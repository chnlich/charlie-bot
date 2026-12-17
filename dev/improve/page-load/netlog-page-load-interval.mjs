// The page-load interval of one load, read from a browser netlog. The module is pure: it takes the parsed netlog and
// the load's counting, and it starts no browser.
//
// The netlog names each event's type, source and phase through its own constants table, so each name is looked up
// there and no number is assumed. A URL request source begins at its REQUEST_ALIVE begin event and ends at its
// REQUEST_ALIVE end event, which follows the final response byte. Its request type is the one that its
// URL_REQUEST_START_JOB begin event names.
//
// The page-load interval (dev/improve/perf.md, M3) runs from the start that M3 gives the navigation to the final
// response byte of the counted requests. Idle gaps between requests count in it, and a request that overlaps another
// shares the time they both cover, so concurrent requests never add up.

import {
  beginsBeforeNextNavigation, candidatesOf, clockOffsetsOf, devtoolsRequestsFor, documentRequestOf, gateError,
  isOwnLoader, isStatusHref, matchGateError, missReportOf, observedBy, pairingOf,
} from './devtools-netlog-correlation.mjs';
import { isPreloadLeg, isServiceWorkerDocumentAnswer, USE_PRELOAD_LEG_EXCLUSION } from './pairing-rule.mjs';
import {
  bodyBytesOf as bytesOf, isAbandonedAttempt, isFailedRequest, isUnsentFailure,
} from './abandoned-attempt.mjs';
import { headerNameOf, sendHeaderTypesOf } from './send-request-headers.mjs';

const OK_STATUSES = new Set([200, 304]);
// The read event that carries the encoded body bytes when a content coding applies.
const CODED_READ_EVENT = 'URL_REQUEST_JOB_BYTES_READ';
// The request type that a navigation's own request carries in the netlog.
const MAIN_FRAME = 'main frame';
// The media type of a document: the page route's 200 answer is HTML.
const DOCUMENT_MEDIA_TYPE = 'text/html';

// The media type of an answer, lowercase and without its parameters, or null when the answer names no Content-Type.
function mediaTypeOf(headers) {
  const line = headers.find((header) => /^content-type:/i.test(header));
  return line === undefined ? null : line.slice(line.indexOf(':') + 1).split(';')[0].trim().toLowerCase();
}

function constantOf(netlog, group, name) {
  const value = netlog.constants?.[group]?.[name];
  if (value === undefined) {
    throw new Error(`the netlog's ${group} table has no ${name}`);
  }
  return value;
}

