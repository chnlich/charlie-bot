// Correlates Chrome DevTools observations with the browser netlog. Both timestamps are milliseconds on Chrome's
// monotonic clock. A navigation's NetLog begin and its DevTools start differ by that navigation's clock offset.
//
// A DevTools request pairs with a NetLog request through its candidates: the NetLog requests with its URL and its
// method whose first event starts no earlier than the DevTools start minus the pairing tolerance, and no later than the
// DevTools end plus the pairing tolerance, with DevTools times corrected by the navigation's clock offset. A candidate
// also starts before the next navigation starts, when there is a next navigation. A DevTools request with no end event
// refuses the load. One candidate pairs whatever its corrected difference. Two or more candidates pair only when
// exactly one of them has a corrected difference below the pairing tolerance; any other count refuses the load.

export const STATUS_PATH = '/api/sessions/status';
// The clock tolerance: the largest navigation clock offset that the clock check accepts, in ms. Host3 calibration
// offsets ranged from -0.079 to +0.963 ms, and 2 ms covers that range.
export const DEVTOOLS_CLOCK_TOLERANCE_MS = 2;
// The NetLog resolution: NetLog writes each start as a whole millisecond, so a NetLog start can differ from its exact
// time by up to 1 ms.
export const NETLOG_RESOLUTION_MS = 1;
// The pairing tolerance: the clock tolerance plus the NetLog resolution. It sets how far a candidate may start before
// the DevTools start and after the DevTools end, and the close candidate that pairs among several candidates.
export const PAIRING_TOLERANCE_MS = DEVTOOLS_CLOCK_TOLERANCE_MS + NETLOG_RESOLUTION_MS;
// Reports print each difference with this many decimal places: DevTools timestamps carry microseconds, so three places
// show every digit a report can rely on.
const REPORT_DECIMALS = 3;

export const isStatusHref = (href) => new URL(href).pathname === STATUS_PATH;

// A refusal by a gate, the clock check or the request start matching. The error keeps the message the caller reports
// and names the gate, so the driver writes its dump for that refusal only: `gate` is { kind: 'clock' | 'match', href },
// and a clock refusal adds the navigation whose offset failed.
export function gateError(message, gate) {
  return Object.assign(new Error(message), { gate });
}

export function documentRequestOf(navigation, documentHref, index) {
  if (typeof navigation.loaderId !== 'string' || navigation.loaderId === '') {
    throw new Error(`DevTools navigation ${index} of ${documentHref} has no loader id`);
  }
  const documents = navigation.requests.filter((request) => request.href === documentHref
    && request.loaderId === navigation.loaderId && request.type === 'Document');
  if (documents.length !== 1) {
    throw new Error(`DevTools navigation ${index} of ${documentHref} has ${documents.length} main-frame requests`);
  }
  return documents[0];
}

// The offset is NetLog minus DevTools milliseconds. The returned observations determine the tolerance; this function
// deliberately does not convert either clock or choose that tolerance. `nextNetlogStartMs` is the begin of the next
// main-frame request of the document, and null for the last navigation, which has no next navigation.
export function clockOffsetsOf(requests, { origin, documentPath, devtoolsNavigations }) {
  const documentHref = new URL(documentPath, origin).href;
  const netlogNavigations = requests.filter((request) => request.href === documentHref
    && request.requestType === 'main frame');
  if (netlogNavigations.length !== devtoolsNavigations.length) {
    throw new Error(`the netlog has ${netlogNavigations.length} navigations for ${documentPath}, but DevTools has `
      + `${devtoolsNavigations.length}`);
  }
  return netlogNavigations.map((navigation, index) => {
    const document = documentRequestOf(devtoolsNavigations[index], documentHref, index);
    return {
      navigation: index,
      netlogStartMs: navigation.begin,
      devtoolsStartMs: document.startMs,
      offsetMs: navigation.begin - document.startMs,
      nextNetlogStartMs: netlogNavigations[index + 1]?.begin ?? null,
    };
  });
}

// Whether a NetLog request begins before the navigation's next navigation starts. The last navigation has no next
// navigation, so no request begins after its end.
export function beginsBeforeNextNavigation(netlogRequest, clock) {
  return clock.nextNetlogStartMs === null || netlogRequest.begin < clock.nextNetlogStartMs;
}

