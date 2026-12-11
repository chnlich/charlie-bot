// The offline shell worker, run as the browser runs it: the real source with the config line the server prepends,
// against fake caches, a scripted network and the worker's own global scope.

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const SOURCE = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'offline-shell-worker.js'), 'utf8');
const ORIGIN = 'https://charlie.test';
const SHELL_URL = ORIGIN + '/?session=';
const SHELL_KEY = ORIGIN + '/shell';
const STORED_AT = 'X-CharlieBot-Stored-At';
const NETWORK_ONLY = 'X-CharlieBot-Network-Only';
const SESSION = 'session-a';
const SHELL_FLAG_URL = ORIGIN + '/stale-shell';
const STALE_NETWORK_CAP_MS = 5000;
const BOOTSTRAP_URL = ORIGIN + '/api/sessions/' + SESSION + '/bootstrap';
const LIST_URL = ORIGIN + '/api/sessions/?compact=1&screen=1&active=' + SESSION;

const WAIT_CAP_MS = 400;
// The client that posts a message unless the test names another; clients.get answers for each live client.
const PAGE_CLIENT = 'client-page';
// The copies sit in the data cache named for the copy format; the shell sits in the shell cache named for the release.
const DATA_CACHE = 'last-state-data-1';
const SHELL_CACHE = 'last-state-shell-v1';
async function openStores(h) {
  return {copies: await h.caches.api.open(DATA_CACHE), shells: await h.caches.api.open(SHELL_CACHE)};
}

// A network answer the test releases by hand, so no test waits on a real timer.
function deferred() {
  let release;
  const promise = new Promise((resolve) => { release = resolve; });
  return {promise, release};
}

// Lets the worker's pending steps run up to their next timer, the fake clock's cue to advance.
const flush = () => new Promise((resolve) => setImmediate(resolve));

// A settle's re-reads chain through timers the fake clock queues as earlier ones fire, so a test
// advances the clock one wait cap at a time, flushing between, until its step ran.
async function settleCaps(t, count) {
  for (let cap = 0; cap < count; cap++) {
    t.mock.timers.tick(WAIT_CAP_MS);
    await flush();
  }
}

function makeCaches() {
  const stores = new Map();
  const keyOf = (input) => new URL(typeof input === 'string' ? input : input.url, ORIGIN).href;
  const api = {
    // Keys here miss their first match, the way a just-started worker's match can race the cache's
    // disk index; the index settles once per worker, so the first match per key misses and every
    // later match answers. The settle re-reads are what the race tests exercise.
    firstMatchMisses: new Set(),
    matched: new Set(),
    open: async (name) => {
      if (!stores.has(name)) stores.set(name, new Map());
      const entries = stores.get(name);
      return {
        match: async (input) => {
          const key = keyOf(input);
          if (api.firstMatchMisses.has(key) && !api.matched.has(key)) {
            api.matched.add(key);
            return undefined;
          }
          return entries.has(key) ? entries.get(key).clone() : undefined;
        },
        put: async (input, response) => {
          if (api.quotaFailures > 0 && name === DATA_CACHE) {
            api.quotaFailures -= 1;
            const error = new Error('storage is full');
            error.name = 'QuotaExceededError';
            throw error;
          }
          entries.set(keyOf(input), response);
        },
        delete: async (input) => entries.delete(keyOf(input)),
        keys: async () => [...entries.keys()].map((url) => ({url})),
      };
    },
    keys: async () => [...stores.keys()],
    delete: async (name) => stores.delete(name),
    quotaFailures: 0,
  };
  return {api, stores};
}

// One worker: its listeners, its caches, and the network it reaches. `network(request, init)` answers a fetch.
function harness({version = 'v1', enabled = true, cacheStorage = makeCaches()} = {}) {
  const listeners = {};
  const cachesFake = cacheStorage;
  const state = {claimed: 0, unregistered: 0, preloadEnabled: 0, network: null, calls: []};
  const liveClients = new Set([PAGE_CLIENT]);
  const self = {
    location: {origin: ORIGIN},
    addEventListener(type, handler) {
      (listeners[type] ||= []).push(handler);
    },
    skipWaiting: async () => {},
    clients: {
      claim: async () => { state.claimed += 1; },
      // As clients.get does, a client resolves while it is present and resolves to undefined once it has gone.
      get: async (id) => (liveClients.has(id) ? {id} : undefined),
    },
    registration: {
      unregister: async () => { state.unregistered += 1; },
      navigationPreload: {enable: async () => { state.preloadEnabled += 1; }},
    },
  };
  const fetch = async (input, init) => {
    const request = typeof input === 'string' ? {url: new URL(input, ORIGIN).href, method: 'GET', headers: new Headers()} : input;
    state.calls.push({url: request.url, init});
    if (!state.network) throw new TypeError('network unreachable');
    return state.network(request, init);
  };
  const context = vm.createContext({
    self, fetch, caches: cachesFake.api, URL, Response, Headers, Error, Promise, Date, Set, Map, JSON, Object, Array,
    String, Number, RegExp, console, setTimeout, clearTimeout, AbortController, TextDecoder,
  });
  vm.runInContext(`const WORKER_CONFIG = ${JSON.stringify({version, enabled})};\n${SOURCE}`, context);
  return {
    state,
    caches: cachesFake,
    liveClients,
    // Fires one event; returns its waitUntil promises and the response its respondWith answered with, if any.
    fire(type, props = {}) {
      const event = {
        source: {id: PAGE_CLIENT},
        ...props,
        waits: [],
        responses: [],
        waitUntil(promise) { this.waits.push(Promise.resolve(promise)); },
        respondWith(promise) { this.responses.push(Promise.resolve(promise)); },
      };
      for (const handler of listeners[type] || []) handler(event);
      return event;
    },
    hasListener: (type) => (listeners[type] || []).length > 0,
  };
}

function request(url, {method = 'GET', mode = 'cors', headers = {}} = {}) {
  return {url, method, mode, headers: new Headers(headers)};
}

// A message channel the test reads the worker's replies from: the worker posts to the port it is given.
function messageChannel() {
  const replies = [];
  return {replies, port2: {postMessage: (message) => replies.push(message)}, port1: {onmessage: null}};
}

// Answers one fetch event with the response (or the rejection), once the background work it kept has ended.
async function answer(h, req) {
  const result = await answerNow(h, req);
  await Promise.all(result.waits);
  return result;
}

// Answers one fetch event with the response, leaving the background work the worker kept to the caller.
async function answerNow(h, req) {
  const event = h.fire('fetch', {request: req});
  if (event.responses.length === 0) return {responded: false, waits: event.waits};
  const response = await event.responses[0];
  return {responded: true, response, waits: event.waits};
}

function firstScreen(body, extra = {}) {
  return new Response(JSON.stringify({body, event_count: 3}), {
    status: 200, headers: {'Content-Type': 'application/json', ETag: '"s1"', ...extra},
  });
}

test('the first load reaches the network, and a warm shell then answers the navigation', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  h.state.network = async (req) => (req.url === SHELL_URL
    ? new Response('<html><body>shell</body></html>', {status: 200, headers: {ETag: '"shell"'}})
    : new Response('unexpected', {status: 500}));
  const nav = request(SHELL_URL, {mode: 'navigate'});
  const pending = answer(h, nav);
  await flush();
  await settleCaps(t, 2);
  const first = await pending;
  assert.equal(await first.response.text(), '<html><body>shell</body></html>', 'the first load is the network page');

  const channel = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
  assert.equal(channel.replies.length, 1, 'the warm answers once');
  assert.equal(channel.replies[0].stored, true, 'the warm reports the stored shell over its channel');
  const second = await answer(h, nav);
  assert.equal(await second.response.text(), '<html><body>shell</body></html>');
  assert.equal(h.state.calls.filter((call) => call.url === SHELL_URL).length, 2,
      'the first load and the warm fetch reached the network; the stored shell answers the second navigation');
});

test('a warm stores server-rendered copies before it reports success', async () => {
  const h = harness();
  h.state.network = async (req) => (req.url === SHELL_URL
    ? new Response('<html><body>shell</body></html>', {status: 200})
    : new Response('unexpected', {status: 500}));
  const bootstrap = {event_count: 4, session: {id: SESSION}};
  const listing = {$encoded: {ids: [SESSION]}, $screen: {partial: false}};
  const channel = messageChannel();
  await Promise.all(h.fire('message', {
    data: {
      type: 'warm',
      copies: [
        {url: BOOTSTRAP_URL, body: bootstrap},
        {url: LIST_URL, body: listing},
      ],
    },
    ports: [channel.port2],
  }).waits);

  const cache = await h.caches.api.open(DATA_CACHE);
  const storedBootstrap = await cache.match(BOOTSTRAP_URL);
  const storedListing = await cache.match(LIST_URL);
  assert.deepEqual(await storedBootstrap.json(), bootstrap);
  assert.ok(storedBootstrap.headers.get(STORED_AT));
  assert.deepEqual(await storedListing.json(), listing);
  assert.equal(channel.replies[0].stored, true);
  assert.deepEqual(h.state.calls.map((call) => call.url), [SHELL_URL], 'seeding uses the page data without a fetch');
});

test('a shell match that races the cache index settles and answers the stored shell', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  const {copies: store, shells} = await openStores(h);
  await shells.put(SHELL_KEY, new Response('<html>stored</html>'));
  h.caches.api.firstMatchMisses.add(SHELL_KEY);
  h.state.network = async () => {
    throw new TypeError('the network must not be reached while the stored shell answers');
  };
  const pending = answer(h, request(SHELL_URL, {mode: 'navigate'}));
  await flush();
  t.mock.timers.tick(WAIT_CAP_MS);
  const nav = await pending;
  assert.equal(await nav.response.text(), '<html>stored</html>', 'the stored shell answers the navigation');
  assert.deepEqual(h.state.calls, [], 'the re-read replaced the network fetch, not the other way round');
});

