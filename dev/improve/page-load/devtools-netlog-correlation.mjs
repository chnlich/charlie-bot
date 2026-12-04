// Correlates Chrome DevTools observations with the browser netlog. Both timestamps are milliseconds on Chrome's
// monotonic clock; callers establish the tolerated measurement difference from raw navigation starts.

export const STATUS_PATH = '/api/sessions/status';
// Host3 calibration offsets ranged from -0.079 to +0.963 ms; 2 ms covers the observed sub-ms difference and NetLog's
// integer-millisecond start timestamps without converting either clock.
export const DEVTOOLS_CLOCK_TOLERANCE_MS = 2;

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

// NetLog and DevTools use the same URL and start timestamp for a browser request. A missing result is distinct from an
// ambiguous match so callers can apply the ruled Service Worker cache case only when there is no NetLog request.
export function netlogRequestFor(devtoolsRequest, netlogRequests, toleranceMs) {
  const matches = netlogRequests.filter((request) => request.href === devtoolsRequest.href
    && Math.abs(request.begin - devtoolsRequest.startMs) <= toleranceMs);
  if (matches.length > 1) {
    throw gateError(`the DevTools request for ${devtoolsRequest.href} matches ${matches.length} netlog requests`,
      { kind: 'match', href: devtoolsRequest.href });
  }
  return matches[0] ?? null;
}

// Match a NetLog request to DevTools requests by exact URL and start, across all observed navigations. Multiple events
// may describe the same start; callers use the loader ids to decide whether any observation belongs to the navigation.
export function devtoolsRequestsFor(netlogRequest, devtoolsNavigations, toleranceMs) {
  return devtoolsNavigations.flatMap((navigation) => navigation.requests)
    .filter((request) => request.href === netlogRequest.href
      && Math.abs(request.startMs - netlogRequest.begin) <= toleranceMs);
}
