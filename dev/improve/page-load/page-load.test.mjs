// Tests of the page-load driver: its statistics, its fetch list and the idle voice prefetch's split from it, its kit
// revision, its argument parse, the capture window that feeds the fetch list, the navigation watch's settle rule, the
// tab's code-block read with the switch off and on (a fake browser), and the server-side measure's fields on one procfs
// sample, and a match refusal's record of the finished reps of a preload pair. The cases use fixed arrays, synthetic
// captures and synthetic DevTools events, with no browser; the measure case starts a loopback HTTP server, and the
// run-without-refusal case runs main with no page and a stub Chrome binary. The page-load interval itself is tested in
// netlog-page-load-interval.test.mjs. A test file's name ends in .test.mjs, so the bench-lock naming check reads it as
// a test.
//   node --test dev/improve/page-load/page-load.test.mjs

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { checkExpectedTokens, servedAssetTokenOf, servedItemsOf } from './asset-token.mjs';
import { NavigationWatch, openTab } from './browser-load.mjs';
import { windowRequests } from './capture-requests.mjs';
import { assertChatBlocksShown, PAGE_TIMINGS_SOURCE } from './code-block-transient.mjs';
import { main as measureMain } from './measure-server.mjs';
import { repeatVisit } from './shell-wait.mjs';
import { median } from './statistics.mjs';
import {
  countedAndBackground, fetchListFromCapture, keepingFinishedReps, kitRevisionOf, main, parseArgs, quartiles,
  resultsHeader, summarize,
} from './pageloads.mjs';

const ORIGIN = 'http://serve.test:8080';
const KIT_REVISION = '0123456789abcdef0123456789abcdef01234567';

// A DevTools request record, as capture-requests.mjs collects it.
const request = (requestPath, timestamp, type = 'XHR') => ({
  requestId: requestPath,
  url: `${ORIGIN}${requestPath}`,
  type,
  timestamp,
});

const pathOf = (entry) => {
  const url = new URL(entry.url);
  return url.pathname + url.search;
};

// The capture file's shape for one load's window, as capture-requests.mjs writes it.
function captureOf(entries, loadAt) {
  const kept = windowRequests(entries, loadAt);
  const first = kept[0].timestamp;
  return {
    view: '/chat',
    requests: kept.map((entry) => ({
      path: pathOf(entry),
      type: entry.type,
      t_ms: Math.round((entry.timestamp - first) * 1000),
    })),
  };
}

test('the median is the middle value of an odd count and the mean of the two middle values of an even count', () => {
  assert.equal(median([9, 1, 5]), 5);
  assert.equal(median([4, 1, 3, 2]), 2.5);
});

test('the quartiles use the inclusive method on fixed arrays, sorted before use', () => {
  assert.deepEqual(quartiles([1, 2, 3, 4, 5, 6, 7, 8, 9, 10]), [3.25, 5.5, 7.75]);
  assert.deepEqual(quartiles([10, 2, 7, 1, 9, 4, 5, 3, 8, 6]), [3.25, 5.5, 7.75]);
  assert.deepEqual(quartiles([2, 4, 4, 5, 7, 9, 10]), [4, 5, 8]);
  assert.deepEqual(quartiles([0, 1, 3, 4, 4, 8, 9, 12]), [2.5, 4, 8.25]);
});

test('the IQR is Q3 minus Q1 and the summary reports the median and extremes of the same series', () => {
  assert.deepEqual(summarize([1, 2, 3, 4, 5, 6, 7, 8, 9, 10]), {
    n: 10,
    median: 5.5,
    q1: 3.25,
    q3: 7.75,
    iqr: 4.5,
    min: 1,
    max: 10,
  });
  assert.equal(summarize([2, 4, 4, 5, 7, 9, 10]).iqr, 4);
});

test('the fetch list is the capture requests read in served order, each with its path and type', () => {
  const capture = JSON.parse(`{
    "view": "/chat",
    "url": "${ORIGIN}/chat",
    "load_event_after_first_request_ms": 812,
    "requests": [
      {"path": "/chat", "type": "Document", "t_ms": 0},
      {"path": "/api/sessions/status", "type": "XHR", "t_ms": 14},
      {"path": "/static/app.js?v=3", "type": "Script", "t_ms": 40}
    ]
  }`);
  assert.deepEqual(fetchListFromCapture(capture), [
    { path: '/chat', type: 'Document' },
    { path: '/api/sessions/status', type: 'XHR' },
    { path: '/static/app.js?v=3', type: 'Script' },
  ]);
});

// A capture's versioned paths carry the token of the build that recorded them. The expected list carries the served
// tree's token instead, and a list that names another token is refused with that path named.
const SERVED_TOKEN = '-0a28dc73d88e';
const CAPTURE_TOKEN = '-ec001eada38c';
const CRON_PATH = '/static/features/cron/cron.js';