test('a navigation with no stored shell fetches the network after the settle', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  const network = deferred();
  h.state.network = () => network.promise.then(() => new Response('<html>network</html>'));
  const pending = answer(h, request(SHELL_URL, {mode: 'navigate'}));
  await flush();
  assert.deepEqual(h.state.calls, [], 'the settle re-reads the cache before it reaches the network');
  await settleCaps(t, 2);
  assert.equal(h.state.calls.length, 1, 'the network fetch starts after the settle');
  network.release();
  const nav = await pending;
  assert.equal(await nav.response.text(), '<html>network</html>');
});

test('a navigation that misses the shell while a warm is in flight waits for the warm, then answers from the shell',
    async (t) => {
      t.mock.timers.enable({apis: ['setTimeout']});
      const h = harness();
      const network = deferred();
      h.state.network = (req) => (req.url === SHELL_URL
        ? network.promise.then(() => new Response('<html>warmed</html>', {status: 200, headers: {ETag: '"shell"'}}))
        : new Response('unexpected', {status: 500}));
      const channel = messageChannel();
      const warming = Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
      await flush();
      let answered = false;
      const pending = answer(h, request(SHELL_URL, {mode: 'navigate'})).then((nav) => {
        answered = true;
        return nav;
      });
      await flush();
      t.mock.timers.tick(STALE_NETWORK_CAP_MS - 1);
      await flush();
      assert.equal(answered, false, 'the navigation waits for the warm until its fetch has been silent for the window');
      assert.equal(h.state.calls.filter((call) => call.url === SHELL_URL).length, 1,
          'the navigation sends no fetch while the warm is in flight');
      network.release();
      await warming;
      const nav = await pending;
      assert.equal(await nav.response.text(), '<html>warmed</html>', 'the navigation answers from the stored shell');
      assert.equal(channel.replies[0].stored, true);
      assert.equal(h.state.calls.filter((call) => call.url === SHELL_URL).length, 1,
          'the warm\'s fetch is the only one');
    });

// The network page a navigation takes when the warm's shell fetch has stalled, and the shell a warm stores.
function networkPage() {
  return new Response('<html>network page</html>', {status: 200, headers: {ETag: '"page"'}});
}
function warmedShell() {
  return new Response('<html>warmed</html>', {status: 200, headers: {ETag: '"shell"'}});
}

// A response whose body arrives in parts: the first at once, each later one gapMs after the one before. The body stays
// open until finish() closes it, so a test sets when the body ends.
function partedResponse(parts, gapMs, headers = {}) {
  const encoder = new TextEncoder();
  let controller;
  const stream = new ReadableStream({start(c) { controller = c; }});
  let next = 0;
  const push = () => {
    controller.enqueue(encoder.encode(parts[next]));
    next += 1;
    if (next < parts.length) setTimeout(push, gapMs);
  };
  push();
  return {response: new Response(stream, {status: 200, headers}), finish: () => controller.close()};
}

test('a navigation that misses the shell while a warm sends no headers answers from the network at the window',
    async (t) => {
      t.mock.timers.enable({apis: ['setTimeout']});
      const h = harness();
      const stalled = deferred();
      let shellFetches = 0;
      h.state.network = (req) => {
        if (req.url !== SHELL_URL) return new Response('unexpected', {status: 500});
        shellFetches += 1;
        if (shellFetches > 1) return networkPage();
        return stalled.promise.then(() => warmedShell());
      };
      const channel = messageChannel();
      const warming = Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
      await flush();
      t.mock.timers.tick(STALE_NETWORK_CAP_MS - 1);
      await flush();
      assert.equal(shellFetches, 1, 'the warm has been stalled for almost one window before the navigation starts');
      let answered = false;
      const pending = answer(h, request(SHELL_URL, {mode: 'navigate'})).then((nav) => {
        answered = true;
        return nav;
      });
      await flush();
      t.mock.timers.tick(STALE_NETWORK_CAP_MS - 1);
      await flush();
      assert.equal(answered, false, 'the navigation gets a full no-progress window after it starts waiting');
      t.mock.timers.tick(1);
      await flush();
      assert.equal(answered, true, 'the navigation answers at the window, while the warm is still stalled');
      const nav = await pending;
      assert.equal(await nav.response.text(), '<html>network page</html>', 'the navigation takes the network page');
      assert.equal(shellFetches, 2, 'the navigation fetches the page once, beside the warm\'s own fetch');
      stalled.release();
      await warming;
      assert.equal(channel.replies[0].stored, true, 'the warm still stores its shell when its fetch ends');
    });

test('a navigation that misses the shell while a warm\'s body stops after one chunk takes the network at the window',
    async (t) => {
      t.mock.timers.enable({apis: ['setTimeout']});
      const h = harness();
      const body = partedResponse(['<html>'], 0);
      let shellFetches = 0;
      h.state.network = (req) => {
        if (req.url !== SHELL_URL) return new Response('unexpected', {status: 500});
        shellFetches += 1;
        if (shellFetches > 1) return networkPage();
        return body.response;
      };
      const channel = messageChannel();
      const warming = Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
      await flush();
      let answered = false;
      const pending = answer(h, request(SHELL_URL, {mode: 'navigate'})).then((nav) => {
        answered = true;
        return nav;
      });
      await flush();
      t.mock.timers.tick(STALE_NETWORK_CAP_MS - 1);
      await flush();
      assert.equal(answered, false, 'the navigation waits while the first chunk is inside the window');
      t.mock.timers.tick(1);
      await flush();
      assert.equal(answered, true, 'the window runs from the last chunk, and the navigation answers at its end');
      const nav = await pending;
      assert.equal(await nav.response.text(), '<html>network page</html>', 'the navigation takes the network page');
      assert.equal(shellFetches, 2, 'the navigation fetches the page once, beside the warm\'s own fetch');
      body.finish();
      await warming;
      assert.equal(channel.replies[0].stored, true, 'the warm still stores its shell when its body ends');
    });

test('a navigation that misses the shell while a warm trickles its body waits for the warm, past the window',
    async (t) => {
      t.mock.timers.enable({apis: ['setTimeout']});
      const h = harness();
      const body = partedResponse(['<html>', '<body>', 'warmed', '</body>', '</html>'], 4000, {ETag: '"shell"'});
      let shellFetches = 0;
      h.state.network = (req) => {
        if (req.url !== SHELL_URL) return new Response('unexpected', {status: 500});
        shellFetches += 1;
        if (shellFetches > 1) return networkPage();
        return body.response;
      };
      const channel = messageChannel();
      const warming = Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
      await flush();
      let answered = false;
      const pending = answer(h, request(SHELL_URL, {mode: 'navigate'})).then((nav) => {
        answered = true;
        return nav;
      });
      await flush();
      // Four gaps of 4 s: 16 s in all, more than the window, with no gap that reaches it.
      for (let gap = 0; gap < 4; gap++) {
        t.mock.timers.tick(4000);
        await flush();
        assert.equal(shellFetches, 1, 'the navigation sends no fetch while the warm\'s body keeps arriving');
      }
      assert.equal(answered, false, 'the navigation waits on the warm while it makes progress');
      body.finish();
      await flush();
      await warming;
      const nav = await pending;
      assert.equal(await nav.response.text(), '<html><body>warmed</body></html>',
          'the navigation answers from the warm\'s shell');
      assert.equal(shellFetches, 1, 'the warm\'s fetch is the only one');
      assert.equal(channel.replies[0].stored, true);
    });

test('a navigation whose warm is still gated gives way and cancels the warm at the window', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  let warmFetches = 0;
  let navigationFetches = 0;
  h.state.network = (req, init) => {
    if (req.url !== SHELL_URL) throw new Error('unexpected ' + req.url);
    if (init && init.cache === 'no-store') {
      warmFetches += 1;
      return warmedShell();
    }
    navigationFetches += 1;
    return networkPage();
  };
  h.fire('message', {data: {type: 'page-request-start', id: 'p1'}});
  const channel = messageChannel();
  const warming = Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
  await flush();
  assert.equal(warmFetches, 0, 'the warm is waiting behind the page-priority gate');

  const navigation = answer(h, request(SHELL_URL, {mode: 'navigate'}));
  await flush();
  t.mock.timers.tick(STALE_NETWORK_CAP_MS);
  await flush();
  const served = await navigation;
  assert.equal(await served.response.text(), '<html>network page</html>', 'the navigation takes the network page');
  assert.equal(navigationFetches, 1, 'the fallback makes one shell request');
  assert.equal(warmFetches, 0, 'the expired wait cancels the warm before it fetches');
  await warming;
  assert.equal(channel.replies[0].stored, false, 'the cancelled warm reports no stored shell');

  h.fire('message', {data: {type: 'page-request-end', id: 'p1'}});
  t.mock.timers.tick(PAGE_QUIET_MS);
  await flush();
  assert.equal(warmFetches, 0, 'opening the gate does not restart the cancelled warm');

  const later = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [later.port2]}).waits);
  assert.equal(later.replies[0].stored, true, 'a later warm stores the shell');
  assert.equal(warmFetches, 1, 'only the later warm fetches the shell');
});

test('a navigation that misses the shell while a warm fails takes the warm\'s error and makes no fetch of its own',
    async (t) => {
      t.mock.timers.enable({apis: ['setTimeout']});
      const h = harness();
      const network = deferred();
      h.state.network = (req) => (req.url === SHELL_URL
        ? network.promise.then(() => new Response('no', {status: 503}))
        : new Response('unexpected', {status: 500}));
      const channel = messageChannel();
      const warming = Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
      await flush();
      const failed = assert.rejects(answer(h, request(SHELL_URL, {mode: 'navigate'})), /shell fetch failed: 503/);
      await flush();
      network.release();
      await warming;
      await failed;
      assert.match(channel.replies[0].error, /503/);
      assert.equal(h.state.calls.filter((call) => call.url === SHELL_URL).length, 1,
          'the navigation makes no second fetch after the warm fails');
    });

