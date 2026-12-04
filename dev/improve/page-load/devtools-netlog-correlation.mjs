// Correlates Chrome DevTools observations with the browser netlog. Both timestamps are milliseconds on Chrome's
// monotonic clock. A navigation's NetLog begin and its DevTools start differ by that navigation's clock offset; a
// request pairs with a NetLog request when its start difference, after that offset is subtracted, is below the pairing
// tolerance.

export const STATUS_PATH = '/api/sessions/status';
// The clock tolerance: the largest navigation clock offset that the clock check accepts, in ms. Host3 calibration
// offsets ranged from -0.079 to +0.963 ms, and 2 ms covers that range.
export const DEVTOOLS_CLOCK_TOLERANCE_MS = 2;
// The NetLog resolution: NetLog writes each start as a whole millisecond, so a NetLog start can differ from its exact
// time by up to 1 ms.
export const NETLOG_RESOLUTION_MS = 1;
// The pairing tolerance: the clock tolerance plus the NetLog resolution. A pair is compared against it strictly.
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
// deliberately does not convert either clock or choose that tolerance.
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
    };
  });
}

// The start difference of one NetLog request and one DevTools request of the same navigation, in ms. `clock` is that
// navigation's clock: its NetLog begin (netlogStartMs) and its DevTools start (devtoolsStartMs). The raw difference
// keeps the navigation's clock offset. The corrected difference subtracts it, and only the corrected difference is
// compared with the pairing tolerance.
export function startDifferenceOf(netlogRequest, devtoolsRequest, clock) {
  return {
    rawMs: netlogRequest.begin - devtoolsRequest.startMs,
    offsetMs: clock.netlogStartMs - clock.devtoolsStartMs,
    correctedMs: (netlogRequest.begin - clock.netlogStartMs) - (devtoolsRequest.startMs - clock.devtoolsStartMs),
  };
}

const isPaired = (difference) => Math.abs(difference.correctedMs) < PAIRING_TOLERANCE_MS;

// NetLog and DevTools use the same URL for a browser request, and their starts agree once the navigation's clock offset
// is subtracted. The result is the NetLog request that pairs with the DevTools request, or null when none pairs; a
// caller reports null with missReportOf. Two pairing requests are a gate refusal, because the pairing must be unique.
// `clock` is the DevTools request's navigation clock.
export function netlogRequestFor(devtoolsRequest, netlogRequests, clock) {
  const matches = netlogRequests.filter((request) => request.href === devtoolsRequest.href
    && isPaired(startDifferenceOf(request, devtoolsRequest, clock)));
  if (matches.length > 1) {
    throw gateError(`the DevTools request for ${devtoolsRequest.href} matches ${matches.length} netlog requests`,
      { kind: 'match', href: devtoolsRequest.href });
  }
  return matches[0] ?? null;
}

// The report for a DevTools request that netlogRequestFor did not pair: the NetLog request of the same URL that is
// nearest by the absolute corrected difference, with its raw and corrected differences in ms. It reads "absent" only
// when no NetLog request has the same URL.
export function missReportOf(devtoolsRequest, netlogRequests, clock) {
  const differences = netlogRequests.filter((request) => request.href === devtoolsRequest.href)
    .map((request) => startDifferenceOf(request, devtoolsRequest, clock));
  if (differences.length === 0) {
    return 'absent';
  }
  const nearest = differences.reduce((best, difference) => (
    Math.abs(difference.correctedMs) < Math.abs(best.correctedMs) ? difference : best
  ));
  return `the nearest netlog request for ${devtoolsRequest.href} has a raw difference of `
    + `${nearest.rawMs.toFixed(REPORT_DECIMALS)} ms and a corrected difference of `
    + `${nearest.correctedMs.toFixed(REPORT_DECIMALS)} ms, not below ${PAIRING_TOLERANCE_MS} ms`;
}

// The DevTools requests that pair with a NetLog request by exact URL, across all observed navigations, each with its
// start difference and the index of its navigation. `clocks[index]` is the clock of `devtoolsNavigations[index]`.
// Multiple events may describe the same start; callers use the loader ids to decide whether any observation belongs to
// the navigation.
export function devtoolsRequestsFor(netlogRequest, devtoolsNavigations, clocks) {
  return devtoolsNavigations.flatMap((navigation, navigationIndex) => navigation.requests
    .filter((request) => request.href === netlogRequest.href)
    .map((request) => ({
      request, navigationIndex, ...startDifferenceOf(netlogRequest, request, clocks[navigationIndex]),
    })))
    .filter(isPaired);
}