// Every URL request of the netlog, with its source id, its href, its span in milliseconds, its request type, its
// method, its HTTP status, its media type, its body bytes, the lowercase names of the request headers it sent
// (sendHeaderNames, from its send-headers events), its net error (netError, from its REQUEST_ALIVE end event, null
// when that event names none) and whether it sent its request (sent). The request type and the method are undefined
// when the netlog has no start event for the request. The status and the media type are null when the answer has no
// response headers. The body bytes are the encoded bytes the network delivered: the netlog logs them as
// URL_REQUEST_JOB_BYTES_READ when a content coding applies, and as URL_REQUEST_JOB_FILTERED_BYTES_READ, which is the
// same count, when none does. `sent` is read only for a failed request (a negative netError), from its
// HTTP_TRANSACTION_SEND_REQUEST events; it is null for every other request.
export function requestsOf(netlog) {
  const eventType = (name) => constantOf(netlog, 'logEventTypes', name);
  const sourceType = constantOf(netlog, 'logSourceType', 'URL_REQUEST');
  const phaseBegin = constantOf(netlog, 'logEventPhase', 'PHASE_BEGIN');
  const phaseEnd = constantOf(netlog, 'logEventPhase', 'PHASE_END');
  const alive = eventType('REQUEST_ALIVE');
  const start = eventType('URL_REQUEST_START_JOB');
  const headers = eventType('HTTP_TRANSACTION_READ_RESPONSE_HEADERS');
  const codedRead = eventType(CODED_READ_EVENT);
  const filteredRead = eventType('URL_REQUEST_JOB_FILTERED_BYTES_READ');
  // The send-headers types are looked up only when part 1 is on, so a netlog without them reads as before with it off.
  const sendHeaders = USE_PRELOAD_LEG_EXCLUSION ? sendHeaderTypesOf(netlog) : new Set();
  const bySource = new Map();
  for (const event of netlog.events) {
    if (event.source.type !== sourceType) {
      continue;
    }
    let request = bySource.get(event.source.id);
    if (request === undefined) {
      request = {
        sourceId: event.source.id, href: null, begin: null, end: null, requestType: undefined, method: undefined,
        status: null, mediaType: null, codedBytes: 0, hasCoded: false, filteredBytes: 0, sendHeaderNames: new Set(),
        netError: null, sent: null,
      };
      bySource.set(event.source.id, request);
    }
    if (event.type === alive) {
      if (event.phase === phaseBegin) {
        request.href = new URL(event.params.url).href;
        request.begin = Number(event.time);
      } else if (event.phase === phaseEnd) {
        request.end = Number(event.time);
        request.netError = event.params?.net_error ?? null;
      }
    } else if (event.type === start) {
      if (event.phase === phaseBegin) {
        request.requestType = event.params.request_type;
        request.method = event.params.method;
      }
    } else if (event.type === headers && request.status === null) {
      request.status = Number(event.params.headers[0].split(' ')[1]);
      request.mediaType = mediaTypeOf(event.params.headers);
    } else if (event.type === codedRead) {
      request.hasCoded = true;
      request.codedBytes += event.params.byte_count;
    } else if (event.type === filteredRead) {
      request.filteredBytes += event.params.byte_count;
    } else if (sendHeaders.has(event.type)) {
      for (const line of event.params.headers) request.sendHeaderNames.add(headerNameOf(line));
    }
  }
  const requests = [...bySource.values()].filter((request) => request.href !== null);
  // The send event is looked up only when a request failed, so a netlog with no failed request needs no such event.
  const failed = requests.filter(isFailedRequest);
  if (failed.length > 0) {
    const sendRequest = eventType('HTTP_TRANSACTION_SEND_REQUEST');
    const sentSources = new Set(netlog.events
      .filter((event) => event.source.type === sourceType && event.type === sendRequest)
      .map((event) => event.source.id));
    for (const request of failed) request.sent = sentSources.has(request.sourceId);
  }
  return requests;
}

const sumOf = (values) => values.reduce((total, value) => total + value, 0);
const isHtmlAnswer = (request) => request.status === 200 && request.mediaType === DOCUMENT_MEDIA_TYPE;
// The body-less answers: no response headers, or the 204 that the product gives a navigation preload.
const PRELOAD_NO_CONTENT = 204;
const isBodylessAnswer = (request) => request.status === null || request.status === PRELOAD_NO_CONTENT;
// The first of the cached answer's three conditions that a navigation with no document fails, in navigationsOf's
// order. When the first two hold, the cached answer fails on the third.
function failedCachedConditionOf(navigation) {
  if (!isBodylessAnswer(navigation)) return `its NetLog answer's status is ${navigation.status}, not null or 204`;
  if (!isPreloadLeg(navigation)) return 'its NetLog request is not a navigation-preload leg';
  return 'the DevTools document is not a service-worker answer';
}

function requestBelongsToNavigation(request, navigation, correlation) {
  const devtoolsRequests = devtoolsRequestsFor(request, correlation);
  return !observedBy(request, correlation) || devtoolsRequests.some(({ request: devtoolsRequest }) => (
    devtoolsRequest.loaderId === '' || devtoolsRequest.loaderId === navigation.loaderId
  ));
}

function requestMatchesNavigation(request, navigation, correlation) {
  return devtoolsRequestsFor(request, correlation).some(({ request: devtoolsRequest }) => (
    devtoolsRequest.loaderId === '' || devtoolsRequest.loaderId === navigation.loaderId
  ));
}

