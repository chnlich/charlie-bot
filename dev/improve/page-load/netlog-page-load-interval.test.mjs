// Tests of the page-load interval read from a browser netlog: the value of the recorded fixture, and synthetic netlogs
// for the overlap, window, byte, document and refusal rules, and the driver's evidence for a refusal: the gate dump and
// the matching-delta file. The netlogs use the event shapes that Chrome writes; no browser starts.
//   node --test dev/improve/page-load/netlog-page-load-interval.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import zlib from 'node:zlib';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { pageLoadFromNetlog as readPageLoad, requestsOf } from './netlog-page-load-interval.mjs';
import { isStatusHref } from './devtools-netlog-correlation.mjs';
import { writeMatchingDeltas } from './gate-evidence.mjs';
import { hostStateOf } from './host-state.mjs';
import { readPageSamples } from './pageloads.mjs';

const ORIGIN = 'https://localhost:8443';
const FIXTURE = fileURLToPath(new URL('./fixtures/netlog/cold-load.netlog.json.gz', import.meta.url));

// The constants table that the netlog carries, with the names the module looks up and small numbers for them.
const CONSTANTS = {
  logEventTypes: {
    REQUEST_ALIVE: 1,
    HTTP_TRANSACTION_READ_RESPONSE_HEADERS: 2,
    URL_REQUEST_JOB_BYTES_READ: 3,
    URL_REQUEST_JOB_FILTERED_BYTES_READ: 4,
    URL_REQUEST_START_JOB: 6,
  },
  logSourceType: { URL_REQUEST: 5 },
  logEventPhase: { PHASE_NONE: 0, PHASE_BEGIN: 1, PHASE_END: 2 },
};

// A netlog of URL requests: each has a path, its span in ms, its coded and filtered body bytes, its status, its media
// type and its request type. A status of null is an answer with no response headers. An answer is HTML unless the
// request names its type. The request type is 'main frame' for the route '/' and 'other' for the other paths, unless
// the request names one.
function netlogOf(requests) {
  const events = [];
  requests.forEach((request, index) => {
    const source = { id: index + 1, type: 5 };
    const time = (value) => String(value);
    const status = request.status === undefined ? 200 : request.status;
    const requestType = request.type ?? (request.path === '/' ? 'main frame' : 'other');
    events.push({ source, type: 1, phase: 1, time: time(request.begin), params: { url: `${ORIGIN}${request.path}` } });
    events.push({ source, type: 6, phase: 1, time: time(request.begin), params: { request_type: requestType } });
    if (status !== null) {
      const mediaType = request.mediaType ?? 'text/html; charset=utf-8';
      events.push({
        source, type: 2, phase: 0, time: time(request.begin),
        params: { headers: [`HTTP/1.1 ${status}`, `content-type: ${mediaType}`] },
      });
    }
    if (request.coded !== undefined) {
      events.push({ source, type: 3, phase: 0, time: time(request.end), params: { byte_count: request.coded } });
    }
    if (request.filtered !== undefined) {
      events.push({ source, type: 4, phase: 0, time: time(request.end), params: { byte_count: request.filtered } });
    }
    events.push({ source, type: 1, phase: 2, time: time(request.end), params: {} });
  });
  return { constants: CONSTANTS, events, polledData: {} };
}

function devtoolsNavigationsOf(netlog, {
  origin = ORIGIN, documentPath = '/', documentFromServiceWorker = false,
} = {}) {
  const requests = requestsOf(netlog).sort((a, b) => a.begin - b.begin);
  const documentHref = new URL(documentPath, origin).href;
  const navigations = requests.filter((request) => request.href === documentHref
    && request.requestType === 'main frame');
  return navigations.map((navigation, index) => {
    const next = navigations[index + 1];
    const loaderId = `loader-${index}`;
    const span = requests.filter((request) => request.begin >= navigation.begin
      && (next === undefined || request.begin < next.begin));
    const traceRequests = span.map((request, requestIndex) => ({
      requestId: `${index}-${requestIndex}`,
      loaderId,
      href: request.href,
      type: request === navigation ? 'Document' : isStatusHref(request.href) ? 'XHR' : 'Other',
      startMs: request.begin,
      endMs: request.end,
      status: request.status,
      fromServiceWorker: request === navigation && documentFromServiceWorker,
      serviceWorkerResponseSource: null,
      finished: request.end !== null,
      failed: false,
    }));
    // The kept Network events of each request, as NavigationWatch records them, with DevTools' second timestamps.
    const eventOf = (method, request, timestamp, wallTime = null) => ({
      method, request_id: request.requestId, loader_id: loaderId, url: request.href, timestamp, wall_time: wallTime,
    });
    const events = traceRequests.flatMap((request) => [
      eventOf('Network.requestWillBeSent', request, request.startMs / 1000, 1.7e9),
      eventOf('Network.responseReceived', request, request.startMs / 1000),
      eventOf('Network.dataReceived', request, request.startMs / 1000),
      ...(request.endMs === null ? [] : [eventOf('Network.loadingFinished', request, request.endMs / 1000)]),
    ]);
    return { loaderId, requests: traceRequests, events };
  });
}

