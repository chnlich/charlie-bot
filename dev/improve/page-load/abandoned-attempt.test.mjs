// Tests of the abandoned-attempt rule (abandoned-attempt.mjs, applied by devtools-netlog-correlation.mjs and read by
// netlog-page-load-interval.mjs). fixtures/abandoned-attempt/font-case.json is cut from the recorded font case: the
// NetLog attempt that ended with no status and no body, and the attempt that carries the 200 140 ms later.
//
//   F1: the recorded font case pairs with the attempt that carries the body; its abandoned attempt counts as one pair,
//       and its bytes are wire bytes of the load. The base refuses this load with the cached-answer refusal.
//   R1: no later attempt: the pairing keeps the abandoned attempt, and the load refuses.
//   R2: two later attempts in the DevTools span: the pairing keeps the abandoned attempt, and the load goes on.
//   R3: a later attempt with another status: the pairing keeps the abandoned attempt, and the span goes on unrefused.
//   C1: two DevTools fetches of one URL share one abandoned attempt and one later attempt: neither pairs with the
//       later attempt, so the rule cannot pair two fetches of one URL with one attempt.
//   C2: a fetch of the same URL from another loader whose span holds the later attempt blocks the pair, finished or
//       not, so the rule cannot pair a fetch with an attempt that another loader's fetch may own; the span goes on.
//   C3: another loader's fetch of the same URL that ends before the later attempt does not block the pair.
//
// The recorded entries 175 and 176 of run f8-H-cold-0138 (fixtures/abandoned-attempt/font-case-unsent-error.json) carry
// the unsent-failure exclusion. Entry 175 failed with net error -400 and never sent its request, so the candidate rule
// leaves it out; entry 176 was sent and answered.
//
//   X1: entry 175 is excluded from the candidates and listed as excluded with its net error and the missing send event.
//   X2: entry 176 stays a candidate and pairs with the font as its only candidate.
//   X3: a request that sends and then fails stays a candidate.
//   X4: a DevTools request with no candidate left refuses the load with the match gate.
//   X5: an unsent failure inside the font's span does not block the pair: the later attempt pairs with the font.
//   X6: the load output's sample lists entry 175 as excluded, with its source id and reason.
//
//   node --test dev/improve/page-load/abandoned-attempt.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { candidatesOf, clockOffsetsOf, pairingOf } from './devtools-netlog-correlation.mjs';
import { readLoadFromNetlog, requestsOf } from './netlog-page-load-interval.mjs';
import { readPageSamples } from './pageloads.mjs';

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

