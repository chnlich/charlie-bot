// Correlates Chrome DevTools observations with the browser netlog. Both timestamps are milliseconds on Chrome's
// monotonic clock. A navigation's clock offset is the median of the raw start deltas of its requests (the NetLog begin
// minus the DevTools start), so one request's delay does not move it. A navigation with fewer than MIN_CLOCK_PAIRS
// pairs takes the pooled offset instead: the median over every pair of every navigation in its netlog file, because
// those navigations share one browser process and one clock.
//
// A DevTools request pairs with a NetLog request through its candidates: the NetLog requests with its URL and its
// method whose first event starts no earlier than the DevTools start minus the pairing tolerance, and no later than the
// DevTools end plus the pairing tolerance, with DevTools times corrected by the navigation's clock offset. A candidate
// also starts before the next navigation starts, when there is a next navigation. A navigation-preload leg is never a
// candidate, and neither is a failed request that never sent its request (abandoned-attempt.mjs). A zero-candidate
// document that the service worker answered is accepted as a cached answer (pairing-rule.mjs). A DevTools request of
// its navigation's own loader with no end event refuses the load; a request of another loader is excluded and never
// pairs (isOwnLoader). One candidate pairs whatever its corrected difference.
// An abandoned attempt (no status, no body) leaves the candidates when one later attempt of its URL replaces it, so the
// later attempt is the request's one candidate (abandoned-attempt.mjs). Two or more candidates pair in start order: the
// navigation's DevTools requests with the same URL and method pair with their NetLog candidates in start order, if the
// counts are equal and each ordered pair is one of its DevTools request's candidates. When the counts differ, that
// span's requests get no pair and their reason names both counts; the load goes on. A pair outside its candidate
// window refuses the load.
// A DevTools navigation with no NetLog navigation is counted only when the caller sets
// countServiceWorkerNavigations and the navigation is one the service worker served without a request
// (served-without-request.mjs); any other count difference refuses the load.

import { median } from './statistics.mjs';
import { isPreloadLeg, isServiceWorkerDocumentAnswer } from './pairing-rule.mjs';
import { isAbandonedAttempt, isUnsentFailure, laterAttemptOf } from './abandoned-attempt.mjs';
import { alignedNavigationsOf } from './served-without-request.mjs';

export const STATUS_PATH = '/api/sessions/status';
// The clock tolerance: the largest navigation clock offset that the clock check accepts, in ms. Host3 calibration
// offsets ranged from -0.079 to +0.963 ms, and 2 ms covers that range.
export const DEVTOOLS_CLOCK_TOLERANCE_MS = 2;
// The fewest pairs that a navigation's own clock offset may rest on. A navigation below it takes the pooled offset of
// its netlog file, and the driver's clock check stops a load whose pooled offset fails.
export const MIN_CLOCK_PAIRS = 3;
// The side output lists each pair whose raw delta lies more than this many ms from the offset its navigation used.
export const CLOCK_PAIR_REPORT_MS = 3;
// The NetLog resolution: NetLog writes each start as a whole millisecond, so a NetLog start can differ from its exact
// time by up to 1 ms.
export const NETLOG_RESOLUTION_MS = 1;
// The pairing tolerance: the clock tolerance plus the NetLog resolution. It sets how far a candidate may start before
// the DevTools start and after the DevTools end.
export const PAIRING_TOLERANCE_MS = DEVTOOLS_CLOCK_TOLERANCE_MS + NETLOG_RESOLUTION_MS;
// Reports print each difference with this many decimal places: DevTools timestamps carry microseconds, so three places
// show every digit a report can rely on.
const REPORT_DECIMALS = 3;

export const isStatusHref = (href) => new URL(href).pathname === STATUS_PATH;