function pageLoadFromNetlog(netlog, options) {
  return readPageLoad(netlog, {
    ...options,
    devtoolsNavigations: options.devtoolsNavigations
      ?? devtoolsNavigationsOf(netlog, { origin: options.origin, documentPath: options.documentPath }),
    toleranceMs: options.toleranceMs ?? 0,
  });
}

const COUNTED = ['/', '/static/app.js', '/api/status'];
// The origin the fixture's front listened on when it was recorded: the port is in every URL the netlog names.
const FIXTURE_ORIGIN = 'https://localhost:38137';

test('the recorded fixture gives the page-load interval, bytes and last path pinned when it was recorded', () => {
  const netlog = JSON.parse(zlib.gunzipSync(fs.readFileSync(FIXTURE)).toString('utf8'));
  const value = pageLoadFromNetlog(netlog, {
    origin: FIXTURE_ORIGIN,
    documentPath: '/',
    counted: ['/', '/static/a.css', '/static/app.js', '/api/sessions/status', '/api/events?tail=1'],
    background: ['/static/features/voice/voice-input.js'],
    load: 0,
  });
  assert.equal(value.interval_ms, 3485);
  assert.equal(value.bytes, 10469);
  assert.equal(value.document_ms, 1167);
  assert.equal(value.last_path, '/api/events?tail=1');
  assert.equal(value.voice_bytes, 5000);
  assert.equal(value.voice_ms, 1124);
});

test('a request that overlaps a longer one adds nothing: the interval runs to the longer request, not a sum', () => {
  // The script runs from 100 to 400 and the status request sits inside it, from 150 to 250. A sum of the spans
  // would be 100 + 300 + 100 = 500; the page-load interval ends with the script at 400.
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, coded: 300 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
    { path: '/api/status', begin: 150, end: 250, coded: 55 },
  ]);
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: COUNTED, background: [], load: 0,
  });
  assert.equal(value.interval_ms, 400);
  assert.equal(value.last_path, '/static/app.js');
});

test('a request that overlaps another and runs past its end extends the interval by the part after that end', () => {
  // The status request runs from 300 to 500, past the script's end at 400: the interval runs to 500, and the 100 ms
  // the two share are counted once. A sum of the spans would be 100 + 300 + 200 = 600.
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, coded: 300 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
    { path: '/api/status', begin: 300, end: 500, coded: 55 },
  ]);
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: COUNTED, background: [], load: 0,
  });
  assert.equal(value.interval_ms, 500);
  assert.equal(value.last_path, '/api/status');
});

test('body bytes are the coded bytes when the netlog logs them, and the filtered bytes otherwise', () => {
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 200, coded: 40, filtered: 9000 },
    { path: '/api/status', begin: 200, end: 300, coded: 55, filtered: 20000 },
  ]);
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: COUNTED, background: [], load: 0,
  });
  assert.equal(value.bytes, 359 + 40 + 55);
});

test('a navigation is the requests from its main-frame request up to the next main-frame request for the route', () => {
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
    { path: '/api/status', begin: 150, end: 250, coded: 55 },
    { path: '/', begin: 1000, end: 1100, filtered: 359 },
    { path: '/static/app.js', begin: 1100, end: 1150, filtered: 300 },
    { path: '/api/status', begin: 1120, end: 1200, coded: 55 },
  ]);
  const counting = { origin: ORIGIN, documentPath: '/', counted: COUNTED, background: [] };
  assert.equal(pageLoadFromNetlog(netlog, { ...counting, load: 0 }).interval_ms, 400);
  assert.equal(pageLoadFromNetlog(netlog, { ...counting, load: 1 }).interval_ms, 200);
  assert.throws(() => pageLoadFromNetlog(netlog, { ...counting, load: 2 }), /has 2 navigations for \//);
});

