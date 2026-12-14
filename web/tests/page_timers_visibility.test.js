// ---------------------------------------------------------------------------
// A hidden tab must do no periodic work: no session-status,
// active-session-view, transcript or ext-usage poll, and no thinking tick.
// Every timer goes through the page-timers registry, so this exercises the
// real registry plus the real call sites in app.js, the sidebar modules and
// ext_usage.js.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic, createVmContext} = require('./lib/static_sources');
// A script the page carries in its document runs while the document is still parsing, so the document reads
// readyState 'loading' in every case below.
const {createDocument} = require('./lib/dom_vm');
const {createTimerHarness} = require('./lib/browser_apis');
const EXT_USAGE_JS = readPackageStatic('features', 'usage', 'ext_usage.js');

function buildRegistryContext() {
  const document = createDocument({readyState: 'loading'});
  const timers = createTimerHarness();
  const context = {
    document,
    setInterval: timers.setInterval,
    clearInterval: timers.clearInterval,
    console: {error() {}, warn() {}, log() {}},
  };
  createVmContext(context, ['page-timers.js']);
  return {context, document, timers};
}

// ---------------------------------------------------------------------------
// The registry itself
// ---------------------------------------------------------------------------

test('startPageTimer creates no interval while the page is hidden', () => {
  const {context, document, timers} = buildRegistryContext();
  document.hidden = true;

  context.startPageTimer('poll', () => {}, 3000);

  assert.equal(timers.live().length, 0);
  assert.equal(context.pageTimerRegistered('poll'), true, 'the timer stays registered while suspended');
});

test('hiding the page tears down live intervals and showing it recreates them', () => {
  const {context, document, timers} = buildRegistryContext();
  let ticks = 0;
  context.startPageTimer('poll', () => { ticks += 1; }, 3000);
  assert.equal(timers.live().length, 1);

  document.hidden = true;
  document.dispatch('visibilitychange');
  assert.equal(timers.live().length, 0, 'no interval survives the hide');

  document.hidden = false;
  document.dispatch('visibilitychange');
  const live = timers.live();
  assert.equal(live.length, 1);
  assert.equal(live[0].ms, 3000, 'the original cadence is restored');
  live[0].fn();
  assert.equal(ticks, 1);
});

test('resume handlers run on show, before the cadences restart', () => {
  const {context, document, timers} = buildRegistryContext();
  const order = [];
  context.startPageTimer('poll', () => {}, 3000);
  context.onPageResume(() => order.push('resume:' + timers.live().length));

  document.hidden = true;
  document.dispatch('visibilitychange');
  assert.deepEqual(order, [], 'no resume handler runs on hide');

  document.hidden = false;
  document.dispatch('visibilitychange');
  assert.deepEqual(order, ['resume:0'], 'the snapshot fetch happens before the intervals are back');
  assert.equal(timers.live().length, 1);
});

test('stopPageTimer clears the interval and drops the registration', () => {
  const {context, timers} = buildRegistryContext();
  context.startPageTimer('poll', () => {}, 3000);

  context.stopPageTimer('poll');

  assert.equal(timers.live().length, 0);
  assert.equal(context.pageTimerRegistered('poll'), false);
});

// ---------------------------------------------------------------------------
// The adaptive sidebar-status poll in app.js
// ---------------------------------------------------------------------------

