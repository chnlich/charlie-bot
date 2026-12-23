// ---------------------------------------------------------------------------
// The open path's last-state contract (sidebar/last-state.js), driven through
// the real session-view.js, filters.js and last-state.js modules. The page's
// document routes dispatchEvent to its listeners, so the charliebot:* seams
// between the modules run as they do in the browser.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');

const {
  bootstrapPayload,
  buildSwitchFlowHarness,
  buildUsageElements,
  makeSessionMeta,
  makeSidebarRow,
  OFFLINE_PANEL_MARK,
} = require('./session_context_stub');
const { createElement } = require('./lib/dom_vm');

// The delay the catch-up line waits for, as sidebar/last-state.js names it.
const CATCH_UP_LINE_DELAY_MS = Number(
  fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'sidebar', 'last-state.js'), 'utf8')
    .match(/const CATCH_UP_LINE_DELAY_MS = (\d+);/)[1]);

const STORED_AT_HEADER = 'X-CharlieBot-Stored-At';
const NETWORK_ONLY_HEADER = 'X-CharlieBot-Network-Only';
const STORED_AT = '2026-11-06T00:00:00Z';
const STARRED_URL = '/api/sessions/starred';

const flush = () => new Promise((resolve) => setImmediate(resolve));

// The response headers the page reads: a stored copy carries the stored-at time, a network answer none.
function responseHeaders({stored}) {
  return {get: (name) => (stored && name === STORED_AT_HEADER ? STORED_AT : null)};
}

const LOAD_READ = '/api/sessions/session-b/read?page_dot=false';

// The page the open runs in. Every GET parks until the test answers it, so the test owns the order in which the
// first screen, the list refresh and the socket's catch-up land. The Starred view is the list the refresh reads: it
// has no workspace badges to answer beside it.
function buildOpenHarness() {
  const page = {requests: [], readPosts: [], log: [], paints: [], markerWhenRendered: []};
  const h = buildSwitchFlowHarness({
    rows: [makeSidebarRow('session-a', 'Alpha'), makeSidebarRow('session-b', 'Beta')],
    scrollHeight: 100,
    fields: {},
    fetch: (_h, url, opts = {}) => {
      if (/\/read(\?page_dot=(true|false))?$/.test(url) && opts.method === 'POST') {
        page.readPosts.push(url);
        return Promise.resolve({
          ok: true, status: 200, headers: responseHeaders({stored: false}), json: async () => ({})});
      }
      page.log.push('fetch ' + url);
      return new Promise((resolve, reject) => {
        page.requests.push({
          url,
          headers: opts.headers || {},
          respond(body, {stored = false} = {}) {
            resolve({ok: true, status: 200, headers: responseHeaders({stored}), json: async () => body});
          },
          refuse(status) {
            resolve({ok: false, status, headers: responseHeaders({stored: false}), json: async () => ({})});
          },
          fail(error) { reject(error); },
        });
      });
    },
    contextTweaks: (context, harness) => {
      context.TextEncoder = TextEncoder;
      // The frame hold's render records the completion marker the list carries when the held frames render.
      const renderHeld = context.endFrameHold;
      context.endFrameHold = () => {
        page.markerWhenRendered.push(harness.elements.get('messages').getAttribute('data-catch-up') ?? null);
        renderHeld();
      };
      const handlers = new Map();
      context.document.addEventListener = (type, handler) => {
        if (!handlers.has(type)) handlers.set(type, []);
        handlers.get(type).push(handler);
      };
      context.document.dispatchEvent = (event) => {
        (handlers.get(event.type) || []).forEach((handler) => handler(event));
        return true;
      };
      // A user sign the owed-read gate listens for (owed-read.js).
      context.document.removeEventListener = (type, handler) => {
        handlers.set(type, (handlers.get(type) || []).filter((added) => added !== handler));
      };
      harness.fireSign = (type) => {
        (handlers.get(type) || []).forEach((handler) => handler({type}));
      };
      harness.listenerCount = (type) => (handlers.get(type) || []).length;
    },
  });
  h.elements.set('session-list', createElement());
  h.context.currentFilter = 'starred';
  const paint = h.context.renderSessionView;
  h.context.renderSessionView = (data, options) => {
    page.log.push('paint ' + data.session.id);
    page.paints.push(options);
    return paint(data, options);
  };
  return {h, page};
}