test('a navigation that misses the shell while a warm is answered 401 gets a copy of that 401, not a network error',
    async (t) => {
      t.mock.timers.enable({apis: ['setTimeout']});
      const h = harness();
      const network = deferred();
      h.state.network = (req) => (req.url === SHELL_URL
        ? network.promise.then(() => new Response('unauthorized page', {status: 401, headers: {'X-Test': 'kept'}}))
        : new Response('unexpected', {status: 500}));
      const channel = messageChannel();
      const warming = Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
      await flush();
      const pending = answer(h, request(SHELL_URL, {mode: 'navigate'}));
      await flush();
      network.release();
      await warming;
      const nav = await pending;
      assert.equal(nav.response.status, 401);
      assert.equal(nav.response.headers.get('X-Test'), 'kept', 'the copy keeps the 401 response\'s headers');
      assert.equal(await nav.response.text(), 'unauthorized page', 'the copy keeps the 401 response\'s body');
      assert.equal(channel.replies[0].stored, false);
      assert.equal('unauthorized' in channel.replies[0], false, 'the reply carries the flags only, not the response');
      assert.equal(h.state.calls.filter((call) => call.url === SHELL_URL).length, 1);
    });

test('a warm that finds the shell stored fetches nothing and reports the shell it has', async () => {
  const h = harness();
  h.state.network = async (req) => (req.url === SHELL_URL
    ? new Response('<html><body>shell</body></html>', {status: 200, headers: {ETag: '"shell"'}})
    : new Response('unexpected', {status: 500}));
  const channel = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
  const again = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [again.port2]}).waits);
  assert.equal(again.replies.length, 1);
  assert.equal(again.replies[0].stored, true);
  assert.equal(h.state.calls.filter((call) => call.url === SHELL_URL).length, 1,
      'the second warm of the same release fetches no shell');
});

test('three warms that start together share one shell fetch and store what one warm stores', async () => {
  const html = '<html><body>shared shell</body></html>';
  const shellAnswer = () => new Response(html, {status: 200, headers: {ETag: '"shell"'}});
  const h = harness();
  const network = deferred();
  h.state.network = async (req) => (req.url === SHELL_URL
    ? network.promise.then(shellAnswer)
    : new Response('unexpected', {status: 500}));
  const channels = [messageChannel(), messageChannel(), messageChannel()];
  const warms = channels.map((channel) =>
    Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits));
  await flush();
  assert.equal(h.state.calls.filter((call) => call.url === SHELL_URL).length, 1,
      'the warms that start while the fetch is in flight wait for it');
  network.release();
  await Promise.all(warms);
  assert.equal(h.state.calls.filter((call) => call.url === SHELL_URL).length, 1, 'the shell is fetched once');
  for (const channel of channels) {
    assert.equal(channel.replies.length, 1);
    assert.equal(channel.replies[0].stored, true, 'every warm reports the stored shell');
  }
  const shared = await (await openStores(h)).shells.match(SHELL_KEY);

  const single = harness();
  single.state.network = async (req) => (req.url === SHELL_URL
    ? shellAnswer()
    : new Response('unexpected', {status: 500}));
  await Promise.all(single.fire('message', {data: {type: 'warm', copies: []}, ports: [messageChannel().port2]}).waits);
  const alone = await (await openStores(single)).shells.match(SHELL_KEY);
  assert.equal(await shared.text(), html);
  assert.equal(shared.headers.get('ETag'), alone.headers.get('ETag'));
  assert.equal(await alone.text(), html, 'a single warm stores the same shell bytes');

  h.state.network = async () => {
    throw new TypeError('offline');
  };
  const nav = await answer(h, request(SHELL_URL, {mode: 'navigate'}));
  assert.equal(await nav.response.text(), html, 'after install the offline shell answers from the stored shell');
  assert.equal(h.state.calls.filter((call) => call.url === SHELL_URL).length, 1, 'the navigation fetches nothing');
});

test('a shell fetch that fails is not shared by the next warm, which fetches the shell again', async () => {
  const h = harness();
  const answers = [new Response('no', {status: 503}), new Response('<html>retried</html>', {status: 200})];
  h.state.network = async (req) => (req.url === SHELL_URL
    ? answers.shift()
    : new Response('unexpected', {status: 500}));
  const failed = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [failed.port2]}).waits);
  assert.match(failed.replies[0].error, /503/);
  const retried = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [retried.port2]}).waits);
  assert.equal(retried.replies[0].stored, true, 'the next warm stores the shell');
  assert.equal(h.state.calls.filter((call) => call.url === SHELL_URL).length, 2, 'the failed fetch is not reused');
});

test('a warm whose shell fetch fails reports the failure', async () => {
  const h = harness();
  h.state.network = async () => new Response('no', {status: 503});
  const channel = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
  assert.equal(channel.replies.length, 1);
  assert.equal(channel.replies[0].stored, false);
  assert.match(channel.replies[0].error, /503/);
});

test('a warm whose shell fetch answers 401 reports no stored shell without an error', async () => {
  const h = harness();
  h.state.network = async () => new Response('unauthorized', {status: 401});
  const cache = await h.caches.api.open(DATA_CACHE);
  await cache.put(BOOTSTRAP_URL, firstScreen('private copy'));
  const channel = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
  assert.equal(channel.replies.length, 1);
  assert.equal(channel.replies[0].stored, false);
  assert.equal('error' in channel.replies[0], false);
  assert.equal(await cache.match(BOOTSTRAP_URL), undefined, 'a 401 drops the stored first screen');
});

test('a shell file 401 clears copies without storing an incomplete shell', async () => {
  const h = harness();
  const html = '<link href="/static/css/private.css" rel="stylesheet">';
  h.state.network = async (req) => (req.url === SHELL_URL
    ? new Response(html, {status: 200})
    : new Response('unauthorized', {status: 401}));
  const cache = await h.caches.api.open(DATA_CACHE);
  await cache.put(BOOTSTRAP_URL, firstScreen('private copy'));
  const channel = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
  assert.equal(channel.replies.length, 1);
  assert.equal(channel.replies[0].stored, false);
  assert.equal('error' in channel.replies[0], false);
  assert.equal(await cache.match(SHELL_KEY), undefined, 'the shell is stored after its files');
  assert.equal(await cache.match(BOOTSTRAP_URL), undefined, 'the 401 drops the stored first screen');
});

test('the retired form answers no message', async () => {
  const h = harness({enabled: false});
  h.state.network = async () => new Response('unexpected', {status: 200});
  const channel = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
  assert.equal(channel.replies.length, 0, 'a worker the switch retired stores nothing');
  assert.deepEqual(h.state.calls, [], 'a worker the switch retired fetches nothing');
});

test('warming stores the shell and the same-origin files it names, and drops the files it no longer names', async () => {
  const h = harness();
  const html = '<link href="/static/css/a.css?v=1" rel="stylesheet"><script src="/static/js/b.js"></script>' +
      '<script defer src="https://cdn.example/x.js"></script>';
  // The warm reads a file's body from the browser's HTTP cache with only-if-cached. A default-mode request for a file the
  // browser holds comes back as a bodyless 304, which the warm cannot store; a file the cache lacks fails with a TypeError.
  h.state.network = async (req, init) => {
    if (req.url === SHELL_URL) return new Response(html, {status: 200});
    if (!init || init.cache !== 'only-if-cached') return new Response(null, {status: 304});
    if (req.url === ORIGIN + '/static/css/a.css?v=1') return new Response('a', {status: 200, headers: {ETag: '"a"'}});
    if (req.url === ORIGIN + '/static/js/b.js') throw new TypeError('only-if-cached: not in the cache');
    throw new Error('unexpected ' + req.url);
  };
  const files = h.caches.api;
  await (await files.open('last-state-files')).put(ORIGIN + '/static/old.css', new Response('old'));
  const channel = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
  assert.equal(channel.replies.length, 1);
  assert.equal(channel.replies[0].stored, true);

  const stored = await (await files.open('last-state-files')).keys();
  assert.deepEqual(stored.map((entry) => entry.url), [ORIGIN + '/static/css/a.css?v=1'],
      'the file with an ETag is stored; the file without one is not, and the old file is dropped');
});

test('a static file fetched on a cache miss is stored for the next request', async () => {
  const h = harness();
  const fileUrl = ORIGIN + '/static/features/cron/cron.js?v=1';
  let calls = 0;
  h.state.network = async () => {
    calls += 1;
    return new Response('feature()', {status: 200, headers: {ETag: '"asset"', 'X-Asset-Version': '1'}});
  };

  const first = await answer(h, request(fileUrl));
  assert.equal(await first.response.text(), 'feature()');
  const files = await h.caches.api.open('last-state-files');
  assert.equal(await (await files.match(fileUrl)).text(), 'feature()');

  const second = await answer(h, request(fileUrl));
  assert.equal(await second.response.text(), 'feature()');
  assert.equal(calls, 1, 'the next request uses the stored response');
});

test('a first screen with no stored copy takes the network answer, however long it takes', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  const network = deferred();
  h.state.network = () => network.promise.then(() => firstScreen('network'));
  const pending = answer(h, request(BOOTSTRAP_URL));
  await flush();
  t.mock.timers.tick(10 * WAIT_CAP_MS);
  network.release();
  const result = await pending;
  assert.equal(result.response.headers.get(STORED_AT), null, 'a network answer carries no stored-at header');
  assert.equal((await result.response.json()).body, 'network');
});

test('a stored first screen answers at once, sends no request, and the catch-up refresh replaces it', async () => {
  const h = harness();
  h.state.network = async () => firstScreen('one');
  await answer(h, request(BOOTSTRAP_URL));

  h.state.network = async () => firstScreen('two');
  const callsAtHit = h.state.calls.length;
  const copy = await answer(h, request(BOOTSTRAP_URL));
  assert.equal((await copy.response.json()).body, 'one');
  assert.ok(copy.response.headers.get(STORED_AT), 'a copy answer carries the time it was stored');
  assert.equal(h.state.calls.length, callsAtHit, 'the hit sends no request: the first screen is not on the link twice');

  // The page reports the catch-up complete, and the refresh replaces the copy for the next open.
  await Promise.all(h.fire('message', {data: {type: 'catchup-complete'}}).waits);
  assert.equal(h.state.calls.length, callsAtHit + 1, 'the refresh is the one network request');
  const later = await answer(h, request(BOOTSTRAP_URL));
  assert.equal((await later.response.json()).body, 'two', 'the refreshed copy serves the next open');
});

