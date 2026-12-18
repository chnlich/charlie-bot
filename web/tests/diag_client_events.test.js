const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic, createVmContext} = require('./lib/static_sources');
const {loadWebsocketContext, CONNECT_DEADLINE_MS} = require('./websocket_context_stub');
const {createFakeWebSocketClass} = require('./lib/browser_apis');
const {jsonResponse} = require('./lib/fetch_mock');

// The wire path every client timing event posts to; an endpoint move on either
// side breaks the pin.
const CLIENT_EVENTS_URL = '/api/diag/client-events';

// The client timing channel: core announces the raw moments as page events and
// the diag package's client-events.js assembles each kind into one POST to
// /api/diag/client-events. These tests pin the assembly — one POST per send
// with both waits, one POST per socket episode with the cause separated, one
// POST per traffic flush with the ids folded out of the paths, and the page
// load's announced cause.

const PAGE_URL = 'http://localhost:8000/?session=sess-1';
const FONTS_URL = 'https://fonts.googleapis.com/css2?family=Fira+Code:wght@400;500&display=swap';
const MARKED_URL = 'https://cdn.jsdelivr.net/npm/marked/marked.min.js';
const TAILWIND_URL = 'http://localhost:8000/static/css/tailwind.css?v=abc';
const BLOCKING_ELEMENTS = [
  {tagName: 'LINK', href: FONTS_URL},
  {tagName: 'LINK', href: TAILWIND_URL},
  {tagName: 'SCRIPT', src: MARKED_URL, async: false, defer: false},
  {tagName: 'SCRIPT', src: 'https://cdn.jsdelivr.net/npm/katex@0.16.21/dist/contrib/auto-render.min.js',
    async: false, defer: true},
];
// The entries the browser reports for the two loaded files: the markup's blocking scripts and stylesheets.
const MARKED_ENTRY = {name: MARKED_URL, startTime: 400.4, responseEnd: 900.6, transferSize: 2500,
  encodedBodySize: 2500, requestStart: 0, responseStart: 0};
const TAILWIND_ENTRY = {name: TAILWIND_URL, startTime: 320, requestStart: 310, responseStart: 320, responseEnd: 330,
  transferSize: 4000, encodedBodySize: 3900};

// A harness whose document keeps one listener list per event type, whose fetch
// records every client-event POST, and whose page-timers registry runs the real
// page-timers.js so the traffic flush is the timer callback the page runs.
function buildClientEventsHarness(overrides = {}) {
  const posts = [];            // every client-event POST body
  const postOptions = [];      // every client-event POST's fetch options
  const listeners = new Map();
  const sessionStorageData = new Map();
  const resourceEntries = [];  // entries the traffic observer callback is fed
  const flushFns = [];         // the page-timers intervals, flushTraffic first
  const timers = [];           // the recorded setTimeout callbacks, cutoffs included
  let navigationEntries = [];
  let resourceBufferClears = 0;
  let clock = 1_000_000;       // the harness clock, in ms
  const navigationStart = clock;
  const mutationObservers = [];
  const renderedSelectors = new Set();

  const context = {
    JSON_HEADERS: {'Content-Type': 'application/json'},
    console: {log: () => {}, warn: () => {}, error: () => {}},
    CustomEvent,
    document: {
      hidden: false,
      visibilityState: 'visible',
      addEventListener: (type, listener) => {
        if (!listeners.has(type)) listeners.set(type, []);
        listeners.get(type).push(listener);
      },
      removeEventListener: () => {},
      dispatchEvent: (event) => {
        for (const listener of listeners.get(event.type) || []) listener(event);
        return true;
      },
      querySelector: (selector) => (renderedSelectors.has(selector) ? {} : null),
      querySelectorAll: () => BLOCKING_ELEMENTS,
    },
    MutationObserver: class {
      constructor(callback) {
        this.callback = callback;
        this.connected = true;
        mutationObservers.push(this);
      }
      observe() {}
      disconnect() { this.connected = false; }
    },
    sessionStorage: {
      getItem: (key) => sessionStorageData.has(key) ? sessionStorageData.get(key) : null,
      setItem: (key, value) => sessionStorageData.set(key, String(value)),
      removeItem: (key) => sessionStorageData.delete(key),
    },
    location: {href: 'http://localhost:8000/', origin: 'http://localhost:8000'},
    URL,
    SESSION_ID: 'sess-1',
    PAGE_ASSET_VERSION: 'build-test',
    SESSION_BOOTSTRAP: {messages: [{id: 7}, {id: 8}]},
    OpenedSessions: {openCase: () => 'B'},
    openContentSource: () => 'network',
    // The committed-reply handler asks the offline shell's worker (offline-shell.js); this harness reads none.
    refreshStoredSessionCopies: () => {},
    offlineShellPresent: () => false,
    CSS: {escape: (value) => value},
    performance: {
      now: () => clock - navigationStart,
      getEntriesByType: (type) => (type === 'resource' ? resourceEntries : type === 'navigation' ? navigationEntries : []),
      clearResourceTimings: () => { resourceBufferClears++; },
    },
    fetch: async (url, opts = {}) => {
      if (url === CLIENT_EVENTS_URL) {
        posts.push(JSON.parse(opts.body));
        postOptions.push(opts);
        return jsonResponse({ok: true});
      }
      throw new Error('unexpected fetch: ' + url);
    },
    Date: class extends Date {
      static now() { return clock; }
      constructor(...args) { super(...(args.length ? args : [clock])); }
    },
    // The cutoffs record instead of firing inline: a no-echo send's post is the
    // timer callback under test.
    setTimeout: (fn, ms) => {
      // The connect deadline has its own tests (websocket_connect_handlers.test.js); this harness records the rest.
      if (ms === CONNECT_DEADLINE_MS) return 0;
      timers.push({fn, ms});
      return timers.length;
    },
    clearTimeout: (id) => { delete timers[id - 1]; },
    setInterval: (fn) => {
      flushFns.push(fn);
      return flushFns.length;
    },
    clearInterval: () => {},
  };
  context.globalThis = context;
  Object.assign(context, overrides);
  context.window = {
    addEventListener: (type, listener) => {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(listener);
    },
  };
  // The observer delivers when the test feeds it entries; observe records
  // nothing by itself, so the test drives exactly the deliveries it asserts on.
  context.PerformanceObserver = class {
    constructor(callback) { context.__trafficObserver = callback; }
    observe() {}
  };
  createVmContext(context, ['reload-state.js', 'page-timers.js']);
  vm.runInContext(readPackageStatic('features', 'diag', 'client-events.js'), context, {filename: 'client-events.js'});

  return {
    context,
    posts,
    postOptions,
    resourceEntries,
    renderMessage(selector) { renderedSelectors.add(selector); },
    notifyMutations() {
      for (const observer of mutationObservers) if (observer.connected) observer.callback([]);
    },
    sessionStorageData,
    timers,
    flush() { flushFns.forEach((fn) => fn()); },
    observeResources(entries) { context.__trafficObserver({getEntries: () => entries}); },
    dispatch(type, detail) {
      context.document.dispatchEvent(new CustomEvent(type, {detail}));
    },
    fireTimers() {
      const pending = timers.splice(0).filter(Boolean);
      for (const timer of pending) timer.fn();
    },
    setVisibility(value) { context.document.visibilityState = value; },
    setWasDiscarded(value) { context.document.wasDiscarded = value; },
    setNavigation(entry) { navigationEntries = entry ? [entry] : []; },
    resourceBufferClears() { return resourceBufferClears; },
    advance(ms) { clock += ms; },
    clock() { return clock; },
  };
}