// A refusal by a gate: the navigation count, the clock check or the request start matching. The error keeps the
// message the caller reports and names the gate, so the driver writes its dump for that refusal only. `gate` is
// { kind: 'count', href }, or { kind: 'clock' | 'match', href, toleranceMs }, where toleranceMs is the tolerance the
// gate applies. A clock refusal of the reader adds the navigation whose offset failed; a clock refusal of the run's
// clock check adds `refusals`: each refused navigation as { navigation, offset_ms }. The count gate has no tolerance.
export function gateError(message, gate) {
  return Object.assign(new Error(message), { gate });
}

// A refusal by the match gate. The gate applies the pairing tolerance, so its dump records that value.
export function matchGateError(message, href) {
  return gateError(message, { kind: 'match', href, toleranceMs: PAIRING_TOLERANCE_MS });
}

// The Document requests of the navigation's loader with the document's URL. A navigation has exactly one.
function documentsOf(navigation, documentHref) {
  return navigation.requests.filter((request) => request.href === documentHref
    && request.loaderId === navigation.loaderId && request.type === 'Document');
}

export function documentRequestOf(navigation, documentHref, index) {
  if (typeof navigation.loaderId !== 'string' || navigation.loaderId === '') {
    throw new Error(`DevTools navigation ${index} of ${documentHref} has no loader id`);
  }
  const documents = documentsOf(navigation, documentHref);
  if (documents.length !== 1) {
    throw new Error(`DevTools navigation ${index} of ${documentHref} has ${documents.length} main-frame requests`);
  }
  return documents[0];
}

// The clock of each navigation, in DevTools order: { navigation, netlogRequest, lost, offsetMs, offsetSource,
// ownOffsetMs, pairCount, pooledOffsetMs, pooledPairCount, documentExcessMs, pairs, excludedRequestCount,
// nextNetlogStartMs }. `offsetMs` is
// the offset the navigation's matching uses: its own median, or the pooled offset when `offsetSource` is 'pooled' (the
// navigation has fewer than MIN_CLOCK_PAIRS pairs; see usingPooledOffsets). The window of a navigation runs from its
// NetLog begin to the next navigation's begin, or to the end of the netlog for the last navigation. The document's
// DevTools request pairs with the navigation's own NetLog request, whatever the counts of its URL: a navigation preload
// answer and a service worker's answer both name the document's URL in one navigation, so those counts are not equal.
// Every other request of the navigation's loader and of the window follows the equal-count rule: a URL pairs only when
// its DevTools and NetLog counts in the window are equal, and then the k-th DevTools request of the URL pairs with the
// k-th NetLog request of the URL, in request order. A URL whose counts differ gives no pair, and the count of its
// DevTools requests is `excludedRequestCount`. Each pair's raw delta is its NetLog begin minus its DevTools start, and
// `ownOffsetMs` is the median of the navigation's own raw deltas, or null when it has none. `documentExcessMs` is the
// document's raw delta minus that median, or null for a lost navigation. The returned clocks determine the tolerance;
// this function deliberately does not choose it, and it does not gate the pair count: the driver's clock check does.
//
// The NetLog and DevTools navigation counts must be equal. They may differ only when `countServiceWorkerNavigations` is
// set, and then each DevTools navigation with no NetLog navigation must be lost under served-without-request.mjs. Any
// other difference refuses with the count gate. A lost navigation's `netlogRequest` is null and its `lost` is true.
export function clockOffsetsOf(requests, {
  origin, documentPath, devtoolsNavigations, countServiceWorkerNavigations = false,
}) {
  const documentHref = new URL(documentPath, origin).href;
  const netlogNavigations = requests.filter((request) => request.href === documentHref
    && request.requestType === 'main frame').sort((a, b) => a.begin - b.begin);
  let entries = null;
  if (netlogNavigations.length === devtoolsNavigations.length) {
    entries = equalCountEntriesOf(netlogNavigations, devtoolsNavigations, documentHref);
  } else if (countServiceWorkerNavigations) {
    entries = alignedEntriesOf(requests, { netlogNavigations, devtoolsNavigations, documentHref });
  }
  if (entries === null) {
    throw gateError(`the netlog has ${netlogNavigations.length} navigations for ${documentPath}, but DevTools has `
      + `${devtoolsNavigations.length}`, { kind: 'count', href: documentHref });
  }
  const ownClocks = entries.map((entry, index) => ownClockOf(requests, devtoolsNavigations[index], entry, index));
  return usingPooledOffsets(ownClocks);
}

