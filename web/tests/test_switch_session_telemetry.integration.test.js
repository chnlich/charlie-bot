const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {answerArchiveConfirmations, baseSessionContext, bootstrapPayload, createChatSidebarContext,
  installSessionDocumentLookups, makeSidebarRow, stubPageTimers} = require('./session_context_stub');
const {createElement, NoopObserver} = require('./lib/dom_vm');
const {readPackageStatic, loadScripts} = require('./lib/static_sources');
const {jsonResponse} = require('./lib/fetch_mock');

// A network answer: no stored-copy header (view-requests.js isStoredResponse reads it).
const NO_STORED_COPY = {get: () => null};

// The wire path the diag package's client-events.js posts each client timing
// event to; an endpoint move on either side breaks the pin.
const CLIENT_EVENTS_URL = '/api/diag/client-events';

// The performance.now() every switch phase reads in the harness.
const SWITCH_CLOCK_MS = 1000;

const tick = () => new Promise((resolve) => setImmediate(resolve));
const flush = async () => { await tick(); await tick(); };

// The harness document calls each listener of an event's type in registration order, as the page's document does. It is
// installed before the page's scripts load, so the listeners a script registers at load (chat/input.js reconciles the
// pending sends at each render) are live.
function recordDocumentListeners(context) {
  const listeners = new Map();
  context.document.addEventListener = (type, listener) => {
    if (!listeners.has(type)) listeners.set(type, []);
    listeners.get(type).push(listener);
  };
  context.document.dispatchEvent = (event) => {
    for (const listener of listeners.get(event.type) || []) listener(event);
    return true;
  };
}

// Core announces each switch phase as a page event, and the diag package's
// listener posts it.
function loadSwitchTelemetry(context) {
  // The Resource Timing entries the switch listener reads the bootstrap's
  // timing from; a test sets resourceEntries to land one on the page. Every
  // phase reads the same clock, so an entry's startTime places it before or
  // inside the switch's window.
  const resourceEntries = [];
  context.performance = Object.assign(context.performance || {}, {
    now: () => SWITCH_CLOCK_MS,
    getEntriesByType: (type) => (type === 'resource' ? resourceEntries : []),
  });
  context.PerformanceObserver = undefined;
  // The package's newest-message watch observes the DOM for each rendered first screen. These switches render no
  // DOM mutations the harness reports, so the observer only has to exist.
  context.MutationObserver = NoopObserver;
  vm.runInContext(readPackageStatic('features', 'diag', 'client-events.js'), context, {filename: 'client-events.js'});
  return resourceEntries;
}