test('a load with no request for a counted path, or with an error answer, is refused by name', () => {
  const counting = { origin: ORIGIN, documentPath: '/', counted: COUNTED, background: [] };
  const missing = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
  ]);
  assert.throws(() => pageLoadFromNetlog(missing, { ...counting, load: 0 }), /has no request for \/api\/status/);
  const failed = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
    { path: '/api/status', begin: 150, end: 250, status: 500, coded: 2 },
  ]);
  assert.throws(() => pageLoadFromNetlog(failed, { ...counting, load: 0 }), /\/api\/status answers 500/);
});

test('the voice prefetch is reported as background cost and stays out of the interval', () => {
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
    { path: '/static/features/voice/voice-input.js', begin: 400, end: 900, filtered: 5000 },
  ]);
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js'],
    background: ['/static/features/voice/voice-input.js'], load: 0,
  });
  assert.equal(value.interval_ms, 400);
  assert.equal(value.voice_bytes, 5000);
  assert.equal(value.voice_ms, 500);
});

test('a service-worker headerless navigation is its own document, and the interval starts at its request', () => {
  // The service worker answers the navigation without a response, so the main-frame request has no headers and is the
  // document. The script and the status request follow it inside the navigation.
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 130, status: null },
    { path: '/static/app.js', begin: 140, end: 400, filtered: 300 },
    { path: '/api/status', begin: 150, end: 250, coded: 55 },
  ]);
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: COUNTED, background: [], load: 0,
    devtoolsNavigations: devtoolsNavigationsOf(netlog, { documentFromServiceWorker: true }),
  });
  assert.equal(value.interval_ms, 400 - 100);
  assert.equal(value.document_ms, 130 - 100);
  assert.equal(value.last_path, '/static/app.js');
});

test('a preload 204 that starts first, then the service worker\'s 200 HTML: the start is the preload', () => {
  // The preload request, a 204, starts the navigation at 100. The service worker's fetch of the route starts at 120,
  // and its 200 HTML answer is handed to the navigation: that answer is the document. The interval starts at 100.
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 117, status: 204 },
    { path: '/', begin: 120, end: 380, type: 'other', filtered: 359 },
    { path: '/static/app.js', begin: 130, end: 370, filtered: 300 },
  ]);
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js'], background: [], load: 0,
    devtoolsNavigations: devtoolsNavigationsOf(netlog, { documentFromServiceWorker: true }),
  });
  assert.equal(value.interval_ms, 380 - 100);
  assert.equal(value.document_ms, 380 - 120);
  assert.equal(value.bytes, 359 + 300);
  assert.equal(value.last_path, '/');
});

test('a network 200 HTML navigation without a service worker is its own document', () => {
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
  ]);
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js'], background: [], load: 0,
  });
  assert.equal(value.interval_ms, 400);
  assert.equal(value.document_ms, 100);
});

test('a main-frame 304 is the navigation document, has zero network bytes, and contributes its response end', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 500, status: 304, coded: 81920, filtered: 81920 },
    { path: '/static/app.js', begin: 110, end: 200, filtered: 300 },
    { path: '/api/sessions/status?ids=painted', begin: 120, end: 300, coded: 55 },
  ]);
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js', '/api/sessions/status'],
    background: [], load: 0,
  });
  assert.equal(value.interval_ms, 500 - 100);
  assert.equal(value.document_ms, 500 - 100);
  assert.equal(value.bytes, 300 + 55);
  assert.equal(value.last_path, '/');
});