// A copy main stored has no older_for_you. Offline it still answers with the body it holds, and the next online open
// stores the field: the worker keeps the whole body, so the refresh carries the field into the copy.
test('a copy stored without older_for_you answers offline, and the next online open stores the field', async () => {
  const h = harness();
  h.state.network = async () => firstScreen('main');
  await answer(h, request(BOOTSTRAP_URL));

  h.state.network = async () => {
    throw new TypeError('the link is down');
  };
  const offline = await answer(h, request(BOOTSTRAP_URL));
  const oldCopy = await offline.response.json();
  assert.equal(oldCopy.body, 'main', 'the copy answers the offline open with the body it stores');
  assert.equal(oldCopy.older_for_you, undefined, 'the copy from main has no For-you field');

  const olderRow = {role: 'user', content: 'older question'};
  h.state.network = async () => new Response(
    JSON.stringify({body: 'release', event_count: 3, older_for_you: [olderRow]}),
    {status: 200, headers: {'Content-Type': 'application/json', ETag: '"s2"'}},
  );
  // The page reports the catch-up complete; the refresh replaces the copy, and the next open answers with the field.
  await Promise.all(h.fire('message', {data: {type: 'catchup-complete'}}).waits);
  const next = await answer(h, request(BOOTSTRAP_URL));
  assert.deepEqual((await next.response.json()).older_for_you, [olderRow], 'the refreshed copy holds the field');
});

test('a copy match that races the cache index answers at the cap, and its fetch is aborted', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  h.state.network = async () => firstScreen('one');
  await answer(h, request(BOOTSTRAP_URL));
  h.caches.api.firstMatchMisses.add(BOOTSTRAP_URL);

  const network = deferred();
  h.state.network = (req, init) => new Promise((resolve, reject) => {
    init.signal?.addEventListener('abort', () => reject(new TypeError('This request was aborted')));
    network.promise.then(() => resolve(firstScreen('two')));
  });
  const callsAtHit = h.state.calls.length;
  const pending = answer(h, request(BOOTSTRAP_URL));
  await flush();
  await settleCaps(t, 2);
  const hit = await pending;
  assert.equal((await hit.response.json()).body, 'one', 'the copy answers at the cap\'s re-read');
  assert.equal(h.state.calls.length, callsAtHit + 1, 'the network fetch of the hit made no call beyond its own');
  network.release();
  await flush();
  assert.equal(h.state.calls.length, callsAtHit + 1, 'the fetch was aborted, not left running');

  await Promise.all(h.fire('message', {data: {type: 'catchup-complete'}}).waits);
  const later = await answer(h, request(BOOTSTRAP_URL));
  assert.equal((await later.response.json()).body, 'two', 'the catch-up refresh replaced the copy');
});

test('a copy hit answers from the copy when the network fails, and the refresh runs after the catch-up', async (t) => {
  const h = harness();
  h.state.network = async () => firstScreen('one');
  await answer(h, request(BOOTSTRAP_URL));

  h.state.network = async () => { throw new TypeError('offline'); };
  const callsAtHit = h.state.calls.length;
  const hit = await answer(h, request(BOOTSTRAP_URL));
  assert.equal((await hit.response.json()).body, 'one', 'the copy answers the first screen while offline');
  assert.equal(h.state.calls.length, callsAtHit, 'the hit sends no request; the refresh waits for the catch-up');

  h.state.network = async () => firstScreen('two');
  await Promise.all(h.fire('message', {data: {type: 'catchup-complete'}}).waits);
  const refreshed = await answer(h, request(BOOTSTRAP_URL));
  assert.equal((await refreshed.response.json()).body, 'two', 'the catch-up refresh replaced the copy');
});

test('a copy hit on one URL leaves the copies of other URLs queued for the same catch-up refresh', async () => {
  const h = harness();
  h.state.network = async () => new Response('<html>shell</html>', {status: 200});
  await Promise.all(h.fire('message', {
    data: {
      type: 'warm',
      copies: [
        {url: BOOTSTRAP_URL, body: {body: 'one'}},
        {url: LIST_URL, body: ['one']},
      ],
    },
  }).waits);

  h.state.network = async () => { throw new TypeError('offline'); };
  await answer(h, request(BOOTSTRAP_URL));
  await answer(h, request(LIST_URL));

  h.state.network = async (req) => (req.url === LIST_URL ? new Response('[]', {status: 200}) : firstScreen('two'));
  await Promise.all(h.fire('message', {data: {type: 'catchup-complete'}}).waits);
  const {copies: store, shells} = await openStores(h);
  assert.equal(JSON.parse(await (await store.match(BOOTSTRAP_URL)).text()).body, 'two');
  assert.equal(await (await store.match(LIST_URL)).text(), '[]');
});

test('a 401 during the catch-up refresh drops every copy', async () => {
  const h = harness();
  h.state.network = async () => firstScreen('one');
  await answer(h, request(BOOTSTRAP_URL));

  h.state.network = async () => { throw new TypeError('offline'); };
  await answer(h, request(BOOTSTRAP_URL));

  h.state.network = async () => new Response('no', {status: 401});
  await Promise.all(h.fire('message', {data: {type: 'catchup-complete'}}).waits);
  const {copies: store, shells} = await openStores(h);
  assert.equal(await store.match(BOOTSTRAP_URL), undefined, 'the refresh 401 empties the copy store');
});

// A list answer with no copy at hand: its one re-read waits a wait cap on the fake clock, then the network answers.
async function answerListWithCapWait(t, h, req) {
  const pending = answer(h, req);
  await flush();
  await settleCaps(t, 1);
  return pending;
}

// The page's ask after a reply the socket delivered: the stored first screen is re-fetched and re-stored,
// so an offline reopen reads a copy that carries the reply.
test('a refresh-copies ask re-fetches the stored first screen and reports the copy it re-stored', async () => {
  const h = harness();
  h.state.network = async () => firstScreen('one');
  await answer(h, request(BOOTSTRAP_URL));

  h.state.network = async () => firstScreen('two');
  const channel = messageChannel();
  await Promise.all(h.fire('message', {
    data: {type: 'refresh-copies', urls: [BOOTSTRAP_URL]},
    ports: [channel.port2],
  }).waits);
  assert.equal(channel.replies.length, 1, 'the ask answers over its channel once');
  assert.equal(channel.replies[0].refreshed, 1, 'the reply names the copy the refresh re-stored');
  const body = await (await (await h.caches.api.open(DATA_CACHE)).match(BOOTSTRAP_URL)).json();
  assert.equal(body.body, 'two', 'the stored copy carries the fresh answer');
});

test('a refresh-copies ask for a URL with no stored copy re-stores nothing', async () => {
  const h = harness();
  h.state.network = async () => firstScreen('one');
  const channel = messageChannel();
  await Promise.all(h.fire('message', {
    data: {type: 'refresh-copies', urls: [BOOTSTRAP_URL]},
    ports: [channel.port2],
  }).waits);
  assert.equal(channel.replies[0].refreshed, 0);
  const {copies: store, shells} = await openStores(h);
  assert.equal(await store.match(BOOTSTRAP_URL), undefined, 'a refresh stores nothing the page did not already hold');
});

test('a 401 during a refresh-copies ask drops every copy', async () => {
  const h = harness();
  h.state.network = async () => firstScreen('one');
  await answer(h, request(BOOTSTRAP_URL));

  h.state.network = async () => new Response('no', {status: 401});
  const channel = messageChannel();
  await Promise.all(h.fire('message', {
    data: {type: 'refresh-copies', urls: [BOOTSTRAP_URL]},
    ports: [channel.port2],
  }).waits);
  assert.equal(channel.replies[0].refreshed, 0);
  const {copies: store, shells} = await openStores(h);
  assert.equal(await store.match(BOOTSTRAP_URL), undefined, 'the refresh 401 empties the copy store');
});


test('a stored list answers from its copy at once, sends no request, and the catch-up refresh replaces it', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  h.state.network = async () => new Response('["one"]', {status: 200, headers: {ETag: '"l1"'}});
  await answerListWithCapWait(t, h, request(LIST_URL));
  h.state.network = async () => new Response('["two"]', {status: 200, headers: {ETag: '"l2"'}});
  const callsAtHit = h.state.calls.length;
  const copy = await answer(h, request(LIST_URL));
  assert.equal(await copy.response.text(), '["one"]');
  assert.ok(copy.response.headers.get(STORED_AT), 'a copy answer carries the time it was stored');
  assert.equal(h.state.calls.length, callsAtHit, 'the hit sends no request: the list is not on the link twice');

  await Promise.all(h.fire('message', {data: {type: 'catchup-complete'}}).waits);
  assert.equal(h.state.calls.length, callsAtHit + 1, 'the refresh is the one network request');
  const later = await answer(h, request(LIST_URL));
  assert.equal(await later.response.text(), '["two"]', 'the refreshed copy serves the next open');
});

test('a list whose first match misses answers from its copy after one re-read, with no request', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  h.state.network = async () => new Response('["one"]', {status: 200, headers: {ETag: '"l1"'}});
  await answerListWithCapWait(t, h, request(LIST_URL));
  h.caches.api.firstMatchMisses.add(LIST_URL);
  const callsAtHit = h.state.calls.length;
  const pending = answer(h, request(LIST_URL));
  await flush();
  await settleCaps(t, 1);
  const hit = await pending;
  assert.equal(await hit.response.text(), '["one"]', 'the re-read finds the copy the index had not yet shown');
  assert.equal(h.state.calls.length, callsAtHit, 'the re-read hit sends no request for the list');
});