// The entries of an equal count: each NetLog navigation is the DevTools navigation of its index.
function equalCountEntriesOf(netlogNavigations, devtoolsNavigations, documentHref) {
  return netlogNavigations.map((netlogRequest, index) => ({
    netlogRequest,
    document: documentRequestOf(devtoolsNavigations[index], documentHref, index),
    startMs: netlogRequest.begin,
    nextNetlogStartMs: netlogNavigations[index + 1]?.begin ?? null,
    lost: false,
  }));
}

// The entries of a count that differs, or null when the rule of served-without-request.mjs does not hold. Each DevTools
// navigation needs a loader and exactly one document of that loader, so that the rule can read its document.
function alignedEntriesOf(requests, { netlogNavigations, devtoolsNavigations, documentHref }) {
  const loaded = devtoolsNavigations.every((navigation) => typeof navigation.loaderId === 'string'
    && navigation.loaderId !== '');
  const documents = devtoolsNavigations.map((navigation) => documentsOf(navigation, documentHref));
  if (!loaded || documents.some((list) => list.length !== 1)) return null;
  return alignedNavigationsOf({
    requests,
    netlogNavigations,
    devtoolsNavigations,
    documents: documents.map((list) => list[0]),
    documentHref,
    toleranceMs: PAIRING_TOLERANCE_MS,
  });
}

// The own clock of one DevTools navigation, before pooling: its pairs with the navigation's start and window, and its
// own median and document excess. A lost navigation has no document pair.
function ownClockOf(requests, devtoolsNavigation, entry, index) {
  const { netlogRequest, document, startMs, nextNetlogStartMs, lost } = entry;
  const documentPair = lost ? null : {
    href: netlogRequest.href, method: netlogRequest.method, rawMs: netlogRequest.begin - document.startMs,
  };
  const { pairs, excludedRequestCount } = pairsOf(requests, devtoolsNavigation, {
    navigation: netlogRequest, startMs, document, documentPair, nextNetlogStartMs,
  });
  const ownOffsetMs = pairs.length === 0 ? null : median(pairs.map((pair) => pair.rawMs));
  return {
    navigation: index,
    netlogRequest,
    lost,
    ownOffsetMs,
    pairCount: pairs.length,
    documentExcessMs: documentPair === null ? null : documentPair.rawMs - ownOffsetMs,
    pairs,
    excludedRequestCount,
    nextNetlogStartMs,
  };
}

// The pooled offset of a netlog file: the median raw start delta over every pair of every navigation in the file.
// Navigations recorded in one netlog share one browser process, so their pairs measure one offset. A navigation with
// fewer than MIN_CLOCK_PAIRS pairs takes the pooled offset as its `offsetMs`; any other keeps its own median.
function usingPooledOffsets(clocks) {
  // A netlog with no navigation for the document has no clock to pool.
  if (clocks.length === 0) return clocks;
  const pooledPairs = clocks.flatMap((clock) => clock.pairs);
  const pooledOffsetMs = median(pooledPairs.map((pair) => pair.rawMs));
  return clocks.map((clock) => {
    const pooled = clock.pairCount < MIN_CLOCK_PAIRS;
    return {
      ...clock,
      offsetMs: pooled ? pooledOffsetMs : clock.ownOffsetMs,
      offsetSource: pooled ? 'pooled' : 'own',
      pooledOffsetMs,
      pooledPairCount: pooledPairs.length,
    };
  });
}