test('missing or headerless NetLog paths use finished Cache Storage responses as zero network bytes', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 180, filtered: 359 },
    { path: '/static/app.js', begin: 120, end: 200, filtered: 300 },
    { path: '/api/sessions/status?ids=painted', begin: 130, end: 220, coded: 55 },
    { path: '/static/headerless-cache.js', begin: 150, end: 151, status: null },
  ]);
  const [trace] = devtoolsNavigationsOf(netlog);
  trace.requests.push({
    requestId: 'cached-script', loaderId: trace.loaderId, href: `${ORIGIN}/static/cached.js`, type: 'Script',
    startMs: 140, endMs: 350, status: 200, fromServiceWorker: false,
    serviceWorkerResponseSource: 'cache-storage', finished: true, failed: false,
  });
  const headerlessCache = trace.requests.find((request) => request.href === `${ORIGIN}/static/headerless-cache.js`);
  Object.assign(headerlessCache, {
    startMs: 158, endMs: 340, status: 200, fromServiceWorker: true,
    serviceWorkerResponseSource: 'cache-storage', finished: true,
  });
  trace.requests.push({
    requestId: 'cached-voice', loaderId: trace.loaderId,
    href: `${ORIGIN}/static/features/voice/voice-input.js`, type: 'Script',
    startMs: 160, endMs: 390, status: 200, fromServiceWorker: true,
    serviceWorkerResponseSource: null, finished: true, failed: false,
  });
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: [
      '/', '/static/app.js', '/static/cached.js', '/api/sessions/status', '/static/headerless-cache.js',
    ],
    background: ['/static/features/voice/voice-input.js'], load: 0, devtoolsNavigations: [trace],
  });
  assert.equal(value.interval_ms, 350 - 100);
  assert.equal(value.bytes, 359 + 300 + 55);
  assert.equal(value.last_path, '/static/cached.js');
  assert.equal(value.voice_bytes, 0);
  assert.equal(value.voice_ms, 390 - 160);
});

test('an unfinished old-loader status poll is excluded even when it starts after the new navigation', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 180, filtered: 359 },
    { path: '/api/sessions/status?ids=current', begin: 160, end: 300, coded: 55 },
  ]);
  const [trace] = devtoolsNavigationsOf(netlog);
  trace.requests.push({
    requestId: 'old-status', loaderId: 'old-loader', href: `${ORIGIN}/api/sessions/status?ids=old`, type: 'XHR',
    startMs: 150, endMs: null, status: null, fromServiceWorker: false,
    serviceWorkerResponseSource: null, finished: false, failed: false,
  });
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: ['/', '/api/sessions/status?ids=captured'],
    background: [], load: 0, devtoolsNavigations: [trace],
  });
  assert.equal(value.interval_ms, 300 - 100);
  assert.equal(value.bytes, 359 + 55);
  assert.equal(value.last_path, '/api/sessions/status?ids=current');
});

test('an ordinary request with current and old-loader DevTools observations stays in the current navigation', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 180, filtered: 359 },
    { path: '/static/app.js', begin: 120, end: 300, filtered: 300 },
  ]);
  const [trace] = devtoolsNavigationsOf(netlog);
  trace.requests.push({
    requestId: 'old-app', loaderId: 'old-loader', href: `${ORIGIN}/static/app.js`, type: 'Script',
    startMs: 120, endMs: 300, status: 200, fromServiceWorker: false,
    serviceWorkerResponseSource: null, finished: true, failed: false,
  });
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js'], background: [], load: 0,
    devtoolsNavigations: [trace],
  });
  assert.equal(value.interval_ms, 300 - 100);
  assert.equal(value.bytes, 359 + 300);
});

test('a late old-loader request does not shadow the current loader response for the same path', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 180, filtered: 359 },
    { path: '/api/concurrency/now', begin: 110, end: 111, status: null },
    { path: '/api/concurrency/now', begin: 130, end: 300, status: 200, mediaType: 'application/json', filtered: 71 },
  ]);
  const [trace] = devtoolsNavigationsOf(netlog);
  const oldRequest = trace.requests.find((request) => request.href === `${ORIGIN}/api/concurrency/now`
    && request.startMs === 110);
  oldRequest.loaderId = 'old-loader';
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: ['/', '/api/concurrency/now'], background: [], load: 0,
    devtoolsNavigations: [trace],
  });
  assert.equal(value.interval_ms, 300 - 100);
  assert.equal(value.bytes, 359 + 71);
});

test('a navigation preload 204 as the only candidate has no document and is refused by name', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 117, status: 204 },
    { path: '/static/app.js', begin: 130, end: 370, filtered: 300 },
  ]);
  assert.throws(
    () => pageLoadFromNetlog(netlog, {
      origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js'], background: [], load: 0,
    }),
    /navigation 0 of \/ has 0 documents, not one/,
  );
});