test('a catch-up refresh that fails or answers 5xx leaves the stored list in place', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  h.state.network = async () => new Response('["one"]', {status: 200, headers: {ETag: '"l1"'}});
  await answerListWithCapWait(t, h, request(LIST_URL));
  await answer(h, request(LIST_URL));

  h.state.network = async () => { throw new TypeError('offline'); };
  await Promise.all(h.fire('message', {data: {type: 'catchup-complete'}}).waits);
  h.state.network = async () => new Response('busy', {status: 503});
  await Promise.all(h.fire('message', {data: {type: 'catchup-complete'}}).waits);
  const after = await answer(h, request(LIST_URL));
  assert.equal(await after.response.text(), '["one"]', 'the failed and 5xx refreshes keep the stored list');
});


test('a 401 at the catch-up refresh drops every stored copy, including the list copy', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  h.state.network = async () => new Response('["one"]', {status: 200, headers: {ETag: '"l1"'}});
  await answerListWithCapWait(t, h, request(LIST_URL));
  h.state.network = async () => firstScreen('one');
  await answer(h, request(BOOTSTRAP_URL));
  // Both copies answer their next opens, so both wait in the queue for the catch-up refresh.
  await answer(h, request(LIST_URL));
  await answer(h, request(BOOTSTRAP_URL));

  h.state.network = async () => new Response('no', {status: 401});
  await Promise.all(h.fire('message', {data: {type: 'catchup-complete'}}).waits);
  const {copies: store, shells} = await openStores(h);
  assert.equal(await store.match(LIST_URL), undefined, 'the refresh 401 empties the list copy too');
  assert.equal(await store.match(BOOTSTRAP_URL), undefined, 'and the first-screen copy');
});


test('a revalidating 304 at the catch-up refresh leaves the stored list as it is', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  h.state.network = async () => new Response('["one"]', {status: 200, headers: {ETag: '"l1"'}});
  await answerListWithCapWait(t, h, request(LIST_URL));
  await answer(h, request(LIST_URL));

  // The refresh's 304 names no body, so it stores nothing and the copy answers the next open.
  h.state.network = async () => new Response(null, {status: 304, headers: {ETag: '"l1"'}});
  await Promise.all(h.fire('message', {data: {type: 'catchup-complete'}}).waits);
  const again = await answer(h, request(LIST_URL));
  assert.equal(await again.response.text(), '["one"]', 'the bodyless 304 leaves the stored list');
  assert.notEqual(again.response.headers.get(STORED_AT), null, 'the answer is the stored copy');
});

test('a 304 with no copy is fetched again past the HTTP cache, and the body reaches the page', async () => {
  const h = harness();
  h.state.network = async (req, init) => (init && init.cache === 'no-store'
    ? firstScreen('fresh')
    : new Response(null, {status: 304}));
  const result = await answer(h, request(BOOTSTRAP_URL, {headers: {'If-None-Match': '"s1"'}}));
  assert.equal((await result.response.json()).body, 'fresh', 'the re-fetch brings the body');
  assert.equal(h.state.calls.length, 2, 'the 304 re-fetched once');
  assert.equal(h.state.calls[1].init.cache, 'no-store', 'the re-fetch bypasses the HTTP cache');
});

test('a network-only request reads no copy and waits for the network', async () => {
  const h = harness();
  h.state.network = async () => firstScreen('one');
  await answer(h, request(BOOTSTRAP_URL));
  h.state.network = async () => firstScreen('two');
  const result = await answer(h, request(BOOTSTRAP_URL, {headers: {[NETWORK_ONLY]: '1'}}));
  assert.equal(result.response.headers.get(STORED_AT), null);
  assert.equal((await result.response.json()).body, 'two');
});

test('a network-only list refresh consumes the queued copy refresh', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  h.state.network = async () => new Response('["one"]', {status: 200, headers: {ETag: '"l1"'}});
  await answerListWithCapWait(t, h, request(LIST_URL));
  await answer(h, request(LIST_URL));

  h.state.network = async () => new Response('["two"]', {status: 200, headers: {ETag: '"l2"'}});
  const callsBeforeRefresh = h.state.calls.length;
  const refreshed = await answer(h, request(LIST_URL, {headers: {[NETWORK_ONLY]: '1'}}));
  assert.equal(await refreshed.response.text(), '["two"]');
  assert.equal(h.state.calls.length, callsBeforeRefresh + 1, 'the page refreshes the list once');

  await Promise.all(h.fire('message', {data: {type: 'catchup-complete'}}).waits);
  assert.equal(h.state.calls.length, callsBeforeRefresh + 1, 'catch-up does not fetch the list a second time');
  const later = await answer(h, request(LIST_URL));
  assert.equal(await later.response.text(), '["two"]', 'the successful page refresh stores the current list');
});

test('the worker answers only the listed GETs; writes, socket paths and the other /api routes pass through', async () => {
  const h = harness();
  h.state.network = async () => new Response('x', {status: 200});
  const passing = [
    request(ORIGIN + '/api/sessions/' + SESSION + '/read', {method: 'POST'}),
    request(ORIGIN + '/api/sessions/' + SESSION + '/events'),
    request(ORIGIN + '/api/sessions/?ids=a,b'),
    request(ORIGIN + '/api/sessions/?compact=move'),
    request(ORIGIN + '/'),
    request('https://other.example/api/sessions/' + SESSION + '/bootstrap'),
    request(ORIGIN + '/api/sessions/' + SESSION + '/bootstrap', {method: 'POST'}),
  ];
  for (const req of passing) {
    const result = await answer(h, req);
    assert.equal(result.responded, false, 'not answered by the worker: ' + req.method + ' ' + req.url);
  }
});


test('a copy-less list re-reads its copy after one wait cap, then takes the network answer', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  const network = deferred();
  h.state.network = () => network.promise.then(() => new Response('[]', {status: 200, headers: {ETag: '"l"'}}));
  const pending = answer(h, request(LIST_URL));
  await flush();
  assert.equal(h.state.calls.length, 0, 'no request is sent before the re-read');
  t.mock.timers.tick(WAIT_CAP_MS);
  await flush();
  assert.equal(h.state.calls.length, 1, 'the network is asked once the re-read has missed');
  network.release();
  const result = await pending;
  assert.equal(await result.response.text(), '[]');
});

test('a list whose session has no copy takes the network, and offline the newest stored list with the same filters answers', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout', 'Date']});
  const h = harness();
  h.state.network = async () => new Response('["one"]', {status: 200, headers: {ETag: '"l1"'}});
  await answerListWithCapWait(t, h, request(LIST_URL));
  t.mock.timers.tick(1000);

  const otherSession = ORIGIN + '/api/sessions/?compact=1&screen=1&active=session-b';
  h.state.network = async () => new Response('["two"]', {status: 200, headers: {ETag: '"l2"'}});
  const online = await answerListWithCapWait(t, h, request(otherSession));
  assert.equal(await online.response.text(), '["two"]', 'online, a session with no copy takes the network answer');
  t.mock.timers.tick(1000);

  h.state.network = async () => { throw new TypeError('offline'); };
  const offline = await answerListWithCapWait(t, h, request(ORIGIN + '/api/sessions/?compact=1&screen=1&active=session-c'));
  assert.equal(await offline.response.text(), '["two"]', 'offline, the newest stored list with the same filters answers');
  assert.ok(offline.response.headers.get(STORED_AT), 'the answer names its stored time, so the page marks it a copy');

  const otherFilters = answer(h, request(ORIGIN + '/api/sessions/?compact=0&screen=1&active=session-c')).catch((error) => error);
  await flush();
  await settleCaps(t, 1);
  assert.equal((await otherFilters).message, 'offline', 'a list with other filters has no stored copy to answer it');
});

test('a full store evicts the session opened longest ago and then stores the new first screen', async () => {
  const h = harness();
  const {copies: store, shells} = await openStores(h);
  await store.put(ORIGIN + '/api/sessions/old/bootstrap', new Response('old'));
  const oldListUrl = ORIGIN + '/api/sessions/?compact=1&screen=1&active=old';
  await store.put(oldListUrl, new Response('old list'));
  await store.put(ORIGIN + '/index', new Response(JSON.stringify({
    sessions: {old: 1, recent: 2}, files: [],
  }), {headers: {'Content-Type': 'application/json'}}));
  h.caches.api.quotaFailures = 1;
  h.state.network = async () => firstScreen('new');

  const result = await answer(h, request(BOOTSTRAP_URL));
  assert.equal((await result.response.json()).body, 'new');
  const keys = (await store.keys()).map((entry) => entry.url);
  assert.ok(!keys.includes(ORIGIN + '/api/sessions/old/bootstrap'), 'the longest-unopened session left the store');
  assert.ok(!keys.includes(oldListUrl), 'its session-specific list copy leaves with its first screen');
  assert.ok(keys.includes(BOOTSTRAP_URL), 'the new first screen is stored');
});

test('a release keeps the stored copies and drops the shell of the release before it', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness({version: 'v2'});
  const previousShell = await h.caches.api.open('last-state-shell-v1');
  await previousShell.put(SHELL_KEY, new Response('<html>previous</html>', {headers: {ETag: '"shell-1"'}}));
  const copies = await h.caches.api.open(DATA_CACHE);
  await copies.put(BOOTSTRAP_URL, firstScreen('stored by the previous release'));
  await copies.put(LIST_URL, new Response('{"sessions":[]}'));
  await h.caches.api.open('last-state-files');
  await h.caches.api.open('other-cache');
  await Promise.all(h.fire('activate').waits);
  assert.deepEqual((await h.caches.api.keys()).sort(), [DATA_CACHE, 'last-state-files', 'other-cache']);
  assert.equal(h.state.unregistered, 0);

  h.state.network = async () => new Response('<html>network</html>', {status: 200});
  // This release stores no shell, so the navigation misses twice (the just-started worker's match
  // race) on the fake clock and falls back to the network.
  const navigation = answer(h, request(SHELL_URL, {mode: 'navigate'}));
  await flush();
  await settleCaps(t, 2);
  const answered = await navigation;
  assert.equal(await answered.response.text(), '<html>network</html>', 'the previous release\'s shell answers no navigation');

  const first = await answer(h, request(BOOTSTRAP_URL));
  assert.equal((await first.response.json()).body, 'stored by the previous release', 'the stored copy answers the open');
  assert.equal(await (await copies.match(LIST_URL)).text(), '{"sessions":[]}');
  assert.deepEqual(h.state.calls.map((call) => call.url), [SHELL_URL], 'the copy answers with no request of its own');
});

