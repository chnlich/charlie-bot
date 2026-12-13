// The chat page's document requests for one session, as the browser sent and the server answered them: the navigation,
// its navigation preload and any revalidation, the requests the origin's service worker sent for them, and each read
// the page posted for the session. The open scenario keeps these in its JSON, so a request that was not revalidated,
// or that carried no accepted encoding, shows in the record with the headers it went out with.
//
// Only the headers in RECORDED_HEADERS are copied. The page's Cookie carries the access key, so a record never holds
// the Cookie or any header outside that list.

// The wire headers a record keeps: the document's validators, its encodings and its cache directives.
export const RECORDED_HEADERS = Object.freeze([
  'accept-encoding',
  'cache-control',
  'content-encoding',
  'content-length',
  'etag',
  'if-none-match',
  'last-modified',
  'service-worker-navigation-preload',
  'vary',
]);

// The path and query of a request URL. The tab has redacted its token values already.
function pathOf(url) {
  const parsed = new URL(url);
  return parsed.pathname + parsed.search;
}

// One side of a request's wire headers, with the names lower-cased and only the recorded ones kept. Null when Chrome
// reported no headers for the request.
function recordedHeaders(headers) {
  if (headers === null) {
    return null;
  }
  return Object.fromEntries(
    Object.entries(headers)
      .map(([name, value]) => [name.toLowerCase(), value])
      .filter(([name]) => RECORDED_HEADERS.includes(name)));
}

// Whether a request is the session's chat page or its read.
function isChatRequest(method, url, sessionId) {
  const parsed = new URL(url);
  if (parsed.pathname === '/' && parsed.searchParams.get('session') === sessionId) {
    return true;
  }
  return method === 'POST' && parsed.pathname === `/api/sessions/${sessionId}/read`;
}

// The chat page's requests for `sessionId`, oldest first. `tab` is the page's record and `worker` the origin's service
// worker record (Tabs.serviceWorker); each record is a Tab, with its `requests` and `wireHeaders`.
export function documentRecords({ tab, worker }, sessionId) {
  const records = [];
  for (const [source, record] of [['page', tab], ['service-worker', worker]]) {
    for (const [requestId, request] of record.requests) {
      if (!isChatRequest(request.method, request.url, sessionId)) {
        continue;
      }
      const wire = record.wireHeaders.get(requestId) ?? null;
      records.push({
        source,
        method: request.method,
        path: pathOf(request.url),
        startedAt: request.startAt,
        status: request.status,
        wireStatus: request.wireStatus,
        fromDiskCache: request.fromDiskCache,
        fromServiceWorker: request.fromServiceWorker,
        fromMemoryCache: wire?.servedFromMemoryCache ?? false,
        requestHeaders: recordedHeaders(wire?.request ?? null),
        responseHeaders: recordedHeaders(wire?.response ?? null),
      });
    }
  }
  return records.sort((a, b) => a.startedAt - b.startedAt);
}