// The pairs of one navigation under the rule of clockOffsetsOf, with the document's pair first when there is one, and
// the number of the navigation's DevTools requests whose URL has unequal counts in the window. The window begins at
// `startMs` on the NetLog clock. The document's own requests, the navigation's NetLog request and the document's
// DevTools request, are left out of the equal-count rule.
function pairsOf(requests, devtoolsNavigation, { navigation, startMs, document, documentPair, nextNetlogStartMs }) {
  const windowRequests = requests.filter((request) => request !== navigation && request.begin >= startMs
    && beginsBeforeNextNavigation(request, { nextNetlogStartMs }))
    .sort((a, b) => a.begin - b.begin);
  const sentRequests = devtoolsNavigation.requests
    .filter((request) => request !== document && request.loaderId === devtoolsNavigation.loaderId);
  const hrefs = new Set([...sentRequests, ...windowRequests].map((request) => request.href));
  let excludedRequestCount = 0;
  const pairs = documentPair === null ? [] : [documentPair];
  for (const href of hrefs) {
    const sent = sentRequests.filter((request) => request.href === href);
    const netlog = windowRequests.filter((request) => request.href === href);
    if (sent.length !== netlog.length) {
      excludedRequestCount += sent.length;
      continue;
    }
    sent.forEach((devtoolsRequest, index) => {
      pairs.push({ href, method: netlog[index].method, rawMs: netlog[index].begin - devtoolsRequest.startMs });
    });
  }
  return { pairs, excludedRequestCount };
}

// The pairs of a clock whose raw delta lies more than CLOCK_PAIR_REPORT_MS from the offset it used: the side output
// lists them.
export function clockPairsBeyond(clock) {
  return clock.pairs.filter((pair) => Math.abs(pair.rawMs - clock.offsetMs) > CLOCK_PAIR_REPORT_MS);
}

// Whether a NetLog request begins before the navigation's next navigation starts. The last navigation has no next
// navigation, so no request begins after its end.
export function beginsBeforeNextNavigation(netlogRequest, clock) {
  return clock.nextNetlogStartMs === null || netlogRequest.begin < clock.nextNetlogStartMs;
}

// The start difference of one NetLog request and one DevTools request of the same navigation, in ms. `clock` is that
// navigation's clock, whose offset is the median of its raw deltas. The raw difference keeps the offset. The corrected
// difference subtracts it, and the candidate window uses the corrected difference.
export function startDifferenceOf(netlogRequest, devtoolsRequest, clock) {
  const rawMs = netlogRequest.begin - devtoolsRequest.startMs;
  return { rawMs, offsetMs: clock.offsetMs, correctedMs: rawMs - clock.offsetMs };
}

// Whether a start difference lies within the pairing tolerance. Only the excluded-request rule
// (nearestNetlogRequestOf) reads it: a pairing takes its candidates whatever their corrected difference.
const isWithinTolerance = (difference) => Math.abs(difference.correctedMs) < PAIRING_TOLERANCE_MS;

// The end of a DevTools request on the NetLog clock: its loadingFinished or loadingFailed time, corrected by its
// navigation's clock offset. A request with no end event refuses the load, and the refusal names the request.
function netlogEndOf(devtoolsRequest, clock) {
  if (devtoolsRequest.endMs === null) {
    throw matchGateError(`DevTools request ${devtoolsRequest.requestId} for ${devtoolsRequest.href} in navigation `
      + `${clock.navigation} has no end event`, devtoolsRequest.href);
  }
  return devtoolsRequest.endMs + clock.offsetMs;
}

// The window candidates of a DevTools request: the NetLog requests with its URL and its method whose first event starts
// no earlier than its DevTools start minus the pairing tolerance, starts before the next navigation starts, and starts
// no later than its DevTools end plus the pairing tolerance. A navigation-preload leg is never a candidate
// (pairing-rule.mjs), and neither is a failed request that never sent its request (isUnsentFailure). `clock` is the
// DevTools request's navigation clock.
function windowCandidatesOf(devtoolsRequest, netlogRequests, clock) {
  const latestBegin = netlogEndOf(devtoolsRequest, clock) + PAIRING_TOLERANCE_MS;
  return netlogRequests.filter((request) => request.href === devtoolsRequest.href
    && request.method === devtoolsRequest.method
    && !isPreloadLeg(request)
    && !isUnsentFailure(request)
    && beginsBeforeNextNavigation(request, clock)
    && request.begin <= latestBegin
    && startDifferenceOf(request, devtoolsRequest, clock).correctedMs >= -PAIRING_TOLERANCE_MS);
}

