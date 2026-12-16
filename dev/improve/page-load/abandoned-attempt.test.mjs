// Tests of the abandoned-attempt rule (abandoned-attempt.mjs, applied by devtools-netlog-correlation.mjs and read by
// netlog-page-load-interval.mjs). fixtures/abandoned-attempt/font-case.json is cut from the recorded font case: the
// NetLog attempt that ended with no status and no body, and the attempt that carries the 200 140 ms later.
//
//   F1: the recorded font case pairs with the attempt that carries the body; its abandoned attempt counts as one pair,
//       and its bytes are wire bytes of the load. The base refuses this load with the cached-answer refusal.
//   R1: no later attempt: the pairing keeps the abandoned attempt, and the load refuses.
//   R2: two later attempts in the DevTools span: the pairing keeps the abandoned attempt, and the load refuses.
//   R3: a later attempt with another status: the pairing keeps the abandoned attempt, and the load refuses.
//   C1: two DevTools fetches of one URL share one abandoned attempt and one later attempt: neither pairs with the
//       later attempt, so the rule cannot pair two fetches of one URL with one attempt.
//   C2: a fetch of the same URL from another loader whose span holds the later attempt blocks the pair, finished or
//       not, so the rule cannot pair a fetch with an attempt that another loader's fetch may own.
//   C3: another loader's fetch of the same URL that ends before the later attempt does not block the pair.
//
//   node --test dev/improve/page-load/abandoned-attempt.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { clockOffsetsOf, pairingOf } from './devtools-netlog-correlation.mjs';
import { readLoadFromNetlog, requestsOf } from './netlog-page-load-interval.mjs';

const FIXTURE = fileURLToPath(new URL('./fixtures/abandoned-attempt/font-case.json', import.meta.url));
const fixture = JSON.parse(fs.readFileSync(FIXTURE, 'utf8'));
const { origin, documentPath, fontPath } = fixture;
const FONT_HREF = new URL(fontPath, origin).href;
const DOCUMENT_HREF = new URL(documentPath, origin).href;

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

// A netlog of the fixture's NetLog requests, written in the event shapes that Chrome writes. A status of null is an
// answer with no response headers, and the request's filtered bytes are read at its end.
function netlogOf(requests) {
  const events = [];
  requests.forEach((request, index) => {
    const source = { id: index + 1, type: 5 };
    const type = request.type ?? (request.path === documentPath ? 'main frame' : 'other');
    const mediaType = request.path === documentPath ? 'text/html; charset=utf-8' : 'font/woff2';
    events.push({
      source, type: 1, phase: 1, time: String(request.begin), params: { url: new URL(request.path, origin).href },
    });
    events.push({
      source, type: 6, phase: 1, time: String(request.begin), params: { method: 'GET', request_type: type },
    });
    if (request.status !== null) {
      events.push({
        source, type: 2, phase: 0, time: String(request.begin),
        params: { headers: [`HTTP/1.1 ${request.status}`, `content-type: ${mediaType}`] },
      });
    }
    events.push({ source, type: 4, phase: 0, time: String(request.end), params: { byte_count: request.filtered } });
    events.push({ source, type: 1, phase: 2, time: String(request.end), params: {} });
  });
  return { constants: CONSTANTS, events, polledData: {} };
}

const fontDevtoolsRequest = (requestId, overrides = {}) => ({
  requestId, href: FONT_HREF, method: 'GET', type: 'Font', loaderId: 'L1', startMs: fixture.font.startMs,
  endMs: fixture.font.endMs, status: fixture.font.status, finished: true, failed: false, fromServiceWorker: false,
  fromDiskCache: false, fromPrefetchCache: false, servedFromCache: false, serviceWorkerResponseSource: null,
  ...overrides,
});

// The DevTools navigation of the fixture: its document and the given font requests, under one loader.
function traceOf(fonts = [fontDevtoolsRequest(fixture.font.requestId)]) {
  const document = {
    requestId: fixture.document.requestId, href: DOCUMENT_HREF, method: 'GET', type: 'Document', loaderId: 'L1',
    startMs: fixture.document.startMs, endMs: fixture.document.endMs, status: fixture.document.status, finished: true,
    failed: false, fromServiceWorker: false, fromDiskCache: false, fromPrefetchCache: false, servedFromCache: false,
    serviceWorkerResponseSource: null,
  };
  return { loaderId: 'L1', requests: [document, ...fonts] };
}

// The NetLog requests of the fixture, with the extra or replaced font requests given.
function netlogRequestsOf(fontRequests = null) {
  const document = fixture.netlogRequests[0];
  const fonts = fontRequests ?? fixture.netlogRequests.slice(1);
  return [document, ...fonts];
}

// The NetLog requests of a netlog built from the given requests, read by the request reader and the clock.
function correlationOf(netlogRequests, devtoolsNavigations) {
  const requests = requestsOf(netlogOf(netlogRequests)).sort((a, b) => a.begin - b.begin);
  const clocks = clockOffsetsOf(requests, { origin, documentPath, devtoolsNavigations });
  return { requests, clocks };
}

const readOf = (netlogRequests, devtoolsNavigations) => readLoadFromNetlog(netlogOf(netlogRequests), {
  origin, documentPath, counted: [documentPath, fontPath], background: [], load: 0, devtoolsNavigations,
  clockToleranceMs: 2,
});

// The NetLog font requests of the fixture: the abandoned attempt A and the attempt B that carries the 200.
const [ABANDONED, CARRIES_BODY] = fixture.netlogRequests.slice(1);

