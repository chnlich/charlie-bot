const assert = require('node:assert/strict');
const test = require('node:test');

// A network answer: no stored-copy header (view-requests.js isStoredResponse reads it).
const NO_STORED_COPY = {get: () => null};

const {bootstrapPayload, buildSwitchFlowHarness, makeSidebarRow} =
  require('./session_context_stub');

const PENDING = Symbol('pending');

const A_PAGE_900 = '/api/sessions/session-a/events?before=900&limit=40';
const B_PAGE_500 = '/api/sessions/session-b/events?before=500&limit=40';

const BOOTSTRAP = {
  'session-a': bootstrapPayload('session-a', 900, true),
  'session-b': bootstrapPayload('session-b', 500, true),
};

// The stale flight's payload: a successful page carrying A's own next cursor
// (800) and content marker (A-OLDER-PAGE) that must never reach B's view.
function aPage(hasMore) {
  return {
    has_more: hasMore,
    next_before: 800,
    messages: [{id: 'a-old-1', role: 'assistant', content: 'A-OLDER-PAGE', event_index: 899}],
  };
}

// B's own page: strictly decreasing cursor so the no-progress guard stays
// quiet. has_more bottoms out below 100, which ends every fill chain of the
// harness (its container never grows) and keeps a never-awaited re-entry from
// flooding it.
function bPage(before) {
  return {
    has_more: before - 50 > 100,
    next_before: before - 50,
    messages: [{id: 'b-old-' + before, role: 'assistant', content: 'B-OLDER-PAGE', event_index: before - 1}],
  };
}

// eventsHandler(sid, before) answers a pagination fetch: PENDING parks the
// request with its resolve/reject handles recorded in pendingEvents; any
// other value is answered immediately as the page payload.
function buildHarness(eventsHandler) {
  return buildSwitchFlowHarness({
    rows: [
      makeSidebarRow('session-a', 'Alpha'),
      makeSidebarRow('session-b', 'Beta'),
    ],
    scrollHeight: 100,
    fields: {fetchCalls: [], pendingEvents: [], errors: [], preBootstrap: null},
    contextTweaks: (context, h) => { context.console.error = (...args) => h.errors.push(args); },
    fetch: (h, url, opts = {}) => {
      const boot = url.match(/\/api\/sessions\/([^/]+)\/bootstrap/);
      if (boot) {
        // Interleaving (a) hook: the test may land the stale flight inside the
        // bootstrap branch, before the response feeds the render microtask.
        if (h.preBootstrap) {
          const pre = h.preBootstrap;
          h.preBootstrap = null;
          pre();
        }
        return {ok: true, headers: NO_STORED_COPY, status: 200, json: async () => BOOTSTRAP[boot[1]]};
      }
      const page = url.match(/\/api\/sessions\/([^/]+)\/events\?before=(\d+)/);
      if (page) {
        h.fetchCalls.push(url);
        const out = eventsHandler(page[1], Number(page[2]));
        if (out === PENDING) {
          const entry = {sessionId: page[1], before: Number(page[2])};
          entry.done = new Promise((resolve, reject) => {
            entry.resolve = resolve;
            entry.reject = reject;
          });
          h.pendingEvents.push(entry);
          return entry.done.then((payload) => new Response(JSON.stringify(payload), {status: 200}));
        }
        return new Response(JSON.stringify(out), {status: 200});
      }
      return {ok: true, headers: NO_STORED_COPY, status: 200, json: async () => ({})};
    },
  });
}

const alwaysPending = () => PENDING;

// B's first pagination request parks (the test controls when it lands); every
// later B request answers immediately so the fill chain runs on to the end of B's history.
function bFirstPendingThenChain() {
  let bCalls = 0;
  return (sid, before) => {
    if (sid === 'session-a') return PENDING;
    bCalls += 1;
    if (bCalls === 1) return PENDING;
    return bPage(before);
  };
}

// Unswitched normal path: one page with has_more, then the final page.
function aImmediateChain() {
  let calls = 0;
  return (sid, before) => {
    calls += 1;
    return {
      has_more: calls === 1,
      next_before: before - 100,
      messages: [{id: 'a-old-' + calls, role: 'assistant', content: 'A-OLDER-PAGE-' + calls, event_index: before - 1}],
    };
  };
}