// A navigation's NetLog requests are the route requests from its main-frame start to the next main-frame start, or to
// the end of the netlog for the last navigation. DevTools loader ids remove a late request from an earlier page from
// that span. A route 200 HTML fetched by a service worker answers the navigation only when its main-frame Document
// response came from that worker. The product answers a navigation preload with a body-less 204, and NetLog may or may
// not record that response, depending on timing: it records the 204 when the preload's headers arrive before the leg is
// cancelled, and holds no response for the leg otherwise. A navigation-preload leg with no status or a 204 is never the
// document. When the worker answered that leg from its cache, the document is the cached response, which DevTools
// reports with its own times (pairing-rule.mjs, part 2). Every navigation must resolve to exactly one document.
// `correlation` holds each navigation's clock, in DevTools order. A navigation that the service worker served without a
// request has no NetLog navigation, so its document is the service worker's answer with no bytes
// (servedWithoutRequestDocumentOf).
function navigationsOf(routed, documentPath, documentHref, correlation, clockToleranceMs) {
  const { devtoolsNavigations, clocks } = correlation;
  return clocks.map((clock) => {
    const index = clock.navigation;
    const trace = devtoolsNavigations[index];
    const devtoolsDocument = documentRequestOf(trace, documentHref, index);
    const { offsetMs } = clock;
    if (Math.abs(offsetMs) > clockToleranceMs) {
      throw gateError(`navigation ${index} of ${documentPath} has a NetLog/DevTools start offset of `
        + `${offsetMs} ms, beyond ${clockToleranceMs} ms`,
      { kind: 'clock', navigation: index, href: documentHref, toleranceMs: clockToleranceMs });
    }
    if (clock.lost) {
      return {
        begin: devtoolsDocument.startMs + offsetMs,
        document: servedWithoutRequestDocumentOf(devtoolsDocument, offsetMs),
        trace, loaderId: trace.loaderId, clock,
      };
    }
    const navigation = clock.netlogRequest;
    const issued = routed.filter((request) => request.begin >= navigation.begin
      && beginsBeforeNextNavigation(request, clock)
      && requestBelongsToNavigation(request, trace, correlation));
    const documents = issued.filter((request) => {
      if (request === navigation) {
        return request.status === 304 || isHtmlAnswer(request)
          || (request.status === null && devtoolsDocument.fromServiceWorker && !isPreloadLeg(request));
      }
      return request.requestType !== MAIN_FRAME && isHtmlAnswer(request) && devtoolsDocument.fromServiceWorker;
    });
    const cachedDocuments = documents.length === 0 && isBodylessAnswer(navigation) && isPreloadLeg(navigation)
      && isServiceWorkerDocumentAnswer(devtoolsDocument, trace) ? [{
        href: documentHref, begin: devtoolsDocument.startMs + offsetMs, end: devtoolsDocument.endMs + offsetMs,
        devtoolsStartMs: devtoolsDocument.startMs, status: devtoolsDocument.status, hasCoded: false, codedBytes: 0,
        filteredBytes: 0, fromDevToolsCache: true,
      }] : [];
    const found = [...documents, ...cachedDocuments];
    if (found.length !== 1) {
      const cause = found.length === 0
        ? `: the cached answer fails because ${failedCachedConditionOf(navigation)}` : '';
      throw new Error(`navigation ${index} of ${documentPath} has ${found.length} documents, not one${cause}`);
    }
    return { begin: navigation.begin, document: found[0], trace, loaderId: trace.loaderId, clock };
  });
}

// The document of a navigation that the service worker served without a request: zero bytes, and DevTools' times under
// the navigation's clock offset, as a zero-byte service worker answer has (cachedRequestOf). `servedWithoutRequest`
// marks it, so that the output tells its zero bytes from a measured document.
function servedWithoutRequestDocumentOf(devtoolsDocument, offsetMs) {
  return {
    href: devtoolsDocument.href,
    begin: devtoolsDocument.startMs + offsetMs,
    end: devtoolsDocument.endMs + offsetMs,
    devtoolsStartMs: devtoolsDocument.startMs,
    status: devtoolsDocument.status,
    hasCoded: false,
    codedBytes: 0,
    filteredBytes: 0,
    fromDevToolsCache: false,
    servedWithoutRequest: true,
  };
}

