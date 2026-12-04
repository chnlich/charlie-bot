// The evidence that the page-load driver keeps for its two gates, the navigation clock check and the request start
// matching. A gate refusal writes one dump into the side's output directory before the driver stops, and every run
// writes one matching-delta file there. The DevTools traces exist only in memory during a run, so a dump is written at
// the refusal, and it names the failing navigation's DevTools Network events, the NetLog entries of every request with
// the failing URL, and the clock pairs and request pairs that the gate compared.
//
// The dump and the matching-delta file are JSON. A write error propagates, so the run stops with that error.

import fs from 'node:fs';
import path from 'node:path';

import { clockOffsetsOf, DEVTOOLS_CLOCK_TOLERANCE_MS } from './devtools-netlog-correlation.mjs';
import { requestsOf } from './netlog-page-load-interval.mjs';

const round3 = (value) => (value === null ? null : Math.round(value * 1000) / 1000);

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

// The dump of one refusal. `gate` is the gate's kind and the failing URL; `navigation` is the navigation whose DevTools
// trace the dump reads.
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
    tolerance_ms: DEVTOOLS_CLOCK_TOLERANCE_MS,
    devtools_network_events: trace.events,
    netlog_entries: candidates.map((request) => ({
      source_id: request.sourceId,
      events: netlogEntriesOf(netlog, request.sourceId),
    })),
    clock_pairs: clockOffsetsOf(requests, { origin, documentPath, devtoolsNavigations: traces }).map((entry) => ({
      navigation: entry.navigation,
      netlog_begin_ms: entry.netlogStartMs,
      devtools_start_ms: entry.devtoolsStartMs,
      delta_ms: entry.offsetMs,
    })),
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

// Writes the matching-delta file of one side. Each row is one counted request of one load: its page, class, netlog,
// load index, URL, match result, the NetLog begin, the DevTools start, their raw difference, their corrected difference
// and the navigation offset in ms, the candidate count of the DevTools request's pairing, and the host's 1-minute load
// average and whether another serve trial runs, as they stood when the load settled.
export function writeMatchingDeltas(outDir, label, rows) {
  const body = rows.map((row) => ({
    ...row,
    netlog_begin_ms: round3(row.netlog_begin_ms),
    devtools_start_ms: round3(row.devtools_start_ms),
    delta_ms: round3(row.delta_ms),
    corrected_delta_ms: round3(row.corrected_delta_ms),
    navigation_offset_ms: round3(row.navigation_offset_ms),
  }));
  const text = `${JSON.stringify({ label, rows: body }, null, 2)}\n`;
  fs.writeFileSync(path.join(outDir, matchingDeltasNameOf(label)), text);
}