function requestsTo(page, suffix) {
  return page.requests.filter((request) => request.url.endsWith(suffix));
}

function lastRequestTo(page, suffix) {
  const found = requestsTo(page, suffix);
  assert.ok(found.length > 0, 'no request to ' + suffix);
  return found[found.length - 1];
}

// The chat column's mark: shown, and the freshness state it carries.
function markOf(h) {
  const mark = h.elements.get('freshness-mark');
  return {shown: !mark.classList.contains('hidden'), state: mark.getAttribute('data-freshness') ?? null};
}

// The message list, which carries the catch-up completion marker.
function messagesOf(h) {
  return h.elements.get('messages');
}

// The catch-up hint in the tag row: shown while the open's shown list is incomplete.
function lineShown(h) {
  return !h.elements.get('catch-up-line').classList.contains('hidden');
}

// The page's timers are held rather than run, so a test says when the catch-up line's delay has passed. A timer
// the page clears is cancelled, as the browser would cancel it.
function holdTimers(h) {
  const held = [];
  h.context.setTimeout = (fn, ms) => {
    const timer = {fn, ms, cancelled: false};
    held.push(timer);
    return timer;
  };
  h.context.clearTimeout = (timer) => {
    if (timer) timer.cancelled = true;
  };
  const lineDelays = () => held.filter((timer) => !timer.cancelled && timer.ms === CATCH_UP_LINE_DELAY_MS);
  return {
    pendingLineDelays: () => lineDelays().length,
    passLineDelay() {
      for (const timer of lineDelays()) {
        timer.cancelled = true;
        timer.fn();
      }
    },
  };
}

// Opens a session whose first screen answers from a stored copy, and leaves the sidebar list refresh and the
// socket's catch-up pending.
async function openFromCopy(h, page, sessionId, body) {
  const opened = h.context.switchSession(sessionId);
  await flush();
  lastRequestTo(page, '/bootstrap').respond(body, {stored: true});
  await opened;
}

function dispatchPage(h, type, detail) {
  h.context.document.dispatchEvent(new h.context.CustomEvent(type, {detail}));
}

test('a network open paints the header usage row from its first screen, with no usage request', async () => {
  const {h, page} = buildOpenHarness();
  for (const [id, el] of buildUsageElements()) h.elements.set(id, el);
  const usage = {context_tokens: 1000, context_full: 10000, context_compact_at: 8000, total_cost_usd: null,
    total_cost_error: null};

  const opened = h.context.openSession('session-b', null);
  page.requests[0].respond({...bootstrapPayload('session-b', 0, false), usage});
  await opened;

  assert.equal(h.elements.get('usage-indicator').classList.contains('hidden'), false, 'the row shows on the first paint');
  assert.notEqual(h.elements.get('usage-text').textContent, '', 'the row names the session context');
  assert.deepEqual(page.log.filter((entry) => /\/usage$/.test(entry.replace(/^fetch /, ''))), [],
      'the first screen carries the usage, so the open requests none');
});

test('a stored first screen paints its messages before the sidebar list refresh starts', async () => {
  const {h, page} = buildOpenHarness();

  await openFromCopy(h, page, 'session-b', bootstrapPayload('session-b', 0, false));

  const paintedAt = page.log.indexOf('paint session-b');
  const refreshedAt = page.log.indexOf('fetch ' + STARRED_URL);
  assert.ok(paintedAt >= 0 && refreshedAt >= 0, page.log.join(', '));
  assert.ok(paintedAt < refreshedAt, 'the messages paint before the list refresh is requested');
  // The copy's paint names it as stored, so the turn engine builds its first window before the paint.
  assert.equal(page.paints[0].stored, true, 'the copy paints with its stored flag');
});

test('the first screen\'s render announces its messages for the page\'s own timing', async () => {
  const {h, page} = buildOpenHarness();
  const announced = [];
  h.context.document.addEventListener('charliebot:session-rendered', (event) => announced.push(event.detail));
  const body = bootstrapPayload('session-b', 0, false);
  body.messages = [{id: 9, role: 'assistant', content: 'newest', event_index: 5}];

  await openFromCopy(h, page, 'session-b', body);

  assert.equal(announced.length, 1);
  assert.equal(announced[0].sessionId, 'session-b');
  assert.equal(announced[0].messages[announced[0].messages.length - 1].id, 9);
});

