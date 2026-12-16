// The page-load pairing rule, in two parts. devtools-netlog-correlation.mjs applies part 1 in candidatesOf and part 2
// in pairingOf. pairingOf also applies the abandoned-attempt rule of abandoned-attempt.mjs after its candidate choice;
// the rest of the correlation is unchanged.
//
// Part 1, a navigation-preload leg is not a candidate. A NetLog request whose send-headers event carries the request
// header Service-Worker-Navigation-Preload is a navigation-preload leg. The page never reads its response, so that
// response is not the one the page used.
//
// Part 2, a zero-candidate document that the service worker answered is a cached answer. DevTools marks the
// document's response as served by the service worker (fromServiceWorker), and no other DevTools request of the
// navigation has the document's URL, so the worker's own fetch of the document does not exist. The cached answer has
// zero network bytes and DevTools' times, as a memory-cache hit has. Any other zero-candidate document refuses.
//
// Each part has a switch, named for the part it turns on. Each is read from the environment at import and defaults to
// 1. A value of 0 turns its part off; any other value fails the read.

// The request header that marks a navigation-preload leg, lowercase because header names match case-insensitively.
const NAVIGATION_PRELOAD_HEADER = 'service-worker-navigation-preload';

function switchOf(name) {
  const text = process.env[name] ?? '1';
  if (text === '1') return true;
  if (text === '0') return false;
  throw new Error(`${name} must be 0 or 1, not ${text}`);
}

export const USE_PRELOAD_LEG_EXCLUSION = switchOf('USE_PRELOAD_LEG_EXCLUSION');
export const USE_SERVICE_WORKER_DOCUMENT_ANSWER = switchOf('USE_SERVICE_WORKER_DOCUMENT_ANSWER');

// Part 1: whether a NetLog request is a navigation-preload leg, so that the pairing does not count it as a candidate.
export function isPreloadLeg(netlogRequest) {
  return USE_PRELOAD_LEG_EXCLUSION && netlogRequest.sendHeaderNames.has(NAVIGATION_PRELOAD_HEADER);
}

// Whether a DevTools request is a document that the service worker answered: a Document whose response came from the
// worker, with a finished, unfailed end that has a time, and no other DevTools request of the navigation with its URL.
// The end must be a finished, unfailed response with a time, as the memory-cache rule requires.
export function isServiceWorkerAnsweredDocument(devtoolsRequest, trace) {
  if (devtoolsRequest.type !== 'Document' || devtoolsRequest.fromServiceWorker !== true) return false;
  if (!devtoolsRequest.finished || devtoolsRequest.failed || devtoolsRequest.endMs === null) return false;
  return !trace.requests.some((other) => other !== devtoolsRequest && other.href === devtoolsRequest.href);
}

// Part 2: whether a DevTools request with no candidate is a service-worker-answered document, so that it is accepted as
// a cached answer.
export function isServiceWorkerDocumentAnswer(devtoolsRequest, trace) {
  return USE_SERVICE_WORKER_DOCUMENT_ANSWER && isServiceWorkerAnsweredDocument(devtoolsRequest, trace);
}