// vm harness for switchSession: bootstrap fetches resolve through manual
// promises (pendingSwitches[i].resolve()), telemetry posts are recorded and
// answered immediately, and every other endpoint gets a benign empty JSON.
// The composer paths ride the real config.js, file-upload.js and chat/input.js,
// since the chat module list loads input.js in page order. So a chat POST, a
// cancel, an upload, a rename and a session create are recorded like the
// telemetry posts are.
function buildSwitchHarness() {
  const bootstrapFetches = [];
  const pendingSwitches = [];
  const telemetryPosts = [];
  const readPosts = [];
  const chatPosts = [];
  const cancelPosts = [];
  const uploadPosts = [];
  const renamePosts = [];
  const sequence = [];
  const failBootstrap = new Set();
  const failBootstrapOnce = new Set();
  const refuseBootstrap = new Set();
  const abortBodies = new Set();  // sessions whose bootstrap body read a newer click aborts
  const signals = [];          // every fetch's {url, signal}, in fetch order
  const retryWaits = [];       // the bootstrap retry backoffs, fired by runWaits
  const knobs = {failTelemetry: false, failChatOnce: false, holdChat: false};
  const payloads = {
    'session-a': bootstrapPayload('session-a', 0, false),
    'session-b': bootstrapPayload('session-b', 0, false),
    'session-c': bootstrapPayload('session-c', 0, false),
  };
  const messages = createElement({id: 'messages'});
  messages.clientHeight = 500;
  messages.scrollHeight = 1000;
  const headerName = createElement({id: 'header-session-name'});
  // getBoundingClientRect stands in for the row geometry startRename anchors on.
  const rowWithGeometry = (sessionId, name) => {
    const row = makeSidebarRow(sessionId, name);
    row.getBoundingClientRect = () => ({top: 0, left: 0, width: 100});
    return row;
  };
  const rows = [
    rowWithGeometry('session-a', 'Alpha'),
    rowWithGeometry('session-b', 'Beta'),
    rowWithGeometry('session-c', 'Gamma'),
  ];
  const elements = new Map([
    ['messages', messages],
    ['header-session-name', headerName],
    ['backend-badge', createElement()],
    ['msg-input', createElement()],
    ['rename-input', createElement({id: 'rename-input', className: 'hidden', select() {}})],
    ['thinking', createElement({className: 'hidden'})],
    ['thinking-time', createElement()],
    ['freshness-mark', createElement({id: 'freshness-mark'})],
    ['catch-up-line', createElement({id: 'catch-up-line', className: 'hidden'})],
    ...rows.map((row) => [row.id, row]),
  ]);

  const {context} = baseSessionContext({elements});
  context.eventCursor = 0;
  context.confirm = () => true;
  context.FormData = class { append() {} };
  installSessionDocumentLookups(context, elements, messages, rows);
  context.fetch = async (url, opts = {}) => {
    if (url === CLIENT_EVENTS_URL) {
      const body = JSON.parse(opts.body);
      telemetryPosts.push(body);
      sequence.push('telemetry:' + body.phase);
      if (knobs.failTelemetry) throw new Error('telemetry down');
      return {ok: true, headers: NO_STORED_COPY, status: 200, json: async () => ({ok: true, headers: NO_STORED_COPY})};
    }
    const readMatch = url.match(/\/api\/sessions\/([^/]+)\/read(?:\?page_dot=(?:true|false))?$/);
    if (readMatch && opts.method === 'POST') {
      readPosts.push(readMatch[1]);
      return {ok: true, headers: NO_STORED_COPY, status: 200, json: async () => ({})};
    }
    if (url.endsWith('/view') && opts.method === 'POST') return jsonResponse({});
    const chatMatch = url.match(/\/api\/chat\/([^/]+)\/message$/);
    if (chatMatch && opts.method === 'POST') {
      const body = JSON.parse(opts.body);
      chatPosts.push({sessionId: chatMatch[1], content: body.content, requestId: body.request_id});
      sequence.push('chat:' + chatMatch[1]);
      if (knobs.holdChat) return new Promise(() => {});
      if (knobs.failChatOnce) {
        knobs.failChatOnce = false;
        throw new Error('chat POST down');
      }
      return {ok: true, headers: NO_STORED_COPY, status: 202, json: async () => ({})};
    }
    const cancelMatch = url.match(/\/api\/chat\/([^/]+)\/cancel$/);
    if (cancelMatch) {
      cancelPosts.push(cancelMatch[1]);
      sequence.push('cancel:' + cancelMatch[1]);
      return {ok: true, headers: NO_STORED_COPY, status: 200, json: async () => ({})};
    }
    const uploadMatch = url.match(/\/api\/chat\/([^/]+)\/upload$/);
    if (uploadMatch) {
      uploadPosts.push({sessionId: uploadMatch[1], filename: opts.body && opts.body.name});
      sequence.push('upload:' + uploadMatch[1]);
      return {ok: true, headers: NO_STORED_COPY, status: 200,
        json: async () => ({filename: 'notes.txt', path: '/tmp/notes.txt', size: 12})};
    }
    const archiveMatch = url.match(/\/api\/sessions\/([^/]+)\/archive$/);
    if (archiveMatch) {
      sequence.push('archive:' + archiveMatch[1]);
      return {ok: true, headers: NO_STORED_COPY, status: 200, json: async () => ({})};
    }
    const renameMatch = url.match(/\/api\/sessions\/([^/]+)$/);
    if (renameMatch && opts.method === 'PATCH') {
      renamePosts.push({sessionId: renameMatch[1], name: JSON.parse(opts.body).name});
      return {ok: true, headers: NO_STORED_COPY, status: 200, json: async () => ({})};
    }
    if (url === '/api/sessions/' && opts.method === 'POST') {
      const created = {id: 'session-new', name: 'Nova', backend: 'claude-opus-4.6', archive_offset: 0,
        thinking_since: null};
      sequence.push('create');
      return {ok: true, headers: NO_STORED_COPY, status: 200, json: async () => created};
    }
    const match = url.match(/\/api\/sessions\/([^/]+)\/bootstrap/);
    bootstrapFetches.push(url);
    signals.push({url, signal: opts.signal || null});
    sequence.push('fetch:' + (match ? match[1] : url));
    if (!match || refuseBootstrap.has(match[1])) {
      return jsonResponse({}, 403);
    }
    if (failBootstrap.has(match[1]) || failBootstrapOnce.delete(match[1])) {
      return jsonResponse({}, 500);
    }
    const entry = {sessionId: match[1]};
    entry.done = new Promise((resolve, reject) => { entry.resolve = resolve; entry.reject = reject; });
    pendingSwitches.push(entry);
    return entry.done.then(() => ({
      ok: true, headers: NO_STORED_COPY,
      status: 200,
      json: async () => {
        if (abortBodies.has(entry.sessionId)) throw Object.assign(new Error('aborted'), {name: 'AbortError'});
        return payloads[entry.sessionId];
      },
    }));
  };
  let locationHref = '';
  context.location = {
    get href() { return locationHref; },
    set href(value) { sequence.push('reload'); locationHref = String(value); },
    protocol: 'http:',
    host: 'localhost:8000',
    search: '',
  };
  stubPageTimers(context);
  // The bootstrap retry backoff records instead of idling: the runWaits helper
  // fires the waits a test has reached, so a retry's second fetch is observable.
  context.setTimeout = (fn, ms) => { retryWaits.push({fn, ms}); return retryWaits.length; };

  recordDocumentListeners(context);
  // The renders that replace the view, logged when the event is dispatched: registered before the page's scripts, so
  // a marker lands ahead of the redraw that a page listener makes on the same event.
  context.document.addEventListener('charliebot:session-rendered', () => sequence.push('render'));
  context.document.addEventListener('charliebot:transcript-repainted', () => sequence.push('repaint'));
  createChatSidebarContext(context);
  // config.js and file-upload.js ride the page ahead of the module list's
  // runtime calls. The real saveDraftNow and showToast replace the base stubs,
  // and the upload gate answers the send path.
  loadScripts(context, ['config.js', 'file-upload.js']);
  const resourceEntries = loadSwitchTelemetry(context);
  // The optimistic bubble's one observable: every user bubble the page draws is recorded with the delivery status it
  // shows, so a test asserts when the bubble appears and which view it lands in through the sequence markers.
  const appendedMessages = [];
  const recordBubble = (msg) => {
    appendedMessages.push({role: msg.role, content: msg.content, requestId: msg.request_id, status: msg.delivery_status});
    sequence.push('append:' + (msg.content || ''));
  };
  context.appendMessage = (role, content, inputMode, timestamp, files, requestId) => {
    const msg = {role, content, request_id: requestId, delivery_status: 'Sending…'};
    recordBubble(msg);
    return msg;
  };
  const renderMessageObject = context.appendMessageObject;
  context.appendMessageObject = (msg, sessionId, forceScroll) => {
    if (msg.role === 'user' && msg.request_id) return recordBubble(msg);
    return renderMessageObject(msg, sessionId, forceScroll);
  };
  return {
    context,
    messages,
    elements,
    headerName,
    bootstrapFetches,
    pendingSwitches,
    telemetryPosts,
    readPosts,
    chatPosts,
    cancelPosts,
    uploadPosts,
    renamePosts,
    appendedMessages,
    sequence,
    failBootstrap,
    failBootstrapOnce,
    refuseBootstrap,
    abortBodies,
    signals,
    retryWaits,
    resourceEntries,
    knobs,
    payloadFor: (sid) => payloads[sid],
    resolveLastSwitch: () => pendingSwitches[pendingSwitches.length - 1].resolve(),
    async runWaits() {
      const pending = retryWaits.splice(0);
      for (const wait of pending) wait.fn();
      await flush();
    },
    signalOf: (urlPart) => {
      const found = signals.filter((entry) => entry.url.includes(urlPart));
      return found.length ? found[found.length - 1].signal : null;
    },
  };
}

// ---------------------------------------------------------------------------
// Acceptance: click-time placeholder, header name, sidebar highlight
// ---------------------------------------------------------------------------

test('click paints the placeholder synchronously over the old session DOM', async () => {
  const h = buildSwitchHarness();
  h.context.renderSessionView(h.payloadFor('session-a'));

  const click = h.context.switchSession('session-b');  // no await: click-time DOM

  assert.deepEqual(h.telemetryPosts.map((t) => t.phase), ['started']);
  const row = h.messages.children[0];
  assert.equal(row.id, 'switch-placeholder', 'placeholder must be the first messages child at click time');
  assert.equal(h.messages.children.length, 1, 'old session DOM must be gone at click time');
  assert.match(row.innerHTML, /class="cb-icon text-blue-400 animate-pulse-dot"/,
      'placeholder must draw the thinking pulse-dot icon');
  assert.match(row.children[0].textContent, /Opening/);
  assert.match(row.children[0].textContent, /Beta/);
  assert.equal(h.headerName.textContent, 'Beta', 'header name must update at click time');
  assert.equal(h.elements.get('session-session-b').classList.contains('bg-blue-600/20'), true,
      'sidebar highlight must move at click time');
  assert.equal(h.elements.get('session-session-a').classList.contains('bg-blue-600/20'), false);

  h.resolveLastSwitch();
  await click;
  assert.match(h.messages.innerHTML, /hello from session-b/, 'render must replace the placeholder');
  assert.equal(h.messages.children.length, 0, 'the placeholder element must not survive the render');
});

