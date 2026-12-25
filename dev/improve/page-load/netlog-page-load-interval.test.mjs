// Tests of the page-load interval read from a browser netlog: the value of the recorded fixture, the documents of the
// warm-0 record (a trimmed fixture), and synthetic netlogs for the overlap, window, byte, document and refusal rules,
// and the driver's evidence for a refusal: the gate dump and the matching-delta file. The netlogs use the event shapes
// that Chrome writes; no browser starts.
//   node --test dev/improve/page-load/netlog-page-load-interval.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import zlib from 'node:zlib';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { paintInterval } from './newest-message.mjs';
import { NavigationWatch } from './browser-load.mjs';
import { pageLoadFromNetlog as readPageLoad, readLoadFromNetlog, requestsOf } from './netlog-page-load-interval.mjs';
import {
  clockOffsetsOf, clockPairsBeyond, DEVTOOLS_CLOCK_TOLERANCE_MS, devtoolsRequestsFor, isStatusHref, MIN_CLOCK_PAIRS,
  missReportOf, PAIRING_TOLERANCE_MS, pairingOf, startDifferenceOf,
} from './devtools-netlog-correlation.mjs';
import { writeMatchingDeltas } from './gate-evidence.mjs';
import { hostStateOf } from './host-state.mjs';
import { readPageSamples, verifyClockOffsets } from './pageloads.mjs';

const ORIGIN = 'https://localhost:8443';
const FIXTURE = fileURLToPath(new URL('./fixtures/netlog/cold-load.netlog.json.gz', import.meta.url));

// The constants table that the netlog carries, with the names the module looks up and small numbers for them. The two
// send-headers names carry the values that Chrome's own table gives them (fixtures/netlog/cold-load.netlog.json.gz).
const CONSTANTS = {
  logEventTypes: {
    REQUEST_ALIVE: 1,
    HTTP_TRANSACTION_READ_RESPONSE_HEADERS: 2,
    URL_REQUEST_JOB_BYTES_READ: 3,
    URL_REQUEST_JOB_FILTERED_BYTES_READ: 4,
    URL_REQUEST_START_JOB: 6,
    HTTP_TRANSACTION_SEND_REQUEST_HEADERS: 240,
    HTTP_TRANSACTION_HTTP2_SEND_REQUEST_HEADERS: 242,
  },
  logSourceType: { URL_REQUEST: 5 },
  logEventPhase: { PHASE_NONE: 0, PHASE_BEGIN: 1, PHASE_END: 2 },
};

// A netlog of URL requests: each has a path, its span in ms, its coded and filtered body bytes, its status, its media
// type and its request type. A status of null is an answer with no response headers. An answer is HTML unless the
// request names its type. The request type is 'main frame' for the route '/' and 'other' for the other paths, unless
// the request names one. `preload: true` marks a navigation-preload leg: its send-headers event carries the preload
// request header.
function netlogOf(requests) {
  const events = [];
  requests.forEach((request, index) => {
    const source = { id: index + 1, type: 5 };
    const time = (value) => String(value);
    const status = request.status === undefined ? 200 : request.status;
    const requestType = request.type ?? (request.path === '/' ? 'main frame' : 'other');
    events.push({ source, type: 1, phase: 1, time: time(request.begin), params: { url: `${ORIGIN}${request.path}` } });
    events.push({
      source, type: 6, phase: 1, time: time(request.begin), params: { method: 'GET', request_type: requestType },
    });
    if (request.preload === true) {
      events.push({
        source, type: 240, phase: 0, time: time(request.begin),
        params: { headers: ['Service-Worker-Navigation-Preload: true', 'Accept: */*'] },
      });
    }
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
      method: request.method,
      type: request === navigation ? 'Document' : isStatusHref(request.href) ? 'XHR' : 'Other',
      startMs: request.begin,
      endMs: request.end,
      status: request.status,
      fromServiceWorker: request === navigation && documentFromServiceWorker,
      serviceWorkerResponseSource: null,
      fromDiskCache: false,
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
    clockToleranceMs: options.clockToleranceMs ?? 0,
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

test('the newest message paints three seconds before the poll that ends the page load', () => {
  const status = '/api/sessions/status?filter=all';
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 200, coded: 300 },
    { path: '/static/app.js', begin: 200, end: 300, coded: 30 },
    { path: status, begin: 3500, end: 3600, coded: 55 },
  ]);
  const options = { origin: ORIGIN, documentPath: '/', devtoolsNavigations: devtoolsNavigationsOf(netlog) };
  const [clock] = clockOffsetsOf(requestsOf(netlog), options);
  const [trace] = options.devtoolsNavigations;
  trace.paintEpochMs = 1.7e12 + 400;
  const sample = pageLoadFromNetlog(netlog, {
    ...options, counted: ['/', '/static/app.js', status], background: [], load: 0,
  });
  assert.equal(paintInterval(trace, clock), 400);
  assert.equal(sample.interval_ms, 3500);
  assert.equal(sample.last_path, status);
  trace.paintEpochMs = null;
  assert.equal(paintInterval(trace, clock), '无');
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

// The two navigations of the route, each with its sub-requests, as the DevTools trace of the measured run records them.
const TWO_NAVIGATIONS = [
  { path: '/', begin: 0, end: 100, filtered: 359 },
  { path: '/static/app.js', begin: 100, end: 200, filtered: 300 },
  { path: '/api/status', begin: 150, end: 250, coded: 55 },
  { path: '/', begin: 1000, end: 1100, filtered: 359 },
  { path: '/static/app.js', begin: 1100, end: 1150, filtered: 300 },
  { path: '/api/status', begin: 1120, end: 1200, coded: 55 },
];

test('a navigation that the netlog types other, or drops, refuses the load by name before any sample is read', () => {
  const counting = { origin: ORIGIN, documentPath: '/', counted: COUNTED, background: [], clockToleranceMs: 0 };
  // DevTools saw both navigations, so the navigation count of each case is taken from the correct netlog.
  const devtoolsNavigations = devtoolsNavigationsOf(netlogOf(TWO_NAVIGATIONS));
  const typedOther = TWO_NAVIGATIONS.map((request, index) => (index === 3 ? { ...request, type: 'other' } : request));
  const dropped = TWO_NAVIGATIONS.slice(0, 3);
  for (const [name, requests] of [['typed other', typedOther], ['missing', dropped]]) {
    assert.throws(
      () => readLoadFromNetlog(netlogOf(requests), { ...counting, devtoolsNavigations, load: 0 }),
      /the netlog has 1 navigations for \/, but DevTools has 2/,
      name,
    );
  }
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

test('a preload leg that NetLog recorded with its 204 is the cached document, as the status-less leg is', () => {
  // The product answers a navigation preload with a body-less 204, and NetLog records it when the preload's headers
  // arrive before the leg is cancelled. The worker answered from its cache, so DevTools reports one finished Document
  // and no other request for the URL. Either record resolves to that cached answer, with the same interval.
  const read = (status) => {
    const netlog = netlogOf([
      { path: '/', begin: 100, end: 117, status, preload: true },
      { path: '/static/app.js', begin: 130, end: 370, filtered: 300 },
    ]);
    return readLoadFromNetlog(netlog, {
      origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js'], background: [], load: 0,
      devtoolsNavigations: devtoolsNavigationsOf(netlog, { documentFromServiceWorker: true }),
      clockToleranceMs: 0,
    });
  };
  const statusless = read(null);
  const recorded = read(204);
  assert.deepEqual(recorded.sample, statusless.sample);
  assert.equal(recorded.sample.interval_ms, 370 - 100);
  assert.equal(recorded.sample.document_ms, 117 - 100);
  assert.equal(recorded.sample.bytes, 300);
  assert.equal(recorded.matches[0].match, 'devtools-cache');
});

test('a preload leg that answers 200 HTML is the document from its own response, not the cached answer', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 117, preload: true, filtered: 359 },
    { path: '/static/app.js', begin: 130, end: 370, filtered: 300 },
  ]);
  const { sample, matches } = readLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js'], background: [], load: 0,
    devtoolsNavigations: devtoolsNavigationsOf(netlog, { documentFromServiceWorker: true }),
    clockToleranceMs: 0,
  });
  assert.notEqual(matches[0].match, 'devtools-cache');
  assert.equal(sample.document_ms, 117 - 100);
  assert.equal(sample.bytes, 359 + 300);
});

test('a preload leg with any answer other than HTML or a body-less 204 stays refused, cached or not', () => {
  // Only the body-less answers widen the cached-answer clause: a preload leg that answers 200 with a non-HTML body, or
  // 404, is refused although the worker answered the document from its cache.
  for (const answer of [{ status: 200, mediaType: 'application/json' }, { status: 404 }]) {
    const netlog = netlogOf([
      { path: '/', begin: 100, end: 117, preload: true, ...answer },
      { path: '/static/app.js', begin: 130, end: 370, filtered: 300 },
    ]);
    assert.throws(
      () => readLoadFromNetlog(netlog, {
        origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js'], background: [], load: 0,
        devtoolsNavigations: devtoolsNavigationsOf(netlog, { documentFromServiceWorker: true }),
        clockToleranceMs: 0,
      }),
      /navigation 0 of \/ has 0 documents, not one/,
    );
  }
});

// A navigation with no document names the first cached-answer condition that it fails: its answer is body-less, its
// request is a navigation-preload leg, and the DevTools document is a service-worker answer.
test('a navigation with no document names the cached-answer condition that it fails', () => {
  const cases = [
    {
      answer: { status: 200, mediaType: 'application/json', preload: true }, documentFromServiceWorker: true,
      cause: 'its NetLog answer\'s status is 200, not null or 204',
    },
    {
      answer: { status: null }, documentFromServiceWorker: false,
      cause: 'its NetLog request is not a navigation-preload leg',
    },
    {
      answer: { status: 204, preload: true }, documentFromServiceWorker: false,
      cause: 'the DevTools document is not a service-worker answer',
    },
  ];
  for (const { answer, documentFromServiceWorker, cause } of cases) {
    const netlog = netlogOf([
      { path: '/', begin: 100, end: 117, ...answer },
      { path: '/static/app.js', begin: 130, end: 370, filtered: 300 },
    ]);
    assert.throws(
      () => readLoadFromNetlog(netlog, {
        origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js'], background: [], load: 0,
        devtoolsNavigations: devtoolsNavigationsOf(netlog, { documentFromServiceWorker }),
        clockToleranceMs: 0,
      }),
      { message: `navigation 0 of / has 0 documents, not one: the cached answer fails because ${cause}` },
    );
  }
});

// The warm-0 documents of a base chat page (fixtures/navigations/warm-0-documents.json). A warm load's navigation
// request is its navigation-preload leg: the worker answered from its cache, so the request has no status, and the page
// read the cached response that DevTools reports. The fixture keeps only what the document decision reads.
const WARM_DOCUMENTS = fileURLToPath(new URL('./fixtures/navigations/warm-0-documents.json', import.meta.url));

function warmDocumentsOf() {
  const fixture = JSON.parse(fs.readFileSync(WARM_DOCUMENTS, 'utf8'));
  const documentHref = new URL(fixture.documentPath, fixture.origin).href;
  const devtoolsNavigations = fixture.devtoolsNavigations.map(({ loaderId, requests }) => ({
    loaderId,
    requests: requests.map((request) => ({
      requestId: request.request_id, loaderId: request.loader_id, href: request.url, method: request.method,
      type: request.request_id === loaderId && request.url === documentHref ? 'Document' : 'Other',
      startMs: request.start_ms, endMs: request.end_ms, fromServiceWorker: request.from_service_worker,
      serviceWorkerResponseSource: null, fromDiskCache: request.from_disk_cache, fromPrefetchCache: false,
      servedFromCache: false, finished: request.end_event === 'Network.loadingFinished',
      failed: request.end_event === 'Network.loadingFailed',
    })),
  }));
  return {
    origin: fixture.origin,
    documentPath: fixture.documentPath,
    netlog: { constants: fixture.constants, events: fixture.events, polledData: {} },
    devtoolsNavigations,
  };
}

test('warm-0 loads 2 to 14 read the cached response that the page used, not the navigation-preload leg', () => {
  const { netlog, origin, documentPath, devtoolsNavigations } = warmDocumentsOf();
  for (let load = 2; load <= 14; load += 1) {
    const { sample, matches: [match] } = readLoadFromNetlog(netlog, {
      origin, documentPath, counted: [documentPath], background: [], load, devtoolsNavigations,
      clockToleranceMs: DEVTOOLS_CLOCK_TOLERANCE_MS,
    });
    const cached = devtoolsNavigations[load].requests.find((request) => request.type === 'Document');
    assert.equal(match.match, 'devtools-cache', `load ${load} reads a DevTools cached answer`);
    assert.equal(match.devtools_start_ms, cached.startMs, `load ${load} reads the response DevTools reports`);
    const span = roundedMs(cached.endMs - cached.startMs);
    assert.equal(roundedMs(sample.document_ms), span, `load ${load}'s document span`);
    assert.equal(sample.bytes, 0, `load ${load} has no network bytes`);
  }
});