test('two documents in one navigation are refused by name', () => {
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/', begin: 120, end: 300, type: 'other', filtered: 359 },
  ]);
  assert.throws(
    () => pageLoadFromNetlog(netlog, {
      origin: ORIGIN, documentPath: '/', counted: ['/'], background: [], load: 0,
      devtoolsNavigations: devtoolsNavigationsOf(netlog, { documentFromServiceWorker: true }),
    }),
    /navigation 0 of \/ has 2 documents, not one/,
  );
});

test('a 200 answer that is not HTML is not a document', () => {
  const netlog = netlogOf([{ path: '/', begin: 0, end: 100, mediaType: 'application/json', filtered: 359 }]);
  assert.throws(
    () => pageLoadFromNetlog(netlog, { origin: ORIGIN, documentPath: '/', counted: ['/'], background: [], load: 0 }),
    /navigation 0 of \/ has 0 documents, not one/,
  );
});

test('the status path counts the load\'s first status request whatever its query, and a request counts once', () => {
  // The capture names the status request with one query and the page sends another. The load's first status request
  // ends at 200; the later one, which ends at 900, is not counted, and the two captured entries count one request.
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/api/sessions/status?filter=all&ids=painted', begin: 120, end: 200, coded: 55 },
    { path: '/api/sessions/status?filter=all&ids=later', begin: 300, end: 900, coded: 70 },
  ]);
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN,
    documentPath: '/',
    counted: ['/', '/api/sessions/status?filter=all&ids=captured', '/api/sessions/status?filter=all&ids=later'],
    background: [],
    load: 0,
  });
  assert.equal(value.interval_ms, 200);
  assert.equal(value.bytes, 359 + 55);
  assert.equal(value.last_path, '/api/sessions/status?filter=all&ids=painted');
});

// The host state of the side, read from fixture text. The side is pid 4321, a child of its own serve trial 4000. Serve
// trial 5000 runs beside it, so only 5000 counts as another trial.
const SIDE_PID = 4321;
const TRIAL_PS = [
  '      1     0 /sbin/init',
  '   4000     1 /bin/bash scripts/release/trial.sh --serve --tree-root /srv/tree -- dev/improve/trial-side.sh',
  '   4321  4000 node dev/improve/page-load/pageloads.mjs synthetic /srv/out',
];
const FIXTURE_LOADAVG = '1.25 0.90 0.60 2/345 6789\n';
const FIXTURE_HOST = hostStateOf({
  loadavg: FIXTURE_LOADAVG,
  psText: [...TRIAL_PS, '   5000     1 /bin/bash scripts/release/trial.sh --serve --tree-root /srv/other'].join('\n'),
  pid: SIDE_PID,
});

test('the host state reads the 1-minute load and names only a serve trial that is not an ancestor of the side', () => {
  assert.deepEqual(hostStateOf({ loadavg: FIXTURE_LOADAVG, psText: TRIAL_PS.join('\n'), pid: SIDE_PID }), {
    loadavg_1m: 1.25, other_trial_serve_running: false,
  });
  assert.deepEqual(FIXTURE_HOST, { loadavg_1m: 1.25, other_trial_serve_running: true });
});

// The driver's evidence. A cold session of `netlog` is read from a netlog file in `dir`, with its DevTools traces, as
// the driver reads it: the clock check first, then the sample. Each navigation carries the host state `host`.
// Returns the samples and the matching deltas it adds.
const EVIDENCE_LABEL = 'synthetic';
const EVIDENCE_PAGE = 'chat';
function readColdSession(dir, netlog, traces, counting, host) {
  const file = path.join(dir, `netlog-${EVIDENCE_LABEL}-${EVIDENCE_PAGE}-cold-0.json`);
  fs.writeFileSync(file, JSON.stringify(netlog));
  const deltaRows = [];
  const byKind = readPageSamples({
    page: EVIDENCE_PAGE, label: EVIDENCE_LABEL, outDir: dir, counting,
    runs: [{ kind: 'cold', file, traces: traces.map((trace) => ({ ...trace, host })), loads: [0] }], deltaRows,
  });
  return { samples: byKind.cold, deltaRows };
}