test('a stored copy shows the mark until catch-up and the list refresh land, then posts the read', async () => {
  const {h, page} = buildOpenHarness();
  await openFromCopy(h, page, 'session-b', bootstrapPayload('session-b', 0, false));

  assert.deepEqual(markOf(h), {shown: true, state: 'not-current'});
  assert.deepEqual(page.readPosts, [], 'no read before the catch-up');

  h.context.onSocketCatchupComplete(6);
  await flush();
  assert.deepEqual(markOf(h), {shown: true, state: 'not-current'}, 'the list refresh still runs');
  assert.deepEqual(page.readPosts, [], 'no read before the list refresh');

  const refresh = lastRequestTo(page, STARRED_URL);
  assert.equal(refresh.headers[NETWORK_ONLY_HEADER], '1', 'the refresh must reach the network');
  refresh.respond([makeSessionMeta('session-b')]);
  await flush();

  assert.deepEqual(markOf(h), {shown: false, state: null});
  assert.deepEqual(page.readPosts, ['/api/sessions/session-b/read?page_dot=false']);
});

test('a stored position past the session event total discards the copy and fetches the first screen', async () => {
  const {h, page} = buildOpenHarness();
  await openFromCopy(h, page, 'session-b', {...bootstrapPayload('session-b', 0, false), event_count: 9});
  lastRequestTo(page, STARRED_URL).respond([makeSessionMeta('session-b')]);
  await flush();

  h.context.onSocketCatchupComplete(6);
  await flush();

  const firstScreens = requestsTo(page, '/bootstrap');
  assert.equal(firstScreens.length, 2, 'the copy is replaced by one network first-screen request');
  assert.equal(firstScreens[1].headers[NETWORK_ONLY_HEADER], '1');
  assert.deepEqual(page.readPosts, [], 'no read while the network first screen waits for its catch-up');

  firstScreens[1].respond(bootstrapPayload('session-b', 0, false));
  await flush();
  assert.equal(page.log.filter((entry) => entry === 'paint session-b').length, 2, 'the network first screen paints');
  assert.deepEqual(markOf(h), {shown: false, state: null});

  h.context.onSocketCatchupComplete(6);
  await flush();
  assert.deepEqual(page.readPosts, ['/api/sessions/session-b/read?page_dot=false'], 'the read posts once, after the second catch-up');
});

test('a socket replay larger than the stored first screen fetches the first screen', async () => {
  const {h, page} = buildOpenHarness();
  await openFromCopy(h, page, 'session-b', bootstrapPayload('session-b', 0, false));

  dispatchPage(h, 'charliebot:client-socket-replay', {bytes: 1});
  assert.equal(requestsTo(page, '/bootstrap').length, 1, 'a replay within the copy keeps it');

  dispatchPage(h, 'charliebot:client-socket-replay', {bytes: 1000000});
  const firstScreens = requestsTo(page, '/bootstrap');
  assert.equal(firstScreens.length, 2, 'a replay past the copy requests the first screen again');
  assert.equal(firstScreens[1].headers[NETWORK_ONLY_HEADER], '1');
});

test('a stored copy whose catch-up ends before the line delay never shows the catch-up line', async () => {
  const {h, page} = buildOpenHarness();
  const timers = holdTimers(h);
  await openFromCopy(h, page, 'session-b', bootstrapPayload('session-b', 0, false));

  assert.equal(lineShown(h), false, 'the copy paints without the line: the line waits for its delay');
  assert.equal(timers.pendingLineDelays(), 1, 'the open holds one delay for the line');
  assert.deepEqual(h.context.frameHolds, ['begin']);

  h.context.onSocketCatchupComplete(6);
  assert.equal(timers.pendingLineDelays(), 0, 'the end of the catch-up cancels the delay');
  timers.passLineDelay();
  assert.equal(lineShown(h), false, 'the line never enters the layout, so it never leaves');
  assert.deepEqual(h.context.frameHolds, ['begin', 'end'], 'the held frames render in the same step');
  assert.deepEqual(markOf(h), {shown: true, state: 'not-current'}, 'the mark still waits on the list refresh');
  assert.equal(messagesOf(h).getAttribute('data-catch-up'), 'done', 'the completion marker shows the catch-up ended');
});

