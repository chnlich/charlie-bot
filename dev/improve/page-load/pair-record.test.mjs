// Tests of the page-load side record of each navigation (pair-record.mjs). The fixtures in fixtures/pair-record/ are
// the four failing navigations of the 0605Z and 0317Z captures: each keeps the navigation's DevTools Network events
// from its gate dump and the NetLog requests of its window, with every query value and path UUID hashed and no header.
// The fixture test checks the record against the gate dump's own values, and the header test checks that no header key
// or value reaches the record. The cases use no browser.
//   node --test dev/improve/page-load/pair-record.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import {
  candidatesOf, clockOffsetsOf, DEVTOOLS_CLOCK_TOLERANCE_MS, excludedRequestsOf,
} from './devtools-netlog-correlation.mjs';
import { writeMatchingDeltas } from './gate-evidence.mjs';
import { verifyClockOffsets } from './pageloads.mjs';
import { navigationRecordOf } from './pair-record.mjs';
import { median } from './statistics.mjs';

const FIXTURES = fileURLToPath(new URL('./fixtures/pair-record/', import.meta.url));
const CLOCK_FIXTURES = fileURLToPath(new URL('./fixtures/clock/', import.meta.url));
const NAMES = ['0605Z-warm-0-nav1', '0605Z-repeat-9-nav1', '0317Z-repeat-3-nav1', '0317Z-repeat-6-nav1'];
// Each navigation's document has one main-frame NetLog request and one other-loader request inside the same window
// (NetLog names no loader). The two candidates against one DevTools request make the span's counts differ, so the span
// pairs nothing; the group total counts both candidates, and the other-loader request is what moves it.
const HELD_SPANS = {
  '0605Z-warm-0-nav1': { oldPair: 193, otherLoader: 204 },
  '0605Z-repeat-9-nav1': { oldPair: 195, otherLoader: 206 },
  '0317Z-repeat-3-nav1': { oldPair: 193, otherLoader: 204 },
  '0317Z-repeat-6-nav1': { oldPair: 193, otherLoader: 204 },
};
const WILL_BE_SENT = 'Network.requestWillBeSent';
const LOADING_FINISHED = 'Network.loadingFinished';
const TOLERANCE = 0.001;

// The fixtures keep no request headers, so their NetLog requests carry no send-header names, and part 1 cannot see a
// navigation-preload leg in them.
const fixtureOf = (name) => {
  const fixture = JSON.parse(fs.readFileSync(`${FIXTURES}${name}.json`, 'utf8'));
  for (const request of fixture.netlog.requests) request.sendHeaderNames = new Set();
  return fixture;
};

// The navigation's DevTools trace, built from its kept events as the page-load watch builds it. The events carry no
// response flags or failure, so those fields are null, as the fixture's provenance states.
function traceOf(fixture, documentHref) {
  const documents = fixture.devtools_events.filter((event) => event.method === WILL_BE_SENT
    && event.url === documentHref && event.request_id === event.loader_id);
  assert.equal(documents.length, 1, 'the navigation has one document request');
  const latest = new Map();
  const requests = [];
  for (const event of fixture.devtools_events) {
    if (event.method === WILL_BE_SENT) {
      const request = {
        requestId: event.request_id,
        loaderId: event.loader_id ?? '',
        href: new URL(event.url).href,
        method: event.request_method,
        type: event === documents[0] ? 'Document' : 'Other',
        startMs: event.timestamp * 1000,
        endMs: null,
        fromDiskCache: null,
        fromServiceWorker: null,
        finished: false,
        failed: false,
      };
      requests.push(request);
      latest.set(event.request_id, request);
    } else if (event.method === LOADING_FINISHED && latest.has(event.request_id)) {
      const request = latest.get(event.request_id);
      request.finished = true;
      request.endMs = event.timestamp * 1000;
    }
  }
  return { loaderId: documents[0].loader_id, events: fixture.devtools_events, requests };
}

// The DevTools traces of every navigation of the fixture's netlog: the navigation's own trace, and for each other
// navigation a stub that touches no value of this navigation's clock.
function tracesOf(fixture) {
  const documentHref = new URL(fixture.documentPath, fixture.origin).href;
  const navigations = fixture.netlog.requests.filter((request) => request.href === documentHref
    && request.requestType === 'main frame');
  return navigations.map((_, index) => {
    if (index === fixture.navigation) return traceOf(fixture, documentHref);
    const loaderId = `stub-${index}`;
    return {
      loaderId,
      events: [],
      requests: [{
        requestId: loaderId, loaderId, href: documentHref, method: 'GET', type: 'Document', startMs: 0, endMs: 0,
        fromDiskCache: false, fromServiceWorker: false, finished: true, failed: false,
      }],
    };
  });
}