test('started telemetry carries exactly the switch schema fields', async () => {
  const h = buildSwitchHarness();

  const click = h.context.switchSession('session-b');
  h.resolveLastSwitch();
  await click;

  assert.equal(h.telemetryPosts.length, 2);
  const started = h.telemetryPosts[0];
  assert.deepEqual(Object.keys(started).sort(), [
    'bound_session', 'client_ts', 'elapsed_ms', 'error', 'from_session', 'generation', 'kind', 'phase',
    'request_start', 'response_end', 'response_start', 'tab_id', 'to_session', 'transfer_size', 'winner_generation',
  ]);
  assert.equal(started.kind, 'switch');
  assert.equal(started.phase, 'started');
  assert.equal(started.from_session, 'session-a');
  assert.equal(started.to_session, 'session-b');
  assert.equal(started.generation, 1);
  assert.equal(started.winner_generation, null);
  assert.equal(started.elapsed_ms, 0);
  assert.equal(started.error, null);
  assert.equal(started.request_start, null, 'the started phase has no Resource Timing entry yet');
  assert.equal(started.transfer_size, null);
  assert.match(started.client_ts, /^\d{4}-\d{2}-\d{2}T/);
  assert.equal(h.telemetryPosts[1].phase, 'completed');
  assert.equal(h.telemetryPosts[1].elapsed_ms >= 0, true);
  assert.equal(h.telemetryPosts[1].transfer_size, null, 'no Resource Timing entry lands without one on the page');
});

test('a completed switch carries its bootstrap Resource Timing', async () => {
  const h = buildSwitchHarness();
  h.resourceEntries.push({
    name: 'http://localhost:8000/api/sessions/session-b/bootstrap',
    startTime: SWITCH_CLOCK_MS + 1,
    requestStart: 120.4,
    responseStart: 410.2,
    responseEnd: 1500.8,
    transferSize: 26592,
  });

  const click = h.context.switchSession('session-b');
  h.resolveLastSwitch();
  await click;

  const completed = h.telemetryPosts[1];
  assert.equal(completed.phase, 'completed');
  assert.deepEqual(
    [completed.request_start, completed.response_start, completed.response_end, completed.transfer_size],
    [120, 410, 1501, 26592]);
});

test('the switch Resource Timing reads only the target session’s bootstrap entry', async () => {
  const h = buildSwitchHarness();
  h.resourceEntries.push({
    name: 'http://localhost:8000/api/sessions/session-z/bootstrap',
    startTime: SWITCH_CLOCK_MS + 1,
    requestStart: 1, responseStart: 2, responseEnd: 3, transferSize: 999,
  });

  const click = h.context.switchSession('session-b');
  h.resolveLastSwitch();
  await click;

  assert.equal(h.telemetryPosts[1].transfer_size, null, 'another session’s bootstrap entry does not apply');
});

test('a switch reports Resource Timing only from a bootstrap that began inside its window', async () => {
  const h = buildSwitchHarness();
  // An earlier switch's fetch of the same session began before this switch's window opened.
  h.resourceEntries.push({
    name: 'http://localhost:8000/api/sessions/session-b/bootstrap',
    startTime: SWITCH_CLOCK_MS - 500,
    requestStart: 1, responseStart: 2, responseEnd: 3, transferSize: 999,
  });

  const click = h.context.switchSession('session-b');
  h.resolveLastSwitch();
  await click;

  assert.deepEqual(h.telemetryPosts.map((post) => [post.phase, post.transfer_size]),
      [['started', null], ['completed', null]],
      'a cache-hit or re-visited switch must not report an earlier fetch’s timing');
});

// ---------------------------------------------------------------------------
// Acceptance: superseded generation + 60s bootstrap cache
// ---------------------------------------------------------------------------

test('superseded generation never renders, logs superseded, and feeds the cache', async () => {
  const h = buildSwitchHarness();
  const p1 = h.context.switchSession('session-b');
  const p2 = h.context.switchSession('session-c');
  h.pendingSwitches[0].resolve();  // b's bootstrap lands after c took over
  await p1;
  h.pendingSwitches[1].resolve();
  await p2;
  h.context.onSocketCatchupComplete(0);  // c's socket catches up: its read posts

  assert.deepEqual(h.telemetryPosts.map((t) => t.phase + ':' + t.to_session), [
    'started:session-b', 'started:session-c', 'superseded:session-b', 'completed:session-c',
  ]);
  const sup = h.telemetryPosts[2];
  assert.equal(sup.generation, 1);
  assert.equal(sup.winner_generation, 2, 'superseded must name the generation that beat it');
  assert.equal(typeof sup.elapsed_ms, 'number');

  assert.match(h.messages.innerHTML, /hello from session-c/);
  assert.doesNotMatch(h.messages.innerHTML, /hello from session-b/);

  // A→B→A: the re-click of b hits the cached bootstrap — zero fetch, direct render.
  const fetchesBefore = h.bootstrapFetches.length;
  await h.context.switchSession('session-b');
  h.context.onSocketCatchupComplete(0);
  assert.equal(h.bootstrapFetches.length, fetchesBefore, 'cache hit must skip the bootstrap fetch');
  assert.match(h.messages.innerHTML, /hello from session-b/);
  assert.doesNotMatch(h.messages.innerHTML, /hello from session-c/);
  assert.deepEqual(h.readPosts, ['session-c', 'session-b'],
      'only landed renders post /read: c network switch, b cache-hit switch');
  assert.equal(h.context.eventCursor, 6, 'cache-hit render must seed the replay cursor');
  assert.equal(h.context.switching, false);
  const completedB = h.telemetryPosts.filter((t) => t.phase === 'completed' && t.to_session === 'session-b');
  assert.equal(completedB.length, 1, 'the cache-hit path must log completed too');
  assert.equal(completedB[0].elapsed_ms < 50, true, 'cache-hit completion should be near-immediate');
});

test('cache hit happens only within the 60s window', async () => {
  const h = buildSwitchHarness();
  const p1 = h.context.switchSession('session-b');
  const p2 = h.context.switchSession('session-c');
  h.pendingSwitches[0].resolve();
  await p1;
  h.pendingSwitches[1].resolve();
  await p2;
  h.context.onSocketCatchupComplete(0);
  // SESSION_ID is now c; b's superseded bootstrap sits in the cache.

  // Age the context clock past the TTL: the re-click must fetch afresh.
  h.context.__clockSkewMs = 0;
  vm.runInContext(
      'const __realDateNow = Date.now; Date.now = () => __realDateNow() + globalThis.__clockSkewMs;',
      h.context);
  h.context.__clockSkewMs = 61000;
  const p3 = h.context.switchSession('session-b');
  h.resolveLastSwitch();
  await p3;
  h.context.onSocketCatchupComplete(0);
  h.context.__clockSkewMs = 0;

  assert.equal(h.bootstrapFetches.filter((u) => u.includes('/session-b/')).length, 2,
      'an expired cache entry must force a fresh fetch (original + aged re-click)');
  assert.match(h.messages.innerHTML, /hello from session-b/);
  assert.deepEqual(h.readPosts, ['session-c', 'session-b'],
      'the aged re-click renders after its fresh fetch and posts /read');
});

// ---------------------------------------------------------------------------
// Acceptance: a refused bootstrap fails the switch in place, a retryable one
// retries on the send path's backoff — the page reloads for neither
// ---------------------------------------------------------------------------