// ---------------------------------------------------------------------------
// Send timing: one POST per send, both waits, retries counted
// ---------------------------------------------------------------------------

test('a send posts once, when the echo lands on its response, with both waits', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-send-click', {request_id: 'r1'});
  h.advance(300);
  h.dispatch('charliebot:client-send-response', {request_id: 'r1', ok: true});
  assert.equal(h.posts.length, 0, 'the send waits for the echo');

  h.advance(320);
  h.dispatch('charliebot:client-send-echo', {request_id: 'r1'});

  assert.equal(h.posts.length, 1);
  const post = h.posts[0];
  assert.equal(post.kind, 'send');
  assert.equal(post.request_id, 'r1');
  assert.equal(post.click_to_response_ms, 300);
  assert.equal(post.click_to_echo_ms, 620);
  assert.equal(post.retries, 0);
  assert.match(post.client_ts, /^\d{4}-\d{2}-\d{2}T/);
});

test('an echo that beats its response still posts once, after the response', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-send-click', {request_id: 'r1'});
  h.advance(100);
  h.dispatch('charliebot:client-send-echo', {request_id: 'r1'});
  assert.equal(h.posts.length, 0);

  h.advance(200);
  h.dispatch('charliebot:client-send-response', {request_id: 'r1', ok: true});

  assert.equal(h.posts.length, 1);
  assert.deepEqual([h.posts[0].click_to_response_ms, h.posts[0].click_to_echo_ms], [300, 100]);
});

test('a refused POST posts with a null echo and the retry count', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-send-click', {request_id: 'r1'});
  h.advance(50);
  h.dispatch('charliebot:client-send-retry', {request_id: 'r1'});
  h.advance(3000);
  h.dispatch('charliebot:client-send-retry', {request_id: 'r1'});
  h.advance(500);
  h.dispatch('charliebot:client-send-response', {request_id: 'r1', ok: false});

  assert.equal(h.posts.length, 1);
  const post = h.posts[0];
  assert.equal(post.click_to_response_ms, 3550);
  assert.equal(post.click_to_echo_ms, null, 'a refused POST gets no echo');
  assert.equal(post.retries, 2);
});

test('a retry after a failed response waits for its echo before posting', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-send-click', {request_id: 'r1'});
  h.advance(200);
  h.dispatch('charliebot:client-send-retry', {request_id: 'r1'});
  h.advance(800);
  h.dispatch('charliebot:client-send-response', {request_id: 'r1', ok: true});
  assert.equal(h.posts.length, 0, 'the retry waits for its echo');

  h.advance(2000);
  h.dispatch('charliebot:client-send-echo', {request_id: 'r1'});

  assert.equal(h.posts.length, 1);
  assert.deepEqual([h.posts[0].click_to_response_ms, h.posts[0].click_to_echo_ms, h.posts[0].retries],
      [1000, 3000, 1]);
});

test('a send whose echo never comes posts at the cutoff with a null echo', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-send-click', {request_id: 'r1'});
  h.advance(300);
  h.dispatch('charliebot:client-send-response', {request_id: 'r1', ok: true});
  assert.equal(h.posts.length, 0, 'the send still waits for its echo');

  h.advance(120000);
  assert.equal(h.timers.length, 1);
  assert.equal(h.timers[0].ms, 120000, 'the cutoff is one send-timing TTL after the POST returned');
  h.fireTimers();

  assert.equal(h.posts.length, 1);
  assert.equal(h.posts[0].click_to_response_ms, 300);
  assert.equal(h.posts[0].click_to_echo_ms, null, 'the echo never arrived');
  assert.equal(h.posts[0].retries, 0);
});

test('an echo before the cutoff cancels the cutoff post', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-send-click', {request_id: 'r1'});
  h.dispatch('charliebot:client-send-response', {request_id: 'r1', ok: true});
  h.dispatch('charliebot:client-send-echo', {request_id: 'r1'});
  assert.equal(h.posts.length, 1);

  h.fireTimers();
  assert.equal(h.posts.length, 1, 'the cutoff timer was cleared with the entry');
});

test('a page hide posts the pending no-echo sends', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-send-click', {request_id: 'r1'});
  h.advance(400);
  h.dispatch('charliebot:client-send-response', {request_id: 'r1', ok: true});

  h.dispatch('pagehide', {});

  assert.equal(h.posts.length, 1, 'the hide posts the send the echo never reached');
  assert.equal(h.posts[0].request_id, 'r1');
  assert.equal(h.posts[0].click_to_response_ms, 400);
  assert.equal(h.posts[0].click_to_echo_ms, null);
  assert.equal(h.postOptions[0].keepalive, true, 'the hide post must outlive the unload');

  h.fireTimers();
  assert.equal(h.posts.length, 1, 'the posted send is gone: the cutoff posts no second event');
});

