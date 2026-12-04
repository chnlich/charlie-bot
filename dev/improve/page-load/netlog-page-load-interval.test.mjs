// Tests of the page-load interval read from a browser netlog: the value of the recorded fixture, and synthetic netlogs
// for the overlap, window, byte, document and refusal rules. The netlogs use the event shapes that Chrome writes; no
// browser starts.
//   node --test dev/improve/page-load/netlog-page-load-interval.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import zlib from 'node:zlib';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { pageLoadFromNetlog as readPageLoad, requestsOf } from './netlog-page-load-interval.mjs';
import { isStatusHref } from './devtools-netlog-correlation.mjs';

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
    return { loaderId, requests: traceRequests };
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