function buildAppContext(href = 'http://charliebot.test/?session=session-a') {
  const document = createDocument({readyState: 'loading'});
  const timers = createTimerHarness();
  const calls = [];
  const replaced = [];
  const noop = (name) => () => { calls.push(name); };
  const context = {
    document,
    // The address the page loaded at, and the history API that names its session in that address.
    location: {href},
    history: {state: null, replaceState(state, title, url) { replaced.push(url); }},
    URL,
    registerOfflineShell() {},
    SESSION_ID: 'session-a',
    SESSION_PROFILE: '',
    SESSION_BOOTSTRAP: null,
    THINKING_SINCE: null,
    DRAFT_KEY: null,
    statusPollMs: 3000,
    switching: false,
    ws: null,
    reconnectTimer: null,
    reconnectDelay: 1000,
    WebSocket: {OPEN: 1},
    autoResize() {},
    // The chat bundle is not loaded, so the engine lookup sees no engine.
    Chat: {activeTurnEngineFor: () => null},
    setInterval: timers.setInterval,
    clearInterval: timers.clearInterval,
    console: {error() {}, warn() {}, log() {}},
    initAuth: noop('initAuth'),
    initSidebarResize: noop('initSidebarResize'),
    // The header controls a page writes when its bootstrap failed.
    paintDisplayedSession: noop('paintDisplayedSession'),
    updateActiveBackendBadges: noop('updateActiveBackendBadges'),
    updateBackendHeaderControls: noop('updateBackendHeaderControls'),
    getActiveBackendId: () => 'backend-a',
    setInputAreaVisible: noop('setInputAreaVisible'),
    BACKEND_TYPES: { 'backend-a': 'synthetic' },
    restoreSidebarFromUrl: noop('restoreSidebarFromUrl'),
    openSession: () => Promise.resolve(),
    updateRelativeTimes: noop('updateRelativeTimes'),
    postProcessRenderedMessages: noop('postProcessRenderedMessages'),
    initScrollPagination: noop('initScrollPagination'),
    connectWS: noop('connectWS'),
    cancelReconnect: noop('cancelReconnect'),
    scheduleLazySessionDataLoad: noop('scheduleLazySessionDataLoad'),
    ensureActiveSessionViewPolling: noop('ensureActiveSessionViewPolling'),
    refreshSessionStatusNow: noop('refreshSessionStatusNow'),
    pollActiveSessionView: noop('pollActiveSessionView'),
    updateThinkingTime: noop('updateThinkingTime'),
    resumeThinkingIfMidThought: noop('resumeThinkingIfMidThought'),
    pollSessionStatus: async () => { calls.push('pollSessionStatus'); return false; },
    platform: {onChange() {}},
    localStorage: {getItem: () => null, setItem() {}},
    sessionStorage: {getItem: () => null, setItem() {}, removeItem() {}},
  };
  context.window = {addEventListener() {}};
  createVmContext(context, ['page-timers.js', 'app.js']);
  return {context, document, timers, calls, replaced};
}

test('a root page names its session in the address bar on boot', () => {
  const {document, replaced} = buildAppContext('http://charliebot.test/');
  document.dispatch('DOMContentLoaded');
  assert.deepEqual(replaced, ['http://charliebot.test/?session=session-a']);
});

test('app.js schedules no sidebar-status poll while the tab loads hidden', () => {
  const {document, timers, calls} = buildAppContext();
  document.hidden = true;

  document.dispatch('DOMContentLoaded');

  assert.equal(timers.live().length, 0, 'the adaptive status poll does not run in a hidden tab');

  document.hidden = false;
  document.dispatch('visibilitychange');

  const live = timers.live();
  assert.equal(live.length, 1);
  assert.equal(live[0].ms, 3000, 'the poll resumes on the cadence it was registered with');
  assert.ok(calls.includes('refreshSessionStatusNow'), 'the sidebar scope is refreshed immediately on show');
  assert.ok(calls.includes('updateThinkingTime'), 'the thinking display is recomputed on show');
});

// ---------------------------------------------------------------------------
// The ext_usage.js timers
// ---------------------------------------------------------------------------

function buildExtUsageContext() {
  const document = createDocument({readyState: 'loading'});
  const timers = createTimerHarness();
  const fetches = [];
  const context = {
    document,
    setInterval: timers.setInterval,
    clearInterval: timers.clearInterval,
    console: {error() {}, warn() {}, log() {}},
    fetch: async (url) => {
      fetches.push(url);
      return {ok: true, json: async () => []};
    },
    localStorage: {getItem: () => null, setItem() {}, removeItem() {}},
    // config.js's shared meter-fill literal; this harness skips config.js.
    // Today's [] payload never paints a bucket, but a provider-bearing fixture
    // must fail on assertions, not on a missing global.
    PROGRESS_BAR_FILL_CLASS: 'h-full rounded-full transition-all duration-300',
    registerWsMessageHandler() {},
    // view-requests.js is not loaded here: the page is online in this test.
    pageIsOffline: () => false,
    // The window's 401 listener of first-screen-layout.js; no test sends a 401.
    window: {addEventListener() {}},
  };
  createVmContext(context, ['page-timers.js', 'first-screen-layout.js']);
  vm.runInContext(EXT_USAGE_JS, context, {filename: 'ext_usage.js'});
  return {context, document, timers, fetches};
}

test('the ext-usage strip runs no timer while hidden and both cadences resume on show', async () => {
  const {document, timers, fetches} = buildExtUsageContext();
  document.hidden = true;

  document.dispatch('DOMContentLoaded');
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(fetches.length, 1, 'the one-time bootstrap fetch still runs');
  assert.equal(timers.live().length, 0, 'no reset tick or usage poll runs in a hidden tab');

  document.hidden = false;
  document.dispatch('visibilitychange');

  assert.deepEqual(
    timers.live().map((t) => t.ms).sort((a, b) => a - b),
    [60000, 600000],
    'the 60s repaint and the 10min refetch resume together'
  );
});