test('warm-0 load 1 reads the worker\'s 200 HTML fetch as its document, not the preload leg that answers 204', () => {
  const { netlog, origin, documentPath, devtoolsNavigations } = warmDocumentsOf();
  const { sample, matches: [match] } = readLoadFromNetlog(netlog, {
    origin, documentPath, counted: [documentPath], background: [], load: 1, devtoolsNavigations,
    clockToleranceMs: DEVTOOLS_CLOCK_TOLERANCE_MS,
  });
  assert.equal(match.match, 'matched');
  assert.equal(match.netlog_begin_ms, 5759815828);
  assert.equal(sample.document_ms, 7267);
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

// A counted script that Chrome answered from its in-memory cache: DevTools reports it served from cache, and NetLog has
// no entry for it in the navigation. The field values are those of the baseline refusal. That refusal's message names
// no end, so the end here is a value the test sets.
const BADGE_PATH = '/static/js/concurrency-badge.js?v=-7ef31254842d';
const BADGE_START_MS = 5613333944.288;
const BADGE_END_MS = 5613333958.5;
const MEMORY_CACHE_COUNTED = ['/', '/static/app.js', BADGE_PATH];
const FAILING_FLAGS = 'failing flags: ';

function memoryCacheRequestOf(loaderId, overrides = {}) {
  return {
    requestId: '171749.24', loaderId, href: `${ORIGIN}${BADGE_PATH}`, method: 'GET', type: 'Script',
    startMs: BADGE_START_MS, endMs: BADGE_END_MS, status: 200, fromServiceWorker: false,
    serviceWorkerResponseSource: null, fromDiskCache: false, fromPrefetchCache: false, servedFromCache: true,
    finished: true, failed: false, ...overrides,
  };
}

function memoryCacheNetlog() {
  return netlogOf([
    { path: '/', begin: 5613333900, end: 5613333920, filtered: 359 },
    { path: '/static/app.js', begin: 5613333901, end: 5613333930, filtered: 300 },
  ]);
}

test('a counted memory-cache hit with no NetLog entry counts with zero network bytes, DevTools begin and end', () => {
  const netlog = memoryCacheNetlog();
  const [trace] = devtoolsNavigationsOf(netlog);
  trace.requests.push(memoryCacheRequestOf(trace.loaderId));
  const { sample, matches } = readLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: MEMORY_CACHE_COUNTED, background: [], load: 0,
    devtoolsNavigations: [trace], clockToleranceMs: 0,
  });
  const badge = matches.find((match) => match.url === `${ORIGIN}${BADGE_PATH}`);
  assert.equal(badge.match, 'devtools-cache');
  assert.equal(badge.devtools_start_ms, BADGE_START_MS);
  assert.equal(sample.interval_ms, BADGE_END_MS - 5613333900);
  assert.equal(sample.bytes, 359 + 300);
  assert.equal(sample.last_path, BADGE_PATH);
});

// DevTools reads its clock 0.25 ms ahead of NetLog, so every DevTools time of the navigation carries that shift. The
// memory-cache hit's end must come back on the NetLog clock, or the interval would run 0.25 ms long.
test('a memory-cache hit takes its end on the NetLog clock, under the navigation\'s clock offset', () => {
  const netlog = memoryCacheNetlog();
  const [trace] = devtoolsNavigationsOf(netlog);
  for (const request of trace.requests) {
    request.startMs += 0.25;
    if (request.endMs !== null) request.endMs += 0.25;
  }
  trace.requests.push(memoryCacheRequestOf(trace.loaderId, {
    startMs: BADGE_START_MS + 0.25, endMs: BADGE_END_MS + 0.25,
  }));
  const value = readPageLoad(netlog, {
    origin: ORIGIN, documentPath: '/', counted: MEMORY_CACHE_COUNTED, background: [], load: 0,
    devtoolsNavigations: [trace], clockToleranceMs: DEVTOOLS_CLOCK_TOLERANCE_MS,
  });
  assert.equal(value.interval_ms, BADGE_END_MS - 5613333900);
});

// Each flag that fails keeps a netlog-absent request out, and the refusal names exactly the flags that failed.
test('a counted request with no NetLog entry refuses as a match gate that names each failing cache flag', () => {
  const cases = [
    ['a disk-cache hit', { fromDiskCache: true }, ['fromDiskCache=true']],
    ['an answer not served from cache', { servedFromCache: false }, ['servedFromCache=false']],
    ['a failed response', { finished: false, failed: true }, ['finished=false', 'failed=true']],
    ['a response with no end', { finished: false, endMs: null }, ['finished=false', 'endMs=null']],
  ];
  for (const [name, overrides, failing] of cases) {
    const netlog = memoryCacheNetlog();
    const [trace] = devtoolsNavigationsOf(netlog);
    trace.requests.push(memoryCacheRequestOf(trace.loaderId, overrides));
    assert.throws(() => readPageLoad(netlog, {
      origin: ORIGIN, documentPath: '/', counted: MEMORY_CACHE_COUNTED, background: [], load: 0,
      devtoolsNavigations: [trace], clockToleranceMs: 0,
    }), (error) => {
      const named = error.message.slice(error.message.indexOf(FAILING_FLAGS) + FAILING_FLAGS.length).split(', ');
      return error.gate?.kind === 'match' && error.gate.href === `${ORIGIN}${BADGE_PATH}`
        && error.message.includes('is absent from the netlog') && named.join(', ') === failing.join(', ');
    }, name);
  }
});

test('a memory-cache hit that answers other than 200 or 304 refuses by its status', () => {
  const netlog = memoryCacheNetlog();
  const [trace] = devtoolsNavigationsOf(netlog);
  trace.requests.push(memoryCacheRequestOf(trace.loaderId, { status: 404 }));
  assert.throws(() => readPageLoad(netlog, {
    origin: ORIGIN, documentPath: '/', counted: MEMORY_CACHE_COUNTED, background: [], load: 0,
    devtoolsNavigations: [trace], clockToleranceMs: 0,
  }), /answers 404, not 200 or 304/);
});

// A counted request with a headerless NetLog answer and no Service Worker or Cache Storage response in DevTools refuses
// the load as a match gate, and the gate names the request's URL, so the driver's dump records it.
test('a counted request with no NetLog answer and no cache response refuses as a match gate naming its URL', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 180, filtered: 359 },
    { path: '/static/headerless.js', begin: 120, end: 151, status: null },
  ]);
  const [trace] = devtoolsNavigationsOf(netlog);
  const href = `${ORIGIN}/static/headerless.js`;
  assert.throws(() => pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: ['/', '/static/headerless.js'], background: [], load: 0,
    devtoolsNavigations: [trace],
  }), (error) => error.gate?.kind === 'match' && error.gate.href === href
    && error.message.includes('is absent from the netlog'));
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

test('a DevTools request without the navigation loader cannot supply the counted response', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 180, filtered: 359 },
    { path: '/static/app.js', begin: 120, end: 210, filtered: 40 },
    { path: '/static/app.js', begin: 130, end: 300, filtered: 300 },
  ]);
  const [trace] = devtoolsNavigationsOf(netlog);
  trace.requests.find((request) => request.href === `${ORIGIN}/static/app.js` && request.startMs === 120).loaderId = '';
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js'], background: [], load: 0,
    devtoolsNavigations: [trace],
  });
  assert.equal(value.interval_ms, 300 - 100);
  assert.equal(value.bytes, 359 + 300);
});

test('a navigation preload 204 as the only candidate has no document and is refused by name', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 117, status: 204, preload: true },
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