function eventsUrls(h, sessionId) {
  return h.fetchCalls.filter((u) => u.includes('/api/sessions/' + sessionId + '/events'));
}

function beforeValues(urls) {
  return urls.map((u) => Number(u.match(/before=(\d+)/)[1]));
}

function findSentinel(h) {
  return h.messages.children.find((c) => c.id === 'load-more-sentinel');
}

function collectText(el) {
  let text = String(el.innerHTML || '') + ' ' + String(el.textContent || '');
  for (const child of el.children) text += ' ' + collectText(child);
  return text;
}

function startHangingAFlight(h) {
  h.context.renderSessionView(BOOTSTRAP['session-a']);
  h.messages.scrollTop = 0;
  h.context.Sidebar.loadOlderIfNeeded(h.messages);
  assert.deepEqual(h.fetchCalls, [A_PAGE_900], 'A pagination must be in flight before the switch');
}

async function completeSwitch(h, sessionId) {
  await h.context.switchSession(sessionId);
}

// Two macrotask turns flush every microtask hop of a landing (fetch await,
// json await, finally). Never `await` a stale flight itself: legacy code
// would hold it open with an auto-continue request the harness parks forever.
async function flush() {
  await new Promise((r) => setImmediate(r));
  await new Promise((r) => setImmediate(r));
}

// ---------------------------------------------------------------------------
// Assertion 1: the interleaving invariant — at every release point, the stale
// landing must leave B exactly as if the flight never existed.
// ---------------------------------------------------------------------------

test('interleaving (a): stale page landing between placeholder and render is dropped wholesale', async () => {
  const h = buildHarness(alwaysPending);
  startHangingAFlight(h);
  // Resolve A inside the bootstrap branch: A's landing microtask lands after
  // the placeholder paint and before B's render microtask.
  h.preBootstrap = () => h.pendingEvents[0].resolve(aPage(true));

  await completeSwitch(h, 'session-b');
  await flush();

  assert.deepEqual(h.fetchCalls, [A_PAGE_900], 'no auto-continue chain and no fresh A request may leak');
  const sentinel = findSentinel(h);
  assert.ok(sentinel, 'B\'s sentinel must survive the stale landing');
  assert.equal(sentinel.getAttribute('data-state'), 'idle', 'B\'s has_more must not be overwritten');
  assert.doesNotMatch(collectText(h.messages), /A-OLDER-PAGE/, 'no A message node in the container');

  h.messages.scrollTop = 0;
  h.context.Sidebar.loadOlderIfNeeded(h.messages);
  assert.deepEqual(eventsUrls(h, 'session-b'), [B_PAGE_500], 'the next request must carry B own cursor');
  assert.equal(eventsUrls(h, 'session-a').length, 1, 'still no fresh A pagination URL');
});

test('interleaving (b): stale page landing after B rendered, no B flight, is dropped wholesale', async () => {
  const h = buildHarness(alwaysPending);
  startHangingAFlight(h);
  await completeSwitch(h, 'session-b');
  // Render pinned scrollTop at scrollHeight(100) > 80, so the switch tail's auto-fetch
  // exited early: B is rendered with no flight of its own.

  h.pendingEvents[0].resolve(aPage(false));  // has_more:false poisons B if applied
  await flush();

  assert.deepEqual(h.fetchCalls, [A_PAGE_900], 'the dropped page must not spawn any request');
  const sentinel = findSentinel(h);
  assert.ok(sentinel, 'a stale has_more:false page must not strip B of its sentinel');
  assert.equal(sentinel.getAttribute('data-state'), 'idle', 'B\'s has_more must not be overwritten');
  assert.doesNotMatch(collectText(h.messages), /A-OLDER-PAGE/, 'no A message node in the container');

  h.messages.scrollTop = 0;
  h.context.Sidebar.loadOlderIfNeeded(h.messages);
  assert.deepEqual(eventsUrls(h, 'session-b'), [B_PAGE_500], 'the next request must carry B own cursor');
  assert.equal(eventsUrls(h, 'session-a').length, 1, 'still no fresh A pagination URL');
});