// The start difference of one NetLog request and one DevTools request of the same navigation, in ms. `clock` is that
// navigation's clock: its NetLog begin (netlogStartMs) and its DevTools start (devtoolsStartMs). The raw difference
// keeps the navigation's clock offset. The corrected difference subtracts it, and the candidate window and the close
// candidate both use the corrected difference.
export function startDifferenceOf(netlogRequest, devtoolsRequest, clock) {
  return {
    rawMs: netlogRequest.begin - devtoolsRequest.startMs,
    offsetMs: clock.netlogStartMs - clock.devtoolsStartMs,
    correctedMs: (netlogRequest.begin - clock.netlogStartMs) - (devtoolsRequest.startMs - clock.devtoolsStartMs),
  };
}

const isClose = (difference) => Math.abs(difference.correctedMs) < PAIRING_TOLERANCE_MS;

// The end of a DevTools request on the NetLog clock: its loadingFinished or loadingFailed time, corrected by its
// navigation's clock offset. A request with no end event refuses the load, and the refusal names the request.
function netlogEndOf(devtoolsRequest, clock) {
  if (devtoolsRequest.endMs === null) {
    throw gateError(`DevTools request ${devtoolsRequest.requestId} for ${devtoolsRequest.href} in navigation `
      + `${clock.navigation} has no end event`, { kind: 'match', href: devtoolsRequest.href });
  }
  return devtoolsRequest.endMs + (clock.netlogStartMs - clock.devtoolsStartMs);
}

// The candidates of a DevTools request: the NetLog requests with its URL and its method whose first event starts no
// earlier than its DevTools start minus the pairing tolerance, starts before the next navigation starts, and starts no
// later than its DevTools end plus the pairing tolerance. `clock` is the DevTools request's navigation clock.
export function candidatesOf(devtoolsRequest, netlogRequests, clock) {
  const latestBegin = netlogEndOf(devtoolsRequest, clock) + PAIRING_TOLERANCE_MS;
  return netlogRequests.filter((request) => request.href === devtoolsRequest.href
    && request.method === devtoolsRequest.method
    && beginsBeforeNextNavigation(request, clock)
    && request.begin <= latestBegin
    && startDifferenceOf(request, devtoolsRequest, clock).correctedMs >= -PAIRING_TOLERANCE_MS);
}

// The pairing of a DevTools request: the NetLog request it pairs with, or null when it has no candidate, and the number
// of its candidates. Two or more candidates refuse the load as a match gate unless exactly one of them is close.
export function pairingOf(devtoolsRequest, netlogRequests, clock) {
  const candidates = candidatesOf(devtoolsRequest, netlogRequests, clock);
  if (candidates.length === 0) {
    return { netlogRequest: null, candidateCount: 0 };
  }
  if (candidates.length === 1) {
    return { netlogRequest: candidates[0], candidateCount: 1 };
  }
  const close = candidates.filter((request) => isClose(startDifferenceOf(request, devtoolsRequest, clock)));
  if (close.length !== 1) {
    throw gateError(`the DevTools request for ${devtoolsRequest.href} has ${candidates.length} candidate netlog `
      + `requests, and ${close.length} of them pair within ${PAIRING_TOLERANCE_MS} ms, not exactly one`,
    { kind: 'match', href: devtoolsRequest.href });
  }
  return { netlogRequest: close[0], candidateCount: candidates.length };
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

// The DevTools requests that pair with a NetLog request, across all observed navigations, each with its start
// difference, its navigation's index and the candidate count of its pairing. `correlation` holds the load's NetLog
// requests, its DevTools navigations and their clocks, where clocks[index] is the clock of devtoolsNavigations[index].
// Multiple events may describe the same start; callers use the loader ids to decide whether any observation belongs to
// the navigation.
export function devtoolsRequestsFor(netlogRequest, { netlogRequests, devtoolsNavigations, clocks }) {
  return devtoolsNavigations.flatMap((navigation, navigationIndex) => navigation.requests
    .filter((request) => request.href === netlogRequest.href)
    .flatMap((request) => {
      const clock = clocks[navigationIndex];
      const { netlogRequest: paired, candidateCount } = pairingOf(request, netlogRequests, clock);
      if (paired !== netlogRequest) {
        return [];
      }
      return [{ request, navigationIndex, candidateCount, ...startDifferenceOf(netlogRequest, request, clock) }];
    }));
}