// The host state of the side, read from fixture text. The side is pid 4321, a child of its own serve trial 4000, and
// both share session 4000. Serve trial 5000 runs in session 5000 beside it, so only 5000 counts as another trial.
const SIDE_PID = 4321;
const TRIAL_PS = [
  '      1     0     1 /sbin/init',
  '   4000     1  4000 /bin/bash scripts/release/trial.sh --serve --tree-root /srv/tree '
    + '-- dev/improve/trial-side.sh',
  '   4321  4000  4000 node dev/improve/page-load/pageloads.mjs synthetic /srv/out',
];
const FIXTURE_LOADAVG = '1.25 0.90 0.60 2/345 6789\n';
const FIXTURE_HOST = hostStateOf({
  loadavg: FIXTURE_LOADAVG,
  psText: [
    ...TRIAL_PS,
    '   5000     1  5000 /bin/bash scripts/release/trial.sh --serve --tree-root /srv/other',
  ].join('\n'),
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
  const run = { kind: 'cold', file, traces: traces.map((trace) => ({ ...trace, host })), loads: [0] };
  verifyClockOffsets([run], { page: EVIDENCE_PAGE, label: EVIDENCE_LABEL, outDir: dir, counting, deltaRows });
  const byKind = readPageSamples({
    page: EVIDENCE_PAGE, label: EVIDENCE_LABEL, outDir: dir, counting, runs: [run], deltaRows,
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
      /navigation 0 of \/ has no NetLog match for its first status request by URL, method and start time/,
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
    // The clock of the navigation: the median of its three raw deltas (0, 0 and -10 ms) is 0, and the status request is
    // the one pair beyond 3 ms. The dump also names the host state of the load.
    assert.deepEqual(dump.clock_loads, [{
      navigation: 0,
      median_offset_ms: 0,
      pair_count: 3,
      offset_source: 'own',
      pooled_pair_count: 3,
      document_excess_ms: 0,
      excluded_request_count: 0,
      pairs_over_3ms: [{ url_path: '/api/sessions/status', raw_delta_ms: -10, method: 'GET' }],
    }]);
    assert.equal(dump.host_loadavg_1m, 1.25);
    assert.equal(dump.other_trial_serve_running, true);
    // The candidate rule gives the status request no candidate: its raw difference is -10 ms, outside the window. So the
    // row pairs nothing, and its reason names the nearest NetLog request's miss, as the record does.
    const { reason, ...fields } = dump.request_pairs[0];
    assert.equal(dump.request_pairs.length, 1);
    assert.deepEqual(fields, {
      netlog_source_id: null,
      netlog_begin_ms: null,
      devtools_request_id: '0-2',
      devtools_loader_id: 'loader-0',
      devtools_start_ms: 130,
      delta_ms: null,
    });
    assert.match(reason, /raw difference of -10\.000 ms and a corrected difference of -10\.000 ms/);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a dump pairs each own-loader request by the candidate rule, not each NetLog request with each DevTools request', () => {
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
    { path: '/api/sessions/status?filter=all&ids=painted', begin: 120, end: 200, coded: 55 },
    { path: '/api/sessions/status?filter=all&ids=painted', begin: 500, end: 520, coded: 55 },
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
    assert.throws(() => readColdSession(dir, netlog, traces, counting, FIXTURE_HOST), /has no NetLog match/);
    const [dumpName] = fs.readdirSync(dir).filter((name) => name.startsWith('gate-dump-'));
    const dump = JSON.parse(fs.readFileSync(path.join(dir, dumpName), 'utf8'));
    // The status URL has two own-loader DevTools requests and two NetLog requests. The first DevTools request has no
    // candidate (its 120 ms NetLog request lies 10 ms before it), so it pairs nothing and names that miss. The second
    // pairs with its own 500 ms request. The cross product gave four rows; the candidate rule gives one row per request.
    assert.equal(dump.request_pairs.length, 2);
    const paired = dump.request_pairs.filter((row) => row.netlog_source_id !== null);
    assert.deepEqual(paired.map((row) => [row.netlog_begin_ms, row.delta_ms]), [[500, 0]]);
    const [unpaired] = dump.request_pairs.filter((row) => row.netlog_source_id === null);
    assert.match(unpaired.reason, /raw difference of -10\.000 ms/);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a match refusal writes a dump whose tolerance is the one its refusal names', () => {
  // Two NetLog requests of a.js begin at 101 and 102 ms. DevTools starts its two requests at 100 and 110 ms, so in
  // start order the second DevTools request pairs with the candidate at 102 ms, 8 ms before its start: outside its
  // window, which refuses the load with the pairing tolerance.
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 300, filtered: 359 },
    { path: '/static/a.js', begin: 101, end: 151, filtered: 40 },
    { path: '/static/a.js', begin: 102, end: 152, filtered: 40 },
    { path: '/static/b.js', begin: 120, end: 160, filtered: 50 },
    { path: '/static/c.js', begin: 130, end: 170, filtered: 50 },
  ]);
  const traces = devtoolsNavigationsOf(netlog);
  const [first, second] = traces[0].requests.filter((request) => request.href === new URL('/static/a.js', ORIGIN).href);
  first.startMs = 100;
  second.startMs = 110;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gate-dump-test-'));
  try {
    const counting = { origin: ORIGIN, documentPath: '/', counted: ['/', '/static/a.js'], background: [] };
    let refusal = '';
    assert.throws(() => readColdSession(dir, netlog, traces, counting, FIXTURE_HOST), (error) => {
      refusal = error.message;
      return /2 DevTools requests and 2 netlog candidates/.test(error.message);
    });
    const [name] = fs.readdirSync(dir).filter((file) => file.startsWith('gate-dump-'));
    assert.equal(name, 'gate-dump-synthetic-chat-cold-0-nav0-match.json');
    const dump = JSON.parse(fs.readFileSync(path.join(dir, name), 'utf8'));
    assert.equal(dump.gate, 'match');
    assert.equal(dump.href, new URL('/static/a.js', ORIGIN).href);
    // The refusal names the tolerance that the match gate applies, and the dump records that same value.
    const [, named] = /pairing tolerance is (\d+) ms/.exec(refusal);
    assert.equal(dump.tolerance_ms, Number(named));
    assert.equal(dump.tolerance_ms, PAIRING_TOLERANCE_MS);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// A navigation count refusal: the NetLog holds one navigation of the chat route and DevTools holds two. The refusal
// keeps its count message, and its dump holds both navigation lists: each NetLog navigation with its URL's keys and no
// query value, its begin and source id, and each DevTools navigation with its URL, loader, start and response flags.
// The second DevTools navigation is the one NetLog lacks, and the service worker served it.
test('a navigation count refusal writes a dump that holds both navigation lists, with no query value', () => {
  const documentPath = '/?session=e91a5f74-1023';
  const twoNavigations = [
    { path: documentPath, type: 'main frame', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 200, filtered: 300 },
    { path: documentPath, type: 'main frame', begin: 1000, end: 1100, filtered: 359 },
    { path: '/static/app.js', begin: 1100, end: 1200, filtered: 300 },
  ];
  const netlog = netlogOf(twoNavigations.slice(0, 2));
  const traces = devtoolsNavigationsOf(netlogOf(twoNavigations), { documentPath });
  traces[1].requests[0].fromServiceWorker = true;
  const counting = { origin: ORIGIN, documentPath, counted: [documentPath, '/static/app.js'], background: [] };
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gate-dump-test-'));
  try {
    assert.throws(
      () => readColdSession(dir, netlog, traces, counting, FIXTURE_HOST),
      /the netlog has 1 navigations for \/\?session=e91a5f74-1023, but DevTools has 2/,
    );
    const dumps = fs.readdirSync(dir).filter((name) => name.startsWith('gate-dump-'));
    assert.deepEqual(dumps, ['gate-dump-synthetic-chat-cold-0-count.json']);
    const dump = JSON.parse(fs.readFileSync(path.join(dir, dumps[0]), 'utf8'));
    assert.equal(dump.gate, 'count');
    assert.deepEqual(dump.netlog_navigations, [{ url: `${ORIGIN}/?session=`, begin_ms: 0, source_id: 1 }]);
    const url = `${ORIGIN}/?session=`;
    assert.deepEqual(dump.devtools_navigations, [
      { loader_id: 'loader-0', url, start_ms: 0, from_service_worker: false, from_disk_cache: false },
      { loader_id: 'loader-1', url, start_ms: 1000, from_service_worker: true, from_disk_cache: false },
    ]);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The preload-off leg's lists: NetLog holds navigation 0 only, and DevTools holds navigation 1 too, served by the
// service worker with no NetLog request for its document. The count refusal's recorded lists have these counts.
const LOST_DOCUMENT = '/?session=e91a5f74-1023';
const LOST_URL = `${ORIGIN}/?session=e91a5f74-1023`;
const LOST_COUNT_MESSAGE = /the netlog has 1 navigations for \/\?session=e91a5f74-1023, but DevTools has 2/;
const LOST_COUNTING = { origin: ORIGIN, documentPath: LOST_DOCUMENT, counted: [LOST_DOCUMENT], background: [] };
const LOST_NAVIGATION_0 = [
  { path: LOST_DOCUMENT, type: 'main frame', begin: 0, end: 100, filtered: 359 },
  { path: '/static/app.js', begin: 100, end: 200, filtered: 300 },
];
const LOST_NAVIGATION_1 = { path: LOST_DOCUMENT, type: 'main frame', begin: 1000, end: 1100, filtered: 359 };
// The DevTools traces of the two navigations: navigation 1's document is the service worker's answer, which has no
// NetLog entry of its own, and its sub-requests begin after its start.
function lostTracesOf(netlogEntries, { documentStartShiftMs = 0 } = {}) {
  const traces = devtoolsNavigationsOf(netlogOf(netlogEntries), { documentPath: LOST_DOCUMENT });
  traces[1].requests[0].fromServiceWorker = true;
  for (const request of traces[1].requests) request.startMs -= documentStartShiftMs;
  return traces;
}

test('a service-worker navigation with no NetLog document counts in the off leg, with zero document bytes', () => {
  const netlog = netlogOf(LOST_NAVIGATION_0);
  const traces = lostTracesOf([...LOST_NAVIGATION_0, LOST_NAVIGATION_1]);
  const clocks = clockOffsetsOf(requestsOf(netlog), {
    origin: ORIGIN, documentPath: LOST_DOCUMENT, devtoolsNavigations: traces, countServiceWorkerNavigations: true,
  });
  assert.equal(clocks[1].lost, true);
  assert.equal(clocks[1].netlogRequest, null);
  assert.equal(clocks[1].ownOffsetMs, null);
  assert.equal(clocks[1].offsetSource, 'pooled');
  assert.equal(clocks[1].offsetMs, 0);
  const read = readLoadFromNetlog(netlog, {
    ...LOST_COUNTING, load: 1, devtoolsNavigations: traces, clockToleranceMs: 2, countServiceWorkerNavigations: true,
  });
  assert.equal(read.sample.interval_ms, 100);
  assert.equal(read.sample.document_ms, 100);
  assert.equal(read.sample.bytes, 0);
  assert.deepEqual(read.document, { status: 200, bytes: 0, servedWithoutRequest: true });
  assert.equal(read.matches[0].match, 'service-worker-no-request');
  assert.equal(read.matches[0].netlog_begin_ms, null);
  assert.equal(read.matches[0].devtools_start_ms, 1000);
});

test('the same lists refuse with the count message when the flag is off, as the preload-on leg does', () => {
  const netlog = netlogOf(LOST_NAVIGATION_0);
  const traces = lostTracesOf([...LOST_NAVIGATION_0, LOST_NAVIGATION_1]);
  assert.throws(() => readLoadFromNetlog(netlog, {
    ...LOST_COUNTING, load: 1, devtoolsNavigations: traces, clockToleranceMs: 2,
  }), LOST_COUNT_MESSAGE);
});

test('a navigation that the service worker did not answer refuses the count, even with the flag on', () => {
  const netlog = netlogOf(LOST_NAVIGATION_0);
  const traces = lostTracesOf([...LOST_NAVIGATION_0, LOST_NAVIGATION_1]);
  traces[1].requests[0].fromServiceWorker = false;
  assert.throws(() => readLoadFromNetlog(netlog, {
    ...LOST_COUNTING, load: 1, devtoolsNavigations: traces, clockToleranceMs: 2, countServiceWorkerNavigations: true,
  }), LOST_COUNT_MESSAGE);
});

test('a service-worker navigation with a NetLog request for its document in the window refuses the count', () => {
  const entries = [...LOST_NAVIGATION_0, LOST_NAVIGATION_1];
  const netlog = netlogOf([...LOST_NAVIGATION_0, { path: LOST_DOCUMENT, type: 'other', begin: 1050, end: 1060 }]);
  const traces = lostTracesOf(entries);
  assert.throws(() => readLoadFromNetlog(netlog, {
    ...LOST_COUNTING, load: 1, devtoolsNavigations: traces, clockToleranceMs: 2, countServiceWorkerNavigations: true,
  }), LOST_COUNT_MESSAGE);
});

test('a service-worker navigation whose document does not answer 200 or 304 refuses the count', () => {
  const netlog = netlogOf(LOST_NAVIGATION_0);
  const traces = lostTracesOf([...LOST_NAVIGATION_0, LOST_NAVIGATION_1]);
  traces[1].requests[0].status = 404;
  assert.throws(() => readLoadFromNetlog(netlog, {
    ...LOST_COUNTING, load: 1, devtoolsNavigations: traces, clockToleranceMs: 2, countServiceWorkerNavigations: true,
  }), LOST_COUNT_MESSAGE);
});

test('a service-worker navigation with three own pairs takes its own offset, and its requests count with it', () => {
  const netlogEntries = [
    ...LOST_NAVIGATION_0,
    { path: '/static/a.js', begin: 1100, end: 1150, filtered: 10 },
    { path: '/static/b.js', begin: 1100, end: 1160, filtered: 10 },
    { path: '/static/c.js', begin: 1100, end: 1170, filtered: 10 },
  ];
  const netlog = netlogOf(netlogEntries);
  // The measured navigation's DevTools times run 0.5 ms before NetLog's: its document starts at 999.5 ms.
  const traces = lostTracesOf([...LOST_NAVIGATION_0, LOST_NAVIGATION_1,
    ...netlogEntries.slice(2)], { documentStartShiftMs: 0.5 });
  const clocks = clockOffsetsOf(requestsOf(netlog), {
    origin: ORIGIN, documentPath: LOST_DOCUMENT, devtoolsNavigations: traces, countServiceWorkerNavigations: true,
  });
  assert.equal(clocks[1].lost, true);
  assert.equal(clocks[1].offsetSource, 'own');
  assert.equal(roundedMs(clocks[1].ownOffsetMs), 0.5);
  assert.equal(clocks[1].pairCount, 3);
  assert.equal(clocks[1].documentExcessMs, null);
  const read = readLoadFromNetlog(netlog, {
    origin: ORIGIN,
    documentPath: LOST_DOCUMENT,
    counted: [LOST_DOCUMENT, '/static/a.js'],
    background: [],
    load: 1,
    devtoolsNavigations: traces,
    clockToleranceMs: 2,
    countServiceWorkerNavigations: true,
  });
  assert.equal(read.sample.interval_ms, 150);
  assert.equal(read.document.bytes, 0);
  const matched = read.matches.find((match) => match.url === `${ORIGIN}/static/a.js`);
  assert.equal(matched.match, 'matched');
  assert.equal(roundedMs(matched.navigation_offset_ms), 0.5);
});

test('a clean load writes the matching-delta file with every counted request and no dump', () => {
  const netlog = JSON.parse(zlib.gunzipSync(fs.readFileSync(FIXTURE)).toString('utf8'));
  const counted = ['/', '/static/a.css', '/static/app.js', '/api/sessions/status', '/api/events?tail=1'];
  const traces = devtoolsNavigationsOf(netlog, { origin: FIXTURE_ORIGIN, documentPath: '/' });
  // Each DevTools start is 0.5 ms before its NetLog begin, so each navigation's clock offset is 0.5 ms and every
  // corrected difference is 0.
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
    // The load row is the navigation's clock: every pair of the one navigation sits at the same 0.5 ms raw delta.
    const [load] = written.rows.filter((row) => row.record === 'load');
    assert.equal(load.median_offset_ms, 0.5);
    assert.equal(load.pair_count, traces[0].requests.length);
    assert.equal(load.document_excess_ms, 0);
    assert.deepEqual(load.pairs_over_3ms, []);
    const countedUrls = counted.map((requestPath) => new URL(requestPath, FIXTURE_ORIGIN).href);
    const requestRows = written.rows.filter((row) => row.record === 'request');
    assert.deepEqual(requestRows.map((row) => row.url), countedUrls);
    for (const row of requestRows) {
      assert.equal(row.page, EVIDENCE_PAGE);
      assert.equal(row.class, 'cold');
      assert.equal(row.load, 0);
      assert.equal(row.match, 'matched');
      assert.equal(row.delta_ms, 0.5);
      assert.equal(row.corrected_delta_ms, 0);
      assert.equal(row.navigation_offset_ms, 0.5);
      assert.equal(row.candidate_count, 1);
      // Each row carries the host state of its navigation: the fixture's load and its other serve trial.
      assert.equal(row.host_loadavg_1m, 1.25);
      assert.equal(row.other_trial_serve_running, true);
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The start matching. A navigation's clock is { offsetMs, nextNetlogStartMs }: the median of its raw start deltas, and
// the NetLog begin of the next navigation (null for the last one). A DevTools request has an end, its loadingFinished
// or loadingFailed time, and it pairs through its candidates: the NetLog requests with its URL and method that start
// no earlier than its DevTools start minus the pairing tolerance, no later than its DevTools end plus the pairing
// tolerance, and before the next navigation starts, with DevTools times corrected by the clock offset. One candidate
// pairs whatever its corrected difference; two or more pair in start order within the navigation's group of that URL
// and method, with equal counts and each pair a candidate pair, and any other case refuses.
// Each fixture is labelled by its shape. The check reads the floating-point value of a corrected difference, which
// differs from its decimal by less than 1e-12 at the boundaries.
const roundedMs = (value) => Number(value.toFixed(3));
const GET = 'GET';
const MATCHED_URL = `${ORIGIN}/fixture/matched`;
const LATE_URL = `${ORIGIN}/fixture/late`;
const OTHER_URL = `${ORIGIN}/fixture/other`;
const BOUNDARY_CLOCK = { offsetMs: 0.5, nextNetlogStartMs: null };
// The DevTools trace of a navigation whose only request is the one the test pairs, so its start-order group is that
// request alone.
const aloneIn = (devtoolsRequest) => ({ requests: [devtoolsRequest] });

// Fixture A, must pair: the raw difference is 2.684 ms, the navigation offset is 0.541 ms, the corrected difference is
// 2.143 ms.
test('a 2.684 ms raw start difference pairs at 2.143 ms once its 0.541 ms navigation offset is removed', () => {
  const clock = { offsetMs: 0.541, nextNetlogStartMs: null };
  const netlogRequest = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 5314841056 };
  const devtoolsRequest = { href: MATCHED_URL, method: GET, startMs: 5314841053.316, endMs: 5314841100 };
  const difference = startDifferenceOf(netlogRequest, devtoolsRequest, clock);
  assert.equal(roundedMs(difference.rawMs), 2.684);
  assert.equal(roundedMs(difference.offsetMs), 0.541);
  assert.equal(roundedMs(difference.correctedMs), 2.143);
  const pairing = pairingOf(devtoolsRequest, [netlogRequest], clock, aloneIn(devtoolsRequest));
  assert.equal(pairing.netlogRequest, netlogRequest);
});

// Fixture (a), from a recorded gate dump: the DevTools request 83240.82 of the cron tasks route, in its navigation's
// clock. Its raw difference to NetLog source 225 is 7.705 ms and the offset is 0.011 ms, so the corrected difference is
// 7.694 ms. Source 136 has the same URL and starts 11.9 s before the DevTools request, outside the window. The dump
// records no HTTP method. The page capture keeps GET requests only, so both requests are GET.
const CRON_URL = 'https://localhost/api/cron/tasks';
test('a unique candidate at 7.694 ms corrected pairs with its NetLog source (fixture a)', () => {
  const clock = { offsetMs: 0.011, nextNetlogStartMs: null };
  const devtoolsRequest = { href: CRON_URL, method: GET, startMs: 5322078390.295, endMs: 5322078715.539 };
  const earlier = { sendHeaderNames: new Set(), sourceId: 136, href: CRON_URL, method: GET, begin: 5322066447 };
  const candidate = { sendHeaderNames: new Set(), sourceId: 225, href: CRON_URL, method: GET, begin: 5322078398 };
  const pairing = pairingOf(devtoolsRequest, [earlier, candidate], clock, aloneIn(devtoolsRequest));
  assert.equal(pairing.candidateCount, 1);
  assert.equal(pairing.netlogRequest, candidate);
  assert.equal(roundedMs(startDifferenceOf(candidate, devtoolsRequest, clock).correctedMs), 7.694);
});

// Fixture (b), synthetic and shaped like (a): the one candidate starts 9.819 ms after the DevTools start, once the
// 0.335 ms navigation offset is removed. An earlier request of the same URL starts 11.9 s before the window.
test('a unique candidate at 9.819 ms corrected pairs (fixture b)', () => {
  const clock = { offsetMs: 0.335, nextNetlogStartMs: null };
  const devtoolsRequest = { href: LATE_URL, method: GET, startMs: 5306177863.846, endMs: 5306178190 };
  const earlier = { sendHeaderNames: new Set(), sourceId: 1, href: LATE_URL, method: GET, begin: 5306165920 };
  const candidate = { sendHeaderNames: new Set(), sourceId: 2, href: LATE_URL, method: GET, begin: 5306177874 };
  const pairing = pairingOf(devtoolsRequest, [earlier, candidate], clock, aloneIn(devtoolsRequest));
  assert.equal(pairing.candidateCount, 1);
  assert.equal(pairing.netlogRequest, candidate);
  assert.equal(roundedMs(startDifferenceOf(candidate, devtoolsRequest, clock).correctedMs), 9.819);
});

// Boundary fixture C: a corrected difference of 2.999 ms lies inside the candidate window, so a lone candidate
// there pairs.
test('a lone candidate at a corrected start difference of 2.999 ms pairs (boundary fixture C)', () => {
  const devtoolsRequest = { href: MATCHED_URL, method: GET, startMs: 1001.501, endMs: 1100 };
  const candidate = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 1005 };
  assert.equal(roundedMs(startDifferenceOf(candidate, devtoolsRequest, BOUNDARY_CLOCK).correctedMs), 2.999);
  const pairing = pairingOf(devtoolsRequest, [candidate], BOUNDARY_CLOCK, aloneIn(devtoolsRequest));
  assert.equal(pairing.netlogRequest, candidate);
});

// Boundary fixture D: a candidate that starts exactly 3.000 ms before the DevTools start lies inside the window. All
// values are integers, so the subtraction is exact.
test('a candidate that starts exactly 3.000 ms before the DevTools start is a candidate (boundary fixture D)', () => {
  const clock = { offsetMs: 0, nextNetlogStartMs: null };
  const devtoolsRequest = { href: MATCHED_URL, method: GET, startMs: 1010, endMs: 1100 };
  const edge = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 1007 };
  assert.equal(startDifferenceOf(edge, devtoolsRequest, clock).correctedMs, -3);
  assert.equal(pairingOf(devtoolsRequest, [edge], clock, aloneIn(devtoolsRequest)).netlogRequest, edge);
});

// The window ends with the navigation: a request that begins at the next navigation's start is not a candidate.
test('a request that begins at the next navigation start is not a candidate', () => {
  const clock = { offsetMs: 0, nextNetlogStartMs: 1020 };
  const devtoolsRequest = { href: MATCHED_URL, method: GET, startMs: 1010, endMs: 1100 };
  const next = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 1020 };
  assert.equal(pairingOf(devtoolsRequest, [next], clock, aloneIn(devtoolsRequest)).candidateCount, 0);
});

test('the NetLog side lists a DevTools request at exactly 3.000 ms with its candidate count', () => {
  const netlogRequest = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 1005 };
  const devtoolsRequest = { href: MATCHED_URL, method: GET, startMs: 1001.5, endMs: 1100 };
  const correlation = {
    netlogRequests: [netlogRequest],
    devtoolsNavigations: [{ requests: [devtoolsRequest] }],
    clocks: [BOUNDARY_CLOCK],
  };
  const pairs = devtoolsRequestsFor(netlogRequest, correlation);
  assert.deepEqual(pairs.map((pair) => [pair.navigationIndex, pair.candidateCount, pair.correctedMs]), [[0, 1, 3]]);
});

test('each DevTools request pairs with the clock of its own navigation', () => {
  const netlogRequest = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 1005 };
  // Both navigations observe a DevTools start of 1001.6. Navigation 0 has a 0.5 ms offset, so its corrected difference
  // is 2.9 ms. Navigation 1 has no offset, so its corrected difference is 3.4 ms. Each DevTools request keeps its own.
  const observed = { href: MATCHED_URL, method: GET, startMs: 1001.6, endMs: 1100 };
  const devtoolsNavigations = [{ requests: [observed] }, { requests: [observed] }];
  const clocks = [BOUNDARY_CLOCK, { offsetMs: 0, nextNetlogStartMs: null }];
  const pairs = devtoolsRequestsFor(netlogRequest, { netlogRequests: [netlogRequest], devtoolsNavigations, clocks });
  assert.deepEqual(pairs.map((pair) => pair.navigationIndex), [0, 1]);
  assert.equal(roundedMs(pairs[0].correctedMs), 2.9);
  assert.equal(roundedMs(pairs[0].rawMs), 3.4);
  assert.equal(roundedMs(pairs[1].correctedMs), 3.4);
});

// Fixture (c): two candidates of one URL and method, at 1 ms and 8 ms corrected, for a DevTools request alone in its
// group. One DevTools request and two candidates differ in count, so the span pairs nothing: the nearer candidate
// decides nothing, and the reason names both counts. The load goes on.
test('two candidates of one DevTools request pair nothing, though one is 1 ms corrected (fixture c)', () => {
  const devtoolsRequest = { href: MATCHED_URL, method: GET, startMs: 1001.5, endMs: 1100 };
  const near = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 1003 };
  const far = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 1010 };
  const pairing = pairingOf(devtoolsRequest, [far, near], BOUNDARY_CLOCK, aloneIn(devtoolsRequest));
  assert.equal(pairing.netlogRequest, null);
  assert.match(pairing.spanReason, /1 DevTools requests and 2 netlog candidates, so the counts differ/);
});