test('F1: the recorded font case pairs with the attempt that carries the body, and counts the abandoned one', () => {
  const trace = traceOf();
  const { requests, clocks } = correlationOf(netlogRequestsOf(), [trace]);
  const font = trace.requests[1];
  const pairing = pairingOf(font, requests, clocks[0], trace);
  assert.equal(pairing.netlogRequest.begin, CARRIES_BODY.begin);
  assert.equal(pairing.netlogRequest.status, 200);
  assert.equal(pairing.abandonedAttempt.begin, ABANDONED.begin);
  assert.equal(pairing.candidateCount, 2);

  const { sample, matches } = readOf(netlogRequestsOf(), [trace]);
  assert.equal(sample.abandoned_attempt_pairs, 1);
  assert.equal(matches[1].netlog_begin_ms, CARRIES_BODY.begin);
  assert.equal(matches[1].match, 'matched');
  // The load's bytes: the document's and the body attempt's, and the abandoned attempt's, which has no body.
  assert.equal(sample.bytes, fixture.netlogRequests[0].filtered + CARRIES_BODY.filtered);
});

test('R1: with no later attempt the pairing keeps the abandoned attempt, and the load refuses', () => {
  const netlogRequests = netlogRequestsOf([ABANDONED]);
  const trace = traceOf();
  const { requests, clocks } = correlationOf(netlogRequests, [trace]);
  const pairing = pairingOf(trace.requests[1], requests, clocks[0], trace);
  assert.equal(pairing.netlogRequest.begin, ABANDONED.begin);
  assert.equal(pairing.abandonedAttempt, null);
  assert.throws(() => readOf(netlogRequests, [trace]), (error) => error.gate?.kind === 'match');
});

test('R2: with two later attempts in the DevTools span, the abandoned attempt stays and the load refuses', () => {
  const second = { ...CARRIES_BODY, begin: 1145, end: 1150.9 };
  const netlogRequests = netlogRequestsOf([ABANDONED, CARRIES_BODY, second]);
  const trace = traceOf();
  const { requests, clocks } = correlationOf(netlogRequests, [trace]);
  const pairing = pairingOf(trace.requests[1], requests, clocks[0], trace);
  assert.equal(pairing.netlogRequest.begin, ABANDONED.begin);
  assert.equal(pairing.abandonedAttempt, null);
  assert.throws(() => readOf(netlogRequests, [trace]), (error) => error.gate?.kind === 'match');
});

test('R3: a later attempt with another status keeps the abandoned attempt, and the load refuses', () => {
  const notFound = { ...CARRIES_BODY, status: 404 };
  const netlogRequests = netlogRequestsOf([ABANDONED, notFound]);
  const trace = traceOf();
  const { requests, clocks } = correlationOf(netlogRequests, [trace]);
  const pairing = pairingOf(trace.requests[1], requests, clocks[0], trace);
  assert.equal(pairing.netlogRequest.begin, ABANDONED.begin);
  assert.equal(pairing.abandonedAttempt, null);
  assert.throws(() => readOf(netlogRequests, [trace]), (error) => error.gate?.kind === 'match');
});

test('C1: two fetches of one URL that share one abandoned attempt never pair with it', () => {
  const netlogRequests = netlogRequestsOf();
  const first = fontDevtoolsRequest('F1');
  const second = fontDevtoolsRequest('F2');
  const trace = traceOf([first, second]);
  const { requests, clocks } = correlationOf(netlogRequests, [trace]);
  for (const devtoolsRequest of [first, second]) {
    const pairing = pairingOf(devtoolsRequest, requests, clocks[0], trace);
    assert.equal(pairing.netlogRequest.begin, ABANDONED.begin, `${devtoolsRequest.requestId} pairs with its attempt`);
    assert.equal(pairing.abandonedAttempt, null);
  }
  assert.throws(() => readOf(netlogRequests, [trace]), (error) => error.gate?.kind === 'match');
});

test('C2: another loader\'s fetch of the same URL whose span holds the later attempt blocks the pair', () => {
  // The other loader's fetch ends at 1160, or never ends; either way it can own the attempt that begins at 1140.31.
  for (const endMs of [1160, null]) {
    const netlogRequests = netlogRequestsOf();
    const other = fontDevtoolsRequest('O1', { loaderId: 'L0', startMs: 1130, endMs });
    const trace = traceOf([fontDevtoolsRequest(fixture.font.requestId), other]);
    const { requests, clocks } = correlationOf(netlogRequests, [trace]);
    const pairing = pairingOf(trace.requests[1], requests, clocks[0], trace);
    assert.equal(pairing.netlogRequest.begin, ABANDONED.begin, `end ${endMs}: pairs with the abandoned attempt`);
    assert.equal(pairing.abandonedAttempt, null, `end ${endMs}: the later attempt is not paired`);
    assert.throws(() => readOf(netlogRequests, [trace]), (error) => error.gate?.kind === 'match');
  }
});

test('C3: another loader\'s fetch of the same URL that ends before the later attempt does not block the pair', () => {
  const other = fontDevtoolsRequest('O1', { loaderId: 'L0', startMs: 1000, endMs: 1100 });
  const trace = traceOf([fontDevtoolsRequest(fixture.font.requestId), other]);
  const { requests, clocks } = correlationOf(netlogRequestsOf(), [trace]);
  const pairing = pairingOf(trace.requests[1], requests, clocks[0], trace);
  assert.equal(pairing.netlogRequest.begin, CARRIES_BODY.begin);
  assert.equal(pairing.abandonedAttempt.begin, ABANDONED.begin);
});