test('a list whose versioned paths carry the served token passes the check, and the check returns the list', () => {
  const expected = ['/chat', `${CRON_PATH}?v=${SERVED_TOKEN}`, '/api/sessions/status?filter=all'];
  assert.equal(checkExpectedTokens(expected, SERVED_TOKEN), expected);
});

test('a list that names a token the served tree does not serve is refused, and the error names that path', () => {
  const stale = `${CRON_PATH}?v=${CAPTURE_TOKEN}`;
  assert.throws(
    () => checkExpectedTokens(['/chat', stale, `${CRON_PATH}?v=${SERVED_TOKEN}`], SERVED_TOKEN),
    (error) => error.message.includes(stale),
  );
});

test('unversioned static paths and the status path pass the check with their paths unchanged', () => {
  const items = [
    { path: '/chat', type: 'Document' },
    { path: '/static/css/app.css', type: 'Stylesheet' },
    { path: '/api/sessions/status?filter=all&ids=captured', type: 'XHR' },
  ];
  assert.deepEqual(servedItemsOf(items, SERVED_TOKEN), items);
  assert.deepEqual(checkExpectedTokens(items.map((item) => item.path), SERVED_TOKEN), items.map((item) => item.path));
});

test('the served list replaces each capture token with the served token and keeps each item type', () => {
  const items = [
    { path: '/chat', type: 'Document' },
    { path: `${CRON_PATH}?v=${CAPTURE_TOKEN}`, type: 'Script' },
  ];
  assert.deepEqual(servedItemsOf(items, SERVED_TOKEN), [
    { path: '/chat', type: 'Document' },
    { path: `${CRON_PATH}?v=${SERVED_TOKEN}`, type: 'Script' },
  ]);
});