// Fixture (d): two candidates at 3.000 ms and 8 ms corrected, for a DevTools request alone in its group: the counts
// differ, so the span pairs nothing and the load goes on.
test('two candidates both at 3 ms or more corrected pair nothing (fixture d)', () => {
  const devtoolsRequest = { href: MATCHED_URL, method: GET, startMs: 1001.5, endMs: 1100 };
  const netlogRequests = [1005, 1010].map((begin) => ({
    sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin,
  }));
  const pairing = pairingOf(devtoolsRequest, netlogRequests, BOUNDARY_CLOCK, aloneIn(devtoolsRequest));
  assert.equal(pairing.netlogRequest, null);
  assert.match(pairing.spanReason, /1 DevTools requests and 2 netlog candidates, so the counts differ/);
});

// Fixture (e): a candidate that starts 4 ms before the DevTools start is outside the window. With no other candidate,
// the DevTools request has none, and the load stops.
test('a candidate that starts more than 3 ms before the DevTools start is not a candidate (fixture e)', () => {
  const clock = { offsetMs: 0, nextNetlogStartMs: null };
  const devtoolsRequest = { href: MATCHED_URL, method: GET, startMs: 1010, endMs: 1100 };
  const early = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 1006 };
  const pairing = pairingOf(devtoolsRequest, [early], clock, aloneIn(devtoolsRequest));
  assert.equal(pairing.candidateCount, 0);
  assert.equal(pairing.netlogRequest, null);
});

test('a NetLog request with the same URL and another method is not a candidate', () => {
  const devtoolsRequest = { href: MATCHED_URL, method: 'POST', startMs: 1001.5, endMs: 1100 };
  const getRequest = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 1003 };
  const postRequest = { sendHeaderNames: new Set(), href: MATCHED_URL, method: 'POST', begin: 1004 };
  // The GET request begins 1 ms after the DevTools start, inside the window, but it has another method, so the POST
  // request is the only candidate.
  const pairing = pairingOf(devtoolsRequest, [getRequest, postRequest], BOUNDARY_CLOCK, aloneIn(devtoolsRequest));
  assert.equal(pairing.candidateCount, 1);
  assert.equal(pairing.netlogRequest, postRequest);
});

// Fixture E, absent: no NetLog request has the DevTools request's URL, so the report is the word "absent" alone.
test('a DevTools request whose URL no NetLog request has reports absent', () => {
  const netlogRequest = { sendHeaderNames: new Set(), href: OTHER_URL, method: GET, begin: 1005 };
  const devtoolsRequest = { href: MATCHED_URL, method: GET, startMs: 1001.5, endMs: 1100 };
  const pairing = pairingOf(devtoolsRequest, [netlogRequest], BOUNDARY_CLOCK, aloneIn(devtoolsRequest));
  assert.equal(pairing.netlogRequest, null);
  assert.equal(missReportOf(devtoolsRequest, [netlogRequest], BOUNDARY_CLOCK), 'absent');
});

// Fixture F, nearest request: both same-URL NetLog requests start before the window, at corrected -12 ms and -7 ms, so
// the DevTools request has no candidate. The nearer one has a raw difference of -6.5 ms and a corrected -7 ms.
test('a DevTools request with no candidate names its nearest same-URL NetLog request', () => {
  const devtoolsRequest = { href: MATCHED_URL, method: GET, startMs: 1001.5, endMs: 1100 };
  const farther = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 990 };
  const nearer = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 995 };
  const pairing = pairingOf(devtoolsRequest, [farther, nearer], BOUNDARY_CLOCK, aloneIn(devtoolsRequest));
  assert.equal(pairing.netlogRequest, null);
  const report = missReportOf(devtoolsRequest, [farther, nearer], BOUNDARY_CLOCK);
  assert.match(report, /-6\.500 ms/);
  assert.match(report, /-7\.000 ms/);
  assert.doesNotMatch(report, /-12\.000/);
});

test('two candidates that are both close pair nothing, and the span names both counts', () => {
  const devtoolsRequest = { href: MATCHED_URL, method: GET, startMs: 1001.5, endMs: 1100 };
  const netlogRequests = [1003, 1004].map((begin) => ({
    sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin,
  }));
  const pairing = pairingOf(devtoolsRequest, netlogRequests, BOUNDARY_CLOCK, aloneIn(devtoolsRequest));
  assert.equal(pairing.netlogRequest, null);
  assert.match(pairing.spanReason, /1 DevTools requests and 2 netlog candidates, so the counts differ/);
});