test('interleaving (c): stale page landing while B own pagination is in flight is dropped', async () => {
  const h = buildHarness(bFirstPendingThenChain());
  startHangingAFlight(h);
  await completeSwitch(h, 'session-b');

  h.messages.scrollTop = 0;
  const bFlight = h.context.Sidebar.loadOlderIfNeeded(h.messages);
  assert.deepEqual(eventsUrls(h, 'session-b'), [B_PAGE_500], 'B own flight is in the air with cursor 500');

  h.pendingEvents[0].resolve(aPage(true));
  await flush();

  h.context.Sidebar.loadOlderIfNeeded(h.messages);
  assert.deepEqual(eventsUrls(h, 'session-b'), [B_PAGE_500], 'the drop must not release B gate ownership');
  assert.equal(eventsUrls(h, 'session-a').length, 1, 'no fresh A pagination URL');

  h.pendingEvents[1].resolve(bPage(500));
  await bFlight;

  assert.deepEqual(beforeValues(eventsUrls(h, 'session-b')), [500, 450, 400, 350, 300, 250, 200, 150],
      'the whole fill chain derives from B own cursor; A next cursor (800) never enters it');
  assert.doesNotMatch(collectText(h.messages), /A-OLDER-PAGE/, 'no A message node in the container');
  assert.ok(!findSentinel(h),
      'B\'s own has_more:false ended the chain; the dropped A page\'s has_more:true never revived it');
});

// ---------------------------------------------------------------------------
// Assertion 2: a rejected stale flight never paints the failure sentinel.
// ---------------------------------------------------------------------------

test('rejected stale flight never paints a failed sentinel onto the new session', async () => {
  const h = buildHarness(alwaysPending);
  startHangingAFlight(h);
  await completeSwitch(h, 'session-b');

  h.pendingEvents[0].reject(new Error('500'));
  await flush();

  const failedNodes = h.messages.children.filter((c) => c.getAttribute('data-state') === 'failed');
  assert.equal(failedNodes.length, 0, 'no data-state=failed sentinel node may land in B view');
  const sentinel = findSentinel(h);
  assert.ok(sentinel);
  assert.equal(sentinel.getAttribute('data-state'), 'idle');
  assert.equal(h.errors.length, 0, 'the stale failure branch (console.error included) is skipped wholesale');
  assert.deepEqual(h.fetchCalls, [A_PAGE_900]);
});

// ---------------------------------------------------------------------------
// Assertion 3: ownership mechanics.
// ---------------------------------------------------------------------------

test('ownership release: after the drop, B paginates again with its own cursor', async () => {
  const h = buildHarness(alwaysPending);
  startHangingAFlight(h);
  await completeSwitch(h, 'session-b');

  h.pendingEvents[0].resolve(aPage(true));
  await flush();
  assert.deepEqual(eventsUrls(h, 'session-b'), [], 'no B request yet');

  h.messages.scrollTop = 0;
  h.context.Sidebar.loadOlderIfNeeded(h.messages);  // direct re-entry via the exported API
  assert.deepEqual(eventsUrls(h, 'session-b'), [B_PAGE_500],
      'the gate is free for B and the request carries B own cursor');
});