test('F1: the font case pairs with the attempt that carries the body, and the abandoned one leaves the count', () => {
  const trace = traceOf();
  const { requests, clocks } = correlationOf(netlogRequestsOf(), [trace]);
  const font = trace.requests[1];
  const pairing = pairingOf(font, requests, clocks[0], trace);
  assert.equal(pairing.netlogRequest.begin, CARRIES_BODY.begin);
  assert.equal(pairing.netlogRequest.status, 200);
  assert.equal(pairing.abandonedAttempt.begin, ABANDONED.begin);
  assert.equal(pairing.candidateCount, 1);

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

test('R2: with two later attempts in the DevTools span, the abandoned attempt stays and the load goes on', () => {
  const second = { ...CARRIES_BODY, begin: 1145, end: 1150.9 };
  const netlogRequests = netlogRequestsOf([ABANDONED, CARRIES_BODY, second]);
  const trace = traceOf();
  const { requests, clocks } = correlationOf(netlogRequests, [trace]);
  // The abandoned attempt keeps the count, so one DevTools request faces three candidates and its span pairs nothing.
  const pairing = pairingOf(trace.requests[1], requests, clocks[0], trace);
  assert.equal(pairing.netlogRequest, null);
  assert.match(pairing.spanReason, /1 DevTools requests and 3 netlog candidates, so the counts differ/);

  // The span's group keeps its bytes and times, and the span pairs no abandoned attempt, so the load does not refuse.
  let read;
  assert.doesNotThrow(() => {
    read = readOf(netlogRequests, [trace]);
  }, 'R2: the count-mismatch span does not refuse the load');
  assert.equal(read.sample.abandoned_attempt_pairs, 0);
  assert.equal(read.matches[1].match, 'netlog-only');
  assert.equal(read.sample.bytes, fixture.netlogRequests[0].filtered + ABANDONED.filtered + CARRIES_BODY.filtered
    + second.filtered);
  assert.equal(read.sample.interval_ms, fixture.netlogRequests[0].end - fixture.netlogRequests[0].begin);
});

test('R3: a later attempt with another status keeps the abandoned attempt, and the count-mismatch span goes on', () => {
  const notFound = { ...CARRIES_BODY, status: 404 };
  const netlogRequests = netlogRequestsOf([ABANDONED, notFound]);
  const trace = traceOf();
  const { requests, clocks } = correlationOf(netlogRequests, [trace]);
  // The later attempt does not carry the status, so the abandoned attempt keeps the count and its span pairs nothing.
  const pairing = pairingOf(trace.requests[1], requests, clocks[0], trace);
  assert.equal(pairing.netlogRequest, null);
  assert.match(pairing.spanReason, /1 DevTools requests and 2 netlog candidates, so the counts differ/);

  // The span's group keeps its bytes and times whatever status its later attempt answers, so the load does not refuse.
  let read;
  assert.doesNotThrow(() => {
    read = readOf(netlogRequests, [trace]);
  }, 'R3: the count-mismatch span does not refuse the load for its 404 attempt');
  assert.equal(read.sample.abandoned_attempt_pairs, 0);
  assert.equal(read.matches[1].match, 'netlog-only');
  assert.equal(read.sample.bytes, fixture.netlogRequests[0].filtered + ABANDONED.filtered + notFound.filtered);
  assert.equal(read.sample.interval_ms, fixture.netlogRequests[0].end - fixture.netlogRequests[0].begin);
});

test('C1: two fetches of one URL that share one abandoned attempt pair in start order, and the load refuses', () => {
  const netlogRequests = netlogRequestsOf();
  const first = fontDevtoolsRequest('F1');
  const second = fontDevtoolsRequest('F2');
  const trace = traceOf([first, second]);
  const { requests, clocks } = correlationOf(netlogRequests, [trace]);
  // Each fetch reaches the abandoned attempt, so neither replaces it: the two candidates of each pair in start order.
  const firstPairing = pairingOf(first, requests, clocks[0], trace);
  assert.equal(firstPairing.netlogRequest.begin, ABANDONED.begin, 'F1 pairs with the first attempt in start order');
  assert.equal(firstPairing.abandonedAttempt, null);
  const secondPairing = pairingOf(second, requests, clocks[0], trace);
  assert.equal(secondPairing.netlogRequest.begin, CARRIES_BODY.begin, 'F2 pairs with the second attempt');
  assert.equal(secondPairing.abandonedAttempt, null);
  assert.throws(() => readOf(netlogRequests, [trace]), (error) => error.gate?.kind === 'match');
});

test('C2: another loader\'s fetch of the same URL blocks the pair, and the span goes on without refusal', () => {
  // The other loader's fetch ends at 1160, or never ends; either way it can own the attempt that begins at 1140.31.
  for (const endMs of [1160, null]) {
    const netlogRequests = netlogRequestsOf();
    const other = fontDevtoolsRequest('O1', { loaderId: 'L0', startMs: 1130, endMs });
    const trace = traceOf([fontDevtoolsRequest(fixture.font.requestId), other]);
    const { requests, clocks } = correlationOf(netlogRequests, [trace]);
    // The other loader's fetch blocks the replacement, so the abandoned attempt keeps the count and the span pairs
    // nothing, and its reason names both counts.
    const pairing = pairingOf(trace.requests[1], requests, clocks[0], trace);
    assert.equal(pairing.netlogRequest, null, `end ${endMs}: the other loader's fetch blocks the pair`);
    assert.match(pairing.spanReason, /1 DevTools requests and 2 netlog candidates, so the counts differ/);
    // The group total counts both candidates of the span: the attempt that the other loader's fetch may own, and the
    // later attempt. That attempt carries no bytes, so the candidates themselves show that it is counted. The span
    // pairs nothing, so the load does not refuse.
    assert.deepEqual(candidatesOf(trace.requests[1], requests, clocks[0], trace).map((request) => request.begin),
      [ABANDONED.begin, CARRIES_BODY.begin]);
    let read;
    assert.doesNotThrow(() => {
      read = readOf(netlogRequests, [trace]);
    }, `end ${endMs}: the count-mismatch span does not refuse the load`);
    assert.equal(read.sample.abandoned_attempt_pairs, 0);
    assert.equal(read.sample.bytes, fixture.netlogRequests[0].filtered + ABANDONED.filtered + CARRIES_BODY.filtered);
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

// The recorded entries 175 and 176 of run f8-H-cold-0138, from fixtures/abandoned-attempt/font-case-unsent-error.json.
// Each event carries its name, its phase and its net error when it has one; the fixture's provenance names the values
// that the matcher needs and the fixture does not hold.
const UNSENT_FIXTURE = fileURLToPath(
  new URL('./fixtures/abandoned-attempt/font-case-unsent-error.json', import.meta.url),
);
const unsent = JSON.parse(fs.readFileSync(UNSENT_FIXTURE, 'utf8'));
const [ENTRY_175, ENTRY_176] = unsent.entries;
const UNSENT_DOCUMENT_HREF = new URL(unsent.documentPath, unsent.origin).href;
const UNSENT_FONT_HREF = new URL(unsent.fontPath, unsent.origin).href;

// The navigation's document: a source that no recorded entry uses, with the fixture's times and status.
const DOCUMENT_SOURCE_ID = 100;
const DOCUMENT_ENTRY = {
  source_id: DOCUMENT_SOURCE_ID, method: 'GET', url_path: unsent.documentPath, begin_ms: unsent.document.startMs,
  end_ms: unsent.document.endMs, status: unsent.document.status,
  events: [
    { event: 'REQUEST_ALIVE', phase: 1 },
    { event: 'URL_REQUEST_START_JOB', phase: 1 },
    { event: 'HTTP_TRANSACTION_READ_RESPONSE_HEADERS', phase: 0 },
    { event: 'URL_REQUEST_JOB_FILTERED_BYTES_READ', phase: 0 },
    { event: 'REQUEST_ALIVE', phase: 2 },
  ],
};
// The answers that the synthetic requests carry: a sub-resource's request type and media type, and the document's.
const FONT_ANSWER = { requestType: 'other', mediaType: 'font/woff2' };
const DOCUMENT_ANSWER = { requestType: 'main frame', mediaType: 'text/html; charset=utf-8' };
const SEND_HEADER_EVENTS = new Set([
  'HTTP_TRANSACTION_SEND_REQUEST_HEADERS', 'HTTP_TRANSACTION_HTTP2_SEND_REQUEST_HEADERS',
]);

// The event names that the reader looks up, and every name that a recorded event carries, each with its own number.
const READER_EVENT_NAMES = [
  'REQUEST_ALIVE', 'URL_REQUEST_START_JOB', 'HTTP_TRANSACTION_READ_RESPONSE_HEADERS', 'URL_REQUEST_JOB_BYTES_READ',
  'URL_REQUEST_JOB_FILTERED_BYTES_READ', 'HTTP_TRANSACTION_SEND_REQUEST', ...SEND_HEADER_EVENTS,
];
const recordedNames = [DOCUMENT_ENTRY, ENTRY_175, ENTRY_176]
  .flatMap((entry) => entry.events.map((event) => event.event));
const RECORDED_CONSTANTS = {
  logEventTypes: Object.fromEntries([...new Set([...READER_EVENT_NAMES, ...recordedNames])]
    .map((name, index) => [name, index + 1])),
  logSourceType: { URL_REQUEST: 5 },
  logEventPhase: { PHASE_NONE: 0, PHASE_BEGIN: 1, PHASE_END: 2 },
};
const typeOf = (name) => RECORDED_CONSTANTS.logEventTypes[name];

// The params the reader reads from one recorded event: its net error when it has one, and the params of its name. The
// status line and the media type are the answer's synthetic values, and the byte counts are zero.
function paramsOf(event, entry, answer) {
  const params = event.net_error === undefined ? {} : { net_error: event.net_error };
  if (event.event === 'REQUEST_ALIVE' && event.phase === 1) {
    params.url = new URL(entry.url_path, unsent.origin).href;
  } else if (event.event === 'URL_REQUEST_START_JOB' && event.phase === 1) {
    Object.assign(params, { method: entry.method, request_type: answer.requestType });
  } else if (event.event === 'HTTP_TRANSACTION_READ_RESPONSE_HEADERS') {
    params.headers = [`HTTP/1.1 ${entry.status} OK`, `content-type: ${answer.mediaType}`];
  } else if (event.event === 'URL_REQUEST_JOB_FILTERED_BYTES_READ' || event.event === 'URL_REQUEST_JOB_BYTES_READ') {
    params.byte_count = 0;
  } else if (SEND_HEADER_EVENTS.has(event.event)) {
    params.headers = [];
  }
  return params;
}

// The NetLog events of one recorded entry, in order. An end event is timed at the entry's end, others at its begin.
function recordedEventsOf(entry, answer) {
  const source = { id: entry.source_id, type: RECORDED_CONSTANTS.logSourceType.URL_REQUEST };
  return entry.events.map((event) => ({
    source,
    type: typeOf(event.event),
    phase: event.phase,
    time: String(event.phase === 2 ? entry.end_ms : entry.begin_ms),
    params: paramsOf(event, entry, answer),
  }));
}

// The netlog of the given recorded requests, each an entry with the answer its requests carry.
const recordedNetlogOf = (requests) => ({
  constants: RECORDED_CONSTANTS,
  events: requests.flatMap(({ entry, answer }) => recordedEventsOf(entry, answer)),
  polledData: {},
});
const DOCUMENT = { entry: DOCUMENT_ENTRY, answer: DOCUMENT_ANSWER };
const fontRequest = (entry) => ({ entry, answer: FONT_ANSWER });

// A DevTools request of the recorded case, from the fixture's values under its masked origin.
function unsentDevtoolsOf(href, type, values) {
  return {
    requestId: values.requestId, href, method: 'GET', type, loaderId: 'L1', startMs: values.startMs,
    endMs: values.endMs, status: values.status, finished: true, failed: false, fromServiceWorker: false,
    fromDiskCache: false, fromPrefetchCache: false, servedFromCache: false, serviceWorkerResponseSource: null,
  };
}

// The DevTools navigation of the recorded case: its document and the given font requests, under one loader.
function unsentTraceOf(fonts = [unsentDevtoolsOf(UNSENT_FONT_HREF, 'Font', unsent.font)]) {
  const document = unsentDevtoolsOf(UNSENT_DOCUMENT_HREF, 'Document', unsent.document);
  return { loaderId: 'L1', requests: [document, ...fonts] };
}

// The NetLog requests and the clock offsets of a recorded netlog, read by the request reader and the clock check.
function unsentCorrelationOf(netlog, trace) {
  const requests = requestsOf(netlog).sort((a, b) => a.begin - b.begin);
  const clocks = clockOffsetsOf(requests, {
    origin: unsent.origin, documentPath: unsent.documentPath, devtoolsNavigations: [trace],
  });
  return { requests, clocks };
}

// The load of the recorded case, counted by its document and its font.
const unsentReadOf = (netlog, trace) => readLoadFromNetlog(netlog, {
  origin: unsent.origin, documentPath: unsent.documentPath, counted: [unsent.documentPath, unsent.fontPath],
  background: [], load: 0, devtoolsNavigations: [trace], clockToleranceMs: 2,
});

test('X1: entry 175 failed with net error -400 and never sent, so it is no candidate and is listed as excluded', () => {
  const netlog = recordedNetlogOf([DOCUMENT, fontRequest(ENTRY_175), fontRequest(ENTRY_176)]);
  const trace = unsentTraceOf();
  const { requests, clocks } = unsentCorrelationOf(netlog, trace);
  const failed = requests.find((request) => request.sourceId === ENTRY_175.source_id);
  assert.equal(failed.netError, -400);
  assert.equal(failed.sent, false);
  const candidates = candidatesOf(trace.requests[1], requests, clocks[0], trace);
  assert.deepEqual(candidates.map((request) => request.sourceId), [ENTRY_176.source_id]);

  const read = unsentReadOf(netlog, trace);
  assert.equal(read.excluded.length, 1);
  assert.equal(read.excluded[0].source_id, ENTRY_175.source_id);
  assert.match(read.excluded[0].reason, /-400/);
  assert.match(read.excluded[0].reason, /HTTP_TRANSACTION_SEND_REQUEST/);
});

test('X2: entry 176 was sent and answered, so it stays a candidate and pairs with the font', () => {
  const netlog = recordedNetlogOf([DOCUMENT, fontRequest(ENTRY_175), fontRequest(ENTRY_176)]);
  const trace = unsentTraceOf();
  const { requests, clocks } = unsentCorrelationOf(netlog, trace);
  const answered = requests.find((request) => request.sourceId === ENTRY_176.source_id);
  assert.equal(answered.netError, null);

  const pairing = pairingOf(trace.requests[1], requests, clocks[0], trace);
  assert.equal(pairing.netlogRequest.sourceId, ENTRY_176.source_id);
  assert.equal(pairing.candidateCount, 1);
  assert.equal(pairing.abandonedAttempt, null);

  const read = unsentReadOf(netlog, trace);
  assert.equal(read.sample.abandoned_attempt_pairs, 0);
  assert.equal(read.matches[1].match, 'matched');
  assert.equal(read.matches[1].netlog_begin_ms, ENTRY_176.begin_ms);
  assert.equal(read.matches[1].candidate_count, 1);
});

test('X3: a request that sends and then fails leaves the count when entry 176 replaces it, and stays otherwise', () => {
  // Entry 175 with its request sent: the two send events come before its end, which keeps net error -400.
  const sentThenFailed = {
    ...ENTRY_175,
    source_id: 3,
    events: [
      ...ENTRY_175.events.slice(0, -1),
      { event: 'HTTP_TRANSACTION_SEND_REQUEST', phase: 1 },
      { event: 'HTTP_TRANSACTION_SEND_REQUEST', phase: 2 },
      ENTRY_175.events.at(-1),
    ],
  };
  const netlog = recordedNetlogOf([DOCUMENT, fontRequest(sentThenFailed), fontRequest(ENTRY_176)]);
  const trace = unsentTraceOf();
  const { requests, clocks } = unsentCorrelationOf(netlog, trace);
  const failed = requests.find((request) => request.sourceId === 3);
  assert.equal(failed.netError, -400);
  assert.equal(failed.sent, true);
  const candidates = candidatesOf(trace.requests[1], requests, clocks[0], trace);
  assert.deepEqual(candidates.map((request) => request.sourceId), [ENTRY_176.source_id]);

  const read = unsentReadOf(netlog, trace);
  assert.deepEqual(read.excluded, []);
  // The sent request is an abandoned attempt that entry 176 replaces, so the pairing takes entry 176.
  assert.equal(read.sample.abandoned_attempt_pairs, 1);

  // With no later attempt, the sent request stays a candidate.
  const alone = unsentCorrelationOf(recordedNetlogOf([DOCUMENT, fontRequest(sentThenFailed)]), trace);
  const kept = candidatesOf(trace.requests[1], alone.requests, alone.clocks[0], trace);
  assert.deepEqual(kept.map((request) => request.sourceId), [3]);
});

test('X4: a DevTools request with no candidate left refuses the load with the match gate', () => {
  const netlog = recordedNetlogOf([DOCUMENT, fontRequest(ENTRY_175)]);
  const trace = unsentTraceOf();
  const { requests, clocks } = unsentCorrelationOf(netlog, trace);
  const pairing = pairingOf(trace.requests[1], requests, clocks[0], trace);
  assert.equal(pairing.candidateCount, 0);
  assert.equal(pairing.netlogRequest, null);
  assert.throws(() => unsentReadOf(netlog, trace), (error) => error.gate?.kind === 'match'
    && error.gate.href === UNSENT_FONT_HREF);
});

// An attempt of the font's URL that ended with no status and no body, as the abandoned attempt of font-case.json did.
// It begins 0.31 ms after the font's DevTools start, so it is the candidate that the later attempt replaces.
const ABANDONED_ENTRY = {
  source_id: 4, method: 'GET', url_path: unsent.fontPath, begin_ms: 1000.31, end_ms: 1000.9,
  events: [
    { event: 'REQUEST_ALIVE', phase: 1 },
    { event: 'URL_REQUEST_START_JOB', phase: 1 },
    { event: 'REQUEST_ALIVE', phase: 2 },
  ],
};

test('X5: an unsent failure inside the font span does not block the later attempt from pairing', () => {
  // Entry 175 moved to begin at 1050, inside the font's span and after the abandoned attempt. Were it a candidate, it
  // would be a second later attempt, and the pair would be refused.
  const unsentInSpan = { ...ENTRY_175, source_id: 3, begin_ms: 1050, end_ms: 1060 };
  const netlog = recordedNetlogOf([
    DOCUMENT, fontRequest(ABANDONED_ENTRY), fontRequest(unsentInSpan), fontRequest(ENTRY_176),
  ]);
  const trace = unsentTraceOf();
  const { requests, clocks } = unsentCorrelationOf(netlog, trace);
  assert.equal(requests.find((request) => request.sourceId === unsentInSpan.source_id).sent, false);

  const pairing = pairingOf(trace.requests[1], requests, clocks[0], trace);
  assert.equal(pairing.netlogRequest.sourceId, ENTRY_176.source_id);
  assert.equal(pairing.abandonedAttempt.sourceId, ABANDONED_ENTRY.source_id);
});

// The load output's sample record: the excluded requests of the load, each with its source id and reason, as the
// driver reads the netlog file.
test('X6: the load output lists entry 175 as excluded, with its source id and reason', () => {
  const netlog = recordedNetlogOf([DOCUMENT, fontRequest(ENTRY_175), fontRequest(ENTRY_176)]);
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'excluded-output-test-'));
  try {
    const file = path.join(dir, 'netlog-synthetic-chat-cold-0.json');
    fs.writeFileSync(file, JSON.stringify(netlog));
    const trace = { ...unsentTraceOf(), host: { loadavg_1m: 1.25, other_trial_serve_running: false } };
    const run = { kind: 'cold', file, traces: [trace], loads: [0] };
    const counting = {
      origin: unsent.origin, documentPath: unsent.documentPath, counted: [unsent.documentPath, unsent.fontPath],
      background: [],
    };
    const { cold: [sample] } = readPageSamples({
      page: 'chat', label: 'synthetic', outDir: dir, counting, runs: [run], deltaRows: [],
    });
    assert.equal(sample.excluded.length, 1);
    const [excluded] = sample.excluded;
    assert.deepEqual(Object.keys(excluded).sort(), ['reason', 'source_id']);
    assert.equal(excluded.source_id, ENTRY_175.source_id);
    assert.match(excluded.reason, /-400/);
    assert.match(excluded.reason, /HTTP_TRANSACTION_SEND_REQUEST/);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
