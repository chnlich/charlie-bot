// The evidence that the page-load driver keeps for its three gates: the navigation count, the navigation clock check
// and the request start matching. A gate refusal writes one dump into the side's output directory before the driver
// stops, and every run writes one matching-delta file there. The DevTools traces exist only in memory during a run, so
// a dump is written at the refusal. A clock or matching dump names the failing navigation's DevTools Network events,
// the NetLog entries of every request with the failing URL, the clock of each navigation, and the host state of the
// failing navigation's load. A count dump names both navigation lists instead, since the counts differ and no clock
// exists.
//
// The dump and the matching-delta file are JSON. A write error propagates, so the run stops with that error.

import fs from 'node:fs';
import path from 'node:path';

import {
  clockOffsetsOf, clockPairsBeyond, isOwnLoader, missReportOf, pairingOf,
} from './devtools-netlog-correlation.mjs';
import { requestsOf } from './netlog-page-load-interval.mjs';
import { navigationRecordOf } from './pair-record.mjs';

// A NetLog request whose type is a navigation's own main-frame request.
const MAIN_FRAME = 'main frame';

// The dump's file name. The netlog's name carries the label, the page, the class and the session, so the dump's name
// repeats them, then names the failing navigation and the gate. A count refusal names no navigation: its dump reads
// every navigation of both lists, so `navigation` is null and the name has no navigation segment.
export function dumpNameOf(netlogName, navigation, gateKind) {
  const stem = netlogName.replace(/^netlog-/, '').replace(/\.json$/, '');
  const segment = navigation === null ? '' : `-nav${navigation}`;
  return `gate-dump-${stem}${segment}-${gateKind}.json`;
}

// The URL with each query value removed and each key kept, and no fragment, so a dump names a query's parameters
// but holds none of their values.
function urlWithoutQueryValues(href) {
  const url = new URL(href);
  const keys = [...url.searchParams.keys()];
  url.search = keys.map((key) => `${encodeURIComponent(key)}=`).join('&');
  url.hash = '';
  return url.href;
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

// One request row of a dump: the NetLog request that the candidate rule pairs a DevTools request with, with the raw
// delta (NetLog begin minus DevTools start), or nulls when it pairs nothing. `reason` says why a request pairs nothing,
// as pair-record.mjs reports it: the start-order span's reason, else the nearest NetLog request's miss report.
function requestRowOf(devtoolsRequest, netlogRequest, reason) {
  return {
    netlog_source_id: netlogRequest === null ? null : netlogRequest.sourceId,
    netlog_begin_ms: netlogRequest === null ? null : netlogRequest.begin,
    devtools_request_id: devtoolsRequest.requestId,
    devtools_loader_id: devtoolsRequest.loaderId,
    devtools_start_ms: devtoolsRequest.startMs,
    delta_ms: netlogRequest === null ? null : netlogRequest.begin - devtoolsRequest.startMs,
    reason,
  };
}

// The request rows of one URL in one navigation, by the candidate rule the matching uses (pairingOf): one row per
// own-loader DevTools request of the URL, in trace order. A request of another loader is not paired, so it has no row.
export function requestPairsOf({ requests, trace, clock, href }) {
  return trace.requests.filter((request) => request.href === href && isOwnLoader(request, trace))
    .map((devtoolsRequest) => {
      try {
        const { netlogRequest, spanReason } = pairingOf(devtoolsRequest, requests, clock, trace);
        const reason = netlogRequest !== null ? null : spanReason ?? missReportOf(devtoolsRequest, requests, clock);
        return requestRowOf(devtoolsRequest, netlogRequest, reason);
      } catch (error) {
        if (error.gate === undefined) throw error;
        return requestRowOf(devtoolsRequest, null, error.message);
      }
    });
}

// The dump of one refusal. `gate` is the gate's kind, the failing URL and the tolerance the gate applies; `navigation`
// is the navigation whose DevTools trace the dump reads.
function dumpOf({
  label, page, kind, file, netlog, traces, origin, documentPath, countServiceWorkerNavigations, navigation, gate,
  message,
}) {
  const trace = traces[navigation];
  const requests = requestsOf(netlog);
  const candidates = requests.filter((request) => request.href === gate.href);
  const clocks = clockOffsetsOf(requests, {
    origin, documentPath, devtoolsNavigations: traces, countServiceWorkerNavigations,
  });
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
    clock_loads: clocks.map((clock) => clockFieldsOf(clock)),
    request_pairs: requestPairsOf({ requests, trace, clock: clocks[navigation], href: gate.href }),
  };
}

// One DevTools navigation of a count dump: its document request's URL without query values, its loader, its start, and
// the service worker and disk-cache flags of its response. A flag is null when the protocol sent no response for the
// document, so no flag was given. The document is null in the count dump when the navigation has no Document request
// of its loader, so the dump still writes and the count refusal stays the stop message.
function devtoolsNavigationOf(trace, documentHref) {
  const documentRequest = trace.requests.find((request) => request.href === documentHref
    && request.type === 'Document' && request.loaderId === trace.loaderId) ?? null;
  const answered = documentRequest !== null && documentRequest.status !== null;
  return {
    loader_id: trace.loaderId,
    url: documentRequest === null ? null : urlWithoutQueryValues(documentRequest.href),
    start_ms: documentRequest === null ? null : documentRequest.startMs,
    from_service_worker: answered ? documentRequest.fromServiceWorker : null,
    from_disk_cache: answered ? documentRequest.fromDiskCache : null,
  };
}

// The dump of a count refusal: the NetLog's main-frame navigations of the document, and DevTools' navigations, each in
// navigation order. The counts differ, so the dump holds no clock and no matching. The lists name each navigation's
// URL and start, the NetLog source id, the DevTools loader, and the DevTools flags.
function countDumpOf({ label, page, kind, file, netlog, traces, gate, message }) {
  const netlogNavigations = requestsOf(netlog)
    .filter((request) => request.href === gate.href && request.requestType === MAIN_FRAME)
    .sort((a, b) => a.begin - b.begin);
  return {
    gate: gate.kind,
    message,
    label,
    page,
    class: kind,
    netlog: file,
    document_url: urlWithoutQueryValues(gate.href),
    netlog_navigations: netlogNavigations.map((request) => ({
      url: urlWithoutQueryValues(request.href),
      begin_ms: request.begin,
      source_id: request.sourceId,
    })),
    devtools_navigations: traces.map((trace) => devtoolsNavigationOf(trace, gate.href)),
  };
}

// Writes the dump of one gate refusal into outDir, and logs its name. A count refusal passes navigation null. The run's
// countServiceWorkerNavigations is passed as the run was read, so the clock section recomputes the same clocks.
export function writeGateDump({
  outDir, label, page, kind, file, netlog, traces, origin, documentPath, countServiceWorkerNavigations, navigation,
  gate, message,
}) {
  const dump = gate.kind === 'count'
    ? countDumpOf({ label, page, kind, file, netlog, traces, gate, message })
    : dumpOf({
      label, page, kind, file, netlog, traces, origin, documentPath, countServiceWorkerNavigations, navigation,
      gate, message,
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