// The abandoned attempts among the window candidates that a later attempt replaces, as `{ abandoned, later }` pairs.
// laterAttemptOf takes the window candidates as its candidates and the window candidates as its claim check, so the
// claim check never applies the replacement itself.
function replacementsOf(devtoolsRequest, netlogRequests, clock, trace) {
  const windowed = windowCandidatesOf(devtoolsRequest, netlogRequests, clock);
  return windowed.filter(isAbandonedAttempt).flatMap((abandoned) => {
    const later = laterAttemptOf({
      devtoolsRequest, abandoned, candidates: windowed, netlogRequests, clock, trace,
      candidatesOf: windowCandidatesOf, toleranceMs: PAIRING_TOLERANCE_MS,
    });
    return later === null ? [] : [{ abandoned, later }];
  });
}

// The candidates of a DevTools request: its window candidates, without an abandoned attempt that a later attempt
// replaces, so the replacing attempt is the one candidate of that fetch. `trace` is the DevTools trace of the request's
// navigation.
export function candidatesOf(devtoolsRequest, netlogRequests, clock, trace) {
  const replaced = replacementsOf(devtoolsRequest, netlogRequests, clock, trace).map(({ abandoned }) => abandoned);
  return windowCandidatesOf(devtoolsRequest, netlogRequests, clock)
    .filter((request) => !replaced.includes(request));
}

// The pairing of a DevTools request: the NetLog request it pairs with, or null when it has no candidate, and the number
// of its candidates. `spanReason` is the reason its start-order span pairs nothing, when the span's counts differ, and
// null otherwise. A zero-candidate request that the service worker answered is accepted as a cached answer: it has
// `cachedAnswer: true` and no NetLog request (pairing-rule.mjs). `trace` is the DevTools trace of the request's
// navigation, which gives the start-order pairing its group when the request has two or more candidates.
// When the chosen NetLog request replaces an abandoned attempt, `abandonedAttempt` names that attempt; otherwise it is
// null.
export function pairingOf(devtoolsRequest, netlogRequests, clock, trace) {
  const candidates = candidatesOf(devtoolsRequest, netlogRequests, clock, trace);
  const pairing = candidatePairingOf(devtoolsRequest, netlogRequests, candidates, clock, trace);
  const replacement = replacementsOf(devtoolsRequest, netlogRequests, clock, trace)
    .find(({ later }) => later === pairing.netlogRequest);
  return {
    spanReason: null,
    ...pairing,
    abandonedAttempt: replacement === undefined ? null : replacement.abandoned,
  };
}

// The pairing of a DevTools request by its candidates: none, one, or two or more, which pair in start order.
function candidatePairingOf(devtoolsRequest, netlogRequests, candidates, clock, trace) {
  if (candidates.length === 0) {
    if (isServiceWorkerDocumentAnswer(devtoolsRequest, trace)) {
      return { netlogRequest: null, candidateCount: 0, cachedAnswer: true };
    }
    return { netlogRequest: null, candidateCount: 0 };
  }
  if (candidates.length === 1) {
    return { netlogRequest: candidates[0], candidateCount: 1 };
  }
  const span = orderedPairOf(devtoolsRequest, netlogRequests, clock, trace);
  return { netlogRequest: span.netlogRequest, candidateCount: candidates.length, spanReason: span.spanReason };
}

const signedMs = (value) => `${value >= 0 ? '+' : ''}${value.toFixed(REPORT_DECIMALS)} ms`;