test('a responded send keeps its cutoff when a later click arrives past the TTL', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-send-click', {request_id: 'r1'});
  h.advance(60000);
  h.dispatch('charliebot:client-send-response', {request_id: 'r1', ok: true});
  h.advance(70000);
  h.dispatch('charliebot:client-send-click', {request_id: 'r2'});

  h.fireTimers();
  assert.equal(h.posts.length, 1, 'the cutoff still reports r1, 130 s after its click');
  assert.equal(h.posts[0].request_id, 'r1');
  assert.equal(h.posts[0].click_to_response_ms, 60000);
  assert.equal(h.posts[0].click_to_echo_ms, null);
});

test('a click whose POST never returns still ages out silently', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-send-click', {request_id: 'r1'});
  h.advance(120000 + 1);
  h.dispatch('charliebot:client-send-click', {request_id: 'r2'});
  h.dispatch('charliebot:client-send-response', {request_id: 'r1', ok: true});
  assert.equal(h.posts.length, 0, 'the aged-out click reports nothing rather than a wrong wait');
  h.fireTimers();
  assert.equal(h.posts.length, 0);
});

// ---------------------------------------------------------------------------
// Socket episodes: one POST per episode plus one per replayed subscription
// ---------------------------------------------------------------------------

test('a network close that reconnects and replays posts the episode and the replay record', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-socket-close', {code: 1006});
  h.advance(1000);
  h.dispatch('charliebot:client-socket-open', {attempts: 1});
  h.advance(900);
  h.dispatch('charliebot:client-socket-catchup', {subscription: 0, session_id: 'session-a', bytes: 80860});

  assert.equal(h.posts.length, 2, 'the replay record posts at once, the episode at its completion');
  const replay = h.posts[0];
  assert.equal(replay.kind, 'socket');
  assert.equal(replay.subscription, 0);
  assert.equal(replay.session_id, 'session-a');
  assert.equal(replay.catchup_bytes, 80860);
  assert.equal(replay.disconnect_at, null, 'the replay record reports no disconnect');
  const episode = h.posts[1];
  assert.equal(episode.close_code, 1006);
  assert.equal(episode.reconnect_count, 1);
  assert.equal(episode.catchup_bytes, 80860);
  assert.match(episode.disconnect_at, /^\d{4}-\d{2}-\d{2}T/);
  assert.match(episode.reconnect_at, /^\d{4}-\d{2}-\d{2}T/);
  assert.match(episode.catchup_at, /^\d{4}-\d{2}-\d{2}T/);
  assert.equal(new Date(episode.reconnect_at) - new Date(episode.disconnect_at), 1000);
});

test('a network close with no reconnect posts when the next close supersedes it', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-socket-close', {code: 1006});
  h.dispatch('charliebot:client-socket-close', {code: 1006});

  assert.equal(h.posts.length, 1, 'the first episode posts when the second close starts');
  const post = h.posts[0];
  assert.equal(post.close_code, 1006);
  assert.equal(post.reconnect_at, null);
  assert.equal(post.catchup_bytes, null);
});

test('an episode that reconnects but never replays posts with null catch-up fields', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-socket-close', {code: 1006});
  h.dispatch('charliebot:client-socket-open', {attempts: 3});
  h.dispatch('charliebot:client-socket-close', {code: 1006});

  assert.equal(h.posts.length, 1);
  assert.deepEqual(
    [h.posts[0].reconnect_at === null, h.posts[0].reconnect_count, h.posts[0].catchup_at, h.posts[0].catchup_bytes],
    [false, 3, null, null]);
});

test('each subscription replays into its own record: the page-load open included', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-socket-catchup', {subscription: 0, session_id: 'session-a', bytes: 500});
  assert.equal(h.posts.length, 1, 'the page-load replay posts without a disconnect');
  assert.deepEqual([h.posts[0].subscription, h.posts[0].session_id, h.posts[0].catchup_bytes], [0, 'session-a', 500]);

  h.dispatch('charliebot:client-socket-catchup', {subscription: 3, session_id: 'session-b', bytes: 64});
  assert.equal(h.posts.length, 2, 'a switch subscription reports the same way');
  assert.deepEqual([h.posts[1].subscription, h.posts[1].session_id, h.posts[1].catchup_bytes], [3, 'session-b', 64]);
  assert.equal(h.posts[1].disconnect_at, null);
});

test('a subscribed replay does not touch the reconnect episode, which posts at its own replay', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-socket-close', {code: 1006});
  h.dispatch('charliebot:client-socket-open', {attempts: 1});
  h.dispatch('charliebot:client-socket-catchup', {subscription: 0, session_id: 'session-a', bytes: 10});
  h.dispatch('charliebot:client-socket-catchup', {subscription: 1, session_id: 'session-b', bytes: 20});
  assert.equal(h.posts.length, 3, 'two replay records and the episode its own replay closed');
  const episode = h.posts[1];
  assert.equal(episode.catchup_bytes, 10, 'the episode closed with the reconnect replay it owns');
  assert.equal(h.posts[2].subscription, 1, 'the subscribed replay posted only its own record');
});

// ---------------------------------------------------------------------------
// Traffic: one POST per flush, ids folded out of the paths
// ---------------------------------------------------------------------------

function resourceEntry(name, transferSize) {
  return {name, transferSize};
}

test('a traffic flush groups the window by endpoint with the ids folded out', () => {
  const h = buildClientEventsHarness();
  h.observeResources([
    resourceEntry('http://localhost:8000/api/sessions/0f0e1d2c-3b4a-5968-7789-aabbccddeeff/bootstrap', 26592),
    resourceEntry('http://localhost:8000/api/sessions/', 113004),
    resourceEntry('http://localhost:8000/api/sessions/', 113004),
    resourceEntry('http://localhost:8000/api/concurrency/now', 365),
  ]);
  h.advance(60000);
  h.flush();

  assert.equal(h.posts.length, 1);
  const post = h.posts[0];
  assert.equal(post.kind, 'traffic');
  assert.equal(post.window_s, 60);
  assert.equal(post.visibility_state, 'visible');
  assert.deepEqual(post.endpoints, [
    {endpoint: '/api/sessions/', transfer_size: 226008, count: 2},
    {endpoint: '/api/sessions/{id}/bootstrap', transfer_size: 26592, count: 1},
    {endpoint: '/api/concurrency/now', transfer_size: 365, count: 1},
  ]);
});