// The page-load interval of navigation `load` of the document path (0 is the first navigation in the netlog), with the
// bytes of the counted requests and the idle voice prefetch's background cost.
//
//   origin         the page's origin, as the netlog names its URLs
//   documentPath   the page route's path and query, the first request of the counted list
//   counted        the counted paths: each is the first request for its URL inside the navigation, and the status path
//                  is the first status request from the navigation's DevTools loader, whatever its query
//   background     the paths of the idle voice prefetch: they stay out of the interval
//   load           which navigation in the netlog the load is
//   devtoolsNavigations the requests observed by DevTools for each navigation, in navigation order
//   clockToleranceMs the largest navigation clock offset the clock check accepts (the clock tolerance)
//   countServiceWorkerNavigations  when set, a DevTools navigation that the service worker served without a request
//                  counts as a navigation with zero document bytes (served-without-request.mjs); default false
//
// Every navigation of the netlog must have exactly one document, and a navigation with zero or several is refused by
// name. A status request must pair with a NetLog request under the candidate rule (devtools-netlog-correlation.mjs).
// A captured path absent from NetLog is accepted only when DevTools reports a finished Service Worker or Cache Storage
// response, or a finished memory-cache hit (cachedRequestOf). Its network bytes are zero, and its begin and end are
// DevTools' times under the navigation's clock offset. A path whose DevTools span and NetLog candidates differ in
// number is read as its span's group (countMismatchRequestOf), and the load goes on. Other missing paths, unfinished
// requests, and answers other than 200 or 304 are refused.
export function pageLoadFromNetlog(netlog, options) {
  return readLoadFromNetlog(netlog, options).sample;
}

