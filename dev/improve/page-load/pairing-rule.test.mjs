// Tests of the page-load pairing rule (pairing-rule.mjs, applied by devtools-netlog-correlation.mjs) on the warm-0
// navigations of round d4376c69. fixtures/pairing-rule/warm-0-navigations.json is cut from that run's record and its
// NetLog, not from a projection: a projection keeps no HTTP method, no navigation-preload header and no service-worker
// mark, so it cannot carry the rule. The fixture's provenance names the cut.
//
//   F1, navigation 1: the document pairs with NetLog source 204, its one candidate. Source 193 is its
//       navigation-preload leg, which the page never reads, so it is not a candidate.
//   F2, navigations 2 to 14: each document is a cached answer with zero candidates (13 of 13).
//   F3, F2 with the service-worker mark removed: each document refuses with the zero-candidate refusal text
//       (13 of 13).
//
// The cases call the correlation's own exports, which the base also has, so each case fails on the base by its
// assertion. They run with both switches at their default, 1; the switch reading is checked by a child process.
//   node --test dev/improve/page-load/pairing-rule.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import { spawnSync } from 'node:child_process';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { clockOffsetsOf, missReportOf, pairingOf } from './devtools-netlog-correlation.mjs';
import { requestsOf } from './netlog-page-load-interval.mjs';

const FIXTURE = fileURLToPath(new URL('./fixtures/pairing-rule/warm-0-navigations.json', import.meta.url));
const RULE_URL = new URL('./pairing-rule.mjs', import.meta.url).href;
const COVERED = Array.from({ length: 13 }, (_, index) => index + 2);
const CACHED = { cachedAnswer: true, candidateCount: 0 };
const ZERO_CANDIDATE_REFUSAL = /^the nearest netlog request for \S+ GET .* ms, outside the candidate window$/;
const PRELOAD = 'service-worker-navigation-preload';

const fixture = JSON.parse(fs.readFileSync(FIXTURE, 'utf8'));
const netlogRequests = fixture.netlog.requests.map((request) => ({
  sourceId: request.sourceId,
  href: request.href,
  requestType: request.requestType,
  method: request.method,
  begin: request.begin,
  end: request.end,
  sendHeaderNames: new Set(request.sendHeaderNames),
})).sort((a, b) => a.begin - b.begin);

// The DevTools trace of one navigation, as the page-load watch builds it. The document is the request whose id is its
// loader id, with the document URL. `dropMark` removes the service-worker mark from every request of the trace.
function traceOf(navigation, { dropMark }) {
  const documentHref = new URL(fixture.documentPath, fixture.origin).href;
  const loaderId = navigation.loaderId;
  return {
    loaderId,
    requests: navigation.requests.map((request) => ({
      requestId: request.request_id,
      loaderId: request.loader_id,
      href: new URL(request.url).href,
      method: request.method,
      type: request.request_id === loaderId && request.url === documentHref ? 'Document' : 'Other',
      startMs: request.start_ms,
      endMs: request.end_ms,
      fromServiceWorker: dropMark ? false : request.from_service_worker,
      fromDiskCache: request.from_disk_cache,
      finished: request.end_event === 'Network.loadingFinished',
      failed: request.end_event === 'Network.loadingFailed',
    })),
  };
}

const traces = fixture.devtoolsNavigations.map((navigation) => traceOf(navigation, { dropMark: false }));
const tracesWithoutMark = fixture.devtoolsNavigations.map((navigation) => traceOf(navigation, { dropMark: true }));

// The decision of a navigation's document as the correlation reports it: the source it pairs with, the cached answer,
// or the refusal text. The clock is the navigation's clock over every navigation of the run, as the driver computes it.
function documentDecisionOf(index, traceSet) {
  const clocks = clockOffsetsOf(netlogRequests, {
    origin: fixture.origin, documentPath: fixture.documentPath, devtoolsNavigations: traceSet,
  });
  const trace = traceSet[index];
  const document = trace.requests.find((request) => request.type === 'Document');
  const clock = clocks[index];
  let pairing;
  try {
    pairing = pairingOf(document, netlogRequests, clock, trace);
  } catch (error) {
    if (error.gate === undefined) throw error;
    return { refusal: error.message };
  }
  if (pairing.netlogRequest !== null) {
    return { source: pairing.netlogRequest.sourceId, candidateCount: pairing.candidateCount };
  }
  if (pairing.cachedAnswer === true) {
    return { cachedAnswer: true, candidateCount: pairing.candidateCount };
  }
  return { refusal: missReportOf(document, netlogRequests, clock) };
}