// The NetLog request that a DevTools request pairs with in start order, for a request with two or more candidates.
// The group is the navigation's own-loader DevTools requests with the request's URL and method, and the NetLog
// candidates of that group. The group's DevTools requests sort by start (equal starts keep the trace's event order),
// and its candidates sort by begin (equal begins by source id). With equal counts, the k-th DevTools request pairs
// with the k-th candidate, and each such pair must be a candidate pair of its DevTools request, so the candidate
// window bounds it. The candidates of the group include a NetLog request of another loader that lies in the window,
// because NetLog names no loader. When the counts differ, the span pairs nothing: the result's `spanReason` names the
// URL, both counts and each corrected delta, and the result's `netlogRequest` is null. A pair outside its window
// refuses the load; the refusal names the URL and the counts, each corrected delta, and the window of the pair.
// Returns { netlogRequest, spanReason }.
function orderedPairOf(devtoolsRequest, netlogRequests, clock, trace) {
  const group = trace.requests.filter((request) => isOwnLoader(request, trace)
    && request.href === devtoolsRequest.href && request.method === devtoolsRequest.method);
  const sent = [...group].sort((a, b) => a.startMs - b.startMs);
  const netlog = [...new Set(group.flatMap((request) => candidatesOf(request, netlogRequests, clock, trace)))]
    .sort((a, b) => a.begin - b.begin || a.sourceId - b.sourceId);
  const where = `${devtoolsRequest.href} ${devtoolsRequest.method} in navigation ${clock.navigation}: `
    + `${sent.length} DevTools requests and ${netlog.length} netlog candidates`;
  const tolerance = `The pairing tolerance is ${PAIRING_TOLERANCE_MS} ms.`;
  const deltaOf = (request, netlogRequest) => `DevTools ${request.requestId} with netlog ${netlogRequest.sourceId} `
    + signedMs(startDifferenceOf(netlogRequest, request, clock).correctedMs);
  if (sent.length !== netlog.length) {
    const deltas = sent.flatMap((request) => netlog.map((netlogRequest) => deltaOf(request, netlogRequest)));
    return {
      netlogRequest: null,
      spanReason: `${where}, so the counts differ and the span pairs nothing. Corrected deltas: ${deltas.join('; ')}. `
        + tolerance,
    };
  }
  const pairs = sent.map((request, index) => ({ request, netlogRequest: netlog[index] }));
  const outside = pairs.filter(({ request, netlogRequest }) => (
    !candidatesOf(request, netlogRequests, clock, trace).includes(netlogRequest)
  ));
  if (outside.length > 0) {
    const named = outside.map(({ request, netlogRequest }) => `the pair of DevTools ${request.requestId} with netlog `
      + `${netlogRequest.sourceId} lies outside the candidate window of ${request.requestId}, which runs from `
      + `${signedMs(-PAIRING_TOLERANCE_MS)} to ${signedMs(request.endMs - request.startMs + PAIRING_TOLERANCE_MS)} `
      + 'of corrected start difference');
    const deltas = pairs.map(({ request, netlogRequest }) => deltaOf(request, netlogRequest));
    throw matchGateError(`${where}, and in start order ${named.join('; ')}. `
      + `Corrected deltas in start order: ${deltas.join('; ')}. ${tolerance}`, devtoolsRequest.href);
  }
  return { netlogRequest: pairs.find(({ request }) => request === devtoolsRequest).netlogRequest, spanReason: null };
}

// The report for a DevTools request with no candidate: "absent" when no NetLog request has its URL and method;
// otherwise the NetLog request of that URL and method that is nearest by the absolute corrected difference, with its
// raw and corrected differences in ms and the note that it lies outside the candidate window.
export function missReportOf(devtoolsRequest, netlogRequests, clock) {
  const differences = netlogRequests.filter((request) => request.href === devtoolsRequest.href
    && request.method === devtoolsRequest.method)
    .map((request) => startDifferenceOf(request, devtoolsRequest, clock));
  if (differences.length === 0) {
    return 'absent';
  }
  const nearest = differences.reduce((best, difference) => (
    Math.abs(difference.correctedMs) < Math.abs(best.correctedMs) ? difference : best
  ));
  return `the nearest netlog request for ${devtoolsRequest.href} ${devtoolsRequest.method} has a raw difference of `
    + `${nearest.rawMs.toFixed(REPORT_DECIMALS)} ms and a corrected difference of `
    + `${nearest.correctedMs.toFixed(REPORT_DECIMALS)} ms, outside the candidate window`;
}