test('ownership probe: gate holds while B is in flight, releases on B own completion', async () => {
  const h = buildHarness(bFirstPendingThenChain());
  startHangingAFlight(h);
  await completeSwitch(h, 'session-b');

  h.messages.scrollTop = 0;
  const bFlight = h.context.Sidebar.loadOlderIfNeeded(h.messages);
  assert.deepEqual(eventsUrls(h, 'session-b'), [B_PAGE_500]);

  h.pendingEvents[0].resolve(aPage(true));
  await flush();

  // Probe 1: an injected re-entry while B is in flight must stay gated — a
  // finally that unconditionally cleared the hold would let this fetch out.
  h.context.Sidebar.loadOlderIfNeeded(h.messages);
  assert.deepEqual(eventsUrls(h, 'session-b'), [B_PAGE_500], 're-entry stays gated during B flight');

  // B's own completion releases the hold (credential-equal finally). Each
  // landed page grows the container, so B's first page overflows it and moves
  // the viewport out of the trigger zone. The fill chain stops there with
  // has_more still true.
  const renderPage = h.context.renderMessagesToDetachedContainer;
  h.context.renderMessagesToDetachedContainer = (pageMessages, sessionId) => {
    h.messages.scrollHeight += 1000;
    return renderPage(pageMessages, sessionId);
  };
  h.pendingEvents[1].resolve(bPage(500));
  await bFlight;
  assert.equal(eventsUrls(h, 'session-b').length, 1, 'the overflow settled the fill chain after the first page');

  // Probe 2: a re-entry now issues a fresh request continuing B's cursor.
  h.messages.scrollTop = 0;
  h.context.Sidebar.loadOlderIfNeeded(h.messages);
  const urls = eventsUrls(h, 'session-b');
  assert.equal(urls.length, 2, 'the post-release re-entry issues a fresh request');
  assert.deepEqual(beforeValues(urls), [500, 450], 'the fresh request continues from B own cursor chain');
});

// ---------------------------------------------------------------------------
// Assertion 4: A→B→A — the session leg matches, the generation leg drops.
// ---------------------------------------------------------------------------

test('A-B-A switch-back: the first A flight is dropped on the generation leg alone', async () => {
  const h = buildHarness(alwaysPending);
  startHangingAFlight(h);
  await completeSwitch(h, 'session-b');  // generation 1
  await completeSwitch(h, 'session-a');  // generation 2: session id matches, generation does not

  h.pendingEvents[0].resolve(aPage(true));
  await flush();

  assert.deepEqual(eventsUrls(h, 'session-a'), [A_PAGE_900], 'no auto-continue chain from the stale landing');
  assert.doesNotMatch(collectText(h.messages), /A-OLDER-PAGE/, 'no stale-page message node in the container');
  assert.match(h.messages.innerHTML, /hello from session-a/, 'the re-rendered A view is intact');
  const sentinel = findSentinel(h);
  assert.ok(sentinel);
  assert.equal(sentinel.getAttribute('data-state'), 'idle');

  h.messages.scrollTop = 0;
  h.context.Sidebar.loadOlderIfNeeded(h.messages);
  assert.deepEqual(eventsUrls(h, 'session-a'), [A_PAGE_900, A_PAGE_900],
      'fresh pagination restarts from the bootstrap cursor (900), not the stale page cursor (800)');
});

// ---------------------------------------------------------------------------
// Assertion 5: normal path regression — no switch, one page lands and applies.
// ---------------------------------------------------------------------------

test('unswitched pagination still lands and applies its page and cursor', async () => {
  const h = buildHarness(aImmediateChain());
  h.context.renderSessionView(BOOTSTRAP['session-a']);
  h.messages.scrollTop = 0;

  await h.context.Sidebar.loadOlderIfNeeded(h.messages);

  assert.deepEqual(h.fetchCalls, [A_PAGE_900, '/api/sessions/session-a/events?before=800&limit=40'],
      'the first page landed, advanced the cursor, and viewport-fill continued from it');
  assert.ok(!findSentinel(h), 'the final has_more:false page removed the sentinel');

  h.messages.scrollTop = 0;
  h.context.Sidebar.loadOlderIfNeeded(h.messages);
  assert.equal(h.fetchCalls.length, 2, 'has_more:false was applied — no further request');
});

test('a seek asks for its whole gap in one page, within the route\'s bounds', () => {
  for (const [gap, limit] of [[300, 300], [0, 1], [1_000_000, 16_384]]) {
    const h = buildHarness(alwaysPending);
    h.context.renderSessionView(BOOTSTRAP['session-a']);
    h.context.Sidebar.sessionViewParts.seekOlderUntil(h.messages, () => false, () => {}, () => gap);
    assert.deepEqual(h.fetchCalls, [`/api/sessions/session-a/events?before=900&limit=${limit}`]);
  }
});