test('a warm open renders the frames its replay carries before the completion marker is set', async () => {
  const {h, page} = buildOpenHarness();
  holdTimers(h);
  await openFromCopy(h, page, 'session-b', bootstrapPayload('session-b', 0, false));

  // The copy holds six events. Two more were written before the open: the socket replays them inside the catch-up,
  // then ends it at a total of eight events.
  dispatchPage(h, 'charliebot:client-socket-replay', {bytes: 1});
  dispatchPage(h, 'charliebot:client-socket-replay', {bytes: 1});
  h.context.onSocketCatchupComplete(8);

  assert.deepEqual(page.markerWhenRendered, [null], 'the replayed frames render while the marker is still unset');
  assert.equal(messagesOf(h).getAttribute('data-catch-up'), 'done', 'the marker follows the render');
});

test('a stored copy shows the catch-up line once its catch-up runs past the delay, until the shown list is complete', async () => {
  const {h, page} = buildOpenHarness();
  const timers = holdTimers(h);
  await openFromCopy(h, page, 'session-b', bootstrapPayload('session-b', 0, false));
  assert.equal(lineShown(h), false);

  timers.passLineDelay();
  assert.equal(lineShown(h), true, 'a catch-up still running past the delay shows the line');
  assert.deepEqual(h.context.frameHolds, ['begin']);

  h.context.onSocketCatchupComplete(6);
  assert.equal(lineShown(h), false, 'the line leaves when the replay ends');
  assert.deepEqual(h.context.frameHolds, ['begin', 'end'], 'the held frames render in the same step');
  assert.equal(messagesOf(h).getAttribute('data-catch-up'), 'done', 'the completion marker shows the catch-up ended');
});

test('a catch-up marks its list running until it ends, and a later open clears the previous mark', async () => {
  const {h, page} = buildOpenHarness();
  holdTimers(h);
  await openFromCopy(h, page, 'session-b', bootstrapPayload('session-b', 0, false));
  assert.notEqual(messagesOf(h).getAttribute('data-catch-up'), 'done', 'a running catch-up carries no done mark');

  h.context.onSocketCatchupComplete(6);
  assert.equal(messagesOf(h).getAttribute('data-catch-up'), 'done');

  await openFromCopy(h, page, 'session-a', bootstrapPayload('session-a', 0, false));
  assert.notEqual(messagesOf(h).getAttribute('data-catch-up'), 'done', 'the next open starts without the previous done mark');
});

test('a stored copy pins a reader the engine keeps at the bottom once its first screen is in the list', async () => {
  const {h, page} = buildOpenHarness();
  holdTimers(h);
  let pins = 0;
  h.context.scrollToBottom = () => { pins += 1; };
  // The engine's other methods are no-ops here: only its pin state is under test.
  const engine = new Proxy({pinnedIntent: true}, {get: (target, key) => (key in target ? target[key] : () => {})});
  h.context.Chat.activeTurnEngineFor = () => engine;
  await openFromCopy(h, page, 'session-b', bootstrapPayload('session-b', 0, false));
  assert.equal(lineShown(h), false, 'the line still waits for its delay');
  assert.equal(pins, 1, 'the open pins the reader once, after the first screen, in place of the line\'s entry pin');
});

test('a stored copy leaves a reader the engine does not pin where the mount put it', async () => {
  const {h, page} = buildOpenHarness();
  holdTimers(h);
  let pins = 0;
  h.context.scrollToBottom = () => { pins += 1; };
  // The engine's other methods are no-ops here: only its pin state is under test.
  const engine = new Proxy({pinnedIntent: false}, {get: (target, key) => (key in target ? target[key] : () => {})});
  h.context.Chat.activeTurnEngineFor = () => engine;
  await openFromCopy(h, page, 'session-b', bootstrapPayload('session-b', 0, false));
  assert.equal(pins, 0, 'a reader mid-history keeps its place');
});