test('a traffic flush covers a hidden tab’s accumulated minutes in one window', () => {
  const h = buildClientEventsHarness();
  h.observeResources([resourceEntry('http://localhost:8000/api/concurrency/now', 365)]);
  h.advance(3600 * 1000);
  h.flush();

  assert.equal(h.posts.length, 1);
  assert.equal(h.posts[0].window_s, 3600, 'the window carries the seconds, so the readback divides by tab-time');
  assert.deepEqual(h.posts[0].endpoints, [{endpoint: '/api/concurrency/now', transfer_size: 365, count: 1}]);
});

test('an empty window still flushes, so the tab-hour denominator survives an idle minute', () => {
  const h = buildClientEventsHarness();
  h.advance(60000);
  h.flush();
  assert.equal(h.posts.length, 1);
  assert.deepEqual([h.posts[0].endpoints, h.posts[0].window_s], [[], 60]);
});

test('a traffic flush clears the resource buffer the observer has already counted', () => {
  const h = buildClientEventsHarness();
  h.observeResources([resourceEntry('http://localhost:8000/api/concurrency/now', 365)]);
  h.advance(60000);
  h.flush();

  assert.equal(h.resourceBufferClears(), 1,
      'the buffer stays under its limit so a switch can still read its bootstrap entry');
  assert.equal(h.posts[0].endpoints[0].count, 1, 'the observer counted the entry before the buffer dropped it');
});

test('the traffic flush reports the tab’s visibility', () => {
  const h = buildClientEventsHarness();
  h.setVisibility('hidden');
  h.advance(60000);
  h.flush();
  assert.equal(h.posts[0].visibility_state, 'hidden');
});

test('the flush clears its window, so the next flush reports only its own minutes', () => {
  const h = buildClientEventsHarness();
  h.observeResources([resourceEntry('http://localhost:8000/api/sessions/status', 1000)]);
  h.advance(60000);
  h.flush();
  h.advance(60000);
  h.flush();
  assert.equal(h.posts.length, 2);
  assert.deepEqual(h.posts[1].endpoints, []);
});

// ---------------------------------------------------------------------------
// Page load: the announced cause reaches the next page's report
// ---------------------------------------------------------------------------

test('a navigating path announces its cause and the report consumes it once', () => {
  const h = buildClientEventsHarness();
  h.context.recordPageLoadCause({cause: 'stale_asset', page_version: 'v1', peer_version: 'v2', script_path: null});
  assert.match(h.sessionStorageData.get('charliebot-page-load-cause'), /stale_asset/,
      'the announcement lands where the next page reads it');
  // The navigation commits, so this page's clean-up timer never runs; the new page reads the mark it left.
  h.timers.splice(0);

  h.setNavigation({responseEnd: 33000.4, domContentLoadedEventEnd: 34500.6, transferSize: 415115});
  h.dispatch('charliebot:client-socket-catchup', {subscription: 0, session_id: 'session-a', bytes: 0});
  h.dispatch('load');
  h.fireTimers();  // the load handler schedules its report on a setTimeout

  // The catch-up dispatched above posted its own socket record first.
  assert.equal(h.posts.length, 2);
  assert.equal(h.posts[0].kind, 'socket');
  const post = h.posts[1];
  assert.equal(post.kind, 'page_load');
  assert.deepEqual([post.response_end_ms, post.dom_content_loaded_ms, post.transfer_size],
      [33000, 34501, 415115]);
  assert.equal(post.cause, 'stale_asset');
  assert.equal(h.sessionStorageData.has('charliebot-page-load-cause'), false,
      'the report consumes the marker, so a later report names a fresh open');
});

test('a reload-context load names its navigation type, discard state, tab and the versions it compared', () => {
  const h = buildClientEventsHarness();
  h.context.recordPageLoadCause({
    cause: 'bfcache_version', page_version: 'v1', peer_version: 'v2', script_path: null,
  });
  h.timers.splice(0);
  h.setNavigation({responseEnd: 300, domContentLoadedEventEnd: 310, transferSize: 0, type: 'back_forward'});
  h.setWasDiscarded(true);
  h.dispatch('load');
  h.fireTimers();
  const post = h.posts.find((entry) => entry.kind === 'page_load');
  assert.equal(post.cause, 'bfcache_version');
  assert.equal(post.navigation_type, 'back_forward');
  assert.equal(post.was_discarded, true);
  assert.equal(post.page_version, 'v1');
  assert.equal(post.peer_version, 'v2');
  assert.equal(post.script_path, null);
  assert.match(post.tab_id, /^tab-/, 'the tab names itself with its temporary id');
});

test('an update reload names the build it loaded and the build it left, and the ms since navigation start', () => {
  const h = buildClientEventsHarness({PAGE_ASSET_VERSION: 'build-new'});
  h.context.recordPageLoadCause({
    cause: 'user_update', page_version: 'build-old', peer_version: 'build-new', script_path: null,
  });
  h.timers.splice(0);
  h.setNavigation({responseEnd: 300, domContentLoadedEventEnd: 310, transferSize: 0, type: 'reload'});
  h.advance(4200);
  h.dispatch('load');
  h.fireTimers();
  const post = h.posts.find((entry) => entry.kind === 'page_load');
  assert.equal(post.page_version, 'build-old', 'page_version keeps the build the navigation left');
  assert.equal(post.loaded_version, 'build-new', 'loaded_version is the build this page holds');
  assert.equal(post.since_navigation_ms, 4200);
});

test('a load whose browser reports neither a type nor a discard state reports both as null, never as a value', () => {
  const h = buildClientEventsHarness();
  h.setNavigation({responseEnd: 300, domContentLoadedEventEnd: 310, transferSize: 0});
  h.dispatch('load');
  h.fireTimers();
  const post = h.posts.find((entry) => entry.kind === 'page_load');
  assert.equal(post.cause, 'open');
  assert.equal(post.navigation_type, null);
  assert.equal(post.was_discarded, null);
  assert.equal(post.page_version, null);
});