// The page-load sample of the load, the matching of each counted path, the load's document record, its count of
// navigation-preload legs (both read before the sample's 304 rule) and the excluded requests of the load: each failed
// request of the load that never sent its request, with its source id and the reason the candidate rule leaves it out.
// The matching of a path says how its request matched DevTools, with the raw start difference, the corrected start
// difference, the navigation offset in ms and the candidate count. The driver writes these matches as the
// matching-delta file.
export function readLoadFromNetlog(netlog, {
  origin, documentPath, counted, background, load, devtoolsNavigations, clockToleranceMs, countServiceWorkerNavigations,
}) {
  if (counted.length === 0) {
    throw new Error(`the counted list of ${documentPath} is empty, so the load has no page-load interval`);
  }
  if (!Array.isArray(devtoolsNavigations) || !Number.isFinite(clockToleranceMs) || clockToleranceMs < 0) {
    throw new Error(`the DevTools navigation traces and measured clock tolerance are required for ${documentPath}`);
  }
  const requests = requestsOf(netlog).sort((a, b) => a.begin - b.begin);
  const hrefOf = (path) => new URL(path, origin).href;
  const routed = requests.filter((request) => request.href === hrefOf(documentPath));
  if (routed.some((request) => request.requestType === undefined)) {
    throw new Error(`a request for ${documentPath} has no request type in the netlog`);
  }
  const clocks = clockOffsetsOf(requests, {
    origin, documentPath, devtoolsNavigations, countServiceWorkerNavigations,
  });
  const correlation = { netlogRequests: requests, devtoolsNavigations, clocks };
  const navigations = navigationsOf(routed, documentPath, hrefOf(documentPath), correlation, clockToleranceMs);
  if (load >= navigations.length) {
    throw new Error(
      `the netlog has ${navigations.length} navigations for ${documentPath}, so it has no navigation ${load}`,
    );
  }
  const { begin, document, trace, clock } = navigations[load];
  const inLoad = (request) => request.begin >= begin && beginsBeforeNextNavigation(request, clock);
  const currentLoaderRequests = trace.requests.filter((request) => request.loaderId === trace.loaderId);
  const firstStatus = currentLoaderRequests.filter((request) => isStatusHref(request.href))
    .sort((a, b) => a.startMs - b.startMs)[0];
  const statusRequest = () => {
    if (firstStatus === undefined) {
      throw new Error(`navigation ${load} of ${documentPath} has no status request from its main-frame loader`);
    }
    const { netlogRequest: request, spanReason } = pairingOf(firstStatus, requests, clock, trace);
    if (request === null) {
      throw matchGateError(`navigation ${load} of ${documentPath} has no NetLog match for its first status request `
        + `by URL, method and start time: ${spanReason ?? missReportOf(firstStatus, requests, clock)}`,
        firstStatus.href);
    }
    if (!inLoad(request) || !requestBelongsToNavigation(request, navigations[load], correlation)) {
      throw matchGateError(`navigation ${load} of ${documentPath} has a status request outside its navigation`,
        request.href);
    }
    return completedNetlogRequest(request, `/api/sessions/status`, load, documentPath);
  };
  const needsStatus = counted.some((requestPath) => isStatusHref(hrefOf(requestPath)));
  const selectedStatus = needsStatus ? statusRequest() : null;
  const cacheOnly = new Map();

  const requestFor = (path) => {
    if (path === documentPath) {
      return document;
    }
    const href = hrefOf(path);
    if (isStatusHref(href)) return selectedStatus;

    const traceRequest = currentLoaderRequests.filter((request) => request.href === href)
      .sort((a, b) => a.startMs - b.startMs)[0];
    if (traceRequest !== undefined && cacheOnly.has(href)) return cacheOnly.get(href);

    // Ordinary requests are assigned by URL and their DevTools loader within the navigation window. A Service Worker
    // may start a fetch after its page request begins, and the status request takes its pairing alone.
    const candidates = requests.filter((request) => request.href === href && inLoad(request));
    const found = candidates.find((request) => requestMatchesNavigation(request, navigations[load], correlation));
    if (found !== undefined && found.status !== null) {
      return completedNetlogRequest(found, path, load, documentPath);
    }
    if (traceRequest !== undefined) {
      // A span has NetLog candidates in the load, so a path with none keeps its cached-answer reading.
      const spanReason = candidates.length === 0 ? null : pairingOf(traceRequest, requests, clock, trace).spanReason;
      const read = spanReason === null
        ? cachedRequestOf(traceRequest, path, load, documentPath, clock.offsetMs)
        : countMismatchRequestOf(traceRequest, path, load, documentPath, { netlogRequests: requests, clock, trace });
      cacheOnly.set(href, read);
      return read;
    }
    const unobserved = candidates.find((request) => !observedBy(request, correlation));
    if (unobserved !== undefined) {
      return completedNetlogRequest(unobserved, path, load, documentPath);
    }
    if (candidates.length === 0) {
      throw new Error(`navigation ${load} of ${documentPath} has no request for ${path}`);
    }
    throw matchGateError(`navigation ${load} of ${documentPath} has no request for ${path} from its main-frame loader`,
      href);
  };
  if (document.end === null) {
    throw new Error(`the document of ${documentPath} never ends in the netlog`);
  }
  // Paths that name one request, such as the status path's entries of one capture, count that request once.
  const countedFor = counted.map((requestPath) => ({ path: requestPath, request: requestFor(requestPath) }));
  const countedRequests = [...new Set(countedFor.map((entry) => entry.request))];
  const final = countedRequests.reduce((latest, request) => (request.end > latest.end ? request : latest));
  const voice = background.map((requestPath) => requestFor(requestPath));
  // The abandoned attempts that the counted requests' pairings replaced: their bytes are wire bytes of the load.
  const abandonedAttempts = countedRequests
    .map((request) => abandonedAttemptOf(request, navigations[load], correlation))
    .filter((attempt) => attempt !== null);
  const sample = {
    interval_ms: final.end - begin,
    bytes: sumOf([...countedRequests.map((request) => (
      request === document && request.status === 304 ? 0 : bytesOf(request)
    )), ...abandonedAttempts.map(bytesOf)]),
    abandoned_attempt_pairs: abandonedAttempts.length,
    document_ms: document.end - document.begin,
    last_path: new URL(final.href).pathname + new URL(final.href).search,
    voice_bytes: sumOf(voice.map(bytesOf)),
    voice_ms: voice.length === 0 ? 0 : Math.max(...voice.map((r) => r.end)) - Math.min(...voice.map((r) => r.begin)),
  };
  const matches = countedFor.map(({ path, request }) => ({
    url: hrefOf(path), ...matchOf(request, navigations[load], correlation),
  }));
  // The failed requests of the load that never sent their request: the candidate rule leaves them out of the pairing.
  const excluded = requests.filter((request) => inLoad(request) && isUnsentFailure(request)).map((request) => ({
    source_id: request.sourceId,
    reason: `REQUEST_ALIVE ended with net error ${request.netError} and no HTTP_TRANSACTION_SEND_REQUEST event`,
  }));
  // The document as the NetLog recorded it, before the 304 rule above zeroes its bytes: the status and the body bytes
  // of the load's document, and the count of navigation-preload legs the load sent (preload-pair.mjs checks both).
  const preloadLegs = routed.filter((request) => inLoad(request) && isPreloadLeg(request)).length;
  return {
    sample,
    matches,
    excluded,
    document: {
      status: document.status, bytes: bytesOf(document), servedWithoutRequest: document.servedWithoutRequest === true,
    },
    preloadLegs,
  };
}