test('a network open shows the catch-up line only once its replay runs past the delay', async () => {
  const {h, page} = buildOpenHarness();
  const timers = holdTimers(h);

  const opened = h.context.openSession('session-b', null);
  page.requests[0].respond(bootstrapPayload('session-b', 0, false));
  await opened;

  assert.equal(lineShown(h), false, 'the network first screen waits for the line delay before it shows the line');
  assert.deepEqual(h.context.frameHolds, ['begin']);

  timers.passLineDelay();
  assert.equal(lineShown(h), true, 'the network first screen waits for its replay under the line');

  h.context.onSocketCatchupComplete(6);
  assert.equal(lineShown(h), false);
  assert.deepEqual(h.context.frameHolds, ['begin', 'end']);
});

test('a replay past the copy sends one first-screen refetch per open, however many frames pass the copy', async () => {
  const {h, page} = buildOpenHarness();
  const timers = holdTimers(h);
  await openFromCopy(h, page, 'session-b', bootstrapPayload('session-b', 0, false));
  timers.passLineDelay();

  for (let i = 0; i < 5; i += 1) dispatchPage(h, 'charliebot:client-socket-replay', {bytes: 1000000});
  assert.equal(requestsTo(page, '/bootstrap').length, 2, 'one refetch request, not one per replay frame');

  h.context.onSocketCatchupComplete(6);
  assert.equal(requestsTo(page, '/bootstrap').length, 2, 'the old replay\'s end asks nothing more');
  assert.equal(lineShown(h), true, 'the refetch still owns the catch-up');

  requestsTo(page, '/bootstrap')[1].respond(bootstrapPayload('session-b', 0, false));
  await flush();
  assert.equal(page.log.filter((entry) => entry === 'paint session-b').length, 2, 'the network first screen paints');
  assert.equal(lineShown(h), true, 'the refetched first screen waits for its own replay');

  h.context.onSocketCatchupComplete(6);
  assert.equal(lineShown(h), false);
  assert.deepEqual(h.context.frameHolds, ['begin', 'begin', 'end'], 'the refetch restarts the hold, then it ends');
});

test('a first-screen refetch the server refuses keeps the copy and its mark, and releases the held frames', async () => {
  const {h, page} = buildOpenHarness();
  await openFromCopy(h, page, 'session-b', bootstrapPayload('session-b', 0, false));

  dispatchPage(h, 'charliebot:client-socket-replay', {bytes: 1000000});
  requestsTo(page, '/bootstrap')[1].refuse(404);
  await flush();

  assert.equal(lineShown(h), false, 'no answer is pending for the line to wait on');
  assert.deepEqual(h.context.frameHolds, ['begin', 'end'], 'the socket\'s frames render as they arrive from here on');
  assert.deepEqual(markOf(h), {shown: true, state: 'not-current'}, 'the copy stays marked as not current');
  assert.equal(messagesOf(h).getAttribute('data-catch-up') ?? null, null, 'the marker waits for the replay still running');

  h.context.onSocketCatchupComplete(6);
  assert.equal(messagesOf(h).getAttribute('data-catch-up'), 'done', 'the replay\'s end ends the refused catch-up');
});

test('a first-screen refetch refused after its replay has ended sets the marker at the refusal', async () => {
  const {h, page} = buildOpenHarness();
  await openFromCopy(h, page, 'session-b', bootstrapPayload('session-b', 0, false));

  dispatchPage(h, 'charliebot:client-socket-replay', {bytes: 1000000});
  h.context.onSocketCatchupComplete(6);
  assert.equal(messagesOf(h).getAttribute('data-catch-up') ?? null, null, 'the refetch still owns the shown list');

  requestsTo(page, '/bootstrap')[1].refuse(404);
  await flush();
  assert.equal(messagesOf(h).getAttribute('data-catch-up'), 'done', 'the refusal ends a catch-up whose replay ended');
});

test('a switch away from an open still catching up drops its line and its held frames', async () => {
  const {h, page} = buildOpenHarness();
  const timers = holdTimers(h);
  await openFromCopy(h, page, 'session-b', bootstrapPayload('session-b', 0, false));
  timers.passLineDelay();
  assert.equal(lineShown(h), true);

  h.context.switchSession('session-a');

  assert.equal(lineShown(h), false, 'the placeholder shows under no catch-up line');
  assert.deepEqual(h.context.frameHolds, ['begin', 'drop']);
});

