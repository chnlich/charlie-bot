// The abandoned-attempt rule of the DevTools/NetLog pairing. In the recorded font case the browser issued one
// request for a URL, and its NetLog request ended with no response headers and no body: its HTTP cache open failed
// (net error -2), and its job ended with net error -400 before any transaction began. A second NetLog request for the
// same URL and method began 140 ms later, inside the DevTools request's span, and carried the 200 that DevTools
// reports. The NetLog records no event that names the component which issued the second request.
//
// The rule: when the NetLog request that the candidate rule chose is an abandoned attempt, the DevTools request pairs
// with the later attempt, if exactly one later attempt of its URL and method begins inside the DevTools request's own
// start-to-end span on the navigation's clock, carries the status DevTools reports, and no other DevTools request of
// the same URL and method can own it: no request of this loader has it as a candidate, and no request of another
// loader spans it. A request of another loader that never ended spans it from its start on. Every other case keeps
// the candidate rule's pairing, and the load's match gate refuses it as before.
//
// The candidates are passed in, and so is the candidate rule for the claim check, so this module does not import the
// correlation that uses it.

// The body bytes of a NetLog request: the coded bytes when a content coding applies, and the filtered bytes otherwise
// (the same count when none does). The request reader of netlog-page-load-interval.mjs uses this function too.
export function bodyBytesOf(netlogRequest) {
  return netlogRequest.hasCoded ? netlogRequest.codedBytes : netlogRequest.filteredBytes;
}

// An abandoned attempt is a NetLog request that ended, with no status and no body bytes.
export function isAbandonedAttempt(netlogRequest) {
  return netlogRequest.end !== null && netlogRequest.status === null && bodyBytesOf(netlogRequest) === 0;
}

// A failed NetLog request is one whose REQUEST_ALIVE end event carries a negative net error.
export function isFailedRequest(netlogRequest) {
  return netlogRequest.netError !== null && netlogRequest.netError < 0;
}

// An unsent failure is a failed NetLog request with no HTTP_TRANSACTION_SEND_REQUEST event: the browser never sent
// it, so the candidate rule leaves it out. requestsOf sets `sent` on failed requests only.
export function isUnsentFailure(netlogRequest) {
  return isFailedRequest(netlogRequest) && netlogRequest.sent === false;
}

// The later attempt that a DevTools request pairs with in place of its abandoned attempt, or null when the rule
// does not apply. `candidates` are the DevTools request's candidates under the candidate rule, which include the
// abandoned attempt. `windowCandidatesOf(devtoolsRequest, netlogRequests, clock)` (devtools-netlog-correlation.mjs)
// is that rule, used for the claim check.
// `toleranceMs` is the pairing tolerance of the correlation that calls this rule.
export function laterAttemptOf({
  devtoolsRequest, abandoned, candidates, netlogRequests, clock, trace, candidatesOf, toleranceMs,
}) {
  const later = candidates.filter((request) => request.begin > abandoned.begin
    && request.begin - clock.offsetMs >= devtoolsRequest.startMs
    && request.begin - clock.offsetMs <= devtoolsRequest.endMs);
  if (later.length !== 1) return null;
  const [attempt] = later;
  if (attempt.status === null || attempt.status !== devtoolsRequest.status) return null;
  // Another fetch of the same URL and method in this navigation that also reaches the attempt would pair with it too.
  const sameFetches = trace.requests.filter((request) => request !== devtoolsRequest
    && request.href === devtoolsRequest.href && request.method === devtoolsRequest.method
    && request.loaderId === trace.loaderId);
  if (sameFetches.some((request) => candidatesOf(request, netlogRequests, clock).includes(attempt))) return null;
  // A fetch of another loader can own the attempt too. Its span, widened by the tolerance, holds the attempt when it
  // starts before the attempt and, if it has ended, ends after it. Only this rule reads that span, so a fetch of
  // another loader that never ended refuses the pair here and nowhere else.
  const attemptAt = attempt.begin - clock.offsetMs;
  const otherLoaderFetches = trace.requests.filter((request) => request.href === devtoolsRequest.href
    && request.method === devtoolsRequest.method && request.loaderId !== trace.loaderId);
  if (otherLoaderFetches.some((request) => attemptAt >= request.startMs - toleranceMs
    && (request.endMs === null || attemptAt <= request.endMs + toleranceMs))) return null;
  return attempt;
}