test('activation drops a copy cache of another format, which no copy of it answers', async () => {
  const h = harness();
  const older = await h.caches.api.open('last-state-data-0');
  await older.put(BOOTSTRAP_URL, firstScreen('a shape the page cannot read'));
  await h.caches.api.open(DATA_CACHE);
  await Promise.all(h.fire('activate').waits);
  assert.deepEqual(await h.caches.api.keys(), [DATA_CACHE]);
});

test('the retired form empties the worker stores, claims the pages and unregisters itself', async () => {
  const h = harness({enabled: false});
  await h.caches.api.open(DATA_CACHE);
  await h.caches.api.open('last-state-files');
  await h.caches.api.open('other-cache');
  await Promise.all(h.fire('activate').waits);
  assert.deepEqual(await h.caches.api.keys(), ['other-cache']);
  assert.equal(h.state.claimed, 1);
  assert.equal(h.state.unregistered, 1);
  const result = await answer(h, request(BOOTSTRAP_URL));
  assert.equal(result.responded, false, 'the retired form answers nothing');
});

test('the enabled form claims no page: the load it arrives in keeps its own requests', async () => {
  const h = harness();
  await Promise.all(h.fire('activate').waits);
  assert.equal(h.state.claimed, 0);
});

test('activation enables navigation preload so the server can answer it without a body', async () => {
  const h = harness();
  await Promise.all(h.fire('activate').waits);
  assert.equal(h.state.preloadEnabled, 1);
});

test('the store-files ask fetches each on-demand file the cache lacks, stores the tagged ones, and reports the count', async () => {
  const h = harness();
  const tagged = ORIGIN + '/static/features/cron/cron.js?v=1';
  const untagged = ORIGIN + '/static/js/chat/status-panel.js?v=1';
  const held = ORIGIN + '/static/css/worker-summary.css?v=1';
  const fetched = [];
  h.state.network = async (req) => {
    fetched.push(req.url);
    if (req.url === tagged) return new Response('cron()', {status: 200, headers: {ETag: '"cron"', 'X-Asset-Version': '1'}});
    if (req.url === untagged) return new Response('status()', {status: 200, headers: {'X-Asset-Version': '1'}});
    throw new Error('unexpected ' + req.url);
  };
  const files = await h.caches.api.open('last-state-files');
  await files.put(held, new Response('held', {headers: {'X-Asset-Version': '1'}}));
  const channel = messageChannel();
  await Promise.all(h.fire('message', {
    data: {type: 'store-files', files: [tagged, untagged, held]},
    ports: [channel.port2],
  }).waits);
  assert.deepEqual(fetched, [tagged, untagged], 'the held file is not fetched again');
  assert.deepEqual(JSON.parse(JSON.stringify(channel.replies)), [{stored: 1, revalidated: 0}],
      'only the tagged file is stored, and the reply counts it');
  assert.equal(await (await files.match(tagged)).text(), 'cron()');
  assert.equal(await files.match(untagged), undefined, 'a file without an ETag is not stored');
});

test('the store-files ask drops an earlier release copy when the page already cached the current URL', async () => {
  // The page caches its on-demand files as it loads them, so a store that runs afterwards finds the current URL
  // already held. The earlier release's copy of the same path is still here and would answer with the release it
  // names: matching the current URL must drop it.
  const h = harness();
  const earlier = ORIGIN + '/static/js/chat/status-panel.js?v=1';
  const current = ORIGIN + '/static/js/chat/status-panel.js?v=2';
  const other = ORIGIN + '/static/css/other.css?v=1';
  const files = await h.caches.api.open('last-state-files');
  await files.put(earlier, new Response('status(1)', {
    status: 200, headers: {ETag: '"same"', 'X-Asset-Version': '1'},
  }));
  await files.put(current, new Response('status(1)', {
    status: 200, headers: {ETag: '"same"', 'X-Asset-Version': '2'},
  }));
  await files.put(other, new Response('other', {status: 200, headers: {ETag: '"other"'}}));
  const channel = messageChannel();
  await Promise.all(h.fire('message', {
    data: {type: 'store-files', files: [current]},
    ports: [channel.port2],
  }).waits);
  assert.deepEqual(JSON.parse(JSON.stringify(channel.replies)), [{stored: 0, revalidated: 0}],
      'a copy the cache already holds under the current URL costs no fetch');
  assert.equal(await (await files.match(current)).text(), 'status(1)', 'the current copy stays');
  assert.equal(await files.match(earlier), undefined, 'the earlier release copy of the same path goes');
  assert.equal(await (await files.match(other)).text(), 'other', 'a copy of another path stays');
  assert.deepEqual(h.state.calls, [], 'the store asks the network for nothing');
});

test('a kept file whose bytes a release leaves unchanged is revalidated with its stored ETag: no body crosses the link', async () => {
  const h = harness();
  const earlier = ORIGIN + '/static/js/chat/status-panel.js?v=1';
  const current = '/static/js/chat/status-panel.js?v=2';
  const files = await h.caches.api.open('last-state-files');
  await files.put(earlier, new Response('status()', {status: 200, headers: {ETag: '"same"'}}));
  const sent = [];
  h.state.network = async (req, init) => {
    sent.push({url: req.url, ifNoneMatch: init.headers['If-None-Match']});
    if (init.headers['If-None-Match'] === '"same"') return new Response(null, {status: 304, headers: {'X-Asset-Version': '2'}});
    throw new Error('unexpected ' + req.url);
  };
  const channel = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'store-files', files: [current]}, ports: [channel.port2]}).waits);
  assert.deepEqual(JSON.parse(JSON.stringify(sent)), [{url: ORIGIN + current, ifNoneMatch: '"same"'}],
      'the request is a conditional revalidation of the earlier copy');
  assert.deepEqual(JSON.parse(JSON.stringify(channel.replies)), [{stored: 0, revalidated: 1}]);
  assert.equal(await (await files.match(ORIGIN + current)).text(), 'status()', 'the stored body answers the new version');
  assert.equal(await files.match(earlier), undefined, 'the earlier version goes once its replacement is stored');
});

test('a revalidated copy names the release that revalidated it in its asset-version header', async () => {
  // The server stamps every /static answer with its asset version, 304s included. A copy stored under the new URL
  // carries the header of the 304, or the feature loader (utils.js checkPageScriptRelease) reloads the page on each
  // load: the stored copy would name the earlier release while the page runs the new one.
  const h = harness();
  const earlier = ORIGIN + '/static/js/chat/status-panel.js?v=1';
  const current = '/static/js/chat/status-panel.js?v=2';
  const files = await h.caches.api.open('last-state-files');
  await files.put(earlier, new Response('status()', {
    status: 200,
    headers: {ETag: '"same"', 'Content-Type': 'text/javascript', 'X-Asset-Version': '1'},
  }));
  h.state.network = async () => new Response(null, {
    status: 304,
    headers: {ETag: '"same"', 'X-Asset-Version': '2'},
  });
  const channel = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'store-files', files: [current]}, ports: [channel.port2]}).waits);
  assert.deepEqual(JSON.parse(JSON.stringify(channel.replies)), [{stored: 0, revalidated: 1}]);
  const stored = await files.match(ORIGIN + current);
  assert.equal(stored.headers.get('X-Asset-Version'), '2', 'the stored copy names the release that revalidated it');
  assert.equal(stored.headers.get('Content-Type'), 'text/javascript', 'the copy keeps its content type');
  assert.equal(await stored.text(), 'status()', 'the stored body answers the new version');
});

test('a kept file whose bytes changed is fetched whole and stored, and its earlier copy goes', async () => {
  const h = harness();
  const earlier = ORIGIN + '/static/js/chat/status-panel.js?v=1';
  const current = '/static/js/chat/status-panel.js?v=2';
  const files = await h.caches.api.open('last-state-files');
  await files.put(earlier, new Response('status(1)', {status: 200, headers: {ETag: '"old"'}}));
  h.state.network = async (req, init) => {
    if (init.headers['If-None-Match'] === '"old"') return new Response('status(2)', {status: 200, headers: {ETag: '"new"', 'X-Asset-Version': '2'}});
    throw new Error('unexpected ' + req.url);
  };
  const channel = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'store-files', files: [current]}, ports: [channel.port2]}).waits);
  assert.deepEqual(JSON.parse(JSON.stringify(channel.replies)), [{stored: 1, revalidated: 0}]);
  assert.equal(await (await files.match(ORIGIN + current)).text(), 'status(2)');
  assert.equal(await files.match(earlier), undefined, 'the earlier version goes once its replacement is stored');
});

test('a store-files response from a newer release keeps the newer cached file', async () => {
  const h = harness({version: 'v2'});
  const newer = ORIGIN + '/static/js/chat/status-panel.js?v=v2';
  const requestedByOldPage = '/static/js/chat/status-panel.js?v=v1';
  const files = await h.caches.api.open('last-state-files');
  await files.put(newer, new Response('status(2)', {
    status: 200,
    headers: {ETag: '"new"', 'X-Asset-Version': 'v2'},
  }));
  h.state.network = async () => new Response('status(2)', {
    status: 200,
    headers: {ETag: '"new"', 'X-Asset-Version': 'v2'},
  });

  const channel = messageChannel();
  await Promise.all(h.fire('message', {
    data: {type: 'store-files', files: [requestedByOldPage]}, ports: [channel.port2],
  }).waits);

  assert.deepEqual(JSON.parse(JSON.stringify(channel.replies)), [{stored: 0, revalidated: 0}]);
  assert.equal(await (await files.match(newer)).text(), 'status(2)', 'the old page does not delete the new release copy');
  assert.equal(await files.match(ORIGIN + requestedByOldPage), undefined, 'the new answer is not stored under the old URL');
});