test('a version mismatch posts its exact cause context once per page', () => {
  const h = buildClientEventsHarness();
  const detail = {
    cause: 'feature_version',
    page_version: 'v1',
    peer_version: 'v2',
    script_path: '/features/usage/static/ext_usage.js',
  };
  h.dispatch('charliebot:version-mismatch', detail);
  h.dispatch('charliebot:version-mismatch', detail);

  assert.equal(h.posts.length, 1, 'the same mismatch is reported once on reconnects');
  assert.deepEqual(Object.keys(h.posts[0]).sort(), [
    'cause', 'client_ts', 'kind', 'page_version', 'peer_version', 'script_path', 'tab_id',
  ]);
  assert.equal(h.posts[0].kind, 'version_mismatch');
  assert.equal(h.posts[0].cause, detail.cause);
  assert.equal(h.posts[0].page_version, detail.page_version);
  assert.equal(h.posts[0].peer_version, detail.peer_version);
  assert.equal(h.posts[0].script_path, detail.script_path);
  assert.match(h.posts[0].tab_id, /^tab-/);
  assert.match(h.posts[0].client_ts, /^\d{4}-\d{2}-\d{2}T/);
});

// ---------------------------------------------------------------------------
// Page lifecycle: each event posts its tab, its bound session and the page build, rate-limited per event
// ---------------------------------------------------------------------------

test('a visibility change, freeze, resume and back/forward restore each post one lifecycle record', () => {
  const h = buildClientEventsHarness();
  h.context.document.hidden = true;
  h.dispatch('visibilitychange', null);
  h.advance(10000);
  h.context.document.hidden = false;
  h.dispatch('visibilitychange', null);
  h.advance(10000);
  h.dispatch('freeze', null);
  h.advance(10000);
  h.dispatch('resume', null);
  h.advance(10000);
  h.context.document.dispatchEvent({type: 'pageshow', persisted: true});

  assert.deepEqual(h.posts.map((post) => post.event), ['hidden', 'visible', 'freeze', 'resume', 'bfcache_restore']);
  for (const post of h.posts) {
    assert.equal(post.kind, 'page_lifecycle');
    assert.deepEqual(Object.keys(post).sort(), ['bound_session', 'client_ts', 'event', 'kind', 'page_version', 'tab_id']);
    assert.match(post.tab_id, /^tab-/, 'the record names the tab');
    assert.equal(post.bound_session, 'sess-1', 'the record names the session the page is bound to');
    assert.equal(post.page_version, 'build-test', 'the record names the page build');
    assert.match(post.client_ts, /^\d{4}-\d{2}-\d{2}T/);
  }
});

test('a lifecycle record on a page with no session names the session as null', () => {
  const h = buildClientEventsHarness();
  h.context.SESSION_ID = null;
  h.dispatch('freeze', null);

  assert.equal(h.posts.length, 1);
  assert.equal(h.posts[0].bound_session, null);
});

test('a pageshow that was not restored from the back/forward cache posts no lifecycle record', () => {
  const h = buildClientEventsHarness();
  h.context.document.dispatchEvent({type: 'pageshow', persisted: false});

  assert.equal(h.posts.length, 0);
});

test('a lifecycle event repeats at most once per ten seconds, and each event keeps its own gap', () => {
  const h = buildClientEventsHarness();
  h.context.document.hidden = true;
  h.dispatch('visibilitychange', null);
  h.advance(1000);
  h.dispatch('visibilitychange', null);
  h.advance(1000);
  h.context.document.hidden = false;
  h.dispatch('visibilitychange', null);
  h.advance(8000);
  h.context.document.hidden = true;
  h.dispatch('visibilitychange', null);

  assert.deepEqual(h.posts.map((post) => post.event), ['hidden', 'visible', 'hidden'],
    'the repeat at one second is dropped; the hidden event at ten seconds posts');
});

test('a freeze inside the gap of an earlier freeze posts nothing, and a resume after it still posts', () => {
  const h = buildClientEventsHarness();
  h.dispatch('freeze', null);
  h.advance(4000);
  h.dispatch('freeze', null);
  h.dispatch('resume', null);

  assert.deepEqual(h.posts.map((post) => post.event), ['freeze', 'resume']);
});

test('a failed diagnostic POST is logged without becoming an unhandled rejection', async () => {
  const h = buildClientEventsHarness();
  const warnings = [];
  h.context.console.warn = (...args) => warnings.push(args);
  h.context.fetch = () => Promise.reject(new Error('network down'));
  h.dispatch('charliebot:version-mismatch', {
    cause: 'stale_asset', page_version: 'v1', peer_version: 'v2', script_path: null,
  });
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(warnings.length, 1);
  assert.equal(warnings[0][0], 'client-events: event POST failed:');
  assert.equal(warnings[0][1], 'version_mismatch');
  assert.match(String(warnings[0][2]), /network down/);
});

test('a cause mark whose navigation never commits is removed after ten seconds, so the next load reads open', () => {
  const h = buildClientEventsHarness();
  h.context.recordPageLoadCause({cause: 'feature_version', page_version: 'v1', peer_version: 'v2', script_path: null});
  h.fireTimers();  // the page stayed alive: its clean-up timer runs
  assert.equal(h.sessionStorageData.has('charliebot-page-load-cause'), false);

  h.setNavigation({responseEnd: 100, domContentLoadedEventEnd: 200, transferSize: 0});
  h.dispatch('charliebot:page-current', {sessionId: 'session-a'});
  h.dispatch('load');
  h.fireTimers();  // the load handler schedules its report on a setTimeout
  assert.equal(h.posts.find((post) => post.kind === 'page_load').cause, 'open');
});

test('the mark is cleared ten seconds after the announcement, not sooner', () => {
  const h = buildClientEventsHarness();
  h.context.recordPageLoadCause({cause: 'stale_asset', page_version: 'v1', peer_version: 'v2', script_path: null});
  assert.equal(h.timers.length, 1);
  assert.equal(h.timers[0].ms, 10000);
});