test('a refused bootstrap logs failed and fails the switch in place, with no reload', async () => {
  const h = buildSwitchHarness();
  h.refuseBootstrap.add('session-b');
  // The Talk tab refuses its start on this event, so a failed open must name its session.
  const failedOpens = [];
  h.context.document.addEventListener('charliebot:session-open-failed', (event) => failedOpens.push(event.detail.sessionId));

  await h.context.switchSession('session-b');

  assert.deepEqual(h.sequence, ['telemetry:started', 'fetch:session-b', 'telemetry:failed']);
  assert.deepEqual(failedOpens, ['session-b']);
  const failed = h.telemetryPosts.find((t) => t.phase === 'failed');
  assert.equal(failed.to_session, 'session-b');
  assert.equal(failed.error, '403');
  assert.equal(typeof failed.elapsed_ms, 'number');
  assert.equal(h.context.location.href, '', 'the page must not navigate to a full load');
  assert.equal(h.context.switching, false, 'the failed path must release the switching flag');
  const placeholder = h.messages.children[0];
  assert.equal(placeholder.id, 'switch-placeholder');
  assert.match(placeholder.textContent, /Could not open/, 'the placeholder names the failure');
  assert.match(placeholder.textContent, /click the row to retry/, 'the placeholder names the way back');
});

test('a superseded switch whose body read the newer click aborted ends superseded and leaves the newer placeholder',
    async () => {
  const h = buildSwitchHarness();
  const clickB = h.context.switchSession('session-b');
  const clickC = h.context.switchSession('session-c');
  h.abortBodies.add('session-b');
  h.pendingSwitches[0].resolve();  // b's body read fails with the abort its superseding click sent

  await clickB;

  const ended = h.telemetryPosts.filter((t) => t.phase !== 'started').map((t) => [t.phase, t.to_session]);
  assert.deepEqual(ended, [['superseded', 'session-b']], 'the superseded switch reports superseded, not failed');
  assert.equal(h.context.switching, true, 'the newer switch still owns the switching flag');
  const placeholder = h.messages.children[0];
  assert.equal(placeholder.id, 'switch-placeholder');
  assert.doesNotMatch(placeholder.textContent, /Could not open/, 'the newer placeholder is not overwritten');

  h.resolveLastSwitch();
  await clickC;
  assert.equal(h.context.switching, false);
});

test('a retryable bootstrap failure retries the same request on the send backoff, with no reload', async () => {
  const h = buildSwitchHarness();
  h.failBootstrapOnce.add('session-b');

  const click = h.context.switchSession('session-b');
  await flush();
  assert.equal(h.bootstrapFetches.length, 1, 'the first attempt went out');
  assert.deepEqual(h.retryWaits.map((wait) => wait.ms), [1000], 'the first retry waits one second');
  assert.deepEqual(h.telemetryPosts.map((t) => t.phase), ['started'], 'a retry is not a failure');

  await h.runWaits();
  assert.equal(h.bootstrapFetches.length, 2, 'the retry repeats the same request');
  assert.equal(h.bootstrapFetches[1].endsWith('/api/sessions/session-b/bootstrap'), true);

  h.resolveLastSwitch();
  await click;
  assert.match(h.messages.innerHTML, /hello from session-b/, 'the retry landed the switch');
  assert.deepEqual(h.telemetryPosts.map((t) => t.phase), ['started', 'completed']);
  assert.equal(h.sequence.includes('reload'), false, 'no full page reload on the retry path');
  assert.equal(h.context.switching, false);
});

// ---------------------------------------------------------------------------
// Acceptance: a switch aborts the leaving session's requests and every
// superseded bootstrap
// ---------------------------------------------------------------------------

test('a switch aborts the leaving session’s in-flight pagination and every superseded bootstrap', async () => {
  const h = buildSwitchHarness();
  h.payloadFor('session-a').has_more = true;
  h.context.renderSessionView(h.payloadFor('session-a'));
  h.messages.scrollTop = 0;  // the render parked the stub container at its scrollHeight
  h.context.Sidebar.loadOlderIfNeeded(h.messages);
  assert.equal(h.bootstrapFetches.filter((url) => url.includes('/events')).length, 1,
      'a pagination flight for the displayed session must be in flight');
  const pageSignal = h.signalOf('/events');
  assert.ok(pageSignal, 'the pagination fetch carries an abort signal');

  const clickB = h.context.switchSession('session-b');
  assert.equal(pageSignal.aborted, true, 'the leaving session’s request aborts at the click');

  const bootstrapSignal = h.signalOf('session-b/bootstrap');
  assert.equal(bootstrapSignal.aborted, false, 'the new target’s own bootstrap is not aborted');

  const clickC = h.context.switchSession('session-c');
  assert.equal(bootstrapSignal.aborted, true, 'b’s superseded bootstrap aborts at the newer click');
  h.resolveLastSwitch();
  await clickC;
  h.pendingSwitches[0].resolve();  // b's superseded bootstrap still lands, into the cache
  await clickB;
});

test('clearing the message area triggers no pagination fetch for the session it leaves', async () => {
  const h = buildSwitchHarness();
  h.payloadFor('session-a').has_more = true;
  h.context.renderSessionView(h.payloadFor('session-a'));

  const click = h.context.switchSession('session-b');
  h.context.Sidebar.loadOlderIfNeeded(h.messages);  // what the debounced scroll would call
  assert.deepEqual(h.bootstrapFetches.filter((url) => url.includes('/events')), [],
      'no /events request may go out for the leaving session during the switch window');
  h.resolveLastSwitch();
  await click;
  await flush();
  assert.match(h.messages.innerHTML, /hello from session-b/);
});

// ---------------------------------------------------------------------------
// Acceptance: a render that throws shows the failure line; its retry renders the session
// ---------------------------------------------------------------------------

// The paint's tray render runs late in each paint and reads its global at call time, so a throw there fails a paint
// after the chat area is built. The first `times` calls throw what `makeError` builds.
function failTrayPaints(context, times, makeError = () => new Error('boom')) {
  const real = context.renderPendingTriggersTray;
  assert.equal(typeof real, 'function', 'the paint reaches the tray render through its global');
  let left = times;
  context.renderPendingTriggersTray = (...args) => {
    if (left > 0) {
      left -= 1;
      throw makeError();
    }
    return real(...args);
  };
}

// The console the render guard writes to: the harness records its arguments instead of printing them.
function captureConsoleErrors(context) {
  const errors = [];
  context.console = {error: (...args) => errors.push(args), log: () => {}, warn: () => {}};
  return errors;
}

function failureLine(h) {
  return h.messages.children.find((child) => child.id === 'render-failure') || null;
}

function pressTryAgain(line) {
  for (const handler of line.children[1]._listeners.click) handler({});
}