test('a static answer names the served token in X-Asset-Version, and one without the header is refused', async () => {
  const server = http.createServer((req, res) => {
    if (req.headers.authorization !== 'Bearer synthetic-key') {
      res.writeHead(401).end();
      return;
    }
    const headers = req.url === '/static/unstamped.js' ? {} : { 'x-asset-version': SERVED_TOKEN };
    res.writeHead(200, headers).end();
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  try {
    const target = { host: '127.0.0.1', port: server.address().port };
    const stamped = [{ path: '/chat', type: 'Document' }, { path: `${CRON_PATH}?v=${CAPTURE_TOKEN}`, type: 'Script' }];
    assert.equal(await servedAssetTokenOf({ target, accessKey: 'synthetic-key' }, stamped), SERVED_TOKEN);
    const unstamped = [{ path: '/chat', type: 'Document' }, { path: '/static/unstamped.js?v=1', type: 'Script' }];
    await assert.rejects(
      servedAssetTokenOf({ target, accessKey: 'synthetic-key' }, unstamped),
      (error) => error.message.includes('/static/unstamped.js'),
    );
  } finally {
    server.close();
  }
});

test('a capture without requests is refused, whether the key is missing or the list is empty', () => {
  assert.throws(() => fetchListFromCapture({ view: '/chat' }), /no requests/);
  assert.throws(() => fetchListFromCapture({ view: '/chat', requests: [] }), /no requests/);
});

test('the idle voice prefetch leaves the counted list and keeps its place in the background list', () => {
  const items = [
    { path: '/chat', type: 'Document' },
    { path: '/static/features/voice/voice-input.js', type: 'Script' },
    { path: '/api/sessions/status', type: 'XHR' },
    { path: '/static/features/voice/voice-overlay.css', type: 'Stylesheet' },
  ];
  assert.deepEqual(countedAndBackground(items), {
    counted: ['/chat', '/api/sessions/status'],
    background: ['/static/features/voice/voice-input.js', '/static/features/voice/voice-overlay.css'],
  });
});

test('the capture window keeps requests up to load+4 s and drops the later ones', () => {
  const loadAt = 101;
  const entries = [
    request('/chat', 100, 'Document'),
    request('/api/at-window-end', loadAt + 4),
    request('/api/after-window-end', loadAt + 4.5),
  ];
  assert.deepEqual(windowRequests(entries, loadAt).map(pathOf), ['/chat', '/api/at-window-end']);
});

// A synthetic load: the document, a script requested twice, a favicon, the status poll repeated, a badge, and requests
// near the window's end.
const LOAD_AT = 101;
const SYNTHETIC_LOAD = [
  request('/chat', 100.0, 'Document'),
  request('/static/app.js', 100.1, 'Script'),
  request('/api/sessions/status', 100.2),
  request('/favicon.ico', 100.3, 'Other'),
  request('/static/app.js', 100.4, 'Script'),
  request('/api/badge', 100.5),
  request('/api/sessions/status', 101.5),
  request('/api/sessions/status', 103.0),
  request('/api/events', 105.0),
  request('/api/late', 105.5),
];

test('the synthetic capture keeps the status request and no URL twice', () => {
  const paths = fetchListFromCapture(captureOf(SYNTHETIC_LOAD, LOAD_AT)).map((item) => item.path);
  assert.ok(paths.some((itemPath) => itemPath.startsWith('/api/sessions/status')), `no status request in ${paths}`);
  assert.equal(new Set(paths).size, paths.length, `a URL repeats in ${paths}`);
  assert.deepEqual(paths, ['/chat', '/static/app.js', '/api/sessions/status', '/api/badge', '/api/events']);
});

// Resolves to 'waiting' once `ms` has passed: a navigation that is still waiting at that time has not settled.
const waitingAfter = (ms) => new Promise((resolve) => setTimeout(() => resolve('waiting'), ms));

test('a new loader ignores an unfinished status request from the previous page', async () => {
  const document = `${ORIGIN}/chat?session=s1`;
  const watch = new NavigationWatch('tab');
  watch.begin(document, [document, `${ORIGIN}/static/app.js`, `${ORIGIN}/api/sessions/status?filter=all&ids=captured`]);
  const settled = watch.settled().then((trace) => ({ state: 'settled', trace }));
  const send = (method, params) => watch.onMessage({ sessionId: 'tab', method, params });
  send('Network.requestWillBeSent', {
    requestId: 'doc', loaderId: 'new-loader', type: 'Document', timestamp: 1,
    request: { url: document },
  });
  send('Network.requestWillBeSent', {
    requestId: 'app', loaderId: 'new-loader', type: 'Script', timestamp: 1.1,
    request: { url: `${ORIGIN}/static/app.js` },
  });
  // The previous page's poll starts after the new main-frame request and never finishes. Its loader keeps it out.
  send('Network.requestWillBeSent', {
    requestId: 'old', loaderId: 'old-loader', type: 'XHR', timestamp: 1.2,
    request: { url: `${ORIGIN}/api/sessions/status?ids=old` },
  });
  const status = (ids) => `${ORIGIN}/api/sessions/status?filter=all&ids=${ids}`;
  send('Network.requestWillBeSent', {
    requestId: 'painted', loaderId: 'new-loader', type: 'XHR', timestamp: 1.3,
    request: { url: status('painted') },
  });
  send('Network.requestWillBeSent', {
    requestId: 'later', loaderId: 'new-loader', type: 'XHR', timestamp: 1.4,
    request: { url: status('later') },
  });
  send('Page.loadEventFired', {});
  for (const [requestId, timestamp] of [['doc', 1.1], ['app', 1.2]]) {
    send('Network.loadingFinished', { requestId, timestamp });
  }
  assert.equal(await Promise.race([settled, waitingAfter(20)]), 'waiting', 'the first status request is still pending');
  send('Network.loadingFinished', { requestId: 'painted', timestamp: 1.5 });
  const result = await settled;
  assert.equal(result.state, 'settled');
  const oldStatus = result.trace.requests.find((entry) => entry.requestId === 'old');
  assert.equal(oldStatus.loaderId, 'old-loader');
  assert.equal(oldStatus.finished, false);
  // The trace keeps every Network event of the navigation, in arrival order, for a gate dump.
  assert.deepEqual(result.trace.events.map((event) => `${event.method} ${event.request_id}`), [
    'Network.requestWillBeSent doc', 'Network.requestWillBeSent app', 'Network.requestWillBeSent old',
    'Network.requestWillBeSent painted', 'Network.requestWillBeSent later',
    'Network.loadingFinished doc', 'Network.loadingFinished app', 'Network.loadingFinished painted',
  ]);
});

// The navigation watch keys each pending request by its DevTools requestId, so a request that finishes clears only its
// own entry. The fixture is one recorded cold chat load (fixtures/browser-load/): the Document and two requests for the
// same voice-input.js path, the second served from disk cache, and no end event for the first.
const BROWSER_LOAD_FIXTURES = fileURLToPath(new URL('./fixtures/browser-load/', import.meta.url));
const flushMicrotasks = () => new Promise((resolve) => setImmediate(resolve));

// Starts a navigation's wait as openTab does. Returns the tab's send function and the wait's outcome: its state becomes
// 'settled', with the trace it resolved to, once the wait resolves.
function watchNavigation(documentHref, expectedHrefs) {
  const watch = new NavigationWatch('tab');
  watch.begin(documentHref, expectedHrefs);
  const outcome = { state: 'waiting', trace: null };
  watch.settled().then((trace) => {
    outcome.state = 'settled';
    outcome.trace = trace;
  });
  const send = (method, params) => watch.onMessage({ sessionId: 'tab', method, params });
  return { send, outcome };
}

// The DevTools params of one fixture event, as the tab sends them. The fixture holds no headers, so none is sent.
function paramsOf(event, origin) {
  if (event.method === 'Network.requestWillBeSent') {
    return {
      requestId: event.request_id,
      loaderId: event.loader_id,
      type: event.request_id === event.loader_id ? 'Document' : undefined,
      timestamp: event.timestamp,
      request: { url: new URL(event.url, origin).href, method: event.request_method },
    };
  }
  if (event.method === 'Network.responseReceived') {
    return {
      requestId: event.request_id,
      loaderId: event.loader_id,
      timestamp: event.timestamp,
      response: { fromDiskCache: event.from_disk_cache, fromServiceWorker: event.from_service_worker },
    };
  }
  return { requestId: event.request_id, timestamp: event.timestamp };
}

// A navigation that loads one URL twice: its Document, two requests for the same voice-input.js path, then its load.
function sameUrlNavigation(session) {
  const documentHref = `${ORIGIN}/chat?session=${session}`;
  const voice = `${ORIGIN}/static/features/voice/voice-input.js?v=1`;
  const { send, outcome } = watchNavigation(documentHref, [voice]);
  send('Network.requestWillBeSent', {
    requestId: 'doc', loaderId: 'doc', type: 'Document', timestamp: 1, request: { url: documentHref, method: 'GET' },
  });
  send('Network.requestWillBeSent', {
    requestId: 'first', loaderId: 'doc', timestamp: 1.1, request: { url: voice, method: 'GET' },
  });
  send('Network.requestWillBeSent', {
    requestId: 'second', loaderId: 'doc', timestamp: 1.2, request: { url: voice, method: 'GET' },
  });
  send('Page.loadEventFired', {});
  return { send, outcome };
}

test('a same-URL request from disk cache does not clear the open request it shares a URL with', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const fixture = JSON.parse(fs.readFileSync(`${BROWSER_LOAD_FIXTURES}1205Z-cold-1-nav0.json`, 'utf8'));
  const { origin } = fixture;
  const events = fixture.devtools_events;
  const { send, outcome } = watchNavigation(
    new URL(fixture.documentPath, origin).href,
    fixture.expected_paths.map((expected) => new URL(expected, origin).href),
  );
  // The record ends with the cached request finishing, so the load event fires after both requests start, before it.
  const last = events.at(-1);
  assert.equal(last.method, 'Network.loadingFinished', 'the record ends with the cached request finishing');
  for (const event of events.slice(0, -1)) send(event.method, paramsOf(event, origin));
  send('Page.loadEventFired', {});
  send(last.method, paramsOf(last, origin));
  await flushMicrotasks();
  assert.equal(outcome.state, 'waiting', 'the navigation settled while 99909.44 had no end event');

  // The record holds no end event for 99909.44, so the test adds the one that follows the record's last event.
  send('Network.loadingFinished', { requestId: '99909.44', timestamp: last.timestamp + 0.001 });
  await flushMicrotasks();
  assert.equal(outcome.state, 'settled', 'the navigation settles once 99909.44 finishes');
  const byId = new Map(outcome.trace.requests.map((request) => [request.requestId, request]));
  assert.equal(byId.get('99909.44').finished, true);
  assert.equal(byId.get('99909.46').finished, true);
  assert.equal(byId.get('99909.44').fromDiskCache, false, 'the first request went to the network');
  assert.equal(byId.get('99909.46').fromDiskCache, true, 'the second request was served from disk cache');
});

test('a navigation settles once both requests for the same URL have finished', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { send, outcome } = sameUrlNavigation('s2');
  send('Network.loadingFinished', { requestId: 'second', timestamp: 1.3 });
  send('Network.loadingFinished', { requestId: 'first', timestamp: 1.4 });
  await flushMicrotasks();
  assert.equal(outcome.state, 'settled', 'the navigation settles once both same-URL requests have finished');
});