test('a page load reports the newest message, the catch-up, the open case and the blocking files', () => {
  const h = buildClientEventsHarness();
  h.setNavigation({name: PAGE_URL, responseEnd: 1300, domContentLoadedEventEnd: 1400, transferSize: 12600,
    requestStart: 0, responseStart: 300, encodedBodySize: 12500});
  h.observeResources([MARKED_ENTRY, TAILWIND_ENTRY]);
  h.advance(900);
  h.renderMessage('[data-message-id="8"]');
  h.notifyMutations();
  h.advance(1000);
  h.dispatch('charliebot:client-socket-catchup', {subscription: 0, session_id: 'session-a', bytes: 10});
  // The catch-up posts its own socket record at once; the page is current once the page-current event
  // lands, and the page load waits for the load event.
  assert.equal(h.posts.length, 1);
  assert.equal(h.posts[0].kind, 'socket');
  h.dispatch('charliebot:page-current', {sessionId: 'session-a'});
  assert.equal(h.posts.length, 1, 'the report waits for the load event');

  h.dispatch('load');
  assert.equal(h.posts.length, 2);
  const post = h.posts[1];
  assert.equal(post.kind, 'page_load');
  assert.equal(post.newest_message_ms, 900);
  assert.equal(post.current_ms, 1900);
  assert.equal(post.open_case, 'B');
  assert.equal(post.content_source, 'network');
  assert.equal(post.offline_shell, false);
  // The deferred script does not block rendering, and the same-origin stylesheet is not cross-origin.
  assert.deepEqual(post.render_blocking, [
    {url: FONTS_URL, start_ms: null, response_end_ms: null, transfer_size: null, encoded_body_size: null},
    {url: MARKED_URL, start_ms: 400, response_end_ms: 901, transfer_size: 2500, encoded_body_size: 2500},
  ]);
  assert.deepEqual(post.same_origin, [
    {url: PAGE_URL, request_start_ms: 0, response_start_ms: 300, response_end_ms: 1300, encoded_body_size: 12500},
    {url: TAILWIND_URL, request_start_ms: 310, response_start_ms: 320, response_end_ms: 330, encoded_body_size: 3900},
  ]);
});

test('the shell page reports the newest message its first screen renders', () => {
  // The shell embeds no first screen (SESSION_BOOTSTRAP is null): the open path paints one and announces its newest
  // message, and the report names the time that message reached the DOM.
  const h = buildClientEventsHarness({SESSION_BOOTSTRAP: null});
  h.setNavigation({name: PAGE_URL, responseEnd: 1300, domContentLoadedEventEnd: 1400, transferSize: 12600,
    requestStart: 0, responseStart: 300, encodedBodySize: 12500});
  h.advance(400);
  h.dispatch('charliebot:session-rendered', {sessionId: 'sess-1', messages: [{id: 'm-8'}, {id: 'm-9'}]});
  h.advance(120);
  h.renderMessage('[data-message-id="m-9"]');
  h.notifyMutations();
  h.advance(280);
  h.dispatch('charliebot:page-current', {sessionId: 'sess-1'});
  h.dispatch('load');

  const post = h.posts.find((entry) => entry.kind === 'page_load');
  assert.equal(post.newest_message_ms, 520, 'the newest message\'s first appearance, from navigation start');
  assert.equal(post.current_ms, 800);
});

test('a page load whose catch-up never comes reports it as null once the wait passes', () => {
  const h = buildClientEventsHarness();
  h.setNavigation({name: PAGE_URL, responseEnd: 1300, domContentLoadedEventEnd: 1400, transferSize: 12600,
    requestStart: 0, responseStart: 300, encodedBodySize: 12500});
  h.dispatch('load');
  assert.equal(h.posts.length, 0, 'the report waits for the catch-up or for the wait to pass');

  h.fireTimers();
  assert.equal(h.posts.length, 1);
  assert.equal(h.posts[0].current_ms, null);
  assert.equal(h.posts[0].newest_message_ms, null, 'no newest message was rendered');
});

// The open case of one chat page: the browser's record decides it, and the page then records its own open.
function openCaseOf(storage, sessionId) {
  const context = {
    localStorage: {
      getItem: (key) => (storage.has(key) ? storage.get(key) : null),
      setItem: (key, value) => storage.set(key, String(value)),
    },
    SESSION_ID: sessionId,
    location: {search: ''},
    URLSearchParams,
    console: {warn: () => {}},
  };
  createVmContext(context, ['opened-sessions.js']);
  return vm.runInContext('OpenedSessions.openCase()', context);
}

test('the open case is A for a session this browser opened, B for another, C for none, and no session has none', () => {
  const storage = new Map();
  assert.equal(openCaseOf(storage, 'sess-1'), 'C');
  assert.equal(openCaseOf(storage, 'sess-1'), 'A');
  assert.equal(openCaseOf(storage, 'sess-2'), 'B');
  assert.equal(openCaseOf(storage, null), null);
});

test('a page without a Navigation Timing entry reports no page load', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-socket-catchup', {subscription: 0, session_id: 'session-a', bytes: 0});
  h.dispatch('load');
  assert.equal(h.posts.filter((post) => post.kind === 'page_load').length, 0,
      'the catch-up posts its socket record, but the load posts nothing without a Navigation Timing entry');
});

// ---------------------------------------------------------------------------
// The transport's announcements
// ---------------------------------------------------------------------------

// websocket.js in a context whose document records the page events it
// announces, with a fake socket the test drives.
function buildTransportHarness() {
  const announced = [];
  const timers = [];
  const sessionStorageData = new Map();
  const {context, FakeWebSocket} = loadWebsocketContext({
    SESSION_ID: 'session-a',
    WebSocket: createFakeWebSocketClass(),
    wsUrlWithToken: (path) => path,
    setTimeout: (fn, ms) => { if (ms === CONNECT_DEADLINE_MS) return 0; timers.push({fn, ms}); return timers.length; },
    clearTimeout: () => {},
    reloadPastStoredShell: () => {},
    sessionStorage: {
      getItem: (key) => sessionStorageData.get(key) ?? null,
      setItem: (key, value) => sessionStorageData.set(key, String(value)),
      removeItem: (key) => sessionStorageData.delete(key),
    },
    document: {
      getElementById: () => null,
      dispatchEvent: (event) => {
        announced.push({type: event.type, detail: event.detail});
        return true;
      },
    },
    console: {log: () => {}, error: () => {}},
  });
  return {context, FakeWebSocket, announced, timers, sessionStorageData};
}