// The own-loader DevTools requests that pair with a NetLog request, across all observed navigations, each with its
// start difference, its navigation's index, the candidate count of its pairing and the abandoned attempt its pairing
// replaced (null when none). `correlation` holds the load's NetLog requests, its DevTools navigations and their clocks,
// where clocks[index] is the clock of devtoolsNavigations[index].
// A request of another loader is not paired here, so its missing end event cannot refuse the load.
export function devtoolsRequestsFor(netlogRequest, { netlogRequests, devtoolsNavigations, clocks }) {
  return devtoolsNavigations.flatMap((navigation, navigationIndex) => navigation.requests
    .filter((request) => request.href === netlogRequest.href && isOwnLoader(request, navigation))
    .flatMap((request) => {
      const clock = clocks[navigationIndex];
      const { netlogRequest: paired, candidateCount, abandonedAttempt } = pairingOf(
        request, netlogRequests, clock, navigation,
      );
      if (paired !== netlogRequest) {
        return [];
      }
      return [{
        request, navigationIndex, candidateCount, abandonedAttempt, ...startDifferenceOf(netlogRequest, request, clock),
      }];
    }));
}

// A request is its navigation's own when its loader is the navigation's main-frame loader.
export function isOwnLoader(request, navigation) {
  return request.loaderId === navigation.loaderId;
}

// The requests of a navigation's trace that belong to another loader: an earlier document's requests that DevTools
// still reports after the next navigation has started. They are excluded from the navigation's window, counting and
// pairing, and the side output lists each one.
export function excludedRequestsOf(navigation) {
  return navigation.requests.filter((request) => !isOwnLoader(request, navigation));
}

// The NetLog request that an excluded DevTools request started: the NetLog request with its URL and method nearest its
// start on the navigation's clock, when that lies within the pairing tolerance, and null otherwise. An excluded request
// has no pairing, so its end event does not bound the search and its absence does not refuse the load.
export function nearestNetlogRequestOf(devtoolsRequest, netlogRequests, clock) {
  let nearest = null;
  for (const request of netlogRequests) {
    if (request.href !== devtoolsRequest.href || request.method !== devtoolsRequest.method) continue;
    if (!beginsBeforeNextNavigation(request, clock)) continue;
    const difference = startDifferenceOf(request, devtoolsRequest, clock);
    if (!isWithinTolerance(difference)) continue;
    if (nearest === null || Math.abs(difference.correctedMs) < Math.abs(nearest.difference.correctedMs)) {
      nearest = { request, difference };
    }
  }
  return nearest === null ? null : nearest.request;
}

// The excluded requests, across the traces, whose NetLog request is `netlogRequest`.
function excludedRequestsObserving(netlogRequest, { netlogRequests, devtoolsNavigations, clocks }) {
  return devtoolsNavigations.flatMap((navigation, navigationIndex) => excludedRequestsOf(navigation)
    .filter((request) => request.href === netlogRequest.href
      && nearestNetlogRequestOf(request, netlogRequests, clocks[navigationIndex]) === netlogRequest));
}

// Whether a DevTools request of any loader observes the NetLog request: an own pairing, or an excluded request's
// nearest NetLog request. A NetLog request that no request observes is one a navigation may count without a DevTools
// request.
export function observedBy(netlogRequest, correlation) {
  return devtoolsRequestsFor(netlogRequest, correlation).length > 0
    || excludedRequestsObserving(netlogRequest, correlation).length > 0;
}