// The side 128327 record of cron.js: one loader fetched the URL twice, 3.550 ms apart, and both DevTools requests have
// two NetLog candidates within the pairing tolerance. The navigation's clock median is 0.759 ms. The two pair in start
// order: 220787.72 with source 226, and 220787.74 with source 227.
const CRON_HREF = 'https://localhost:46257/static/features/cron/cron.js?v=-7ef31254842d';
const CRON_LOADER = 'C2FC552A6840D978CE26B09E61328087';
test('two fetches of cron.js 3.550 ms apart pair with their NetLog sources in start order (side 128327)', () => {
  const clock = { offsetMs: 0.759, nextNetlogStartMs: null, navigation: 1 };
  const first = {
    requestId: '220787.72', loaderId: CRON_LOADER, href: CRON_HREF, method: GET, startMs: 5598050119.596,
    endMs: 5598050122.855,
  };
  const second = {
    requestId: '220787.74', loaderId: CRON_LOADER, href: CRON_HREF, method: GET, startMs: 5598050123.146,
    endMs: 5598050124.842,
  };
  const source226 = { sendHeaderNames: new Set(), sourceId: 226, href: CRON_HREF, method: GET, begin: 5598050121 };
  const source227 = { sendHeaderNames: new Set(), sourceId: 227, href: CRON_HREF, method: GET, begin: 5598050124 };
  const trace = { loaderId: CRON_LOADER, requests: [first, second] };
  const netlogRequests = [source226, source227];
  assert.equal(pairingOf(second, netlogRequests, clock, trace).candidateCount, 2);
  assert.equal(pairingOf(first, netlogRequests, clock, trace).netlogRequest, source226);
  assert.equal(pairingOf(second, netlogRequests, clock, trace).netlogRequest, source227);
  const correlation = { netlogRequests, devtoolsNavigations: [trace], clocks: [clock] };
  assert.deepEqual(devtoolsRequestsFor(source226, correlation).map((pair) => pair.request.requestId), ['220787.72']);
  const [pairWith227] = devtoolsRequestsFor(source227, correlation);
  assert.equal(pairWith227.request.requestId, '220787.74');
  assert.equal(roundedMs(pairWith227.correctedMs), 0.095);
});

// Two DevTools requests and three NetLog candidates of one URL: the counts differ, so the span pairs nothing. Its
// reason names the URL, both counts and each corrected delta, with each DevTools request's deltas to the three
// candidates. The load goes on.
test('a start-order group whose counts differ pairs nothing, and names both counts and each delta', () => {
  const clock = { offsetMs: 0, nextNetlogStartMs: null, navigation: 0 };
  const first = { requestId: 'A', href: MATCHED_URL, method: GET, startMs: 1001.5, endMs: 1100 };
  const second = { requestId: 'B', href: MATCHED_URL, method: GET, startMs: 1002, endMs: 1100 };
  const netlogRequests = [1003, 1004, 1005].map((begin, index) => ({
    sourceId: index + 1, sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin,
  }));
  const pairing = pairingOf(first, netlogRequests, clock, { requests: [first, second] });
  assert.equal(pairing.netlogRequest, null);
  assert.ok(pairing.spanReason.includes(
    `${MATCHED_URL} GET in navigation 0: 2 DevTools requests and 3 netlog candidates`,
  ));
  assert.ok(pairing.spanReason.includes('DevTools A with netlog 1 +1.500 ms'));
  assert.ok(pairing.spanReason.includes('DevTools B with netlog 3 +3.000 ms'));
});

// Two DevTools requests, A at 1000 ms and B at 1010 ms, and two NetLog candidates, at 1001 and 1002 ms. In start order
// A pairs with 1001 at +1.000 ms, and B pairs with 1002 at -8.000 ms. That delta lies outside B's candidate window, so
// B is not a candidate of 1002 and the pair is refused. The refusal names both deltas.
test('a start-order pair that its DevTools request cannot form refuses, and names the counts and each delta', () => {
  const clock = { offsetMs: 0, nextNetlogStartMs: null, navigation: 0 };
  const first = { requestId: 'A', href: MATCHED_URL, method: GET, startMs: 1000, endMs: 1100 };
  const second = { requestId: 'B', href: MATCHED_URL, method: GET, startMs: 1010, endMs: 1100 };
  const netlogRequests = [1001, 1002].map((begin, index) => ({
    sourceId: index + 1, sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin,
  }));
  assert.throws(
    () => pairingOf(first, netlogRequests, clock, { requests: [first, second] }),
    (error) => error.gate?.kind === 'match'
      && error.message.includes('2 DevTools requests and 2 netlog candidates')
      && error.message.includes('DevTools A with netlog 1 +1.000 ms')
      && error.message.includes('DevTools B with netlog 2 -8.000 ms'),
  );
});

// Two DevTools requests start 0.4 ms apart, and two NetLog candidates begin at 1001 and 1002 ms. B is 0.6 ms from
// 1001, closer to it than A is. In start order A pairs with 1001 at +1.000 ms and B pairs with 1002 at +1.600 ms,
// each inside the tolerance, so the load does not refuse.
test('two DevTools starts too close to tell apart pair in start order, each inside the tolerance', () => {
  const clock = { offsetMs: 0, nextNetlogStartMs: null, navigation: 0 };
  const first = { requestId: 'A', href: MATCHED_URL, method: GET, startMs: 1000, endMs: 1100 };
  const second = { requestId: 'B', href: MATCHED_URL, method: GET, startMs: 1000.4, endMs: 1100 };
  const netlogRequests = [1001, 1002].map((begin, index) => ({
    sourceId: index + 1, sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin,
  }));
  const trace = { requests: [first, second] };
  assert.equal(pairingOf(first, netlogRequests, clock, trace).netlogRequest.sourceId, 1);
  assert.equal(pairingOf(second, netlogRequests, clock, trace).netlogRequest.sourceId, 2);
});

// Two same-URL DevTools requests: A runs from 1000 to 1000.2 ms, and B starts at 1000.5 ms, after A
// ends. Two NetLog requests begin at whole milliseconds, 1001 and 1002. B's closer candidate is 1001, at 0.5 ms against
// 1.5 ms for 1002, so rounding makes the wrong pairing look closer. In start order A pairs with 1001 at +1.000 ms and B
// pairs with 1002 at +1.500 ms, each inside the candidate window, so the load does not refuse.
test('two same-URL DevTools requests that end before the next starts pair in start order', () => {
  const clock = { offsetMs: 0, nextNetlogStartMs: null, navigation: 0 };
  const first = { requestId: 'A', href: MATCHED_URL, method: GET, startMs: 1000, endMs: 1000.2 };
  const second = { requestId: 'B', href: MATCHED_URL, method: GET, startMs: 1000.5, endMs: 1000.8 };
  const netlogRequests = [1001, 1002].map((begin, index) => ({
    sourceId: index + 1, sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin,
  }));
  const trace = { requests: [first, second] };
  const firstPairing = pairingOf(first, netlogRequests, clock, trace);
  const secondPairing = pairingOf(second, netlogRequests, clock, trace);
  assert.equal(firstPairing.netlogRequest.sourceId, 1);
  assert.equal(secondPairing.netlogRequest.sourceId, 2);
  assert.equal(firstPairing.candidateCount, 2);
  assert.equal(secondPairing.candidateCount, 2);
});

// Out of window: A runs from 1000 to 1010 ms, and B is a zero-length request at 1000.5 ms. A's two
// candidates are 1001 and 1011, so A reaches the group check. In start order A pairs with 1001 and B with 1011, but
// 1011 lies 10.5 ms from B, outside B's window of -3 ms to +3 ms, so the refusal names that pair and the window.
test('a start-order pair outside its DevTools request window refuses and names the pair and the window', () => {
  const clock = { offsetMs: 0, nextNetlogStartMs: null, navigation: 0 };
  const first = { requestId: 'A', href: MATCHED_URL, method: GET, startMs: 1000, endMs: 1010 };
  const second = { requestId: 'B', href: MATCHED_URL, method: GET, startMs: 1000.5, endMs: 1000.5 };
  const netlogRequests = [1001, 1011].map((begin, index) => ({
    sourceId: index + 1, sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin,
  }));
  assert.throws(
    () => pairingOf(first, netlogRequests, clock, { requests: [first, second] }),
    (error) => error.gate?.kind === 'match'
      && error.message.includes('the pair of DevTools B with netlog 2 lies outside the candidate window of B')
      && error.message.includes('from -3.000 ms to +3.000 ms'),
  );
});

// Unequal counts: A and B are both same-URL requests of one navigation, and three NetLog requests begin
// at 1001, 1002 and 1003 ms, all inside A's window. Two DevTools requests and three candidates refuse, and the refusal
// names both counts.
test('a group whose DevTools and netlog counts differ pairs nothing, and its reason names both counts', () => {
  const clock = { offsetMs: 0, nextNetlogStartMs: null, navigation: 0 };
  const first = { requestId: 'A', href: MATCHED_URL, method: GET, startMs: 1000, endMs: 1000.2 };
  const second = { requestId: 'B', href: MATCHED_URL, method: GET, startMs: 1000.5, endMs: 1000.8 };
  const netlogRequests = [1001, 1002, 1003].map((begin, index) => ({
    sourceId: index + 1, sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin,
  }));
  const pairing = pairingOf(first, netlogRequests, clock, { requests: [first, second] });
  assert.equal(pairing.netlogRequest, null);
  assert.ok(pairing.spanReason.includes('2 DevTools requests and 3 netlog candidates, so the counts differ'));
});

// A DevTools request of the first navigation's loader, as NavigationWatch keeps a finished request.
const FIRST_LOADER = 'loader-0';
function devtoolsRequestOf(href, startMs, endMs, overrides = {}) {
  return {
    requestId: `${href}@${startMs}`, loaderId: FIRST_LOADER, href, method: 'GET', type: 'Other', startMs, endMs,
    status: 200, fromServiceWorker: false, serviceWorkerResponseSource: null, fromDiskCache: false,
    fromPrefetchCache: false, servedFromCache: false, finished: true, failed: false, ...overrides,
  };
}

// The DevTools trace of the first navigation: its document as devtoolsNavigationsOf reads it, and the given requests.
function traceOfLoad(netlog, requests) {
  const [navigation] = devtoolsNavigationsOf(netlog);
  const document = navigation.requests.find((request) => request.type === 'Document');
  return { ...navigation, requests: [document, ...requests] };
}

// The clock of the first navigation, and the NetLog requests it is read with, for the pairing of one DevTools request.
function firstClockOf(netlog, trace) {
  const requests = requestsOf(netlog).sort((a, b) => a.begin - b.begin);
  const [clock] = clockOffsetsOf(requests, { origin: ORIGIN, documentPath: '/', devtoolsNavigations: [trace] });
  return { requests, clock };
}

const COUNT_PATH = '/static/app.js';
const COUNT_HREF = `${ORIGIN}${COUNT_PATH}`;
const COUNT_COUNTING = { origin: ORIGIN, documentPath: '/', counted: ['/', COUNT_PATH], background: [], load: 0 };

// A count-mismatch span: the load's one DevTools request for app.js runs from 120 to 135 ms, and two NetLog requests of
// that URL begin inside its window, at 120 and 121 ms. The second answers 404. The span pairs nothing, and its group is
// both NetLog requests: their bytes are summed, and their begin and end are the group's.
test('a count-mismatch span whose candidate answers other than 200 or 304 does not refuse the load', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 110, filtered: 359 },
    { path: COUNT_PATH, begin: 120, end: 140, filtered: 300 },
    { path: COUNT_PATH, begin: 121, end: 150, filtered: 40, status: 404 },
  ]);
  const trace = traceOfLoad(netlog, [devtoolsRequestOf(COUNT_HREF, 120, 135)]);
  let read;
  assert.doesNotThrow(() => {
    read = readLoadFromNetlog(netlog, { ...COUNT_COUNTING, devtoolsNavigations: [trace], clockToleranceMs: 0 });
  }, 'the count-mismatch span does not refuse the load for its 404 candidate');
  assert.equal(read.sample.bytes, 359 + 300 + 40, 'the group total keeps both candidates');
  assert.equal(read.sample.interval_ms, 150 - 100, 'the group ends at the later candidate\'s end');
  assert.equal(read.sample.last_path, COUNT_PATH);
  assert.equal(read.sample.abandoned_attempt_pairs, 0);
  assert.equal(read.matches.find((match) => match.url === COUNT_HREF).match, 'netlog-only', 'no per-request pair');
  const { requests, clock } = firstClockOf(netlog, trace);
  const pairing = pairingOf(trace.requests[1], requests, clock, trace);
  assert.equal(pairing.netlogRequest, null);
  assert.match(pairing.spanReason, /1 DevTools requests and 2 netlog candidates, so the counts differ/);
});

// The same 404 answer with matching counts is still refused: the path pairs with that request, and its answer is read.
test('a 404 answer on a span whose DevTools and NetLog counts match still refuses the load', () => {
  const cases = [
    ['one request each', [devtoolsRequestOf(COUNT_HREF, 120, 135)], [120]],
    ['two requests each', [
      devtoolsRequestOf(COUNT_HREF, 120, 125),
      devtoolsRequestOf(COUNT_HREF, 121, 130),
    ], [120, 121]],
  ];
  for (const [name, devtoolsRequests, begins] of cases) {
    const netlog = netlogOf([
      { path: '/', begin: 100, end: 110, filtered: 359 },
      ...begins.map((begin) => ({ path: COUNT_PATH, begin, end: begin + 20, filtered: 40, status: 404 })),
    ]);
    const trace = traceOfLoad(netlog, devtoolsRequests);
    assert.throws(() => readLoadFromNetlog(netlog, {
      ...COUNT_COUNTING, devtoolsNavigations: [trace], clockToleranceMs: 0,
    }), /the request for \/static\/app\.js answers 404, not 200 or 304/, name);
  }
});