test('a warm keeps the earlier copy of a kept file until its replacement is stored', async () => {
  const h = harness();
  const earlier = ORIGIN + '/static/js/chat/status-panel.js?v=1';
  const html = '<link href="/static/css/a.css?v=2" rel="stylesheet">';
  h.state.network = async (req, init) => {
    if (req.url === SHELL_URL) return new Response(html, {status: 200});
    if (!init || init.cache !== 'only-if-cached') return new Response(null, {status: 304});
    if (req.url === ORIGIN + '/static/css/a.css?v=2') return new Response('a', {status: 200, headers: {ETag: '"a"'}});
    throw new Error('unexpected ' + req.url);
  };
  const files = await h.caches.api.open('last-state-files');
  await files.put(earlier, new Response('status(1)', {status: 200, headers: {ETag: '"old"'}}));
  const channel = messageChannel();
  await Promise.all(h.fire('message', {
    data: {type: 'warm', copies: [], files: ['/static/js/chat/status-panel.js?v=2']},
    ports: [channel.port2],
  }).waits);
  assert.equal(channel.replies[0].stored, true);
  assert.equal(await (await files.match(earlier)).text(), 'status(1)', 'the earlier copy is the revalidation base until store-files runs');
});

test('a warm keeps the on-demand files it names and drops other stored files', async () => {
  const h = harness();
  const onDemand = ORIGIN + '/static/features/cron/cron.js?v=2';
  const html = '<link href="/static/css/a.css?v=2" rel="stylesheet">';
  h.state.network = async (req, init) => {
    if (req.url === SHELL_URL) return new Response(html, {status: 200});
    if (!init || init.cache !== 'only-if-cached') return new Response(null, {status: 304});
    if (req.url === ORIGIN + '/static/css/a.css?v=2') return new Response('a', {status: 200, headers: {ETag: '"a"'}});
    throw new Error('unexpected ' + req.url);
  };
  const files = await h.caches.api.open('last-state-files');
  await files.put(onDemand, new Response('cron()'));
  await files.put(ORIGIN + '/static/old.css?v=1', new Response('old'));
  const channel = messageChannel();
  await Promise.all(h.fire('message', {
    data: {type: 'warm', copies: [], files: ['/static/features/cron/cron.js?v=2']},
    ports: [channel.port2],
  }).waits);
  assert.equal(channel.replies[0].stored, true);
  const stored = (await files.keys()).map((entry) => entry.url).sort();
  assert.deepEqual(stored, [ORIGIN + '/static/css/a.css?v=2', onDemand].sort(),
      'the on-demand file survives the warm; the file of an older version is dropped');
});

// The quiet gap as offline-shell-worker.js names it.
const PAGE_QUIET_MS = 1000;

// A shell fetch the test answers by hand. It rejects when the worker aborts it, as a fetch does.
function heldShellFetches(h) {
  const fetches = [];
  h.state.network = (req, init) => {
    if (req.url !== SHELL_URL) throw new Error('unexpected ' + req.url);
    const attempt = deferred();
    fetches.push({signal: init.signal, finish: attempt.release});
    return new Promise((resolve, reject) => {
      init.signal.addEventListener('abort', () => reject(new TypeError('This request was aborted')));
      attempt.promise.then(() => resolve(new Response('<html>shell</html>', {status: 200, headers: {ETag: '"s"'}})));
    });
  };
  return fetches;
}

test('a page request aborts the shell fetch, and the shell runs again once the page has been quiet', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  const fetches = heldShellFetches(h);
  const channel = messageChannel();
  const warming = Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
  await flush();
  assert.equal(fetches.length, 1, 'the shell fetch starts on an idle page');

  h.fire('message', {data: {type: 'page-request-start', id: 'p1'}});
  assert.equal(fetches[0].signal.aborted, true, 'a page request start aborts the shell fetch in flight');
  await flush();
  h.fire('message', {data: {type: 'page-request-end', id: 'p1'}});
  t.mock.timers.tick(PAGE_QUIET_MS - 1);
  await flush();
  assert.equal(fetches.length, 1, 'the shell waits out the quiet gap');
  t.mock.timers.tick(1);
  await flush();
  assert.equal(fetches.length, 2, 'the shell runs again once the page has been quiet');
  fetches[1].finish();
  await warming;
  assert.equal(channel.replies[0].stored, true);
  assert.equal(channel.replies[0].fetchHolds.count, 1, 'the reply counts the one wait the page request imposed');
});

test('a user request in flight past ten seconds holds the shell install until it ends and the page has been quiet',
    async (t) => {
      t.mock.timers.enable({apis: ['setTimeout']});
      const h = harness();
      const fetches = heldShellFetches(h);
      const channel = messageChannel();
      const warming = Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
      await flush();
      assert.equal(fetches.length, 1, 'the shell fetch starts on an idle page');

      h.fire('message', {data: {type: 'page-request-start', id: 'slow-1'}});
      assert.equal(fetches[0].signal.aborted, true, 'a page request start aborts the shell fetch in flight');
      await flush();
      t.mock.timers.tick(15000);
      await flush();
      assert.equal(fetches.length, 1, 'the install stays held past fifteen seconds while the request is in flight');

      h.fire('message', {data: {type: 'page-request-end', id: 'slow-1'}});
      t.mock.timers.tick(PAGE_QUIET_MS - 1);
      await flush();
      assert.equal(fetches.length, 1, 'the install waits out the quiet gap');
      t.mock.timers.tick(1);
      await flush();
      assert.equal(fetches.length, 2, 'the install runs again once the page has been quiet');
      fetches[1].finish();
      await warming;
      assert.equal(channel.replies[0].stored, true);
      assert.equal(channel.replies[0].fetchHolds.count, 1, 'the one wait is counted');
    });

test('a page request whose client is gone never ends, and the shell install still runs once the page is quiet',
    async (t) => {
      t.mock.timers.enable({apis: ['setTimeout']});
      const h = harness();
      const fetches = heldShellFetches(h);
      const closed = 'client-closed';
      h.liveClients.add(closed);
      h.fire('message', {data: {type: 'page-request-start', id: 'p1'}, source: {id: closed}});
      h.liveClients.delete(closed);
      const channel = messageChannel();
      const warming = Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
      await flush();
      assert.equal(fetches.length, 0, 'the shell waits: the request left by the gone client ends at the gate\'s check');
      t.mock.timers.tick(PAGE_QUIET_MS - 1);
      await flush();
      assert.equal(fetches.length, 0, 'the shell waits out the quiet gap');
      t.mock.timers.tick(1);
      await flush();
      assert.equal(fetches.length, 1, 'the shell runs once the page has been quiet, with no end from the gone client');
      fetches[0].finish();
      await warming;
      assert.equal(channel.replies[0].stored, true);
      assert.equal(channel.replies[0].fetchHolds.count, 1, 'the one wait is counted');
    });

test('a page request from a client still present holds the shell install until its end and the quiet gap',
    async (t) => {
      t.mock.timers.enable({apis: ['setTimeout']});
      const h = harness();
      const fetches = heldShellFetches(h);
      const channel = messageChannel();
      const warming = Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
      await flush();
      assert.equal(fetches.length, 1, 'the shell fetch starts on an idle page');

      // Both requests come from the page, which is present: its client resolves at each check.
      h.fire('message', {data: {type: 'page-request-start', id: 'p1'}});
      h.fire('message', {data: {type: 'page-request-start', id: 'p2'}});
      await flush();
      h.fire('message', {data: {type: 'page-request-end', id: 'p1'}});
      t.mock.timers.tick(15000);
      await flush();
      assert.equal(fetches.length, 1, 'p2 is still in flight, so the install stays held past the quiet gap');
      h.fire('message', {data: {type: 'page-request-end', id: 'p2'}});
      t.mock.timers.tick(PAGE_QUIET_MS - 1);
      await flush();
      assert.equal(fetches.length, 1, 'the install waits out the quiet gap');
      t.mock.timers.tick(1);
      await flush();
      assert.equal(fetches.length, 2, 'the install runs again once the page has been quiet');
      fetches[1].finish();
      await warming;
      assert.equal(channel.replies[0].stored, true);
    });

test('a client that has gone ends only its own request: the in-flight request of a live client still holds the install',
    async (t) => {
      t.mock.timers.enable({apis: ['setTimeout']});
      const h = harness();
      const fetches = heldShellFetches(h);
      const closed = 'client-closed';
      h.liveClients.add(closed);
      h.fire('message', {data: {type: 'page-request-start', id: 'gone'}, source: {id: closed}});
      h.fire('message', {data: {type: 'page-request-start', id: 'live'}});
      h.liveClients.delete(closed);
      const channel = messageChannel();
      const warming = Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
      await flush();
      t.mock.timers.tick(15000);
      await flush();
      assert.equal(fetches.length, 0, 'the live client\'s request still in flight holds the install');

      h.fire('message', {data: {type: 'page-request-end', id: 'live'}});
      t.mock.timers.tick(PAGE_QUIET_MS);
      await flush();
      assert.equal(fetches.length, 1, 'once that request ends, the install runs: the gone client\'s id holds nothing');
      fetches[0].finish();
      await warming;
      assert.equal(channel.replies[0].stored, true);
    });