test('a failed request clears only its own pending entry', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { send, outcome } = sameUrlNavigation('s3');
  send('Network.loadingFailed', { requestId: 'second', timestamp: 1.3 });
  await flushMicrotasks();
  assert.equal(outcome.state, 'waiting', 'the navigation settled while the first same-URL request was still open');
  send('Network.loadingFinished', { requestId: 'first', timestamp: 1.4 });
  await flushMicrotasks();
  assert.equal(outcome.state, 'settled', 'the navigation settles once the first request finishes');
  assert.equal(outcome.trace.requests.find((request) => request.requestId === 'second').failed, true);
});

// A fake browser whose one tab loads its page: on Page.navigate the tab emits the Document request and the load event
// after the navigation's send has returned, as the DevTools events arrive. The tab's evaluate answers the observer's
// promise and the page timings, and `sent` and `evaluated` keep the CDP methods and the expressions in order.
function fakeBrowser() {
  let deliver = null;
  const tab = { sessionId: 'tab', sent: [], evaluated: [] };
  const emit = (method, params) => deliver({ sessionId: 'tab', method, params });
  tab.send = async (method, params) => {
    tab.sent.push(method);
    if (method === 'Page.navigate') {
      setImmediate(() => {
        emit('Network.requestWillBeSent', {
          requestId: 'doc',
          loaderId: 'doc',
          type: 'Document',
          timestamp: 1,
          request: { url: params.url, method: 'GET' },
        });
        emit('Page.loadEventFired', {});
      });
    }
    return {};
  };
  tab.evaluate = async (expression) => {
    tab.evaluated.push(expression);
    if (expression === 'globalThis.__codeBlockTransient') return { timed_out: false, blocks: [], error: null };
    return { first_paint_ms: 40, dcl_ms: 300 };
  };
  const browser = { newPage: async () => tab, onMessage: (handler) => { deliver = handler; } };
  return { browser, tab };
}

