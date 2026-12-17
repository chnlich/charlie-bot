// The page-load side record of each navigation's DevTools requests and DevTools-NetLog pairs. clockRowOf spreads
// navigationRecordOf's fields into the navigation's matching-delta row, so every navigation of every run carries them,
// passing or refused alike. The record only reads the matching: it changes no gate, offset, pairing or interval.
//
// Each value keeps its DevTools or NetLog meaning, with no navigation offset applied. DevTools times are seconds on
// Chrome's monotonic clock; the record writes each one in ms, seconds times 1000 (the conversion the matching uses),
// which keeps every microsecond. A raw delta is the NetLog begin minus the DevTools start, the sign the matching and
// the clock median use. The record keeps both ends of each delta, so the other sign is one subtraction away.
//
// A field is read by name from a DevTools request, its requestWillBeSent event and its NetLog request. No request
// object is copied whole, so no header, in any form, reaches the record.
//
// The fields of a navigation:
//   netlog_time_tick_offset     constants.timeTickOffset of the NetLog as written; null when the NetLog has none
//   first_request_wall_time_ms  the wallTime of the navigation's first requestWillBeSent, in ms
//   devtools_requests           every DevTools request of the navigation, in the order DevTools sent it: request_id,
//                               url, method, loader_id, start_ms, wall_time_ms, from_disk_cache, from_service_worker,
//                               status, end_event ('Network.loadingFinished', 'Network.loadingFailed' or null), end_ms
//   devtools_netlog_pairs       the pair that the matching gives each own-loader DevTools request it pairs: request_id,
//                               netlog_source_id, devtools_start_ms, netlog_begin_ms, raw_delta_ms, candidate_count
//   unpaired_devtools_requests  each own-loader DevTools request the matching does not pair: request_id, url, and
//                               reason, the matching's own report ('absent', the nearest NetLog request with its
//                               differences, or the refusal the matching raises for it)
//
// A DevTools request of another loader is neither a pair nor unpaired: the navigation excludes it. Its one row, an
// `excluded-loader-request` row, is listed by excludedLoaderRowsOf below.
//   median_pairs                the navigation's own equal-count pairs, over which its own median is taken:
//                               url, method, raw_delta_ms, the document's pair first. A navigation with fewer than
//                               MIN_CLOCK_PAIRS pairs takes the pooled offset, so its matching uses another median

import path from 'node:path';

import {
  isOwnLoader, excludedRequestsOf, missReportOf, nearestNetlogRequestOf, pairingOf, startDifferenceOf,
} from './devtools-netlog-correlation.mjs';
import { endStateOf } from './netlog-page-load-interval.mjs';

const WILL_BE_SENT = 'Network.requestWillBeSent';

// The DevTools time in ms, from the seconds that DevTools gives. A value the event does not carry stays null.
const msOf = (seconds) => (seconds == null ? null : seconds * 1000);

// The requestWillBeSent event of a DevTools request, matched by its id and its URL, or null when the trace keeps none.
function willBeSentOf(trace, request) {
  return trace.events.find((event) => event.method === WILL_BE_SENT && event.request_id === request.requestId
    && new URL(event.url).href === request.href) ?? null;
}

function endEventOf(request) {
  if (request.finished) return 'Network.loadingFinished';
  if (request.failed) return 'Network.loadingFailed';
  return null;
}

function devtoolsRequestOf(request, event) {
  return {
    request_id: request.requestId,
    url: event === null ? null : event.url,
    method: request.method,
    loader_id: request.loaderId,
    start_ms: request.startMs,
    wall_time_ms: event === null ? null : msOf(event.wall_time),
    from_disk_cache: request.fromDiskCache,
    from_service_worker: request.fromServiceWorker,
    status: request.status ?? null,
    end_event: endEventOf(request),
    end_ms: request.endMs,
  };
}

// The matching's answer for one DevTools request: its pair, or its unpaired reason. The matching raises a gate refusal
// for a request it cannot pair (no end event, or a start-order pair outside its window). The record keeps that
// refusal's message as the reason and raises nothing, so it lists every request the matching saw. A start-order span
// whose counts differ pairs nothing, and its reason names both counts.
function matchOf(request, event, requests, clock, trace) {
  let match;
  try {
    match = pairingOf(request, requests, clock, trace);
  } catch (error) {
    if (error.gate === undefined) throw error;
    return {
      unpaired: { request_id: request.requestId, url: event === null ? null : event.url, reason: error.message },
    };
  }
  if (match.netlogRequest === null) {
    return {
      unpaired: {
        request_id: request.requestId,
        url: event === null ? null : event.url,
        reason: match.spanReason ?? missReportOf(request, requests, clock),
      },
    };
  }
  return {
    pair: {
      request_id: request.requestId,
      netlog_source_id: match.netlogRequest.sourceId,
      devtools_start_ms: request.startMs,
      netlog_begin_ms: match.netlogRequest.begin,
      raw_delta_ms: startDifferenceOf(match.netlogRequest, request, clock).rawMs,
      candidate_count: match.candidateCount,
    },
  };
}

// The record fields of one navigation. `requests` are the NetLog requests of the whole netlog, `clock` is the
// navigation's clock from clockOffsetsOf, and `trace` is the navigation's DevTools trace.
export function navigationRecordOf({ netlog, requests, clock, trace }) {
  const devtoolsRequests = [];
  const pairs = [];
  const unpaired = [];
  for (const request of trace.requests) {
    const event = willBeSentOf(trace, request);
    devtoolsRequests.push(devtoolsRequestOf(request, event));
    if (!isOwnLoader(request, trace)) continue;
    const match = matchOf(request, event, requests, clock, trace);
    if (match.pair === undefined) {
      unpaired.push(match.unpaired);
    } else {
      pairs.push(match.pair);
    }
  }
  const firstWillBeSent = trace.events.find((event) => event.method === WILL_BE_SENT);
  return {
    netlog_time_tick_offset: netlog.constants.timeTickOffset ?? null,
    first_request_wall_time_ms: msOf(firstWillBeSent.wall_time),
    devtools_requests: devtoolsRequests,
    devtools_netlog_pairs: pairs,
    unpaired_devtools_requests: unpaired,
    median_pairs: clock.pairs.map((pair) => ({ url: pair.href, method: pair.method, raw_delta_ms: pair.rawMs })),
  };
}

// The side output's rows for the excluded requests of a navigation, one row per request in trace order. A row names its
// navigation, URL path, request id, loader id suffix (the loader id's last 8 characters) and its NetLog result: the
// source id and end state of the NetLog request nearest the request's start, or null for both when none lies within the
// pairing tolerance. The row also names the offset its navigation used (`offset_source`) and the netlog's pooled pair
// count, because that offset sets the nearest request. A row is neither a count nor a pair.
export function excludedLoaderRowsOf({ page, kind, file, netlog, requests, clock, trace }) {
  return excludedRequestsOf(trace).map((request) => {
    const netlogRequest = nearestNetlogRequestOf(request, requests, clock);
    return {
      record: 'excluded-loader-request',
      page,
      class: kind,
      netlog: path.basename(file),
      navigation: clock.navigation,
      offset_source: clock.offsetSource,
      pooled_pair_count: clock.pooledPairCount,
      url_path: new URL(request.href).pathname,
      request_id: request.requestId,
      loader_id_suffix: request.loaderId.slice(-8),
      netlog_source_id: netlogRequest === null ? null : netlogRequest.sourceId,
      netlog_end_state: netlogRequest === null ? null : endStateOf(netlog, netlogRequest.sourceId),
    };
  });
}