test('the transport announces a socket-driven close as a network close with the code', () => {
  const h = buildTransportHarness();
  h.context.connectWS();
  const socket = h.FakeWebSocket.instances[h.FakeWebSocket.instances.length - 1];
  socket.emitOpen();
  socket.emitClose({code: 1006});

  const close = h.announced.filter((event) => event.type === 'charliebot:client-socket-close').pop();
  assert.deepEqual({...close.detail}, {code: 1006},
      'a switch keeps the socket, so every announced close is a network close');
  assert.deepEqual(h.timers.map((timer) => timer.ms), [1000, 250], 'the close schedules its reconnect and quick retry');
});

test('the transport announces the protocol close once and marks the reload cause', () => {
  const h = buildTransportHarness();
  h.context.connectWS();
  const socket = h.FakeWebSocket.instances[h.FakeWebSocket.instances.length - 1];
  socket.emitOpen();
  socket.emitClose({code: 4409});

  const close = h.announced.filter((event) => event.type === 'charliebot:client-socket-close').pop();
  assert.deepEqual({...close.detail}, {code: 4409});
  const cause = JSON.parse(h.sessionStorageData.get('charliebot-page-load-cause'));
  assert.equal(cause.cause, 'protocol_reload', 'the reload names its cause');
  assert.deepEqual(h.timers.map((timer) => timer.ms), [10000],
      'the cause expires after ten seconds, with no reconnect timer');
});

test('the transport announces the reopen with the reconnect attempt count', () => {
  const h = buildTransportHarness();
  h.context.connectWS();
  let socket = h.FakeWebSocket.instances[h.FakeWebSocket.instances.length - 1];
  socket.emitClose({code: 1006});           // first attempt dies before opening
  assert.equal(h.announced.filter((event) => event.type === 'charliebot:client-socket-close').length, 0,
      'a reconnect attempt that never opened is part of the disconnect no close was announced for');
  h.timers.pop().fn();                      // the quick retry fires the second attempt
  socket = h.FakeWebSocket.instances[h.FakeWebSocket.instances.length - 1];
  socket.emitOpen();

  const open = h.announced.filter((event) => event.type === 'charliebot:client-socket-open').pop();
  assert.deepEqual({...open.detail}, {attempts: 2});

  socket.emitMessage({type: 'catchup_complete', session_id: 'session-a', subscription: 0, event_total: 0, uptime_ms: 0});
  const catchup = h.announced.filter((event) => event.type === 'charliebot:client-socket-catchup').pop();
  assert.deepEqual({...catchup.detail}, {subscription: 0, session_id: 'session-a', bytes: 0, eventTotal: 0, uptimeMs: 0},
      'an empty replay reports zero bytes');
});

test('the transport counts the replay bytes up to catchup_complete', () => {
  const h = buildTransportHarness();
  h.context.connectWS();
  const socket = h.FakeWebSocket.instances[h.FakeWebSocket.instances.length - 1];
  socket.emitOpen();

  socket.emitMessage({type: 'ping'});
  socket.emitMessage({type: 'message', message: {role: 'assistant', content: 'héllo 世界', event_index: 1}});
  socket.emitMessage({type: 'catchup_complete', session_id: 'session-a', subscription: 0, event_total: 2, uptime_ms: 0});
  socket.emitMessage({type: 'message', message: {role: 'assistant', content: 'after the replay', event_index: 2}});

  const catchup = h.announced.find((event) => event.type === 'charliebot:client-socket-catchup');
  const replayed = JSON.stringify({type: 'ping'}) + JSON.stringify(
    {type: 'message', message: {role: 'assistant', content: 'héllo 世界', event_index: 1}});
  assert.deepEqual({...catchup.detail},
      {subscription: 0, session_id: 'session-a', bytes: Buffer.byteLength(replayed, 'utf8'), eventTotal: 2, uptimeMs: 0},
      'the replay bytes are the frames before catchup_complete, in UTF-8');
});

// ---------------------------------------------------------------------------
// The return point: when the page came back, for the wait from return to caught up
// ---------------------------------------------------------------------------

function socketEpisodeOf(h) {
  return h.posts.filter((post) => post.kind === 'socket' && post.disconnect_at !== null).pop();
}

function setTabHidden(h, hidden) {
  h.context.document.hidden = hidden;
  h.dispatch('visibilitychange');
}

test('a watched restart returns at the server ready instant: the device time less the catch-up uptime', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-socket-close', {code: 1000});
  h.advance(1000);
  h.dispatch('charliebot:client-socket-open', {attempts: 1});
  h.advance(900);
  h.dispatch('charliebot:client-socket-catchup', {subscription: 0, session_id: 'session-a', bytes: 0, uptimeMs: 400});

  assert.equal(socketEpisodeOf(h).return_at, new Date(h.clock() - 400).toISOString());
});

test('a 1000 close taken while visible where the tab hid before returning uses the return time, not uptime', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-socket-close', {code: 1000});
  h.advance(1000);
  setTabHidden(h, true);
  h.advance(60000);
  setTabHidden(h, false);
  const returnedAt = h.clock();
  h.advance(200);
  h.dispatch('charliebot:client-socket-open', {attempts: 1});
  h.dispatch('charliebot:client-socket-catchup', {subscription: 0, session_id: 'session-a', bytes: 0, uptimeMs: 55000});

  assert.equal(socketEpisodeOf(h).return_at, new Date(returnedAt + 200).toISOString());
});

test('a close the page took while hidden, caught up while still hidden, has no return point', () => {
  const h = buildClientEventsHarness();
  setTabHidden(h, true);
  h.dispatch('charliebot:client-socket-close', {code: 1006});
  h.advance(1000);
  h.dispatch('charliebot:client-socket-open', {attempts: 1});
  h.advance(300);
  h.dispatch('charliebot:client-socket-catchup', {subscription: 0, session_id: 'session-a', bytes: 0, uptimeMs: 0});

  assert.equal(socketEpisodeOf(h).return_at, null, 'a replay finished while hidden waits for nothing');
});