const addScriptCount = (tab) => tab.sent.filter((method) => method === 'Page.addScriptToEvaluateOnNewDocument').length;

test('with the code-block switch off, a navigation gives its settled trace and reads no record', async () => {
  const { browser, tab } = fakeBrowser();
  const { navigate } = await openTab(browser, { accessKey: 'key', origin: ORIGIN, enableCodeBlockTransient: false });
  const trace = await navigate(`${ORIGIN}/home`, []);
  assert.equal(Object.hasOwn(trace, 'code_block_transient'), false);
  assert.deepEqual(tab.evaluated, []);
  assert.equal(addScriptCount(tab), 2, 'the access-key script and the shell report are added');
});

test('with the code-block switch on, the record is read after the settle: the observer, then the timings', async () => {
  const { browser, tab } = fakeBrowser();
  const { navigate } = await openTab(browser, { accessKey: 'key', origin: ORIGIN, enableCodeBlockTransient: true });
  const trace = await navigate(`${ORIGIN}/home`, []);
  assert.deepEqual(tab.evaluated, ['globalThis.__codeBlockTransient', PAGE_TIMINGS_SOURCE]);
  assert.equal(addScriptCount(tab), 3, 'the access-key script, the shell report and the observer');
  assert.deepEqual(trace.code_block_transient, {
    timed_out: false,
    block_count: 0,
    blocks: [],
    first_paint_ms: 40,
    dcl_ms: 300,
    first_paint_to_highlight_ms: null,
  });
});

test('the row header carries the kit revision from IMPROVE_KIT_REVISION and no other provenance field', () => {
  const header = resultsHeader('synthetic', { IMPROVE_KIT_REVISION: KIT_REVISION });
  assert.equal(header.label, 'synthetic');
  assert.equal(header.kit_revision, KIT_REVISION);
  assert.deepEqual(Object.keys(header).sort(), ['kit_revision', 'label', 'link', 'load_model']);
});

test('a kit revision that is missing or empty is refused, and the error names IMPROVE_KIT_REVISION', () => {
  assert.throws(() => kitRevisionOf({}), /IMPROVE_KIT_REVISION must be set/);
  assert.throws(() => kitRevisionOf({ IMPROVE_KIT_REVISION: '' }), /IMPROVE_KIT_REVISION must be set/);
});

test('a kit revision that is not 40 lowercase hex characters is refused, and the error names it', () => {
  const malformed = [
    'NOT-HEX',
    KIT_REVISION.toUpperCase(),
    KIT_REVISION.slice(1),
    `${KIT_REVISION}0`,
    `${KIT_REVISION}\n`,
  ];
  for (const value of malformed) {
    assert.throws(() => kitRevisionOf({ IMPROVE_KIT_REVISION: value }), /must be 40 lowercase hex/);
  }
});

