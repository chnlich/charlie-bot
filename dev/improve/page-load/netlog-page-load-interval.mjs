// The page-load interval of one load, read from a browser netlog. The module is pure: it takes the parsed netlog and
// the load's counting, and it starts no browser.
//
// The netlog names each event's type, source and phase through its own constants table, so each name is looked up
// there and no number is assumed. A URL request source begins at its REQUEST_ALIVE begin event and ends at its
// REQUEST_ALIVE end event, which follows the final response byte.
//
// The page-load interval is the wall-clock length from the document request's start to the final response byte of the
// counted requests; idle gaps between requests count in it. A request that overlaps another shares the time they both
// cover, so concurrent requests never add up; a request that outlasts the others extends the interval by the part after
// their end.

const OK_STATUSES = new Set([200, 304]);
// The read event that carries the encoded body bytes when a content coding applies.
const CODED_READ_EVENT = 'URL_REQUEST_JOB_BYTES_READ';

function constantOf(netlog, group, name) {
  const value = netlog.constants?.[group]?.[name];
  if (value === undefined) {
    throw new Error(`the netlog's ${group} table has no ${name}`);
  }
  return value;
}

// Every URL request of the netlog, with its href, its span in milliseconds, its HTTP status and its body bytes. The
// body bytes are the encoded bytes the network delivered: the netlog logs them as URL_REQUEST_JOB_BYTES_READ when a
// content coding applies, and as URL_REQUEST_JOB_FILTERED_BYTES_READ, which is the same count, when none does.
export function requestsOf(netlog) {
  const eventType = (name) => constantOf(netlog, 'logEventTypes', name);
  const sourceType = constantOf(netlog, 'logSourceType', 'URL_REQUEST');
  const phaseBegin = constantOf(netlog, 'logEventPhase', 'PHASE_BEGIN');
  const phaseEnd = constantOf(netlog, 'logEventPhase', 'PHASE_END');
  const alive = eventType('REQUEST_ALIVE');
  const headers = eventType('HTTP_TRANSACTION_READ_RESPONSE_HEADERS');
  const codedRead = eventType(CODED_READ_EVENT);
  const filteredRead = eventType('URL_REQUEST_JOB_FILTERED_BYTES_READ');
  const bySource = new Map();
  for (const event of netlog.events) {
    if (event.source.type !== sourceType) {
      continue;
    }
    let request = bySource.get(event.source.id);
    if (request === undefined) {
      request = { href: null, begin: null, end: null, status: null, codedBytes: 0, hasCoded: false, filteredBytes: 0 };
      bySource.set(event.source.id, request);
    }
    if (event.type === alive) {
      if (event.phase === phaseBegin) {
        request.href = new URL(event.params.url).href;
        request.begin = Number(event.time);
      } else if (event.phase === phaseEnd) {
        request.end = Number(event.time);
      }
    } else if (event.type === headers) {
      request.status ??= Number(event.params.headers[0].split(' ')[1]);
    } else if (event.type === codedRead) {
      request.hasCoded = true;
      request.codedBytes += event.params.byte_count;
    } else if (event.type === filteredRead) {
      request.filteredBytes += event.params.byte_count;
    }
  }
  return [...bySource.values()].filter((request) => request.href !== null);
}

const bytesOf = (request) => (request.hasCoded ? request.codedBytes : request.filteredBytes);
const sumOf = (values) => values.reduce((total, value) => total + value, 0);

// The page-load interval of load `load` of the document path (0 is the first document request in the netlog), with the
// bytes of the counted requests and the idle voice prefetch's background cost.
//
//   origin         the page's origin, as the netlog names its URLs
//   documentPath   the document's path and query, the first request of the counted list
//   counted        the counted paths: each is the first request for its URL inside the load
//   background     the paths of the idle voice prefetch: they stay out of the interval
//   load           which document request in the netlog starts the load
//
// A load's requests run from its document request up to the next document request. A counted path with no request in
// its load, one that never ends, or one that answers neither 200 nor 304 is refused by name.
export function pageLoadFromNetlog(netlog, { origin, documentPath, counted, background, load }) {
  if (counted.length === 0) {
    throw new Error(`the counted list of ${documentPath} is empty, so the load has no page-load interval`);
  }
  const requests = requestsOf(netlog).sort((a, b) => a.begin - b.begin);
  const hrefOf = (path) => new URL(path, origin).href;
  const documents = requests.filter((request) => request.href === hrefOf(documentPath));
  if (load >= documents.length) {
    throw new Error(`the netlog has ${documents.length} requests for ${documentPath}, so it has no load ${load}`);
  }
  const document = documents[load];
  const nextDocument = documents[load + 1];
  const inLoad = (request) => request.begin >= document.begin
    && (nextDocument === undefined || request.begin < nextDocument.begin);
  const requestFor = (path) => {
    const found = requests.find((request) => request.href === hrefOf(path) && inLoad(request));
    if (found === undefined) {
      throw new Error(`load ${load} of ${documentPath} has no request for ${path}`);
    }
    if (found.end === null) {
      throw new Error(`the request for ${path} never ends in the netlog`);
    }
    if (!OK_STATUSES.has(found.status)) {
      throw new Error(`the request for ${path} answers ${found.status ?? 'no status'}, not 200 or 304`);
    }
    return found;
  };
  if (document.end === null) {
    throw new Error(`the document request for ${documentPath} never ends in the netlog`);
  }
  const countedRequests = counted.map(requestFor);
  const final = countedRequests.reduce((latest, request) => (request.end > latest.end ? request : latest));
  const voice = background.map(requestFor);
  return {
    interval_ms: final.end - document.begin,
    bytes: sumOf(countedRequests.map(bytesOf)),
    document_ms: document.end - document.begin,
    last_path: new URL(final.href).pathname + new URL(final.href).search,
    voice_bytes: sumOf(voice.map(bytesOf)),
    voice_ms: voice.length === 0 ? 0 : Math.max(...voice.map((r) => r.end)) - Math.min(...voice.map((r) => r.begin)),
  };
}