// An out-of-window traced path with an equal-count in-load candidate: the app.js request is a zero-length request that
// the service worker answered at 100 ms, and its one NetLog request begins at 110 ms, beyond its window (100 ms plus
// the 3 ms pairing tolerance). The counts are equal, so the path is not a count mismatch and stays a cached answer.
// The other.js pair, at a zero raw delta, keeps the navigation's clock offset at 0 ms.
test('an out-of-window traced path with an equal-count in-load candidate does not refuse the load', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 110, filtered: 359 },
    { path: '/static/other.js', begin: 105, end: 106, filtered: 10 },
    { path: COUNT_PATH, begin: 110, end: 120, filtered: 300 },
  ]);
  const trace = traceOfLoad(netlog, [
    devtoolsRequestOf(COUNT_HREF, 100, 100, { fromServiceWorker: true }),
    devtoolsRequestOf(`${ORIGIN}/static/other.js`, 105, 106),
  ]);
  const { requests, clock } = firstClockOf(netlog, trace);
  assert.equal(clock.offsetMs, 0);
  const pairing = pairingOf(trace.requests[1], requests, clock, trace);
  assert.equal(pairing.netlogRequest, null, 'the in-load candidate lies outside the request\'s window');
  assert.equal(pairing.spanReason, null, 'equal counts give no span reason');
  let read;
  assert.doesNotThrow(() => {
    read = readLoadFromNetlog(netlog, {
      ...COUNT_COUNTING, devtoolsNavigations: [trace], clockToleranceMs: 0,
    });
  }, 'an out-of-window equal-count traced path does not refuse the load');
  assert.equal(read.matches.find((match) => match.url === COUNT_HREF).match, 'devtools-cache');
  assert.equal(read.sample.bytes, 359);
});

// Fixture (f), last navigation: the DevTools request ends at 1010 ms, so its candidates start by 1013 ms. The in-load
// request starts at 1007 ms, 7 ms corrected, and is a candidate; the later one starts at 1014 ms, after the end plus
// 3 ms, so it is not a candidate. Without the end bound both would be candidates, and the load would refuse.
test('a same-URL request after the DevTools end plus 3 ms is not a candidate in the last navigation (f)', () => {
  const clock = { offsetMs: 0, nextNetlogStartMs: null, navigation: 1 };
  const devtoolsRequest = { href: MATCHED_URL, method: GET, startMs: 1000, endMs: 1010 };
  const inLoad = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 1007 };
  const later = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 1014 };
  const pairing = pairingOf(devtoolsRequest, [later, inLoad], clock, aloneIn(devtoolsRequest));
  assert.equal(pairing.candidateCount, 1);
  assert.equal(pairing.netlogRequest, inLoad);
});

// A DevTools request with no end event stops the load. The refusal names the request by its URL, request id and
// navigation, and it is not skipped.
test('a DevTools request with no end event refuses the load and names the request', () => {
  const clock = { offsetMs: 0, nextNetlogStartMs: null, navigation: 2 };
  const devtoolsRequest = { requestId: '7.1', href: MATCHED_URL, method: GET, startMs: 1010, endMs: null };
  const netlogRequest = { sendHeaderNames: new Set(), href: MATCHED_URL, method: GET, begin: 1011 };
  assert.throws(
    () => pairingOf(devtoolsRequest, [netlogRequest], clock, aloneIn(devtoolsRequest)),
    (error) => error.gate?.kind === 'match' && error.message.includes('7.1')
      && error.message.includes(MATCHED_URL) && error.message.includes('navigation 2'),
  );
});