// What the record's devtools_requests must hold for the events: each requestWillBeSent event in order, with its
// loadingFinished event's time, and the response flags and status, which the events do not carry, as null.
function expectedRequestsOf(events) {
  return events.filter((event) => event.method === WILL_BE_SENT).map((event) => {
    const finished = events.find((other) => other.method === LOADING_FINISHED && other.request_id === event.request_id);
    return {
      request_id: event.request_id,
      url: event.url,
      method: event.request_method,
      loader_id: event.loader_id ?? '',
      start_ms: event.timestamp * 1000,
      wall_time_ms: event.wall_time === null ? null : event.wall_time * 1000,
      from_disk_cache: null,
      from_service_worker: null,
      status: null,
      end_event: finished === undefined ? null : LOADING_FINISHED,
      end_ms: finished === undefined ? null : finished.timestamp * 1000,
    };
  });
}

function recordOf(fixture) {
  const traces = tracesOf(fixture);
  const clocks = clockOffsetsOf(fixture.netlog.requests, {
    origin: fixture.origin, documentPath: fixture.documentPath, devtoolsNavigations: traces,
  });
  const clock = clocks[fixture.navigation];
  const record = navigationRecordOf({
    netlog: fixture.netlog, requests: fixture.netlog.requests, clock, trace: traces[fixture.navigation],
  });
  return { clock, record };
}

for (const name of NAMES) {
  test(`${name}: the record holds the request list, the pairs and the gate values of its dump`, () => {
    const fixture = fixtureOf(name);
    const dump = fixture.gate_dump;
    let built;
    assert.doesNotThrow(() => {
      built = recordOf(fixture);
    }, `${name}: the navigation's record is built without a refusal`);
    const { clock, record } = built;

    // The gate values: the clock median, its pair count and the document's pair, as the dump records them.
    assert.ok(Math.abs(clock.offsetMs - fixture.expected.median_offset_ms) <= TOLERANCE, `${name}: median`);
    assert.equal(clock.pairCount, fixture.expected.pair_count);
    if (dump.schema === 'clock_loads') {
      assert.ok(Math.abs(clock.offsetMs - dump.median_offset_ms) <= TOLERANCE, `${name}: dump median`);
      assert.equal(clock.pairCount, dump.pair_count);
      assert.equal(clock.excludedRequestCount, dump.excluded_request_count);
      assert.ok(Math.abs(clock.documentExcessMs - dump.document_excess_ms) <= TOLERANCE, `${name}: document excess`);
      assert.ok(Math.abs(clock.offsetMs) > DEVTOOLS_CLOCK_TOLERANCE_MS, `${name}: the gate refuses this navigation`);
    } else {
      assert.ok(Math.abs(clock.pairs[0].rawMs - dump.document_delta_ms) <= TOLERANCE, `${name}: document delta`);
    }

    // The request list, as the events give it: ids, URLs, loaders, times in ms, and the end events.
    assert.deepEqual(record.devtools_requests, expectedRequestsOf(fixture.devtools_events));
    assert.equal(record.netlog_time_tick_offset, fixture.netlog.constants.timeTickOffset);
    const firstWillBeSent = fixture.devtools_events.find((event) => event.method === WILL_BE_SENT);
    assert.equal(record.first_request_wall_time_ms, firstWillBeSent.wall_time * 1000);

    // Each pair is the raw delta of its NetLog begin and DevTools start, and each DevTools request is paired, listed as
    // unpaired, or excluded as another loader's request.
    const netlogSources = new Set(fixture.netlog.requests.map((request) => request.sourceId));
    for (const pair of record.devtools_netlog_pairs) {
      assert.equal(pair.raw_delta_ms, pair.netlog_begin_ms - pair.devtools_start_ms,
        `${name}: raw delta of ${pair.request_id}`);
      assert.ok(netlogSources.has(pair.netlog_source_id), `${name}: pair names a netlog source of the fixture`);
    }
    const excluded = excludedRequestsOf(tracesOf(fixture)[fixture.navigation]);
    assert.equal(record.devtools_netlog_pairs.length + record.unpaired_devtools_requests.length + excluded.length,
      record.devtools_requests.length);
    for (const unpaired of record.unpaired_devtools_requests) {
      assert.ok(typeof unpaired.reason === 'string' && unpaired.reason !== '',
        `${name}: ${unpaired.request_id} has a reason`);
    }

    // The document's span has one DevTools request and two NetLog candidates, so it pairs nothing and its reason names
    // both counts. The load goes on, and the span's candidates are the old pair and the other-loader request.
    const document = record.devtools_requests.find((request) => request.loader_id === request.request_id);
    assert.equal(record.devtools_netlog_pairs.find((pair) => pair.request_id === document.request_id), undefined,
      `${name}: the document's span pairs nothing`);
    const unpaired = record.unpaired_devtools_requests.find((request) => request.request_id === document.request_id);
    assert.ok(unpaired !== undefined, `${name}: the document is listed as unpaired`);
    assert.match(unpaired.reason, /1 DevTools requests and 2 netlog candidates, so the counts differ/);
    const documentTrace = tracesOf(fixture)[fixture.navigation].requests
      .find((request) => request.requestId === document.request_id);
    const trace = tracesOf(fixture)[fixture.navigation];
    const spanSources = candidatesOf(documentTrace, fixture.netlog.requests, clock, trace)
      .map((request) => request.sourceId).sort((a, b) => a - b);
    assert.deepEqual(spanSources, [HELD_SPANS[name].oldPair, HELD_SPANS[name].otherLoader], `${name}: the group total`);

    // The median pairs are the clock's inputs: their median is the clock's median, and the dump's pairs beyond 3 ms are
    // among them with the same raw deltas.
    assert.equal(record.median_pairs.length, fixture.expected.pair_count);
    const medianOfPairs = median(record.median_pairs.map((pair) => pair.raw_delta_ms));
    assert.ok(Math.abs(medianOfPairs - clock.offsetMs) <= 1e-9, `${name}: median of the pairs`);
    if (dump.schema === 'clock_loads') {
      for (const beyond of dump.pairs_over_3ms) {
        const pair = record.median_pairs.find((candidate) => new URL(candidate.url).pathname === beyond.url_path
          && candidate.method === beyond.method && Math.abs(candidate.raw_delta_ms - beyond.raw_delta_ms) <= 1e-6);
        assert.ok(pair !== undefined, `${name}: the dump's pair ${beyond.url_path} is among the median pairs`);
      }
    }
  });
}