test('main refuses a run with a missing, empty or malformed kit revision, and writes no row', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'page-load-test-'));
  const before = process.env.IMPROVE_KIT_REVISION;
  try {
    for (const value of [undefined, '', 'NOT-HEX']) {
      if (value === undefined) delete process.env.IMPROVE_KIT_REVISION;
      else process.env.IMPROVE_KIT_REVISION = value;
      await assert.rejects(main(['synthetic', dir]), /IMPROVE_KIT_REVISION/);
      assert.deepEqual(fs.readdirSync(dir), []);
    }
  } finally {
    if (before === undefined) delete process.env.IMPROVE_KIT_REVISION;
    else process.env.IMPROVE_KIT_REVISION = before;
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('the two switches are read in either order, before the label and the out dir', () => {
  const expected = {
    enableCodeBlockTransient: true, preloadPair: false, onlyRow: 'chat-warm', label: 'after', outDir: '/srv/out',
  };
  assert.deepEqual(parseArgs(['--code-block-transient', '--only-row', 'chat-warm', 'after', '/srv/out']), expected);
  assert.deepEqual(parseArgs(['--only-row', 'chat-warm', '--code-block-transient', 'after', '/srv/out']), expected);
});

test('without the switches the label and the out dir are read as before, with the switch off and every row', () => {
  assert.deepEqual(parseArgs(['after', '/srv/out']), {
    enableCodeBlockTransient: false, preloadPair: false, onlyRow: null, label: 'after', outDir: '/srv/out',
  });
});

test('the preload-pair switch is read beside the other switches, and it is off without the switch', () => {
  assert.deepEqual(parseArgs(['--preload-pair', '--only-row', 'chat-repeat', 'after', '/srv/out']), {
    enableCodeBlockTransient: false, preloadPair: true, onlyRow: 'chat-repeat', label: 'after', outDir: '/srv/out',
  });
  assert.ok(parseArgs(['--preload-pair', '--preload-pair', 'after', '/srv/out']).usage);
});

test('an unknown leading flag, a repeated switch or a trailing argument is refused, and no row runs', async (t) => {
  t.mock.method(console, 'error', () => {});
  for (const argv of [
    ['--bogus', 'after', '/srv/out'],
    ['--code-block-transient', '--code-block-transient', 'after', '/srv/out'],
    ['--only-row', 'chat-warm', '--only-row', 'home-cold', 'after', '/srv/out'],
    ['--only-row'],
    ['after', '/srv/out', '--only-row', 'chat-warm'],
  ]) {
    assert.ok(parseArgs(argv).usage, JSON.stringify(argv));
    assert.equal(await main(argv), 2, JSON.stringify(argv));
  }
});

// The measure fixture: one procfs sample of a serve process (status, stat and statm, 4096-byte pages) and the values
// that a run of the reference measure, which lives outside the repository, reported on that sample. The values hold the
// fields the sample and the fixture server fix; latencies and the sampler's count depend on the clock and are left out.
const MEASURE_FIXTURE = fileURLToPath(new URL('./fixtures/measure-server/', import.meta.url));
const MEASURE_AUTH = 'Bearer parity-test';

// Answers 200 to each GET that carries the auth header, with a body of 100 bytes plus the path's length, and gzip
// Content-Encoding on the /api/ routes. Any other GET answers 401.
function fixtureServer() {
  return new Promise((resolve) => {
    const server = http.createServer((req, res) => {
      if (req.headers.authorization !== MEASURE_AUTH) {
        res.writeHead(401).end();
        return;
      }
      const body = Buffer.alloc(100 + req.url.length, 'x');
      const headers = { 'content-length': body.length };
      if (req.url.startsWith('/api/')) headers['content-encoding'] = 'gzip';
      res.writeHead(200, headers).end(body);
    });
    server.listen(0, '127.0.0.1', () => resolve(server));
  });
}

// The output without the fields that the clock decides: each route's latencies and the workload's sample count.
function withoutClockFields(output) {
  const copy = structuredClone(output);
  for (const route of Object.values(copy.routes)) {
    delete route.median_ms;
    delete route.p90_ms;
  }
  delete copy.workload.sampler_samples;
  return copy;
}

test('measure-server.mjs reports each fixed field of one procfs sample as the reference measure does', async () => {
  const server = await fixtureServer();
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'measure-server-test-'));
  const names = ['CHARLIEBOT_SERVE_PID', 'CHARLIEBOT_SERVE_URL', 'CHARLIEBOT_SERVE_AUTH_HEADER'];
  const before = Object.fromEntries(names.map((name) => [name, process.env[name]]));
  try {
    Object.assign(process.env, {
      // /proc/<PID>/ resolves a relative PID, so this PID reaches the sample directory through /proc/../..
      CHARLIEBOT_SERVE_PID: `../..${path.join(MEASURE_FIXTURE, 'sample')}`,
      CHARLIEBOT_SERVE_URL: `http://127.0.0.1:${server.address().port}`,
      CHARLIEBOT_SERVE_AUTH_HEADER: `Authorization: ${MEASURE_AUTH}`,
    });
    await measureMain(['parity', dir]);
    const output = JSON.parse(fs.readFileSync(path.join(dir, 'measure-server-parity.json'), 'utf8'));
    const expected = JSON.parse(fs.readFileSync(path.join(MEASURE_FIXTURE, 'expected.json'), 'utf8'));
    assert.deepEqual(withoutClockFields(output), expected);
    for (const route of Object.values(output.routes)) {
      assert.ok(route.p90_ms >= route.median_ms, `p90 is below the median on ${route.path}`);
    }
    assert.ok(Number.isInteger(output.workload.sampler_samples) && output.workload.sampler_samples > 0);
  } finally {
    for (const [name, value] of Object.entries(before)) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
    server.closeAllConnections();
    server.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// A tab whose page carries the shell or not. Its warm report appears on the `reportAfterPolls`-th poll of the window
// report, and each navigation is logged in `events`, so a test reads whether the measured load started after it.
function shellTab({ carriesShell = true, reportAfterPolls = 2 }) {
  const events = [];
  let polls = 0;
  const tab = {
    evaluate: async (expression) => {
      if (expression.includes('outerHTML')) return carriesShell;
      if (expression === 'window.__warmReport ?? null') {
        polls += 1;
        if (polls < reportAfterPolls) return null;
        if (polls === reportAfterPolls) events.push('report stored');
        return { stored: true };
      }
      if (expression === 'window.__filesStored ?? null') return { stored: true, revalidated: false };
      throw new Error(`the fake tab has no answer to ${expression}`);
    },
  };
  const navigate = async (url) => {
    events.push(`navigate ${url}`);
    return { url };
  };
  return { tab, navigate, events };
}

test('a repeat row measures only after the shell is stored, and records the wait', async () => {
  const { tab, navigate, events } = shellTab({ reportAfterPolls: 2 });
  const where = 'row chat repeat 0';
  const [unmeasured, measured] = await repeatVisit({ navigate, tab, url: 'u', expected: [], where });
  assert.deepEqual(events, ['navigate u', 'report stored', 'navigate u']);
  assert.equal(unmeasured.url, 'u');
  assert.equal(typeof measured.shell_wait_ms, 'number');
});

test('a shell that is not stored by the bound refuses the repetition before its measured load', async () => {
  const { tab, navigate, events } = shellTab({ reportAfterPolls: Infinity });
  await assert.rejects(
    repeatVisit({ navigate, tab, url: 'u', expected: [], where: 'row chat repeat 0', timeoutMs: 50 }),
    /the page shell of row chat repeat 0 is not stored/,
  );
  assert.deepEqual(events, ['navigate u'], 'the measured load never starts');
});

test('a page that carries no shell has no wait, and its repeat row records null', async () => {
  const { tab, navigate, events } = shellTab({ carriesShell: false });
  const [, measured] = await repeatVisit({ navigate, tab, url: 'u', expected: [], where: 'row events repeat 0' });
  assert.deepEqual(events, ['navigate u', 'navigate u']);
  assert.equal(measured.shell_wait_ms, null);
});

test('a chat load with block_count 0 under the code-block switch is an error', () => {
  const load = (blockCount) => ({ code_block_transient: { block_count: blockCount } });
  assert.throws(() => assertChatBlocksShown(load(0), 'row chat'), /block_count 0/);
  assertChatBlocksShown(load(3), 'row chat');
});

// The error that readPageSamples raises for a match refusal: the gate error, wrapped with the NetLog's file name.
function matchRefusalOf(text) {
  const gate = Object.assign(new Error(text), { gate: { kind: 'match', href: ORIGIN, toleranceMs: 3 } });
  return new Error(`synthetic-netlog.json: ${text}`, { cause: gate });
}

// One leg as readLeg leaves it: the accepted runs, each with its visit's fields, and the details of the reps read so
// far, each with its document's bytes. `visits` is [shellStored, primeToRepeatMs] per run.
function legReadOf(leg, visits, bytes) {
  return {
    leg,
    runs: visits.map(([shellStored, primeToRepeatMs]) => ({ visit: { shellStored, primeToRepeatMs } })),
    details: bytes.map((value) => ({ document: { status: 200, bytes: value } })),
  };
}

test('a match refusal keeps each finished rep on disk, and names the refused leg, rep and text', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'page-load-test-'));
  try {
    const refusal = matchRefusalOf('DevTools 1000.000 with netlog 1 +4.000 ms; no close candidate');
    const legsRead = [];
    await assert.rejects(keepingFinishedReps({ outDir: dir, label: 'synthetic', page: 'chat', legsRead }, async () => {
      // The on leg reads its three reps. The off leg reads two, and its third rep is the refused one.
      legsRead.push(legReadOf('on', [[true, 100], [true, 101], [false, 102]], [5000, 5001, 5002]));
      legsRead.push(legReadOf('off', [[true, 200], [true, 201], [true, 202]], [5003, 5004]));
      throw refusal;
    }), refusal);
    const record = JSON.parse(fs.readFileSync(path.join(dir, 'preload-refused-synthetic-chat.json'), 'utf8'));
    assert.deepEqual(Object.keys(record).sort(), ['label', 'page', 'refusal', 'refused', 'reps']);
    assert.equal(record.refused, true);
    assert.deepEqual(record.refusal, { leg: 'off', rep: 2, message: refusal.message });
    assert.deepEqual(record.reps, [
      { leg: 'on', rep: 0, shell_stored: true, prime_to_repeat_ms: 100, document_bytes: 5000 },
      { leg: 'on', rep: 1, shell_stored: true, prime_to_repeat_ms: 101, document_bytes: 5001 },
      { leg: 'on', rep: 2, shell_stored: false, prime_to_repeat_ms: 102, document_bytes: 5002 },
      { leg: 'off', rep: 0, shell_stored: true, prime_to_repeat_ms: 200, document_bytes: 5003 },
      { leg: 'off', rep: 1, shell_stored: true, prime_to_repeat_ms: 201, document_bytes: 5004 },
    ]);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a refusal other than a match writes no refusal record, and is rethrown as raised', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'page-load-test-'));
  try {
    const clock = Object.assign(new Error('the clock check refused'), { gate: { kind: 'clock' } });
    const measure = async () => { throw clock; };
    await assert.rejects(
      keepingFinishedReps({ outDir: dir, label: 'synthetic', page: 'chat', legsRead: [] }, measure),
      (error) => error === clock,
    );
    assert.deepEqual(fs.readdirSync(dir), []);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a refusal record that cannot be written is logged, and the match refusal is rethrown unchanged', async (t) => {
  const logged = [];
  t.mock.method(console, 'error', (line) => logged.push(line));
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'page-load-test-'));
  const missing = path.join(dir, 'no-such-out-dir');
  const refusal = matchRefusalOf('DevTools 1000.000 with netlog 1 +4.000 ms; no close candidate');
  try {
    await assert.rejects(
      keepingFinishedReps({
        outDir: missing, label: 'synthetic', page: 'chat', legsRead: [legReadOf('on', [[true, 100]], [5000])],
      }, async () => { throw refusal; }),
      (error) => error === refusal,
    );
    assert.equal(logged.length, 1);
    assert.match(
      logged[0],
      /^pageloads\.mjs: the refusal record preload-refused-synthetic-chat\.json was not written: /,
    );
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// A run with no refusal writes its pageloads file as before: the header and the pages, and no refusal record. The
// Chrome binary is a stub that no page launches, because the run measures no page; the TLS front binds an ephemeral
// port.
test('a run without a refusal writes the same pageloads file as before, and no refusal record', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'page-load-test-'));
  const stub = path.join(dir, 'chrome-stub');
  fs.writeFileSync(stub, '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  const env = {
    IMPROVE_KIT_REVISION: KIT_REVISION,
    CHARLIEBOT_SERVE_URL: ORIGIN,
    CHARLIEBOT_SERVE_AUTH_HEADER: 'Authorization: Bearer synthetic-key',
    POOR_NETWORK_CHROME: stub,
  };
  const before = Object.fromEntries(Object.keys(env).map((key) => [key, process.env[key]]));
  Object.assign(process.env, env);
  t.mock.method(console, 'log', () => {});
  try {
    const outDir = path.join(dir, 'out');
    fs.mkdirSync(outDir);
    assert.equal(await main(['synthetic', outDir], { pages: [] }), 0);
    const written = JSON.parse(fs.readFileSync(path.join(outDir, 'pageloads-synthetic.json'), 'utf8'));
    assert.deepEqual(written, { ...resultsHeader('synthetic', { IMPROVE_KIT_REVISION: KIT_REVISION }), pages: {} });
    assert.deepEqual(fs.readdirSync(outDir).filter((name) => name.startsWith('preload-refused-')), []);
  } finally {
    for (const [key, value] of Object.entries(before)) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The CLI entry ends the process with main's code once main settles. The preloaded interval is a handle that main
// leaves open, so a process that is not ended stays alive past the 5 s limit, and the case fails with a signal. The
// usage refusal resolves main with 2; an unknown row rejects it, and the entry prints the message and exits 1.
const PAGELOADS_CLI = fileURLToPath(new URL('./pageloads.mjs', import.meta.url));
const OPEN_HANDLE = 'data:text/javascript,setInterval(() => {}, 1000);';

function runCli(args) {
  return spawnSync(process.execPath, ['--import', OPEN_HANDLE, PAGELOADS_CLI, ...args], {
    encoding: 'utf8', timeout: 5000,
  });
}

test('the CLI exits with main\'s code 2 when main resolves, though a handle stays open', () => {
  const usage = runCli([]);
  assert.equal(usage.signal, null, `the process outlived the 5 s limit: ${usage.stderr}`);
  assert.equal(usage.status, 2, usage.stderr);
});

test('the CLI prints main\'s rejection and exits 1, though a handle stays open', () => {
  const rejected = runCli(['--only-row', 'chat-bogus', 'label', os.tmpdir()]);
  assert.equal(rejected.signal, null, `the process outlived the 5 s limit: ${rejected.stderr}`);
  assert.equal(rejected.status, 1, rejected.stderr);
  assert.ok(rejected.stderr.startsWith('pageloads.mjs: --only-row chat-bogus is not a row'), rejected.stderr);
});