test('a render that throws shows the failure line, and its retry renders the session', async () => {
  const h = buildSwitchHarness();
  const logged = captureConsoleErrors(h.context);
  failTrayPaints(h.context, 1);

  const click = h.context.switchSession('session-b');
  h.resolveLastSwitch();
  await click;

  const line = failureLine(h);
  assert.ok(line, 'the chat area shows the failure line');
  assert.equal(line.getAttribute('role'), 'alert');
  assert.equal(line.children[0].textContent, 'This session could not be displayed.');
  assert.equal(line.children[1].textContent, 'Try again');
  assert.equal(h.messages.children.length, 1, 'the failed paint leaves nothing beside the line');
  assert.equal(logged.length, 1, 'the error reaches the console');
  assert.equal(logged[0][1].message, 'boom');
  assert.equal(h.context.switching, false, 'the failed switch releases the status poll hold');
  assert.deepEqual(h.telemetryPosts.map((t) => t.phase), ['started', 'render_error']);
  const re = h.telemetryPosts[1];
  assert.equal(re.error, 'boom');
  assert.equal(re.to_session, 'session-b');
  assert.equal(typeof re.elapsed_ms, 'number');

  pressTryAgain(line);
  await flush();
  assert.equal(failureLine(h), null, 'the retry replaces the line with the session');
  assert.match(h.messages.innerHTML, /hello from session-b/, 'the retry shows the session’s messages');
  assert.deepEqual(h.telemetryPosts.map((t) => t.phase), ['started', 'render_error', 'completed']);
});

test('a render that throws on a switch reports the failed open, so Talk refuses to start on it', async () => {
  const h = buildSwitchHarness();
  captureConsoleErrors(h.context);
  // The Talk tab refuses its start on this event: a render that fails leaves the session unshown, as a failed
  // bootstrap does.
  const failedOpens = [];
  h.context.document.addEventListener('charliebot:session-open-failed',
      (event) => failedOpens.push(event.detail.sessionId));
  failTrayPaints(h.context, 1);

  const click = h.context.switchSession('session-b');
  h.resolveLastSwitch();
  await click;

  assert.deepEqual(failedOpens, ['session-b']);
  assert.deepEqual(h.telemetryPosts.map((t) => t.phase), ['started', 'render_error']);
});

test('a retry that throws again shows the failure line and its button again', async () => {
  const h = buildSwitchHarness();
  captureConsoleErrors(h.context);
  failTrayPaints(h.context, 2);

  const click = h.context.switchSession('session-b');
  h.resolveLastSwitch();
  await click;
  pressTryAgain(failureLine(h));
  await flush();

  const line = failureLine(h);
  assert.ok(line, 'the second failure shows the line again');
  assert.equal(line.children[1].textContent, 'Try again');
  assert.deepEqual(h.telemetryPosts.map((t) => t.phase), ['started', 'render_error', 'render_error']);

  pressTryAgain(line);
  await flush();
  assert.equal(failureLine(h), null);
  assert.match(h.messages.innerHTML, /hello from session-b/);
  assert.deepEqual(h.telemetryPosts.map((t) => t.phase), ['started', 'render_error', 'render_error', 'completed']);
});

// Arms one throw in the paint at a named call: `before` throws ahead of the real call, `after` lets it run and throws.
function failOnce(owner, name, when) {
  const real = owner[name];
  assert.equal(typeof real, 'function', `the paint reaches ${name} through its owner`);
  let armed = true;
  owner[name] = (...args) => {
    if (!armed) return real.apply(owner, args);
    armed = false;
    if (when === 'before') throw new Error('boom');
    real.apply(owner, args);
    throw new Error('boom');
  };
}

// Throws on the nth message row the paint builds, so the list mount fails after the rows before it are in.
function failRowBuild(context, nth) {
  const real = context.renderMessage;
  assert.equal(typeof real, 'function', 'the rows are built through renderMessage');
  let built = 0;
  context.renderMessage = (...args) => {
    built += 1;
    if (built === nth) throw new Error('boom');
    return real(...args);
  };
}

const ROW_WORDS = ['one', 'two', 'three', 'four'];

// A session with an older page behind it, so a view that stays armed for pagination would ask for that page.
function pagedSession(h, sessionId) {
  const payload = h.payloadFor(sessionId);
  payload.has_more = true;
  payload.oldest_message_ordinal = 5;
  payload.messages = ROW_WORDS.map((word, i) => ({role: 'assistant', content: 'row ' + word, event_index: 5 + i}));
  return payload;
}

// A message row names its text in a data-raw attribute and again as its visible text: count
// the attribute, once per row.
function countRows(html, text) {
  return html.split(`data-raw="${text}"`).length - 1;
}

function assertPaginationStoodDown(h) {
  assert.equal(h.context.Sidebar.sessionViewParts.viewState.sessionHasMore, false,
      'the failed view stands its pagination down, so no older page is asked for');
}

// Each throw point of the paint: the line stands alone, the failed view stands its pagination down, and the retry
// draws each message once.
const PAINT_THROW_POINTS = [
  {name: 'at the start', arm: (h) => failOnce(h.context, 'setActiveSessionBackend', 'before')},
  {name: 'after the header name', arm: (h) => failOnce(h.context, 'refreshDisplayedSessionName', 'after')},
  {name: 'after Chat.ForYou.viewFor', arm: (h) => failOnce(h.context.Chat.ForYou, 'viewFor', 'after')},
  {name: 'inside the list mount, after three rows', arm: (h) => failRowBuild(h.context, 3)},
  // The turn engine mounts the rows when the page has the engine (the document can walk a tree); its mount moves
  // the stream element into its own holder, so this point is the one that reaches the engine's dispose.
  {name: 'inside the turn engine mount, after three rows', engine: true, arm: (h) => failRowBuild(h.context, 3)},
  {name: 'at the end', arm: (h) => failTrayPaints(h.context, 1)},
];

// Puts the turn engine on the page. The engine reads each node's box to place it, detaches its scroll listener on
// dispose, and empties the container through firstChild; the vm elements have no layout and no firstChild, so every
// box is empty and firstChild reads the first child.
function enableTurnEngine(h) {
  const box = () => ({top: 0, left: 0, width: 0, height: 0, bottom: 0, right: 0});
  Object.defineProperty(h.messages, 'firstChild', {get: () => h.messages.children[0] || null});
  const realCreate = h.context.document.createElement;
  h.context.document.createElement = (...args) => {
    const el = realCreate(...args);
    el.getBoundingClientRect = box;
    el.replaceWith = function replaceWith(node) {
      this.parentNode.insertBefore(node, this);
      this.parentNode.removeChild(this);
    };
    return el;
  };
  h.context.document.createTreeWalker = () => ({});
  h.messages.getBoundingClientRect = box;
  h.messages.removeEventListener = () => {};
}

for (const point of PAINT_THROW_POINTS) {
  test(`a render that throws ${point.name} shows the line alone, and its retry draws each message once`, async () => {
    const h = buildSwitchHarness();
    captureConsoleErrors(h.context);
    if (point.engine) enableTurnEngine(h);
    pagedSession(h, 'session-b');
    point.arm(h);

    const click = h.context.switchSession('session-b');
    h.resolveLastSwitch();
    await click;

    const line = failureLine(h);
    assert.ok(line, 'the chat area shows the failure line');
    assert.equal(h.messages.children.length, 1, 'the line stands alone in the chat area');
    assert.equal(h.messages.children[0], line);
    assertPaginationStoodDown(h);

    pressTryAgain(line);
    await flush();
    assert.equal(failureLine(h), null, 'the retry replaces the line with the session');
    for (const word of ROW_WORDS) {
      const drawn = countRows(h.messages.innerHTML, 'row ' + word);
      // The engine builds its rows in idle slices that the stub's timers never run, so its rows are checked in the
      // browser run; here the retry must not draw a row twice.
      if (point.engine) assert.ok(drawn <= 1, `the retry draws "row ${word}" at most once`);
      else assert.equal(drawn, 1, `the retry draws "row ${word}" once`);
    }
  });
}