// How a counted request matched DevTools. A request served from DevTools' cache has no NetLog begin, and a request the
// navigation never observed has no DevTools start. A matched request reports the first DevTools request of its
// navigation that pairs with it: the raw start difference, the corrected difference and the offset of the clock of the
// navigation that observed the DevTools request, all in ms, and the candidate count of that DevTools request's pairing.
// The candidate count is null for a request without a DevTools pair.
function matchOf(request, navigation, correlation) {
  if (request.servedWithoutRequest === true) {
    return {
      match: 'service-worker-no-request', netlog_begin_ms: null, devtools_start_ms: request.devtoolsStartMs,
      delta_ms: null, corrected_delta_ms: null, navigation_offset_ms: null, offset_source: null,
      pooled_pair_count: null, candidate_count: null,
    };
  }
  if (request.fromDevToolsCache === true) {
    return {
      match: 'devtools-cache', netlog_begin_ms: null, devtools_start_ms: request.devtoolsStartMs, delta_ms: null,
      corrected_delta_ms: null, navigation_offset_ms: null, offset_source: null, pooled_pair_count: null,
      candidate_count: null,
    };
  }
  const observed = devtoolsRequestsFor(request, correlation)
    .filter(({ request: devtoolsRequest }) => (
      devtoolsRequest.loaderId === '' || devtoolsRequest.loaderId === navigation.loaderId
    ));
  if (observed.length === 0) {
    return {
      match: 'netlog-only', netlog_begin_ms: request.begin, devtools_start_ms: null, delta_ms: null,
      corrected_delta_ms: null, navigation_offset_ms: null, offset_source: null, pooled_pair_count: null,
      candidate_count: null,
    };
  }
  const [first] = observed;
  const { offsetSource, pooledPairCount } = correlation.clocks[first.navigationIndex];
  return {
    match: 'matched',
    netlog_begin_ms: request.begin,
    devtools_start_ms: first.request.startMs,
    delta_ms: first.rawMs,
    corrected_delta_ms: first.correctedMs,
    navigation_offset_ms: first.offsetMs,
    offset_source: offsetSource,
    pooled_pair_count: pooledPairCount,
    candidate_count: first.candidateCount,
  };
}

// The abandoned attempt that a counted request's pairing replaced (abandoned-attempt.mjs), or null. The first
// pairing of the request decides it, as matchOf reads it.
function abandonedAttemptOf(request, navigation, correlation) {
  const [first] = devtoolsRequestsFor(request, correlation).filter(({ request: devtoolsRequest }) => (
    devtoolsRequest.loaderId === '' || devtoolsRequest.loaderId === navigation.loaderId
  ));
  return first === undefined ? null : first.abandonedAttempt;
}

function completedNetlogRequest(request, path, load, documentPath) {
  if (request.end === null) {
    throw new Error(`navigation ${load} of ${documentPath}: the request for ${path} never ends in the netlog`);
  }
  if (!OK_STATUSES.has(request.status)) {
    throw new Error(`navigation ${load} of ${documentPath}: the request for ${path} answers `
      + `${request.status ?? 'no status'}, not 200 or 304`);
  }
  return request;
}