test('a return from hidden is the later of the last visible moment and the first answer after the close', () => {
  const h = buildClientEventsHarness();
  setTabHidden(h, true);
  h.dispatch('charliebot:client-socket-close', {code: 1006});
  h.advance(100);
  h.dispatch('charliebot:page-answer');
  h.advance(100);
  setTabHidden(h, false);
  const visibleAt = h.clock();
  h.advance(100);
  h.dispatch('charliebot:client-socket-open', {attempts: 1});
  h.dispatch('charliebot:client-socket-catchup', {subscription: 0, session_id: 'session-a', bytes: 0, uptimeMs: 0});

  assert.equal(socketEpisodeOf(h).return_at, new Date(visibleAt).toISOString(),
      'the answer came first, so the visible moment is the later');
});

test('an answer after the page became visible is the return point', () => {
  const h = buildClientEventsHarness();
  setTabHidden(h, true);
  h.dispatch('charliebot:client-socket-close', {code: 1006});
  h.advance(200);
  setTabHidden(h, false);
  h.advance(400);
  h.dispatch('charliebot:page-answer');
  const answeredAt = h.clock();
  h.dispatch('charliebot:client-socket-open', {attempts: 1});
  h.dispatch('charliebot:client-socket-catchup', {subscription: 0, session_id: 'session-a', bytes: 0, uptimeMs: 0});

  assert.equal(socketEpisodeOf(h).return_at, new Date(answeredAt).toISOString(), 'the answer came later');
});

test('a page loaded in the background reports the navigation millisecond it came back to view', () => {
  const h = buildClientEventsHarness();
  setTabHidden(h, true);
  h.advance(1500);
  setTabHidden(h, false);
  h.advance(400);
  h.setNavigation({responseEnd: 300, domContentLoadedEventEnd: 310, transferSize: 0});
  h.dispatch('charliebot:page-current', {sessionId: 'session-a'});
  h.dispatch('load');

  const post = h.posts.find((candidate) => candidate.kind === 'page_load');
  assert.equal(post.return_ms, 1500);
  assert.equal(post.current_ms, 1900);
});

test('a page loaded in the background that completes its catch-up hidden reports no return point', () => {
  const h = buildClientEventsHarness();
  setTabHidden(h, true);
  h.advance(300);
  h.setNavigation({responseEnd: 300, domContentLoadedEventEnd: 310, transferSize: 0});
  h.dispatch('charliebot:page-current', {sessionId: 'session-a'});
  h.dispatch('load');

  assert.equal(h.posts.find((candidate) => candidate.kind === 'page_load').return_ms, null);
});

test('a page loaded in view reports return 0', () => {
  const h = buildClientEventsHarness();
  h.advance(300);
  h.setNavigation({responseEnd: 300, domContentLoadedEventEnd: 310, transferSize: 0});
  h.dispatch('charliebot:page-current', {sessionId: 'session-a'});
  h.dispatch('load');

  assert.equal(h.posts.find((candidate) => candidate.kind === 'page_load').return_ms, 0);
});

// ---------------------------------------------------------------------------
// Tab and bound session: each switch, send and socket record names the tab
// and the session the page was bound to when the record's moment was taken
// ---------------------------------------------------------------------------

test('a switch record names its tab and the session the page is bound to when the phase lands', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:session-switch-phase', {
    phase: 'started', from_session: 'sess-1', to_session: 'session-b', generation: 1,
    winner_generation: null, elapsed_ms: null, error: null,
  });
  h.context.SESSION_ID = 'session-b';
  h.dispatch('charliebot:session-switch-phase', {
    phase: 'completed', from_session: 'sess-1', to_session: 'session-b', generation: 1,
    winner_generation: 1, elapsed_ms: 40, error: null,
  });

  assert.deepEqual(h.posts.map((post) => post.kind), ['switch', 'switch']);
  assert.match(h.posts[0].tab_id, /^tab-/);
  assert.equal(h.posts[0].bound_session, 'sess-1', 'the started phase lands while the page still shows sess-1');
  assert.equal(h.posts[1].bound_session, 'session-b', 'the completed phase lands on the session it committed');
});

test('a send record names the session it bound at the click, its tab, and its last POST start', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-send-click', {request_id: 'r1', bound_session: 'session-b'});
  h.advance(40);
  h.dispatch('charliebot:client-send-post', {request_id: 'r1'});
  h.advance(60);
  h.dispatch('charliebot:client-send-retry', {request_id: 'r1'});
  h.advance(2900);
  h.dispatch('charliebot:client-send-post', {request_id: 'r1'});
  h.advance(400);
  h.dispatch('charliebot:client-send-response', {request_id: 'r1', ok: true});
  h.advance(100);
  h.dispatch('charliebot:client-send-echo', {request_id: 'r1'});

  assert.equal(h.posts.length, 1);
  const post = h.posts[0];
  assert.match(post.tab_id, /^tab-/);
  assert.equal(post.bound_session, 'session-b', 'the page is bound to sess-1; the send names its click-time session');
  assert.equal(post.click_to_post_start_ms, 3000, 'the last attempt started 3000 ms after the click');
  assert.equal(post.click_to_response_ms, 3400);
  assert.equal(post.retries, 1);
});

test('a send whose POST start the page never announced posts a null start', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-send-click', {request_id: 'r1', bound_session: 'session-b'});
  h.advance(300);
  h.dispatch('charliebot:client-send-response', {request_id: 'r1', ok: true});
  h.advance(20);
  h.dispatch('charliebot:client-send-echo', {request_id: 'r1'});

  assert.equal(h.posts[0].click_to_post_start_ms, null);
  assert.equal(h.posts[0].click_to_response_ms, 300);
});

test('a socket episode and its replay record name the tab and the session bound when the connection dropped', () => {
  const h = buildClientEventsHarness();
  h.dispatch('charliebot:client-socket-close', {code: 1006});
  h.context.SESSION_ID = 'session-b';
  h.advance(1000);
  h.dispatch('charliebot:client-socket-open', {attempts: 1});
  h.advance(900);
  h.dispatch('charliebot:client-socket-catchup', {subscription: 0, session_id: 'session-b', bytes: 80860});

  const [replay, episode] = h.posts;
  assert.match(replay.tab_id, /^tab-/);
  assert.equal(replay.bound_session, 'session-b', 'the replay record names the page binding at its completion');
  assert.match(episode.tab_id, /^tab-/);
  assert.equal(episode.bound_session, 'sess-1', 'the episode keeps the binding of the drop, not of its completion');
});