test('a status request with a 4.5 ms raw start difference pairs at 2.5 ms when its navigation offset is 2 ms', () => {
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
    { path: '/api/sessions/status?filter=all&ids=painted', begin: 120, end: 200, coded: 55 },
  ]);
  const traces = devtoolsNavigationsOf(netlog);
  // The DevTools clock runs 2 ms behind NetLog for every request, and the status request starts 2.5 ms later still.
  for (const request of traces[0].requests) request.startMs -= 2;
  traces[0].requests.find((request) => isStatusHref(request.href)).startMs -= 2.5;
  const statusPath = '/api/sessions/status?filter=all&ids=painted';
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gate-dump-test-'));
  try {
    const counting = {
      origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js', statusPath], background: [],
    };
    const { deltaRows } = readColdSession(dir, netlog, traces, counting, FIXTURE_HOST);
    assert.deepEqual(fs.readdirSync(dir).filter((name) => name.startsWith('gate-dump-')), []);
    const status = deltaRows.find((row) => row.url === new URL(statusPath, ORIGIN).href);
    assert.equal(status.match, 'matched');
    assert.equal(status.delta_ms, 4.5);
    assert.equal(status.navigation_offset_ms, 2);
    assert.equal(status.corrected_delta_ms, 2.5);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The projection fixtures. The DevTools side is the navigation that NavigationWatch resolves from the tab's Network
// events, as the driver reads it, and the NetLog side is requestsOf over Chrome's URL request events. A field that the
// projection drops therefore fails these tests. Each request's method is the one the browser sent: DevTools' from
// Network.requestWillBeSent, NetLog's from the URL_REQUEST_START_JOB event. DevTools times are in seconds.
const PROJECTION_ORIGIN = 'https://localhost';
const DOCUMENT_URL = `${PROJECTION_ORIGIN}/`;
const STATUS_URL = `${PROJECTION_ORIGIN}/api/sessions/status?filter=all&ids=session-0000&answer=ids`;
const SCRIPT_URL = `${PROJECTION_ORIGIN}/static/app.js`;
const WATCH_SESSION = 'tab';

// A navigation, its status request and a script. The script's DevTools start and NetLog begin are the Document's, so
// the three raw deltas are the Document's, the status request's and the Document's again, and the median is the
// Document's.
// The DevTools times are in seconds: the Document's and the status request's start and the status request's end. The
// NetLog begins and end are in ms.
const PAIR_DEVTOOLS = {
  documentSeconds: 5329502.795605, statusSeconds: 5329517.810738, statusEndSeconds: 5329518.55658,
};
const PAIR_NETLOG = { documentBegin: 5329502796, statusBegin: 5329517811, statusEnd: 5329518557 };
// A navigation and its status request with one clock offset of 0.011 ms: the status request's raw start difference is
// 7.705 ms, and its corrected difference is 7.694 ms.
const COLD_DEVTOOLS = {
  documentSeconds: 5322070.191989, statusSeconds: 5322078.390295, statusEndSeconds: 5322078.715539,
};
const COLD_NETLOG = { documentBegin: 5322070192, statusBegin: 5322078398, statusEnd: 5322078716 };

// The NetLog events of one navigation: its Document is a main-frame request, and its status request an ordinary one.
// Each request has the events Chrome writes for a URL request: its URL, its method and request type at the start, and
// its end.
function netlogOfNavigation({ documentBegin, statusBegin, statusEnd }) {
  const requestEvents = (sourceId, { href, requestType, begin, end }) => {
    const source = { id: sourceId, type: 5 };
    return [
      { source, type: 1, phase: 1, time: String(begin), params: { url: href } },
      { source, type: 6, phase: 1, time: String(begin), params: { method: GET, request_type: requestType } },
      { source, type: 1, phase: 2, time: String(end), params: {} },
    ];
  };
  const documentRequest = {
    href: DOCUMENT_URL, requestType: 'main frame', begin: documentBegin, end: documentBegin + 4,
  };
  const statusRequest = { href: STATUS_URL, requestType: 'other', begin: statusBegin, end: statusEnd };
  const scriptRequest = { href: SCRIPT_URL, requestType: 'other', begin: documentBegin, end: documentBegin + 4 };
  return {
    constants: CONSTANTS,
    events: [
      ...requestEvents(1, documentRequest), ...requestEvents(2, statusRequest), ...requestEvents(3, scriptRequest),
    ],
    polledData: {},
  };
}

// Resolves one navigation through NavigationWatch, fed as the driver feeds it: the Document request, the status
// request, the script request, the load event, and the status request's finished event. The times are DevTools seconds.
async function projectedNavigationOf({ documentSeconds, statusSeconds, statusEndSeconds }) {
  const watch = new NavigationWatch(WATCH_SESSION);
  watch.begin(DOCUMENT_URL, [STATUS_URL]);
  const settled = watch.settled();
  const send = (method, params) => watch.onMessage({ sessionId: WATCH_SESSION, method, params });
  send('Network.requestWillBeSent', {
    requestId: 'document', loaderId: 'loader-0', type: 'Document', timestamp: documentSeconds,
    request: { url: DOCUMENT_URL, method: GET },
  });
  send('Network.requestWillBeSent', {
    requestId: 'status', loaderId: 'loader-0', type: 'XHR', timestamp: statusSeconds,
    request: { url: STATUS_URL, method: GET },
  });
  send('Network.requestWillBeSent', {
    requestId: 'script', loaderId: 'loader-0', type: 'Script', timestamp: documentSeconds,
    request: { url: SCRIPT_URL, method: GET },
  });
  send('Page.loadEventFired', {});
  send('Network.loadingFinished', { requestId: 'status', timestamp: statusEndSeconds });
  return settled;
}

// Pairs the status request of one navigation with the NetLog requests of its netlog, as the matcher does. Returns the
// pairing, the NetLog request of the status URL, and the start difference between the two.
async function pairedStatusOf(netlog, devtools) {
  const netlogRequests = requestsOf(netlogOfNavigation(netlog));
  const trace = await projectedNavigationOf(devtools);
  const [clock] = clockOffsetsOf(netlogRequests, {
    origin: PROJECTION_ORIGIN, documentPath: '/', devtoolsNavigations: [trace],
  });
  const status = trace.requests.find((request) => request.requestId === 'status');
  const statusNetlog = netlogRequests.find((request) => request.href === STATUS_URL);
  return {
    pairing: pairingOf(status, netlogRequests, clock, trace),
    statusNetlog,
    difference: startDifferenceOf(statusNetlog, status, clock),
  };
}

test('the projected status request keeps the GET method that its Network.requestWillBeSent event carried', async () => {
  const trace = await projectedNavigationOf(PAIR_DEVTOOLS);
  assert.equal(trace.requests.find((request) => request.requestId === 'status').method, GET);
});

// The raw start difference is 0.262 ms and the corrected difference is -0.133 ms. The NetLog request has the same URL
// and method, so it is the one candidate and pairs.
test('a status request pairs through the projection with its one NetLog request at -0.133 ms corrected', async () => {
  const { pairing, statusNetlog, difference } = await pairedStatusOf(PAIR_NETLOG, PAIR_DEVTOOLS);
  assert.equal(pairing.candidateCount, 1);
  assert.equal(pairing.netlogRequest, statusNetlog);
  assert.equal(roundedMs(difference.offsetMs), 0.395);
  assert.equal(roundedMs(difference.rawMs), 0.262);
  assert.equal(roundedMs(difference.correctedMs), -0.133);
});

// A unique candidate pairs whatever its corrected difference, so a 7.694 ms difference pairs.
test('a status request with one NetLog candidate at 7.694 ms corrected pairs through the projection', async () => {
  const { pairing, statusNetlog, difference } = await pairedStatusOf(COLD_NETLOG, COLD_DEVTOOLS);
  assert.equal(pairing.candidateCount, 1);
  assert.equal(pairing.netlogRequest, statusNetlog);
  assert.equal(roundedMs(difference.offsetMs), 0.011);
  assert.equal(roundedMs(difference.rawMs), 7.705);
  assert.equal(roundedMs(difference.correctedMs), 7.694);
});

// The clock of a navigation is the median of its raw start deltas (NetLog begin minus DevTools start). A navigation is
// its Document, then one sub-request for each further raw delta, on its own URL. Its NetLog begin is 1000 ms, and its
// sub-requests begin every 10 ms after the Document's end at 1100 ms.
const CLOCK_DOCUMENT = `${ORIGIN}/`;
function clockCaseOf(rawDeltas) {
  const requests = [{ href: CLOCK_DOCUMENT, requestType: 'main frame', begin: 1000, method: GET }];
  const devtoolsRequests = [{
    requestId: 'doc',
    loaderId: 'loader',
    href: CLOCK_DOCUMENT,
    type: 'Document',
    startMs: 1000 - rawDeltas[0],
    endMs: 1100,
  }];
  rawDeltas.slice(1).forEach((raw, index) => {
    const href = `${ORIGIN}/sub/${index}`;
    const begin = 1100 + index * 10;
    requests.push({ href, requestType: 'other', begin, method: GET });
    devtoolsRequests.push({
      requestId: `r${index}`, loaderId: 'loader', href, type: 'Other', startMs: begin - raw, endMs: begin + 5,
    });
  });
  return { requests, devtoolsNavigations: [{ loaderId: 'loader', requests: devtoolsRequests }] };
}
const clocksOf = ({ requests, devtoolsNavigations }) => clockOffsetsOf(requests, {
  origin: ORIGIN, documentPath: '/', devtoolsNavigations,
});

test('an odd count of raw deltas has its middle one as the clock offset; the document excess is less that', () => {
  const [clock] = clocksOf(clockCaseOf([0.2, 0.1, 9, 0.3, 0.4]));
  assert.equal(clock.pairCount, 5);
  assert.equal(roundedMs(clock.offsetMs), 0.3);
  assert.equal(roundedMs(clock.documentExcessMs), -0.1);
});

test('the clock offset of an even count of raw deltas is the mean of the two middle ones', () => {
  const [clock] = clocksOf(clockCaseOf([0.2, 0.1, 0.4, 0.3]));
  assert.equal(clock.pairCount, 4);
  assert.equal(roundedMs(clock.offsetMs), 0.25);
});

test('two outlier pairs of 25 and 18 ms leave the median at 0.4 ms, and they are the pairs beyond 3 ms', () => {
  const [clock] = clocksOf(clockCaseOf([0.1, 0.2, 0.3, 0.4, 0.5, 25, 18]));
  assert.equal(roundedMs(clock.offsetMs), 0.4);
  assert.deepEqual(clockPairsBeyond(clock).map((pair) => pair.href), [`${ORIGIN}/sub/4`, `${ORIGIN}/sub/5`]);
});

test('a URL whose DevTools and NetLog counts differ gives no pair, and its requests are excluded', () => {
  const requests = [
    { href: CLOCK_DOCUMENT, requestType: 'main frame', begin: 1000, method: GET },
    { href: `${ORIGIN}/sub/0`, requestType: 'other', begin: 1100, method: GET },
    { href: `${ORIGIN}/sub/2`, requestType: 'other', begin: 1200, method: GET },
  ];
  const devtoolsNavigations = [{
    loaderId: 'loader',
    requests: [
      { requestId: 'doc', loaderId: 'loader', href: CLOCK_DOCUMENT, type: 'Document', startMs: 999.5, endMs: 1100 },
      { requestId: 'a', loaderId: 'loader', href: `${ORIGIN}/sub/0`, type: 'Other', startMs: 1099.5, endMs: 1101 },
      { requestId: 'b', loaderId: 'loader', href: `${ORIGIN}/sub/0`, type: 'Other', startMs: 1150, endMs: 1160 },
      { requestId: 'c', loaderId: 'loader', href: `${ORIGIN}/sub/1`, type: 'Other', startMs: 1160, endMs: 1170 },
    ],
  }];
  const [clock] = clocksOf({ requests, devtoolsNavigations });
  // sub/0 has two DevTools requests and one NetLog request, and sub/1 has one DevTools request and no NetLog request.
  // Both URLs are unequal, so only the document pairs. The three DevTools requests of the two URLs are excluded.
  assert.deepEqual(clock.pairs.map((pair) => pair.href), [CLOCK_DOCUMENT]);
  assert.equal(clock.pairCount, 1);
  assert.equal(roundedMs(clock.offsetMs), 0.5);
  assert.equal(clock.excludedRequestCount, 3);
});

test('the document pairs with its navigation even when its URL has a second NetLog request', () => {
  const requests = [
    { href: CLOCK_DOCUMENT, requestType: 'main frame', begin: 1000, method: GET },
    { href: CLOCK_DOCUMENT, requestType: 'other', begin: 1100, method: GET },
  ];
  const devtoolsNavigations = [{
    loaderId: 'loader',
    requests: [
      { requestId: 'doc', loaderId: 'loader', href: CLOCK_DOCUMENT, type: 'Document', startMs: 999.5, endMs: 1100 },
    ],
  }];
  const [clock] = clocksOf({ requests, devtoolsNavigations });
  assert.deepEqual(clock.pairs.map((pair) => pair.href), [CLOCK_DOCUMENT]);
  assert.equal(roundedMs(clock.offsetMs), 0.5);
  assert.equal(clock.excludedRequestCount, 0);
});

test('a navigation with fewer than three pairs stops the load by name and writes its clock dump', () => {
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
  ]);
  const traces = devtoolsNavigationsOf(netlog);
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gate-dump-test-'));
  try {
    const counting = { origin: ORIGIN, documentPath: '/', counted: ['/'], background: [] };
    assert.throws(
      () => readColdSession(dir, netlog, traces, counting, FIXTURE_HOST),
      /navigation 0 in netlog-synthetic-chat-cold-0\.json has 2 pairs, fewer than 3/,
    );
    const dumps = fs.readdirSync(dir).filter((name) => name.startsWith('gate-dump-'));
    assert.deepEqual(dumps, ['gate-dump-synthetic-chat-cold-0-nav0-clock.json']);
    const dump = JSON.parse(fs.readFileSync(path.join(dir, dumps[0]), 'utf8'));
    assert.equal(dump.gate, 'clock');
    assert.equal(dump.clock_loads[0].pair_count, 2);
    assert.equal(dump.host_loadavg_1m, 1.25);
    assert.equal(dump.other_trial_serve_running, true);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The clock fixtures, projected from the NetLog captures and gate dumps by project-clock-fixture.mjs: the failing
// navigations of the clock validation (repeat 5, 7 and 8), the base loads of repeat 3 and 6 (baseline 2b627d0a), and
// one synthetic shift of a real load. The fixtures keep no host state, so the test supplies FIXTURE_HOST, as the
// existing evidence tests do.
const CLOCK_FIXTURES = fileURLToPath(new URL('./fixtures/clock/', import.meta.url));
const clockFixtureOf = (name) => JSON.parse(fs.readFileSync(path.join(CLOCK_FIXTURES, name), 'utf8'));

// The clock check of a fixture's navigations through verifyClockOffsets, as the driver runs it on each run.
// It adds the load rows the check wrote to `deltaRows`, and it throws the check's refusal.
function clockRowsOf(fixture, dir, deltaRows = []) {
  const file = path.join(dir, `netlog-${EVIDENCE_LABEL}-${EVIDENCE_PAGE}-cold-0.json`);
  fs.writeFileSync(file, JSON.stringify(fixture.netlog));
  verifyClockOffsets([{
    kind: 'cold', file, traces: fixture.navigations.map((trace) => ({ ...trace, host: FIXTURE_HOST })),
  }], {
    page: EVIDENCE_PAGE,
    label: EVIDENCE_LABEL,
    outDir: dir,
    counting: { origin: fixture.origin, documentPath: fixture.documentPath, counted: [], background: [] },
    deltaRows,
  });
  return deltaRows;
}

test('the six pass fixtures match their medians to 0.001 ms and pass the clock gate', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'clock-fixture-test-'));
  try {
    // The medians and pair counts (the document included) of each navigation, as project-clock-fixture.mjs computes
    // them from the recorded captures and gate dumps.
    const expected = {
      'repeat-5.json': [[0.097, 27], [0.514, 20]],
      'repeat-7-nav1.json': [[1.319, 20]],
      'repeat-8-nav1.json': [[0.682, 18]],
      'base-repeat-3-nav1.json': [[0.533, 18]],
      'base-repeat-6-nav1.json': [[0.54, 16]],
    };
    for (const [name, navigations] of Object.entries(expected)) {
      const rows = clockRowsOf(clockFixtureOf(name), dir);
      assert.deepEqual(rows.map((row) => row.pair_count), navigations.map(([, count]) => count), name);
      rows.forEach((row, index) => {
        const where = `${name} navigation ${row.navigation}`;
        const [median] = navigations[index];
        assert.ok(Math.abs(row.median_offset_ms - median) <= 0.001, `${where}: median ${row.median_offset_ms}`);
        assert.ok(Math.abs(row.median_offset_ms) <= DEVTOOLS_CLOCK_TOLERANCE_MS, where);
        assert.ok(row.pair_count >= MIN_CLOCK_PAIRS, where);
      });
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a passing run writes each navigation\'s median, pair count, document excess and pairs beyond 3 ms', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'clock-fixture-test-'));
  try {
    writeMatchingDeltas(dir, EVIDENCE_LABEL, clockRowsOf(clockFixtureOf('repeat-5.json'), dir));
    const written = JSON.parse(fs.readFileSync(path.join(dir, 'matching-deltas-synthetic.json'), 'utf8'));
    assert.deepEqual(written.rows.map((row) => row.record), ['load', 'load']);
    const [first, second] = written.rows;
    assert.equal(first.navigation, 0);
    assert.equal(first.pair_count, 27);
    assert.equal(first.excluded_request_count, 0);
    // The document's 4.060 ms sits 3.963 ms above the median; no other pair lies beyond 3 ms of it.
    assert.deepEqual(first.pairs_over_3ms.map((pair) => pair.url_path), ['/']);
    assert.equal(second.navigation, 1);
    assert.ok(Math.abs(second.median_offset_ms - 0.514) <= 0.001);
    assert.equal(second.pair_count, 20);
    assert.equal(second.document_excess_ms, 10.061);
    assert.equal(second.excluded_request_count, 7);
    assert.equal(second.host_loadavg_1m, 1.25);
    assert.equal(second.other_trial_serve_running, true);
    // The document and four other pairs lie beyond 3 ms of the median; the marked library's pair is one of them. The
    // recorded fixture holds that library under the URL it had when recorded, so the test reads the path from the pair.
    const pairPaths = second.pairs_over_3ms.map((pair) => pair.url_path);
    const marked = pairPaths.find((urlPath) => urlPath.startsWith('/static/vendor/marked-'));
    assert.deepEqual(pairPaths.sort(), [
      '/', '/api/cron/tasks', '/npm/katex@0.16.21/dist/katex.min.css', '/npm/katex@0.16.21/dist/katex.min.js', marked,
    ]);
    assert.ok(second.pairs_over_3ms.some((pair) => (
      pair.url_path === marked && pair.raw_delta_ms === -1408.921 && pair.method === 'GET'
    )));
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a 2.5 ms shift of every NetLog begin refuses the clock gate, and its dump names the host state', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'clock-fixture-test-'));
  try {
    const fixture = clockFixtureOf('repeat-7-nav1-synthetic-shift-of-real-load-2.5ms.json');
    const deltaRows = [];
    assert.throws(
      () => clockRowsOf(fixture, dir, deltaRows),
      /cold navigation 0 in netlog-synthetic-chat-cold-0\.json: median 3\.819 ms over 20 pairs/,
    );
    // The refused run still writes its load row: the matching-delta file holds the clock it measured, not no rows.
    writeMatchingDeltas(dir, EVIDENCE_LABEL, deltaRows);
    const written = JSON.parse(fs.readFileSync(path.join(dir, 'matching-deltas-synthetic.json'), 'utf8'));
    assert.deepEqual(written.rows.map((row) => row.record), ['load']);
    assert.equal(written.rows[0].pair_count, 20);
    assert.equal(written.rows[0].host_loadavg_1m, 1.25);
    const dumps = fs.readdirSync(dir).filter((name) => name.startsWith('gate-dump-'));
    assert.deepEqual(dumps, ['gate-dump-synthetic-chat-cold-0-nav0-clock.json']);
    const dump = JSON.parse(fs.readFileSync(path.join(dir, dumps[0]), 'utf8'));
    assert.equal(dump.gate, 'clock');
    assert.equal(dump.host_loadavg_1m, 1.25);
    assert.equal(dump.other_trial_serve_running, true);
    assert.equal(dump.clock_loads.length, 1);
    assert.ok(Math.abs(dump.clock_loads[0].median_offset_ms - 3.819) <= 0.001);
    assert.equal(dump.clock_loads[0].pair_count, 20);
    assert.equal(dump.clock_loads[0].excluded_request_count, 8);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The pooled clock. A navigation with fewer than MIN_CLOCK_PAIRS pairs takes the median raw delta of every pair in its
// netlog file. `rawDeltaRows[n]` holds navigation n's raw start deltas (NetLog begin minus DevTools start, in ms), its
// Document first. Navigation n's Document begins at 1000 + 1000 n ms, and its sub-requests begin every 10 ms from 100
// ms after it, each on its own URL. The DevTools trace of each request starts and ends its raw delta before NetLog's
// times.
function pooledFixtureOf(rawDeltaRows) {
  const requests = rawDeltaRows.flatMap((rawDeltas, navigation) => {
    const begin = 1000 + navigation * 1000;
    return rawDeltas.map((_, index) => (index === 0
      ? { path: '/', begin, end: begin + 50 }
      : { path: `/sub/${navigation}-${index}`, begin: begin + 100 + index * 10, end: begin + 105 + index * 10 }));
  });
  const netlog = netlogOf(requests);
  const navigations = devtoolsNavigationsOf(netlog).map((trace, navigation) => ({
    ...trace,
    requests: trace.requests.map((request, index) => {
      const raw = rawDeltaRows[navigation][index];
      return { ...request, startMs: request.startMs - raw, endMs: request.endMs - raw };
    }),
  }));
  return { origin: ORIGIN, documentPath: '/', netlog, navigations };
}

test('a navigation with fewer than three pairs takes the pooled offset of its netlog, and the gate passes it', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pooled-clock-test-'));
  try {
    // Navigation 0 has four pairs and navigations 1 and 2 have two each. The eight pairs pool to a median of 0.25 ms,
    // and navigation 1's own median is 0 ms, so its matching offset shows which one it used.
    const fixture = pooledFixtureOf([[0.2, 0.1, 0.3, 0.4], [0.5, -0.5], [0.6, -0.2]]);
    const rows = clockRowsOf(fixture, dir);
    assert.deepEqual(rows.map((row) => row.pair_count), [4, 2, 2]);
    assert.deepEqual(rows.map((row) => row.offset_source), ['own', 'pooled', 'pooled']);
    assert.deepEqual(rows.map((row) => row.pooled_pair_count), [8, 8, 8]);
    const clocks = clockOffsetsOf(requestsOf(fixture.netlog), {
      origin: ORIGIN, documentPath: '/', devtoolsNavigations: fixture.navigations,
    });
    assert.equal(roundedMs(clocks[1].offsetMs), 0.25);
    assert.equal(roundedMs(clocks[1].ownOffsetMs), 0);
    // The document of navigation 1 matches its DevTools request with the pooled offset, and its row says so.
    const { matches } = readLoadFromNetlog(fixture.netlog, {
      origin: ORIGIN, documentPath: '/', counted: ['/'], background: [], load: 1,
      devtoolsNavigations: fixture.navigations, clockToleranceMs: DEVTOOLS_CLOCK_TOLERANCE_MS,
    });
    assert.equal(matches[0].match, 'matched');
    assert.equal(roundedMs(matches[0].navigation_offset_ms), 0.25);
    assert.equal(matches[0].offset_source, 'pooled');
    assert.equal(matches[0].pooled_pair_count, 8);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a pooled navigation with an own pair more than 3 ms from the pooled offset is refused by name', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pooled-clock-test-'));
  try {
    // The same shape, with navigation 1's second pair at 4.5 ms. The eight pairs pool to 0.35 ms, so that pair lies
    // 4.150 ms from the pooled offset.
    assert.throws(() => clockRowsOf(pooledFixtureOf([[0.2, 0.1, 0.3, 0.4], [0.5, 4.5], [0.6, -0.2]]), dir), (error) => {
      assert.match(error.message, /cold navigation 1 in netlog-synthetic-chat-cold-0\.json has 2 pairs, fewer than 3/);
      assert.match(error.message, /localhost:8443\/sub\/1-1 GET has a raw delta of 4\.500 ms, 4\.150 ms/);
      assert.match(error.message, /pooled offset 0\.350 ms, beyond 3 ms/);
      // The message lists every navigation's clock after its failures; only navigation 1 fails.
      const [failures] = error.message.split('. Observed clocks:');
      assert.doesNotMatch(failures, /cold navigation [02] in/);
      return true;
    });
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a netlog whose navigations pool to fewer than three pairs is refused on the pooled count', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pooled-clock-test-'));
  try {
    assert.throws(
      () => clockRowsOf(pooledFixtureOf([[0.1], [0.2]]), dir),
      /the pooled offset of netlog-synthetic-chat-cold-0\.json rests on 2 pairs, fewer than 3/,
    );
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a pooled offset beyond the clock tolerance refuses the navigations that take it, by its median', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pooled-clock-test-'));
  try {
    // Four pairs of 2.4 to 2.7 ms pool to 2.550 ms: every own pair lies within 3 ms of it, and the offset does not.
    assert.throws(
      () => clockRowsOf(pooledFixtureOf([[2.5, 2.4], [2.6, 2.7]]), dir),
      /the pooled median 2\.550 ms over 4 pairs is beyond 2 ms/,
    );
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The base loads of repeat 3 and 6 pair only URLs whose DevTools and NetLog counts are equal. The test counts the
// unequal URLs from the fixture's own requests, leaves the document out, and checks that no unequal URL is a pair.
test('the base loads pair only URLs with equal DevTools and NetLog counts, plus the document', () => {
  const cases = [
    { name: 'base-repeat-3-nav1.json', pairCount: 18, excluded: 9, median: 0.533 },
    { name: 'base-repeat-6-nav1.json', pairCount: 16, excluded: 11, median: 0.54 },
  ];
  for (const { name, pairCount, excluded, median } of cases) {
    const fixture = clockFixtureOf(name);
    const requests = requestsOf(fixture.netlog);
    const [clock] = clockOffsetsOf(requests, {
      origin: fixture.origin, documentPath: fixture.documentPath, devtoolsNavigations: fixture.navigations,
    });
    const documentHref = new URL(fixture.documentPath, fixture.origin).href;
    const [navigation] = fixture.navigations;
    const isNavigation = (request) => request.href === documentHref && request.requestType === 'main frame';
    const sent = navigation.requests.filter((request) => request.type !== 'Document');
    const netlog = requests.filter((request) => !isNavigation(request));
    const unequal = new Set(sent.map((request) => request.href).concat(netlog.map((request) => request.href))
      .filter((href) => sent.filter((request) => request.href === href).length
        !== netlog.filter((request) => request.href === href).length));
    assert.equal(clock.pairCount, pairCount, name);
    assert.equal(clock.excludedRequestCount, excluded, name);
    assert.ok(Math.abs(clock.offsetMs - median) <= 0.001, name);
    assert.equal(clock.pairs[0].href, documentHref, name);
    assert.ok(unequal.size > 0, name);
    for (const pair of clock.pairs.slice(1)) {
      assert.ok(!unequal.has(pair.href), `${name}: ${pair.href} has unequal counts but is a pair`);
    }
  }
});

// The loader scope. A navigation counts only the DevTools requests of its own main-frame loader. Each recorded warm
// session of the chat page is a fixture of navigations 0 to 2 (fixtures/loader-scope/): its NetLog URL requests in
// those windows, its DevTools requests with their loader ids, and the page's fetch list. Session identifiers use stable
// redacted-N placeholders, the port is 8443, and the WebSocket token parameter is removed. The earlier loader's
// requests that DevTools never ended are the ones named here:
// record A's navigation 1 holds 303964.48 and its navigation 2 holds 303964.117; record B's navigation 1 holds
// 158601.51 and 158601.53. The fixtures keep no DevTools response status. A static file that a service worker or the
// cache answered has a headerless NetLog answer, so the counted list of these tests is the document and the API
// requests: the static files and the voice prefetch are left out.
const LOADER_FIXTURES = fileURLToPath(new URL('./fixtures/loader-scope/', import.meta.url));
const loaderScopeOf = (name) => JSON.parse(fs.readFileSync(path.join(LOADER_FIXTURES, name), 'utf8'));
const apiCountedOf = (fixture) => fixture.fetch_list.map((item) => item.path)
  .filter((item) => !item.startsWith('/static/'));

// Reads the warm loads of one netlog through the driver's sample reader, with its side output's matching deltas in
// `deltaRows`. A refusal throws; the rows it has written stay in `deltaRows`.
function readWarmLoads({ origin, documentPath, netlog, navigations }, loads, counted, deltaRows) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'loader-scope-test-'));
  try {
    const file = path.join(dir, `netlog-${EVIDENCE_LABEL}-${EVIDENCE_PAGE}-warm-0.json`);
    fs.writeFileSync(file, JSON.stringify(netlog));
    const traces = navigations.map((navigation) => ({ ...navigation, host: FIXTURE_HOST }));
    const run = { kind: 'warm', file, traces, loads };
    const counting = { origin, documentPath, counted, background: [] };
    verifyClockOffsets([run], { page: EVIDENCE_PAGE, label: EVIDENCE_LABEL, outDir: dir, counting, deltaRows });
    return readPageSamples({
      page: EVIDENCE_PAGE, label: EVIDENCE_LABEL, outDir: dir, counting, runs: [run], deltaRows,
    }).warm;
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

// The side output's rows for requests of an earlier loader, one row each, in the fields the tests compare.
const oldLoaderRowsOf = (deltaRows) => deltaRows.filter((row) => row.record === 'excluded-loader-request')
  .map(({
    navigation, url_path: urlPath, request_id: requestId, loader_id_suffix: loader,
    netlog_source_id: source, netlog_end_state: end,
  }) => ({ navigation, urlPath, requestId, loader, source, end }));
// The loader-scope fixtures hold no send-header events, so isPreloadLeg cannot mark the document's first NetLog request
// as a navigation-preload leg. That request has response headers and no body bytes; the document's second NetLog
// request reads its body. Both lie in the document's own window, so the start-order rule refuses the navigation on the
// counts before the navigation's API requests are paired.
// Each navigation below has a document with two NetLog candidates in its own window: one main-frame request and one
// other loader's. The document's span has one DevTools request and two candidates, so it pairs nothing, and the load
// goes on. The counted requests of the navigation pair in their own spans, so every counted row is paired.
const pairedRowsOf = (fixture, load) => {
  const deltaRows = [];
  readWarmLoads(fixture, [load], apiCountedOf(fixture), deltaRows);
  assert.ok(deltaRows.length > 0);
  assert.deepEqual(deltaRows.filter((row) => row.record === 'request' && row.unpaired !== undefined), []);
  return deltaRows;
};

test('record B, navigation 1: the document span pairs nothing, and the load goes on', () => {
  pairedRowsOf(loaderScopeOf('record-b-chat-warm.json'), 1);
});

test('record A, navigation 1: the document span pairs nothing, and the load goes on', () => {
  pairedRowsOf(loaderScopeOf('record-a-chat-warm.json'), 1);
});

test('record A, navigation 2: the navigation 1 document span pairs nothing, and the load goes on', () => {
  pairedRowsOf(loaderScopeOf('record-a-chat-warm.json'), 2);
});

// Record A's navigation 1 has two explain.js requests of its own loader, 303964.69 and 303964.75, each within 3 ms of
// both NetLog requests of its URL (sources 212 and 215). Their own start-order span has equal counts, so the explain
// status requests pair in start order, whatever the document's span pairs.
test('record A, navigation 1: the explain requests pair in their own span, and the document span pairs nothing', () => {
  const deltaRows = pairedRowsOf(loaderScopeOf('record-a-chat-warm.json'), 1);
  const explainRows = deltaRows.filter((row) => row.record === 'request' && row.url.includes('/explain/'));
  assert.ok(explainRows.length > 0);
  assert.ok(explainRows.every((row) => row.unpaired === undefined));
});

test('a counted request of the navigation with no end event refuses the load, and the refusal names it', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 180, filtered: 359 },
    { path: '/static/app.js', begin: 120, end: 300, filtered: 300 },
  ]);
  const [trace] = devtoolsNavigationsOf(netlog);
  trace.requests.find((request) => request.href === `${ORIGIN}/static/app.js`).endMs = null;
  assert.throws(() => pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js'], background: [], load: 0,
    devtoolsNavigations: [trace],
  }), (error) => error.gate?.kind === 'match' && error.message.includes('/static/app.js')
    && error.message.includes('has no end event') && error.message.includes('navigation 0'));
});