test('a page load on an already-read session posts one read once it is current', async () => {
  const {h, page} = buildOpenHarness();
  const listenersBefore = h.listenerCount('pointermove');

  const opened = h.context.openSession('session-b', null, false);
  assert.equal(page.requests.length, 1, 'the first-screen request leaves before any await');
  assert.ok(page.requests[0].url.endsWith('/api/sessions/session-b/bootstrap'), page.requests[0].url);

  page.requests[0].respond(bootstrapPayload('session-b', 0, false));
  await opened;

  assert.equal(requestsTo(page, STARRED_URL).length, 0, 'a network first screen starts no list refresh');
  assert.deepEqual(markOf(h), {shown: false, state: null});
  assert.deepEqual(page.readPosts, [], 'no read before the catch-up');

  h.context.onSocketCatchupComplete(6);
  assert.deepEqual(page.readPosts, [LOAD_READ]);
  assert.equal(h.listenerCount('pointermove'), listenersBefore, 'no sign listener is added');

  // A dropped socket or a restarted server ends another replay on the same page.
  h.context.onSocketCatchupComplete(6);
  h.fireSign('pointermove');
  assert.deepEqual(page.readPosts, [LOAD_READ], 'a reconnect and a later sign post no other read');
});

test('a hidden page load posts its read only when the page turns visible', async () => {
  const {h, page} = buildOpenHarness();
  h.context.document.hidden = true;

  const opened = h.context.openSession('session-b', null, false);
  page.requests[0].respond(bootstrapPayload('session-b', 0, false));
  await opened;
  h.context.onSocketCatchupComplete(6);
  h.fireSign('visibilitychange');
  assert.deepEqual(page.readPosts, [], 'no read while nobody can see the page');

  h.context.document.hidden = false;
  h.fireSign('visibilitychange');
  h.fireSign('visibilitychange');
  assert.deepEqual(page.readPosts, [LOAD_READ]);
});

test('a load by the protocol recovery, or on a session its first screen names unread, posts no read', async () => {
  for (const unread of [false, true]) {
    const {h, page} = buildOpenHarness();
    if (!unread) h.context.sessionStorage.setItem('charliebot-protocol-recovery', 'v1');
    const body = bootstrapPayload('session-b', 0, false);
    body.session.has_unread = unread;

    const opened = h.context.openSession('session-b', null, false);
    page.requests[0].respond(body);
    await opened;
    h.context.onSocketCatchupComplete(6);

    assert.deepEqual(page.readPosts, [], unread ? 'unread waits for a sign' : 'the recovery reload records nothing');
  }
});

test('unread content that arrives during a boot catch-up reads once, at the first sign', async () => {
  const {h, page} = buildOpenHarness();

  const opened = h.context.openSession('session-b', null, false);
  page.requests[0].respond(bootstrapPayload('session-b', 0, false));
  await opened;

  h.context.recordUnreadFact('session-b', true);
  assert.deepEqual(page.readPosts, [], 'unread content with no user sign posts no read');
  h.fireSign('pointermove');
  assert.deepEqual(page.readPosts, ['/api/sessions/session-b/read'], 'the sign posts the one read');
  assert.equal(h.context.ownUnread('session-b'), false);

  h.context.onSocketCatchupComplete(6);
  assert.deepEqual(page.readPosts, ['/api/sessions/session-b/read'],
      'catch-up complete neither posts nor owes another read for the same content');
});

test('a welcome-page row click loads the page with no user start: the read waits for a sign', async () => {
  const {h, page} = buildOpenHarness();
  h.context.SESSION_ID = null;
  h.context.switchSession('session-b');

  assert.equal(h.context.location.href, '/?session=session-b', 'the full load carries no click marker');
  assert.deepEqual(page.requests, [], 'the welcome view starts no open of its own');
});