test('a 10 ms request-start mismatch writes its dump first, then refuses the load with the existing message', () => {
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
    { path: '/api/sessions/status?filter=all&ids=painted', begin: 120, end: 200, coded: 55 },
  ]);
  const traces = devtoolsNavigationsOf(netlog);
  const status = traces[0].requests.find((request) => isStatusHref(request.href));
  status.startMs += 10;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gate-dump-test-'));
  try {
    const counting = {
      origin: ORIGIN,
      documentPath: '/',
      counted: ['/', '/static/app.js', '/api/sessions/status?filter=all&ids=painted'],
      background: [],
    };
    assert.throws(
      () => readColdSession(dir, netlog, traces, counting, FIXTURE_HOST),
      /navigation 0 of \/ has no unique NetLog match for its first status request by exact URL and start time/,
    );
    const dumps = fs.readdirSync(dir).filter((name) => name.startsWith('gate-dump-'));
    assert.deepEqual(dumps, ['gate-dump-synthetic-chat-cold-0-nav0-match.json']);
    const dump = JSON.parse(fs.readFileSync(path.join(dir, dumps[0]), 'utf8'));
    // The failing navigation's DevTools Network events, each with its timestamp and its wallTime when it has one.
    assert.deepEqual(
      [...new Set(dump.devtools_network_events.map((event) => event.method))].sort(),
      ['Network.dataReceived', 'Network.loadingFinished', 'Network.requestWillBeSent', 'Network.responseReceived'],
    );
    const sent = dump.devtools_network_events.find((event) => event.method === 'Network.requestWillBeSent');
    assert.equal(typeof sent.timestamp, 'number');
    assert.equal(typeof sent.wall_time, 'number');
    // The NetLog entries of the status URL, with each event's type and ticks.
    assert.equal(dump.netlog_entries.length, 1);
    const [entry] = dump.netlog_entries;
    assert.ok(entry.events.some((event) => event.type === 'REQUEST_ALIVE' && typeof event.ticks === 'string'));
    // The clock pair of the document and the request pair of the status URL, each with its delta.
    assert.deepEqual(dump.clock_pairs, [{ navigation: 0, netlog_begin_ms: 0, devtools_start_ms: 0, delta_ms: 0 }]);
    assert.deepEqual(dump.request_pairs, [{
      netlog_source_id: entry.source_id,
      netlog_begin_ms: 120,
      devtools_request_id: '0-2',
      devtools_loader_id: 'loader-0',
      devtools_start_ms: 130,
      delta_ms: -10,
    }]);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a clean load writes the matching-delta file with every counted request and no dump', () => {
  const netlog = JSON.parse(zlib.gunzipSync(fs.readFileSync(FIXTURE)).toString('utf8'));
  const counted = ['/', '/static/a.css', '/static/app.js', '/api/sessions/status', '/api/events?tail=1'];
  const traces = devtoolsNavigationsOf(netlog, { origin: FIXTURE_ORIGIN, documentPath: '/' });
  // Each DevTools start is 0.5 ms before its NetLog begin, inside the 2 ms tolerance, so every check passes.
  for (const request of traces.flatMap((trace) => trace.requests)) request.startMs -= 0.5;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gate-dump-test-'));
  try {
    const { samples, deltaRows } = readColdSession(dir, netlog, traces, {
      origin: FIXTURE_ORIGIN, documentPath: '/', counted, background: ['/static/features/voice/voice-input.js'],
    }, FIXTURE_HOST);
    writeMatchingDeltas(dir, EVIDENCE_LABEL, deltaRows);
    assert.equal(samples.length, 1);
    assert.deepEqual(fs.readdirSync(dir).filter((name) => name.startsWith('gate-dump-')), []);
    const written = JSON.parse(fs.readFileSync(path.join(dir, 'matching-deltas-synthetic.json'), 'utf8'));
    const countedUrls = counted.map((requestPath) => new URL(requestPath, FIXTURE_ORIGIN).href);
    assert.deepEqual(written.rows.map((row) => row.url), countedUrls);
    for (const row of written.rows) {
      assert.equal(row.page, EVIDENCE_PAGE);
      assert.equal(row.class, 'cold');
      assert.equal(row.load, 0);
      assert.equal(row.match, 'matched');
      assert.equal(row.delta_ms, 0.5);
      // Each row carries the host state of its navigation: the fixture's load and its other serve trial.
      assert.equal(row.host_loadavg_1m, 1.25);
      assert.equal(row.other_trial_serve_running, true);
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