test('an earlier loader\'s request with no NetLog answer is listed with no NetLog result, and is not counted', () => {
  const netlog = netlogOf([
    { path: '/', begin: 100, end: 180, filtered: 359 },
    { path: '/static/a.js', begin: 120, end: 200, filtered: 40 },
    { path: '/static/b.js', begin: 130, end: 210, filtered: 50 },
    { path: '/', begin: 400, end: 480, filtered: 359 },
    { path: '/static/a.js', begin: 420, end: 500, filtered: 40 },
    { path: '/static/b.js', begin: 430, end: 510, filtered: 50 },
  ]);
  const navigations = devtoolsNavigationsOf(netlog);
  // An unanswered request of navigation 0's loader, in navigation 1's DevTools trace, with no NetLog request at all.
  navigations[1].requests.push({
    requestId: 'stale-api', loaderId: navigations[0].loaderId, href: `${ORIGIN}/api/stale`, method: GET, type: 'XHR',
    startMs: 450, endMs: null, status: null, fromServiceWorker: false, serviceWorkerResponseSource: null,
    fromDiskCache: false, fromPrefetchCache: false, servedFromCache: false, finished: false, failed: false,
  });
  const deltaRows = [];
  const [sample] = readWarmLoads({ origin: ORIGIN, documentPath: '/', netlog, navigations }, [1],
    ['/', '/static/a.js', '/static/b.js'], deltaRows);
  // Navigation 1 ends with its last counted request at 510 ms, from its start at 400 ms; the stale request adds
  // nothing.
  assert.equal(sample.interval_ms, 110);
  assert.equal(sample.bytes, 359 + 40 + 50);
  assert.deepEqual(oldLoaderRowsOf(deltaRows), [{
    navigation: 1, urlPath: '/api/stale', requestId: 'stale-api', loader: 'loader-0', source: null, end: null,
  }]);
});