test('a boot on an unread session keeps its dot until a user sign reads it', async () => {
  const {h, page} = buildOpenHarness();
  h.context.recordUnreadFact('session-b', true);

  const opened = h.context.openSession('session-b', null, false);
  page.requests[0].respond(bootstrapPayload('session-b', 0, false));
  await opened;
  h.context.onSocketCatchupComplete(6);

  assert.equal(h.context.ownUnread('session-b'), true, 'the boot keeps the unread fact and the dot');
  assert.deepEqual(page.readPosts, [], 'no read before a user sign');
  h.fireSign('wheel');
  assert.deepEqual(page.readPosts, ['/api/sessions/session-b/read?page_dot=true']);
  assert.equal(h.context.ownUnread('session-b'), false);
});

test('a shell list copy waits for the first screen before starting its refresh', async () => {
  const {h, page} = buildOpenHarness();
  h.context.SESSION_ID = null;
  h.context.location.search = '?session=session-b';
  let currentEvents = 0;
  h.context.document.addEventListener('charliebot:page-current', () => { currentEvents += 1; });

  dispatchPage(h, 'charliebot:stored-list');

  assert.equal(requestsTo(page, STARRED_URL).length, 0, 'no list refresh precedes the first screen');
  assert.deepEqual(markOf(h), {shown: true, state: 'not-current'});

  const opening = h.context.openSession('session-b', null, false);
  await flush();
  lastRequestTo(page, '/bootstrap').respond(bootstrapPayload('session-b', 0, false), {stored: true});
  await opening;

  assert.equal(requestsTo(page, STARRED_URL).length, 1, 'the first screen starts one list refresh');
  assert.deepEqual(page.readPosts, [], 'the read waits for both catch-up parts');
  h.context.onSocketCatchupComplete(6);
  await flush();
  assert.equal(currentEvents, 0, 'the page is not current while the list refresh is pending');

  lastRequestTo(page, STARRED_URL).respond([makeSessionMeta('session-b')]);
  await flush();

  assert.equal(currentEvents, 1);
  assert.deepEqual(markOf(h), {shown: false, state: null});
  assert.deepEqual(page.readPosts, [LOAD_READ], 'the shell open is a page load on a read session');
  h.fireSign('keydown');
  assert.deepEqual(page.readPosts, [LOAD_READ], 'a sign after the shell open posts nothing more');
});

test('a refused shell open still refreshes its stored list, whichever answers first', async () => {
  for (const listFirst of [true, false]) {
    const {h, page} = buildOpenHarness();
    h.context.SESSION_ID = null;
    h.context.location.search = '?session=session-b';
    // With no session open, the list refresh reads the session id from the page URL.
    h.context.location.href = 'http://page.invalid/?session=session-b';
    h.context.URL = URL;

    if (listFirst) dispatchPage(h, 'charliebot:stored-list');
    const opening = h.context.openSession('session-b', null, false);
    await flush();
    lastRequestTo(page, '/bootstrap').refuse(404);
    await opening;
    if (!listFirst) dispatchPage(h, 'charliebot:stored-list');

    lastRequestTo(page, STARRED_URL).respond([makeSessionMeta('session-b')]);
    await flush();
    assert.deepEqual(markOf(h), {shown: false, state: null}, 'list answered first: ' + listFirst);
  }
});

test('an offline open with no stored copy names the missing copy and shows the offline mark', async () => {
  const {h, page} = buildOpenHarness();
  for (const [id, el] of buildUsageElements()) h.elements.set(id, el);
  h.context.navigator = {userAgent: 'TestAgent/1.0', onLine: false};

  h.context.switchSession('session-b');
  await flush();
  page.requests[0].fail(new TypeError('Failed to fetch'));
  await flush();

  const placeholder = h.messages.children.find((child) => child.id === 'switch-placeholder');
  assert.ok(placeholder, 'the switch placeholder stays on screen while the open retries');
  assert.equal(placeholder.textContent, h.context.NO_LOCAL_COPY_LABEL);
  assert.equal(h.elements.get('usage-text')?.innerHTML, OFFLINE_PANEL_MARK, 'the usage cell carries the offline mark');
});

test('an offline usage panel shows the offline label and loads no usage', async () => {
  const {h} = buildOpenHarness();
  for (const [id, el] of buildUsageElements()) h.elements.set(id, el);
  h.context.navigator = {userAgent: 'TestAgent/1.0', onLine: false};

  h.context.renderUsageFromData({});

  assert.equal(h.elements.get('usage-text')?.innerHTML, OFFLINE_PANEL_MARK);
});