test('a transcript poll in flight when a render fails lands no rows under the failure line', async () => {
  const h = buildSwitchHarness();
  captureConsoleErrors(h.context);
  const pollTicks = [];
  h.context.setInterval = (fn) => {
    pollTicks.push(fn);
    return 1;
  };
  const worker = h.payloadFor('session-b');
  worker.session.profile = 'worker';
  worker.worker_summary = {task_state: 'open', runs: [], closing: {}};
  // The transcript request answers only when the test says so, and rejects on an abort as fetch does.
  const transcriptAnswers = [];
  const baseFetch = h.context.fetch;
  h.context.fetch = (url, opts = {}) => {
    if (!url.includes('/transcript?')) return baseFetch(url, opts);
    return new Promise((resolve, reject) => {
      transcriptAnswers.push(resolve);
      opts.signal.addEventListener('abort', () => reject(new Error('aborted')));
    });
  };

  const click = h.context.switchSession('session-b');
  h.resolveLastSwitch();
  await click;
  assert.equal(pollTicks.length, 1, 'the worker open starts the transcript poll');
  const poll = pollTicks[0]();
  await flush();
  assert.equal(transcriptAnswers.length, 1, 'the poll is in flight when the render fails');

  failTrayPaints(h.context, 1);
  h.context.renderSessionView(worker);
  const line = failureLine(h);
  assert.ok(line, 'the re-render fails and shows the line');

  // The poll's answer arrives after the failure: a reset carrying messages the failed view must not draw.
  transcriptAnswers[0]({
    ok: true,
    json: async () => ({
      reset: true,
      messages: [{role: 'assistant', content: 'poll row', event_index: 5}],
      revision: 'r1',
      total: 1,
      summary: {task_state: 'open', runs: [], closing: {}},
    }),
  });
  await poll;
  await flush();
  assert.equal(h.messages.children.length, 1, 'the late poll adds no row beside the line');
  assert.equal(h.messages.children[0], line);
  assert.equal(countRows(h.messages.innerHTML, 'poll row'), 0);
});

test('a message that arrives while the failure line shows adds no row under it', async () => {
  const h = buildSwitchHarness();
  captureConsoleErrors(h.context);
  failTrayPaints(h.context, 1);
  const click = h.context.switchSession('session-b');
  h.resolveLastSwitch();
  await click;
  const line = failureLine(h);
  assert.ok(line, 'the failed render shows the line');

  h.context.appendMessageObject({role: 'assistant', content: 'a live reply', event_index: 9}, 'session-b', false);
  await flush();
  assert.equal(h.messages.children.length, 1, 'the live message adds no row beside the line');
  assert.equal(h.messages.children[0], line);
  assert.equal(countRows(h.messages.innerHTML, 'a live reply'), 0);
});

test('a render_error report carries the error stack cut to its first 2,000 code points', async () => {
  const h = buildSwitchHarness();
  captureConsoleErrors(h.context);
  const stack = '𐍈'.repeat(2500);  // 2,500 code points, 5,000 UTF-16 units: the cut counts code points
  failTrayPaints(h.context, 1, () => {
    const err = new Error('boom');
    err.stack = stack;
    return err;
  });

  const click = h.context.switchSession('session-b');
  h.resolveLastSwitch();
  await click;

  const re = h.telemetryPosts[1];
  assert.equal(re.phase, 'render_error');
  assert.equal(re.stack, Array.from(stack).slice(0, 2000).join(''));
  assert.equal(Array.from(re.stack).length, 2000);
});

// ---------------------------------------------------------------------------
// Acceptance: telemetry failure cannot break switching
// ---------------------------------------------------------------------------

test('telemetry failure cannot break the switch', async () => {
  const h = buildSwitchHarness();
  h.knobs.failTelemetry = true;

  const click = h.context.switchSession('session-b');
  h.resolveLastSwitch();
  await click;

  assert.match(h.messages.innerHTML, /hello from session-b/);
  assert.equal(h.context.switching, false);
  assert.deepEqual(h.telemetryPosts.map((t) => t.phase), ['started', 'completed']);
});

// ---------------------------------------------------------------------------
// Acceptance: the displayed session, the composer target and the held sends
// ---------------------------------------------------------------------------

// The two surfaces the displayed-session module paints agree on one name.
function assertDisplayedAgreement(h, expectedName, label) {
  assert.equal(h.headerName.textContent, expectedName, 'header at ' + label);
  assert.equal(h.context.document.title, expectedName + ' · CharlieBot@localhost:8000', 'title at ' + label);
}

test('a send pressed inside the switch window shows its bubble at once, pending, and posts to the session the header names', async () => {
  const h = buildSwitchHarness();
  h.context.renderSessionView(h.payloadFor('session-a'));

  const click = h.context.switchSession('session-b');  // bootstrap held: the header names Beta
  const input = h.elements.get('msg-input');
  input.value = 'held words';
  await h.context.sendMessage();

  assert.deepEqual(h.appendedMessages.map((bubble) => [bubble.content, bubble.status]), [['held words', 'Sending…']],
      'the bubble shows at press, pending, while S2 still loads');
  assert.deepEqual(h.chatPosts, [], 'the send must wait for the switch to land');
  h.resolveLastSwitch();
  await click;
  await flush();

  assert.deepEqual(h.chatPosts.map((post) => post.sessionId), ['session-b'],
      'the message lands in the session the header named at press');
  assert.equal(h.chatPosts[0].content, 'held words');
  const requestId = h.chatPosts[0].requestId;
  assert.deepEqual(h.appendedMessages, [
    {role: 'user', content: 'held words', requestId, status: 'Sending…'},
    {role: 'user', content: 'held words', requestId, status: 'Sending…'},
  ], 'the landing render draws the bubble again, still pending, in S2’s rendered view');
  assert.ok(h.sequence.indexOf('append:held words') < h.sequence.indexOf('telemetry:completed'),
      'the press bubble is appended before the switch lands');
  assert.ok(h.sequence.lastIndexOf('render') < h.sequence.lastIndexOf('append:held words'),
      'the redraw follows the render that replaced the view');
  assert.ok(h.sequence.lastIndexOf('append:held words') < h.sequence.indexOf('telemetry:completed'),
      'the redraw lands before the switch completes');
  assert.ok(h.sequence.lastIndexOf('append:held words') < h.sequence.indexOf('chat:session-b'),
      'the POST follows the redraw');
});