test('a record keeps the response status that each DevTools request of its trace holds', () => {
  const fixture = fixtureOf(NAMES[0]);
  const traces = tracesOf(fixture);
  const own = traces[fixture.navigation];
  for (const request of own.requests) request.status = 200;
  const clock = clockOffsetsOf(fixture.netlog.requests, {
    origin: fixture.origin, documentPath: fixture.documentPath, devtoolsNavigations: traces,
  })[fixture.navigation];
  const record = navigationRecordOf({ netlog: fixture.netlog, requests: fixture.netlog.requests, clock, trace: own });
  assert.ok(record.devtools_requests.length > 0);
  assert.ok(record.devtools_requests.every((request) => request.status === 200));
});

test('no header key or header value reaches the fixtures or the record', () => {
  const headerKey = /header|cookie|authori[sz]ation/i;
  const forbiddenText = /bearer |authorization:|cookie:|set-cookie/i;
  for (const name of NAMES) {
    const text = fs.readFileSync(`${FIXTURES}${name}.json`, 'utf8');
    const keys = [...text.matchAll(/"([^"]+)":/g)].map((match) => match[1]);
    assert.deepEqual(keys.filter((key) => headerKey.test(key)), [], `${name}: no header key`);
    assert.equal(forbiddenText.test(text), false, `${name}: no header text`);
  }

  // A DevTools request object that carries its headers must not carry them into the record.
  const fixture = fixtureOf(NAMES[0]);
  const { clock, record } = recordOf(fixture);
  const traces = tracesOf(fixture);
  const headers = { Authorization: 'Bearer test-only-key', Cookie: 'session=test-only' };
  const withHeaders = traces.map((trace) => ({
    ...trace,
    requests: trace.requests.map((request) => ({ ...request, headers })),
    events: trace.events.map((event) => ({ ...event, headers })),
  }));
  const headed = navigationRecordOf({
    netlog: fixture.netlog, requests: fixture.netlog.requests, clock, trace: withHeaders[fixture.navigation],
  });
  assert.deepEqual(headed, record);
  const text = JSON.stringify(headed);
  assert.equal(headerKey.test(text), false, 'the record names no header key');
  assert.equal(text.includes('test-only'), false, 'the record holds no header value');
});

test('a run writes one navigation record for each navigation of the run, in its matching-delta file', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pair-record-test-'));
  try {
    // The clock fixture of two navigations, each with its own DevTools trace: a run of one repeat session.
    const fixture = JSON.parse(fs.readFileSync(`${CLOCK_FIXTURES}repeat-5.json`, 'utf8'));
    const file = path.join(dir, 'netlog-pair-chat-repeat-0.json');
    fs.writeFileSync(file, JSON.stringify(fixture.netlog));
    const host = { loadavg_1m: 0.5, other_trial_serve_running: false };
    const deltaRows = [];
    verifyClockOffsets([{ kind: 'repeat', file, traces: fixture.navigations.map((trace) => ({ ...trace, host })) }], {
      page: 'chat',
      label: 'pair',
      outDir: dir,
      counting: { origin: fixture.origin, documentPath: fixture.documentPath, counted: [], background: [] },
      deltaRows,
    });
    writeMatchingDeltas(dir, 'pair', deltaRows);
    const written = JSON.parse(fs.readFileSync(path.join(dir, 'matching-deltas-pair.json'), 'utf8'));
    const loads = written.rows.filter((row) => row.record === 'load');
    assert.deepEqual(loads.map((row) => row.navigation), fixture.navigations.map((_, index) => index));
    loads.forEach((row, index) => {
      const { requests } = fixture.navigations[index];
      assert.equal(row.devtools_requests.length, requests.length, `navigation ${index}: every DevTools request`);
      assert.equal(row.devtools_netlog_pairs.length + row.unpaired_devtools_requests.length, requests.length,
        `navigation ${index}: each request is paired or listed`);
      assert.equal(row.median_pairs.length, row.pair_count, `navigation ${index}: the median's pairs`);
    });
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
