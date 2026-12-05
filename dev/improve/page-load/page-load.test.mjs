// Tests of the page-load driver: its statistics, its fetch list and the idle voice prefetch's split from it, its kit
// revision, the capture window that feeds the fetch list, the navigation watch's settle rule, and the server-side
// measure's fields on one procfs sample. The cases use fixed arrays, synthetic captures and synthetic DevTools events,
// with no browser; the measure case starts a loopback HTTP server. The page-load interval itself is tested in
// netlog-page-load-interval.test.mjs. A test file's name ends in .test.mjs, so the bench-lock naming check reads it as
// a test.
//   node --test dev/improve/page-load/page-load.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { NavigationWatch } from './browser-load.mjs';
import { windowRequests } from './capture-requests.mjs';
import { main as measureMain } from './measure-server.mjs';
import { median } from './statistics.mjs';
import {
  countedAndBackground, fetchListFromCapture, kitRevisionOf, main, quartiles, resultsHeader, summarize,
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