test('F1: navigation 1 of warm-0 pairs with source 204, its one candidate, not the preload leg 193', () => {
  assert.deepEqual(documentDecisionOf(1, traces), { source: 204, candidateCount: 1 });
});

test('F2: navigations 2 to 14 of warm-0 are cached answers with zero candidates: 13 of 13', () => {
  assert.deepEqual(COVERED.map((navigation) => documentDecisionOf(navigation, traces)), COVERED.map(() => CACHED));
});

test('F3: navigations 2 to 14 of warm-0 without the service-worker mark refuse by zero candidates: 13 of 13', () => {
  const decisions = COVERED.map((navigation) => documentDecisionOf(navigation, tracesWithoutMark));
  for (const [index, decision] of decisions.entries()) {
    const label = `navigation ${COVERED[index]}`;
    assert.equal(decision.cachedAnswer, undefined, `${label} is not a cached answer`);
    assert.equal(decision.source, undefined, `${label} pairs with no source`);
    assert.match(decision.refusal, ZERO_CANDIDATE_REFUSAL, `${label} refuses with the zero-candidate text`);
  }
});

test('the NetLog reader names the navigation-preload header from the HTTP/1.1 and HTTP/2 send-headers events', () => {
  const constants = {
    logEventTypes: {
      REQUEST_ALIVE: 1,
      HTTP_TRANSACTION_READ_RESPONSE_HEADERS: 2,
      URL_REQUEST_JOB_BYTES_READ: 3,
      URL_REQUEST_JOB_FILTERED_BYTES_READ: 4,
      URL_REQUEST_START_JOB: 6,
      HTTP_TRANSACTION_SEND_REQUEST_HEADERS: 240,
      HTTP_TRANSACTION_HTTP2_SEND_REQUEST_HEADERS: 242,
    },
    logSourceType: { URL_REQUEST: 1 },
    logEventPhase: { PHASE_NONE: 0, PHASE_BEGIN: 1, PHASE_END: 2 },
  };
  const source = (id) => ({ id, type: 1 });
  const events = [
    { source: source(7), type: 1, phase: 1, time: '10', params: { url: 'https://localhost:8443/' } },
    { source: source(7), type: 6, phase: 1, time: '10', params: { method: 'GET', request_type: 'main frame' } },
    { source: source(7), type: 242, phase: 0, time: '10', params: { headers: [':method: GET', 'accept: text/html'] } },
    { source: source(7), type: 1, phase: 2, time: '12', params: {} },
    { source: source(8), type: 1, phase: 1, time: '20', params: { url: 'https://localhost:8443/app.js' } },
    { source: source(8), type: 6, phase: 1, time: '20', params: { method: 'GET', request_type: 'other' } },
    { source: source(8), type: 240, phase: 0, time: '20', params: {
      headers: ['Service-Worker-Navigation-Preload: true', 'Accept: */*'], line: 'GET https://localhost:8443/app.js',
    } },
    { source: source(8), type: 1, phase: 2, time: '22', params: {} },
  ];
  const byId = new Map(requestsOf({ constants, events, polledData: {} }).map((request) => [request.sourceId, request]));
  assert.deepEqual([...byId.get(7).sendHeaderNames].sort(), [':method', 'accept']);
  assert.deepEqual([...byId.get(8).sendHeaderNames].sort(), ['accept', PRELOAD].sort());
});

test('the switches are read from the environment at import: each defaults to 1, 0 turns its part off', () => {
  const { USE_PRELOAD_LEG_EXCLUSION, USE_SERVICE_WORKER_DOCUMENT_ANSWER, ...inherited } = process.env;
  const read = (env) => spawnSync(process.execPath, ['--input-type=module', '-e',
    `import * as rule from ${JSON.stringify(RULE_URL)};`
    + 'console.log(rule.USE_PRELOAD_LEG_EXCLUSION, rule.USE_SERVICE_WORKER_DOCUMENT_ANSWER);'],
  { env: { ...inherited, ...env }, encoding: 'utf8' });

  const defaults = read({});
  assert.equal(defaults.status, 0, defaults.stderr);
  assert.equal(defaults.stdout.trim(), 'true true');

  const off = read({ USE_PRELOAD_LEG_EXCLUSION: '0', USE_SERVICE_WORKER_DOCUMENT_ANSWER: '0' });
  assert.equal(off.status, 0, off.stderr);
  assert.equal(off.stdout.trim(), 'false false');

  const invalid = read({ USE_SERVICE_WORKER_DOCUMENT_ANSWER: '2' });
  assert.notEqual(invalid.status, 0);
  assert.match(invalid.stderr, /USE_SERVICE_WORKER_DOCUMENT_ANSWER must be 0 or 1, not 2/);
});