test('a send in flight keeps its bubble through a transcript reset that repaints the view', async () => {
  const h = buildSwitchHarness();
  const pollTicks = [];
  h.context.setInterval = (fn) => {
    pollTicks.push(fn);
    return 1;
  };
  const worker = h.payloadFor('session-b');
  worker.session.profile = 'worker';
  worker.worker_summary = {task_state: 'open', runs: [], closing: {}};
  // The first transcript answer after the load is a reset with the committed history, which lacks the send. The send's
  // POST stays unanswered, so the bubble is still in flight when the repaint lands.
  const transcriptAnswers = [];
  const baseFetch = h.context.fetch;
  h.context.fetch = (url, opts = {}) => {
    if (!url.includes('/transcript?')) return baseFetch(url, opts);
    return new Promise((resolve) => transcriptAnswers.push(resolve));
  };

  const click = h.context.switchSession('session-b');
  h.resolveLastSwitch();
  await click;
  h.knobs.holdChat = true;
  h.elements.get('msg-input').value = 'reset words';
  // The held POST never settles, so the send's promise stays open: the test does not wait on it.
  h.context.sendMessage();
  await flush();
  assert.deepEqual(h.appendedMessages.map((bubble) => bubble.content), ['reset words'], 'the bubble shows at press');

  const poll = pollTicks[0]();
  await flush();
  assert.equal(transcriptAnswers.length, 1, 'the first transcript poll is in flight');
  transcriptAnswers[0]({
    ok: true,
    json: async () => ({
      reset: true,
      messages: [{role: 'assistant', content: 'history row', event_index: 5}],
      revision: 'r1',
      total: 1,
      summary: {task_state: 'open', runs: [], closing: {}},
    }),
  });
  await poll;
  await flush();

  assert.deepEqual(h.appendedMessages.map((bubble) => [bubble.content, bubble.status]),
      [['reset words', 'Sending…'], ['reset words', 'Sending…']],
      'the repaint draws the bubble again, still pending');
  assert.ok(h.sequence.includes('repaint'), 'the reset repainted the view');
  assert.ok(h.sequence.lastIndexOf('append:reset words') > h.sequence.lastIndexOf('repaint'),
      'the redraw follows the repaint that replaced the bubble');
});

test('a send superseded by a newer click posts to the session it bound, and the new draft is untouched', async () => {
  const h = buildSwitchHarness();
  h.context.renderSessionView(h.payloadFor('session-a'));
  h.context.localStorage.setItem('charliebot-draft-session-b', 'press-time words');
  h.context.localStorage.setItem('charliebot-draft-session-c', 'c draft');

  const clickB = h.context.switchSession('session-b');
  await h.context.sendMessage();  // the composer carries S2's draft; the send binds session-b

  const clickC = h.context.switchSession('session-c');
  h.resolveLastSwitch();
  await clickC;
  await flush();

  assert.deepEqual(h.chatPosts.map((post) => post.sessionId), ['session-b'],
      'the send posts to the session it bound before the newer click swapped the composer');
  assert.equal(h.chatPosts[0].content, 'press-time words');
  assert.equal(h.context.localStorage.getItem('charliebot-draft-session-b'), null,
      'the send cleared the bound session’s draft');
  assert.equal(h.context.localStorage.getItem('charliebot-draft-session-c'), 'c draft',
      'S3’s draft is untouched');
  assert.equal(h.elements.get('msg-input').value, 'c draft');
  assert.ok(h.sequence.indexOf('append:press-time words') < h.sequence.indexOf('fetch:session-c'),
      'the bubble is appended into the dying view before S3’s render, so S3 never shows it');
  h.pendingSwitches[0].resolve();  // b's superseded bootstrap still lands, into the cache
  await clickB;
});

test('header and tab title agree at click, after render and after renames', async () => {
  const h = buildSwitchHarness();
  h.context.renderSessionView(h.payloadFor('session-a'));
  assertDisplayedAgreement(h, 'Session session-a', 'the initial render');

  const click = h.context.switchSession('session-b');
  assertDisplayedAgreement(h, 'Beta', 'the click');

  h.resolveLastSwitch();
  await click;
  assertDisplayedAgreement(h, 'Session session-b', 'the landed render');

  // Rename the displayed session through its sidebar menu.
  h.context.startRename({preventDefault() {}, stopPropagation() {}}, 'session-b');
  const renameInput = h.elements.get('rename-input');
  renameInput.value = 'Renamed B';
  await h.context.commitRename();
  assertDisplayedAgreement(h, 'Renamed B', 'the displayed session’s rename');

  // Rename a different session from its sidebar menu: nothing repaints.
  h.context.startRename({preventDefault() {}, stopPropagation() {}}, 'session-c');
  renameInput.value = 'Renamed C';
  await h.context.commitRename();
  assertDisplayedAgreement(h, 'Renamed B', 'another session’s rename');
  assert.deepEqual(h.renamePosts, [
    {sessionId: 'session-b', name: 'Renamed B'},
    {sessionId: 'session-c', name: 'Renamed C'},
  ]);

  // The send target is still the displayed session.
  const input = h.elements.get('msg-input');
  input.value = 'target check';
  await h.context.sendMessage();
  await flush();
  assert.deepEqual(h.chatPosts.map((post) => post.sessionId), ['session-b']);
});

test('the composer carries the target’s draft at click and keeps window typing across the landing', async () => {
  const h = buildSwitchHarness();
  h.context.renderSessionView(h.payloadFor('session-a'));
  h.context.localStorage.setItem('charliebot-draft-session-b', 'b draft');

  const click = h.context.switchSession('session-b');
  const input = h.elements.get('msg-input');
  assert.equal(input.value, 'b draft', 'the composer shows S2’s draft at click');

  input.value = 'b draft typed on';
  h.context.saveDraftNow();  // the debounced save flushes against the live DRAFT_KEY

  h.resolveLastSwitch();
  await click;

  assert.equal(input.value, 'b draft typed on', 'the landing leaves the composer as the user left it');
  assert.equal(h.context.localStorage.getItem('charliebot-draft-session-b'), 'b draft typed on',
      'typing inside the window stored as S2’s draft');
});

test('Stop and attach pressed in the window act on the target after it lands and are dropped when superseded', async () => {
  // Both act on S2 once its switch lands.
  const h = buildSwitchHarness();
  h.context.renderSessionView(h.payloadFor('session-a'));
  const click = h.context.switchSession('session-b');
  await h.context.cancelMaster();
  await h.context.uploadFile({name: 'notes.txt', size: 12});
  assert.deepEqual(h.cancelPosts, [], 'Stop waits for the landing');
  assert.deepEqual(h.uploadPosts, [], 'the upload waits for the landing');
  h.resolveLastSwitch();
  await click;
  await flush();
  assert.deepEqual(h.cancelPosts, ['session-b']);
  assert.deepEqual(h.uploadPosts.map((upload) => upload.sessionId), ['session-b']);

  // S3 supersedes: both are dropped with a note by the composer.
  const h2 = buildSwitchHarness();
  h2.context.renderSessionView(h2.payloadFor('session-a'));
  const clickB = h2.context.switchSession('session-b');
  await h2.context.cancelMaster();
  await h2.context.uploadFile({name: 'notes.txt', size: 12});
  const toasts = [];
  h2.context.showToast = (msg, isError) => toasts.push({msg, isError});
  const clickC = h2.context.switchSession('session-c');
  h2.resolveLastSwitch();
  await clickC;
  await flush();
  assert.deepEqual(h2.cancelPosts, []);
  assert.deepEqual(h2.uploadPosts, []);
  assert.equal(toasts.length, 2, 'both drops leave a visible note');
  assert.equal(toasts.every((toast) => toast.isError), true);
  h2.pendingSwitches[0].resolve();  // b's superseded bootstrap still lands, into the cache
  await clickB;
});

