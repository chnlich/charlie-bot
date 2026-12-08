// The evidence that the page-load driver keeps for its two gates, the navigation clock check and the request start
// matching. A gate refusal writes one dump into the side's output directory before the driver stops, and every run
// writes one matching-delta file there. The DevTools traces exist only in memory during a run, so a dump is written at
// the refusal, and it names the failing navigation's DevTools Network events, the NetLog entries of every request with
// the failing URL, the clock of each navigation, and the host state of the failing navigation's load.
//
// The dump and the matching-delta file are JSON. A write error propagates, so the run stops with that error.

import fs from 'node:fs';
import path from 'node:path';

import { clockOffsetsOf, clockPairsBeyond } from './devtools-netlog-correlation.mjs';
import { requestsOf } from './netlog-page-load-interval.mjs';
import { navigationRecordOf } from './pair-record.mjs';

// The dump's file name. The netlog's name carries the label, the page, the class and the session, so the dump's name
// repeats them, then names the failing navigation and the gate.
export function dumpNameOf(netlogName, navigation, gateKind) {
  const stem = netlogName.replace(/^netlog-/, '').replace(/\.json$/, '');
  return `gate-dump-${stem}-nav${navigation}-${gateKind}.json`;
}

// The matching-delta file's name: one file for each side.
export function matchingDeltasNameOf(label) {
  return `matching-deltas-${label}.json`;
}

// The NetLog's constant names keyed by value, so a dump names each event type and phase.
function namesOf(table) {
  return new Map(Object.entries(table).map(([name, value]) => [value, name]));
}

// The events of one NetLog source, each with its type, its phase and its ticks as the netlog wrote them.
function netlogEntriesOf(netlog, sourceId) {
  const types = namesOf(netlog.constants.logEventTypes);
  const phases = namesOf(netlog.constants.logEventPhase);
  return netlog.events.filter((event) => event.source.id === sourceId).map((event) => ({
    type: types.get(event.type) ?? event.type,
    phase: phases.get(event.phase) ?? event.phase,
    ticks: event.time,
  }));
}

// The clock fields of one navigation's record: its own median offset, its pair count, the offset it used ('own', or
// 'pooled' for the netlog's pooled offset) with the pooled pair count, the document's excess over the own median, the
// count of DevTools requests that the equal-count rule excluded, and each pair beyond CLOCK_PAIR_REPORT_MS of the
// offset it used, with its URL path, raw delta and method.
export function clockFieldsOf(clock) {
  return {
    navigation: clock.navigation,
    median_offset_ms: clock.ownOffsetMs,
    pair_count: clock.pairCount,
    offset_source: clock.offsetSource,
    pooled_pair_count: clock.pooledPairCount,
    document_excess_ms: clock.documentExcessMs,
    excluded_request_count: clock.excludedRequestCount,
    pairs_over_3ms: clockPairsBeyond(clock).map((pair) => ({
      url_path: new URL(pair.href).pathname,
      raw_delta_ms: pair.rawMs,
      method: pair.method,
    })),
  };
}

// The row of one navigation's clock in the matching-delta file: the clock fields, the page, the class, the netlog, the
// host state the navigation's load carried when it settled, and the navigation's DevTools requests and pairs.
export function clockRowOf({ page, kind, file, clock, host, netlog, requests, trace }) {
  return {
    record: 'load',
    page,
    class: kind,
    netlog: path.basename(file),
    ...clockFieldsOf(clock),
    host_loadavg_1m: host.loadavg_1m,
    other_trial_serve_running: host.other_trial_serve_running,
    ...navigationRecordOf({ netlog, requests, clock, trace }),
  };
}

// The dump of one refusal. `gate` is the gate's kind, the failing URL and the tolerance the gate applies; `navigation`
// is the navigation whose DevTools trace the dump reads.
function dumpOf({ label, page, kind, file, netlog, traces, origin, documentPath, navigation, gate, message }) {
  const trace = traces[navigation];
  const requests = requestsOf(netlog);
  const candidates = requests.filter((request) => request.href === gate.href);
  const devtoolsRequests = trace.requests.filter((request) => request.href === gate.href);
  return {
    gate: gate.kind,
    message,
    label,
    page,
    class: kind,
    netlog: file,
    navigation,
    href: gate.href,
    tolerance_ms: gate.toleranceMs,
    host_loadavg_1m: trace.host.loadavg_1m,
    other_trial_serve_running: trace.host.other_trial_serve_running,
    devtools_network_events: trace.events,
    netlog_entries: candidates.map((request) => ({
      source_id: request.sourceId,
      events: netlogEntriesOf(netlog, request.sourceId),
    })),
    clock_loads: clockOffsetsOf(requests, { origin, documentPath, devtoolsNavigations: traces })
      .map((clock) => clockFieldsOf(clock)),
    request_pairs: candidates.flatMap((request) => devtoolsRequests.map((devtoolsRequest) => ({
      netlog_source_id: request.sourceId,
      netlog_begin_ms: request.begin,
      devtools_request_id: devtoolsRequest.requestId,
      devtools_loader_id: devtoolsRequest.loaderId,
      devtools_start_ms: devtoolsRequest.startMs,
      delta_ms: request.begin - devtoolsRequest.startMs,
    }))),
  };
}

// Writes the dump of one gate refusal into outDir, and logs its name.
export function writeGateDump({
  outDir, label, page, kind, file, netlog, traces, origin, documentPath, navigation, gate, message,
}) {
  const dump = dumpOf({
    label, page, kind, file, netlog, traces, origin, documentPath, navigation, gate, message,
  });
  const name = dumpNameOf(file, navigation, gate.kind);
  fs.writeFileSync(path.join(outDir, name), `${JSON.stringify(dump, null, 2)}\n`);
  console.log(`GATE_DUMP ${name} gate=${gate.kind}`);
  return name;
}

// Every number of a row, rounded to three decimals; the other values pass as they are.
function roundDeep(value) {
  if (typeof value === 'number') return Math.round(value * 1000) / 1000;
  if (Array.isArray(value)) return value.map(roundDeep);
  if (value !== null && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([key, inner]) => [key, roundDeep(inner)]));
  }
  return value;
}

// Writes the matching-delta file of one side. Its rows come in three records, told apart by `record`. A `load` row is a
// navigation's clock: its median offset, pair count, document excess, the count of requests the equal-count rule
// excluded, the pairs beyond CLOCK_PAIR_REPORT_MS, and the navigation's DevTools requests and pairs (pair-record.mjs).
// A `request` row is one counted request of one load: its page, class, netlog, load index, URL, match result, the
// NetLog begin, the DevTools start, their raw difference, their corrected difference and the navigation offset in ms,
// the candidate count of the DevTools request's pairing, and the host's 1-minute load average and whether another serve
// trial runs, as they stood when the load settled. An `excluded-loader-request` row is one DevTools request of another
// loader, listed by pair-record.mjs; it is neither a count nor a pair. A refused run still writes its `load` and
// excluded-loader rows.
export function writeMatchingDeltas(outDir, label, rows) {
  const text = `${JSON.stringify({ label, rows: roundDeep(rows) }, null, 2)}\n`;
  fs.writeFileSync(path.join(outDir, matchingDeltasNameOf(label)), text);
}