test('a navigation that misses the shell opens the gate for an install parked behind a gone client\'s request',
    async (t) => {
      t.mock.timers.enable({apis: ['setTimeout']});
      const h = harness();
      const fetches = heldShellFetches(h);
      const closed = 'client-closed';
      h.liveClients.add(closed);
      h.fire('message', {data: {type: 'page-request-start', id: 'p1'}, source: {id: closed}});
      const channel = messageChannel();
      const warming = Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
      await flush();
      assert.equal(fetches.length, 0, 'the install parks in the gate behind the request its client left open');
      h.liveClients.delete(closed);
      const pending = answer(h, request(SHELL_URL, {mode: 'navigate'}));
      await flush();
      assert.equal(fetches.length, 0, 'the gate stays shut until the quiet gap after the gone client\'s request');
      t.mock.timers.tick(PAGE_QUIET_MS);
      await flush();
      assert.equal(fetches.length, 1, 'the install runs: the navigation\'s check ended the gone client\'s request');
      fetches[0].finish();
      await warming;
      const nav = await pending;
      assert.equal(await nav.response.text(), '<html>shell</html>', 'the navigation is answered from the stored shell');
      assert.equal(channel.replies[0].stored, true);
      assert.equal(channel.replies[0].fetchHolds.count, 1, 'the wait the gone client\'s request imposed is counted');
    });

// A reload past the stored shell carries the reload parameter; the worker leaves that navigation to the network, so
// the stored shell never answers it, while a plain navigation still takes the stored shell.
// A page running this worker's release marks this worker's shell stale: online navigations then go to the network, so
// a tab's next navigation cannot take that stale shell again. Offline, the stored shell still answers.
test('after a stale-shell mark a navigation goes to the network; offline the stored shell answers', async () => {
  const h = harness();
  h.state.network = async () => new Response('<html>shell</html>', {status: 200, headers: {ETag: '"s"'}});
  const warm = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [warm.port2]}).waits);
  assert.equal(warm.replies[0].stored, true, 'a shell is stored');
  assert.equal(warm.replies[0].version, 'v1', 'the warm reply names the release the worker serves');

  const mark = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'stale-shell', pageVersion: 'v1'}, ports: [mark.port2]}).waits);
  assert.equal(mark.replies.length, 1, 'the mark is acknowledged');

  h.state.network = async () => new Response('<html>release</html>', {status: 200});
  const online = await answer(h, request(SHELL_URL, {mode: 'navigate'}));
  assert.equal(await online.response.text(), '<html>release</html>', 'the navigation takes the network page');

  h.state.network = async () => { throw new TypeError('network unreachable'); };
  const offline = await answer(h, request(SHELL_URL, {mode: 'navigate'}));
  assert.equal(await offline.response.text(), '<html>shell</html>', 'offline, the stored shell answers');
});

test('a newer worker keeps its shell current when an older page asks to reload', async () => {
  const h = harness({version: 'v2'});
  h.state.network = async () => new Response('<html>v2 shell</html>', {status: 200, headers: {ETag: '"v2"'}});
  const warm = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [warm.port2]}).waits);
  assert.equal(warm.replies[0].stored, true);
  const callsAfterWarm = h.state.calls.length;

  const mark = messageChannel();
  await Promise.all(h.fire('message', {
    data: {type: 'stale-shell', pageVersion: 'v1'}, ports: [mark.port2],
  }).waits);
  const current = await answer(h, request(SHELL_URL, {mode: 'navigate'}));

  assert.equal(mark.replies.length, 1, 'the reload request is acknowledged');
  assert.equal(h.state.calls.length, callsAfterWarm, 'the current shell answers from its cache');
  assert.equal(await current.response.text(), '<html>v2 shell</html>');
});

// A blackout holds the stale navigation's network attempt without a fast error: past the deadline the attempt is
// aborted and the stored shell answers, so the offline view still opens.
test('a stale navigation whose network attempt hangs past the deadline is answered from the stored shell', async (t) => {
  t.mock.timers.enable({apis: ['setTimeout']});
  const h = harness();
  h.state.network = async () => new Response('<html>shell</html>', {status: 200, headers: {ETag: '"s"'}});
  const warm = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [warm.port2]}).waits);
  const mark = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'stale-shell', pageVersion: 'v1'}, ports: [mark.port2]}).waits);

  let aborted = false;
  h.state.network = (req, init) => new Promise((resolve, reject) => {
    init.signal.addEventListener('abort', () => {
      aborted = true;
      const error = new Error('the attempt was aborted');
      error.name = 'AbortError';
      reject(error);
    });
  });
  const pending = answer(h, request(SHELL_URL, {mode: 'navigate'}));
  await flush();
  assert.equal(aborted, false, 'the attempt waits for the network until the deadline');
  t.mock.timers.tick(STALE_NETWORK_CAP_MS);
  await flush();
  const served = await pending;
  assert.equal(aborted, true, 'the deadline aborts the attempt');
  assert.equal(await served.response.text(), '<html>shell</html>', 'past the deadline the stored shell answers');
});

// The release's activation drops the stale flag an older release's worker set, so the flag never outlives that worker.
test('activating a release drops the stale flag an older release set', async () => {
  const cacheStorage = makeCaches();
  const older = harness({version: 'v1', cacheStorage});
  await Promise.all(older.fire('message', {data: {type: 'stale-shell', pageVersion: 'v1'}, ports: [messageChannel().port2]}).waits);
  const stateKeys = () => [...(cacheStorage.stores.get('offline-shell-state')?.keys() ?? [])];
  assert.deepEqual(stateKeys(), [SHELL_FLAG_URL], 'the older release set its flag');

  const newer = harness({version: 'v2', cacheStorage});
  await Promise.all(newer.fire('activate', {}).waits);
  assert.deepEqual(stateKeys(), [], 'the newer release\'s activation drops the flag');
});

test('a navigation that carries the reload parameter goes to the network, though a shell is stored', async () => {
  const h = harness();
  h.state.network = async () => new Response('<html>shell</html>', {status: 200, headers: {ETag: '"s"'}});
  const channel = messageChannel();
  await Promise.all(h.fire('message', {data: {type: 'warm', copies: []}, ports: [channel.port2]}).waits);
  assert.equal(channel.replies[0].stored, true, 'a shell is stored');

  const plain = await answerNow(h, request(SHELL_URL, {mode: 'navigate'}));
  assert.equal(plain.responded, true, 'a plain navigation is answered from the stored shell');
  const reload = await answerNow(h, request(ORIGIN + '/?session=' + SESSION + '&reloading=1', {mode: 'navigate'}));
  assert.equal(reload.responded, false, 'a reload past the stored shell is left to the network');
});

test('a cache miss after a release switch never stores a new file under the old version', async () => {
  const shared = makeCaches();
  const oldWorker = harness({version: 'v1', cacheStorage: shared});
  const files = await shared.api.open('last-state-files');
  const cachedUrl = ORIGIN + '/static/feature-cached.js?v=v1';
  const missingUrl = ORIGIN + '/static/feature-missing.js?v=v1';
  await files.put(cachedUrl, new Response('old', {headers: {'X-Asset-Version': 'v1'}}));
  const shells = await shared.api.open('last-state-shell-v1');
  await shells.put(SHELL_KEY, new Response('shell v1'));
  oldWorker.state.network = async () => new Response('new', {
    headers: {ETag: '"new"', 'X-Asset-Version': 'v2'},
  });
  const shell = await answer(oldWorker, request(SHELL_URL, {mode: 'navigate'}));
  const hit = await answer(oldWorker, request(cachedUrl));
  const miss = await answer(oldWorker, request(missingUrl));
  const repeatedMiss = await answer(oldWorker, request(missingUrl));
  assert.equal(await shell.response.text(), 'shell v1');
  assert.equal(hit.response.headers.get('X-Asset-Version'), 'v1');
  assert.equal(miss.response.headers.get('X-Asset-Version'), 'v2');
  assert.equal(repeatedMiss.response.headers.get('X-Asset-Version'), 'v2');
  assert.equal(await files.match(missingUrl), undefined);
  assert.equal(oldWorker.state.calls.filter((call) => call.url === missingUrl).length, 2);
  // An older worker may already have stored the mismatched answer before this release.
  await files.put(missingUrl, new Response('new', {headers: {'X-Asset-Version': 'v2'}}));
  const newWorker = harness({version: 'v2', cacheStorage: shared});
  newWorker.state.network = oldWorker.state.network;
  await Promise.all(newWorker.fire('activate').waits);
  assert.equal(newWorker.state.claimed, 0);
  const takeoverHit = await answer(newWorker, request(missingUrl));
  assert.equal(takeoverHit.response.headers.get('X-Asset-Version'), 'v2');
  assert.equal(newWorker.state.calls.filter((call) => call.url === missingUrl).length, 1);
});

test('a release warm leaves the next online open on the new shell, with no click on the notice', async () => {
  const shared = makeCaches();
  const oldWorker = harness({version: 'v1', cacheStorage: shared});
  const oldShells = await shared.api.open('last-state-shell-v1');
  await oldShells.put(SHELL_KEY, new Response('shell v1'));
  const newWorker = harness({version: 'v2', cacheStorage: shared});
  newWorker.state.network = async (req) => (req.url === SHELL_URL
    ? new Response('shell v2', {status: 200, headers: {ETag: '"shell-v2"', 'X-Asset-Version': 'v2'}})
    : new Response('unexpected', {status: 500}));
  const channel = messageChannel();
  await Promise.all(newWorker.fire('message', {
    data: {type: 'warm', copies: [], files: []},
    ports: [channel.port2],
  }).waits);
  assert.equal(channel.replies[0].stored, true, 'the release warm stores the new shell');
  assert.equal(channel.replies[0].version, 'v2', 'the reply names the release that holds the shell');

  const storedShell = await (await shared.api.open('last-state-shell-v2')).match(SHELL_KEY);
  assert.equal(await storedShell.text(), 'shell v2', 'the stored shell is the new release before any open');
  const oldStored = await oldShells.match(SHELL_KEY);
  assert.equal(await oldStored.text(), 'shell v1', 'the old release keeps its own shell until it is dropped');

  // The tab that showed the notice is closed and nothing was clicked: a new online open gets the new release.
  const nextOpen = await answer(newWorker, request(SHELL_URL, {mode: 'navigate'}));
  assert.equal(await nextOpen.response.text(), 'shell v2');
});