test('a new session and the archive back to the welcome page keep the display and the send target together', async () => {
  // New session: created, displayed and sendable.
  const h = buildSwitchHarness();
  h.context.renderSessionView(h.payloadFor('session-a'));
  await h.context.createSession();
  assertDisplayedAgreement(h, 'Nova', 'the new session');
  assert.equal(h.context.SESSION_ID, 'session-new');
  const input = h.elements.get('msg-input');
  input.value = 'first words';
  await h.context.sendMessage();
  await flush();
  assert.deepEqual(h.chatPosts.map((post) => post.sessionId), ['session-new']);

  // Archive the displayed session with no other row left: the welcome view
  // restores the original title.
  const h2 = buildSwitchHarness();
  h2.context.renderSessionView(h2.payloadFor('session-a'));
  const rowA = h2.elements.get('session-session-a');
  h2.context.document.querySelectorAll = () => [rowA];
  const main = createElement({id: 'main'});
  const welcomeTpl = createElement({id: 'welcome-view'});
  welcomeTpl.innerHTML = '<div>welcome</div>';
  h2.elements.set('welcome-view', welcomeTpl);
  h2.context.document.querySelector = (sel) => (sel === 'main' ? main : null);
  answerArchiveConfirmations(h2.context);
  await h2.context.archiveSession('session-a');
  await flush();
  assert.equal(h2.context.SESSION_ID, null);
  assert.equal(h2.context.closedSockets, 1,
      'the welcome view closes the socket, so the archived session’s live frames stop arriving');
  assert.equal(h2.context.document.title, 'CharlieBot@localhost:8000',
      'the welcome page restores the original title');
});

test('a send pressed in a failing switch’s window posts to the bound session before the failure lands', async () => {
  const h = buildSwitchHarness();
  h.context.renderSessionView(h.payloadFor('session-a'));
  h.refuseBootstrap.add('session-b');

  const click = h.context.switchSession('session-b');
  const input = h.elements.get('msg-input');
  input.value = 'last words';
  await h.context.sendMessage();
  await click;
  await flush();

  assert.deepEqual(h.chatPosts.map((post) => post.sessionId), ['session-b'],
      'the held message posts to the session it bound');
  assert.equal(h.chatPosts[0].content, 'last words');
  assert.ok(h.sequence.indexOf('chat:session-b') > h.sequence.indexOf('telemetry:failed'),
      'the failure releases the held send, which posts to the session it bound: ' + h.sequence.join(' -> '));
  assert.equal(h.sequence.includes('reload'), false, 'the failed switch no longer navigates');
});

test('clicking back to the loaded session inside a pending switch lands on one session everywhere', async () => {
  const h = buildSwitchHarness();
  h.context.renderSessionView(h.payloadFor('session-a'));

  const clickB = h.context.switchSession('session-b');
  await h.context.switchSession('session-a');  // the early return: a is still the loaded session
  assert.equal(h.headerName.textContent, 'Beta', 'the pending switch still owns the display');
  assert.deepEqual(h.context.subscribeRequests, [],
      'a click on the displayed session during the switch requests no subscription, so its live frames stay off the placeholder');

  h.resolveLastSwitch();
  await clickB;
  await flush();

  assert.equal(h.context.SESSION_ID, 'session-b');
  assertDisplayedAgreement(h, 'Session session-b', 'the landing');
  assert.match(h.messages.innerHTML, /hello from session-b/,
      'the rendered session is the one every surface names');
  const input = h.elements.get('msg-input');
  input.value = 'target check';
  await h.context.sendMessage();
  await flush();
  assert.deepEqual(h.chatPosts.map((post) => post.sessionId), ['session-b'],
      'the send target is the rendered session');
});

test('page load starts the displayed session from the template name, with no bootstrap payload', () => {
  const h = buildSwitchHarness();
  assert.equal(h.context.SESSION_BOOTSTRAP, null);
  assert.equal(vm.runInContext('displayedSessionId', h.context), 'session-a');
  assert.equal(vm.runInContext('displayedSessionName', h.context), 'Session session-a');
});

test('a second click on the pending target keeps its held composer actions for the landing', async () => {
  const h = buildSwitchHarness();
  h.context.renderSessionView(h.payloadFor('session-a'));

  const firstClick = h.context.switchSession('session-b');
  h.elements.get('msg-input').value = 'held words';
  await h.context.sendMessage();
  await h.context.cancelMaster();
  const secondClick = h.context.switchSession('session-b');  // a double click on the same row
  await flush();
  assert.deepEqual(h.chatPosts, [], 'the re-click leaves the held send waiting for the landing');
  assert.deepEqual(h.cancelPosts, [], 'the re-click leaves the held Stop waiting for the landing');

  h.resolveLastSwitch();
  await secondClick;
  await flush();
  h.pendingSwitches[0].resolve();  // the first click's superseded bootstrap
  await firstClick;
  assert.deepEqual(h.chatPosts.map((post) => post.sessionId), ['session-b']);
  assert.deepEqual(h.cancelPosts, ['session-b']);
});

test('a superseded switch that fails does not navigate the page away from the newer target', async () => {
  const h = buildSwitchHarness();
  h.context.renderSessionView(h.payloadFor('session-a'));

  const clickB = h.context.switchSession('session-b');
  const clickC = h.context.switchSession('session-c');
  h.elements.get('msg-input').value = 'for c';
  await h.context.sendMessage();  // held for session-c's switch
  h.pendingSwitches[0].reject(new Error('bootstrap 500'));  // session-b fails after the click moved on
  await clickB;
  assert.equal(h.context.location.href, '', 'the page stays on the view the newer click owns');

  h.resolveLastSwitch();
  await clickC;
  await flush();
  assert.deepEqual(h.chatPosts.map((post) => post.sessionId), ['session-c'],
      'the send held for session-c still lands in session-c');
});

// ---------------------------------------------------------------------------
// Acceptance: the send timing rides the same channel
// ---------------------------------------------------------------------------

test('a send posts one client event with both waits once its echo arrives', async () => {
  const h = buildSwitchHarness();
  h.context.renderSessionView(h.payloadFor('session-a'));
  const input = h.elements.get('msg-input');
  input.value = 'timed words';

  await h.context.sendMessage();
  await flush();

  // The 202 response returned; the send waits for its echo before posting.
  const sends = h.telemetryPosts.filter((t) => t.kind === 'send');
  assert.equal(sends.length, 0, 'the send waits for the echo');
  const requestId = h.chatPosts[0].requestId;

  h.context.document.dispatchEvent(new CustomEvent('charliebot:client-send-echo', {detail: {request_id: requestId}}));
  const send = h.telemetryPosts.filter((t) => t.kind === 'send').pop();
  assert.equal(send.kind, 'send');
  assert.equal(send.request_id, requestId);
  assert.equal(send.click_to_response_ms >= 0, true);
  assert.equal(send.click_to_echo_ms >= send.click_to_response_ms, true,
      'this order lands the echo after the response it waits on');
  assert.equal(send.retries, 0);
});