// The group of a count-mismatch span, read as one request. The span's DevTools requests and NetLog candidates differ in
// number, so the span pairs nothing (devtools-netlog-correlation.mjs), and the load goes on. The group is the
// navigation's own-loader DevTools requests with the path's URL and method, with their NetLog candidates. The group's
// bytes and its begin and end count. A candidate that never ends refuses the load as a broken log, and so does an
// answer other than 200 or 304 from a candidate that is not an abandoned attempt (abandoned-attempt.mjs).
function countMismatchRequestOf(devtoolsRequest, path, load, documentPath, { netlogRequests, clock, trace }) {
  const group = trace.requests.filter((request) => isOwnLoader(request, trace)
    && request.href === devtoolsRequest.href && request.method === devtoolsRequest.method);
  const candidates = [...new Set(group.flatMap((request) => candidatesOf(request, netlogRequests, clock, trace)))];
  for (const candidate of candidates) {
    if (candidate.end === null) {
      throw new Error(`navigation ${load} of ${documentPath}: the request for ${path} never ends in the netlog`);
    }
    if (!isAbandonedAttempt(candidate) && !OK_STATUSES.has(candidate.status)) {
      throw matchGateError(`navigation ${load} of ${documentPath}: the count-mismatched request for ${path} has a `
        + `candidate that answers ${candidate.status ?? 'no status'}, not 200 or 304`, devtoolsRequest.href);
    }
  }
  return {
    href: devtoolsRequest.href,
    begin: Math.min(...candidates.map((request) => request.begin)),
    end: Math.max(...candidates.map((request) => request.end)),
    hasCoded: false,
    codedBytes: 0,
    filteredBytes: sumOf(candidates.map(bytesOf)),
  };
}

// A request with no NetLog answer counts as cached when DevTools reports a finished Service Worker or Cache Storage
// response, or a finished memory-cache hit. Chrome serves a memory-cache hit from memory, so it reads nothing from the
// network or the disk and NetLog writes no entry for it. A disk-cache read leaves a NetLog entry, so a disk-cache hit
// does not count. The refusal names each flag that fails. The begin and end are DevTools' times, corrected by the
// navigation's clock offset onto the NetLog clock.
function cachedRequestOf(request, path, load, documentPath, clockOffsetMs) {
  const cacheStorage = request.serviceWorkerResponseSource === 'cache-storage';
  const endFailures = [
    ...(request.finished ? [] : ['finished=false']),
    ...(request.failed ? ['failed=true'] : []),
    ...(request.endMs === null ? ['endMs=null'] : []),
  ];
  const serviceWorker = request.fromServiceWorker || cacheStorage;
  const failures = serviceWorker ? endFailures : [
    ...(request.servedFromCache ? [] : ['servedFromCache=false']),
    ...(request.fromDiskCache ? ['fromDiskCache=true'] : []),
    ...endFailures,
  ];
  if (failures.length > 0) {
    throw matchGateError(`navigation ${load} of ${documentPath}: the request for ${path} is absent from the netlog `
      + `and DevTools did not report a finished Service Worker, Cache Storage or memory-cache response `
      + `(requestId=${request.requestId}, loaderId=${request.loaderId}, type=${request.type}, `
      + `status=${request.status}, `
      + `startMs=${request.startMs}, fromServiceWorker=${request.fromServiceWorker}, `
      + `source=${request.serviceWorkerResponseSource}, fromDiskCache=${request.fromDiskCache}, `
      + `fromPrefetchCache=${request.fromPrefetchCache}, servedFromCache=${request.servedFromCache}, `
      + `finished=${request.finished}, failed=${request.failed}); failing flags: ${failures.join(', ')}`, request.href);
  }
  if (!OK_STATUSES.has(request.status)) {
    throw new Error(`navigation ${load} of ${documentPath}: the cached request for ${path} answers `
      + `${request.status ?? 'no status'}, not 200 or 304`);
  }
  return {
    href: request.href,
    begin: request.startMs + clockOffsetMs,
    end: request.endMs + clockOffsetMs,
    devtoolsStartMs: request.startMs,
    status: request.status,
    hasCoded: false,
    codedBytes: 0,
    filteredBytes: 0,
    fromDevToolsCache: true,
  };
}

// The end state of one NetLog URL request, for the side output: CANCELLED when its events hold a CANCELLED event,
// FINISHED when they hold its REQUEST_ALIVE end, and OPEN otherwise.
export function endStateOf(netlog, sourceId) {
  const eventType = (name) => constantOf(netlog, 'logEventTypes', name);
  const sourceType = constantOf(netlog, 'logSourceType', 'URL_REQUEST');
  const phaseEnd = constantOf(netlog, 'logEventPhase', 'PHASE_END');
  const events = netlog.events.filter((event) => event.source.id === sourceId && event.source.type === sourceType);
  if (events.some((event) => event.type === eventType('CANCELLED'))) return 'CANCELLED';
  if (events.some((event) => event.type === eventType('REQUEST_ALIVE') && event.phase === phaseEnd)) return 'FINISHED';
  return 'OPEN';
}
