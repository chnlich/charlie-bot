// The navigations of a load that the service worker served without a document request. In the preload-off leg, the
// page's measured navigation is answered by the worker from its own state: DevTools reports the navigation, and NetLog
// holds no request for its document. A DevTools navigation with no NetLog navigation counts as one only under the rule
// below. Any other count difference is refused by the caller.
//
// Each NetLog navigation belongs to the DevTools navigation whose window holds its begin. A window runs from its
// navigation's document start on the DevTools clock, less the pairing tolerance, to the next navigation's window. Each
// window holds at most one NetLog navigation, so the navigations pair in order. A DevTools navigation with no NetLog
// navigation is lost when all of these hold: its document is answered by the service worker
// (isServiceWorkerAnsweredDocument), its status is 200 or 304, and no NetLog request for its document begins in its
// window. Its start on the NetLog clock is its DevTools start plus the document offset, the median of the logged
// navigations' document deltas, which the logged navigations' own document pairs measure without any window.

import { median } from './statistics.mjs';
import { isServiceWorkerAnsweredDocument } from './pairing-rule.mjs';

const OK_STATUSES = new Set([200, 304]);

// The aligned navigations of a load in DevTools order, or null when the rule does not hold, so the caller refuses the
// count. Each entry is { netlogRequest, document, startMs, nextNetlogStartMs, lost }: `netlogRequest` is the NetLog
// navigation (null when lost), `startMs` is its start on the NetLog clock, and `nextNetlogStartMs` is the start of the
// next navigation on that clock (null for the last). `documents` holds each DevTools navigation's document request.
// `toleranceMs` is the pairing tolerance, which widens each window start.
export function alignedNavigationsOf({
  requests, netlogNavigations, devtoolsNavigations, documents, documentHref, toleranceMs,
}) {
  const starts = documents.map((document) => document.startMs);
  const ascending = starts.every((start, index) => index === 0 || start > starts[index - 1]);
  if (netlogNavigations.length === 0 || !ascending) return null;
  const windowStartOf = (index) => starts[index] - toleranceMs;
  const windowEndOf = (index) => (index + 1 < starts.length ? windowStartOf(index + 1) : Infinity);
  const assigned = starts.map(() => []);
  for (const navigation of netlogNavigations) {
    const index = starts.findLastIndex((_, candidate) => windowStartOf(candidate) <= navigation.begin);
    if (index < 0) return null;
    assigned[index].push(navigation);
  }
  if (assigned.some((list) => list.length > 1)) return null;
  const lost = assigned.map((list) => list.length === 0);
  for (let index = 0; index < starts.length; index += 1) {
    if (!lost[index]) continue;
    const document = documents[index];
    if (!isServiceWorkerAnsweredDocument(document, devtoolsNavigations[index])) return null;
    if (!OK_STATUSES.has(document.status)) return null;
    const windowStart = windowStartOf(index);
    const windowEnd = windowEndOf(index);
    const documentBegins = requests.some((request) => request.href === documentHref
      && request.begin >= windowStart && request.begin < windowEnd);
    if (documentBegins) return null;
  }
  const loggedDeltas = starts.flatMap((_, index) => (lost[index] ? []
    : [assigned[index][0].begin - documents[index].startMs]));
  const documentOffsetMs = median(loggedDeltas);
  return starts.map((start, index) => {
    const nextIndex = index + 1;
    let nextNetlogStartMs = null;
    if (nextIndex < starts.length) {
      nextNetlogStartMs = lost[nextIndex] ? starts[nextIndex] + documentOffsetMs : assigned[nextIndex][0].begin;
    }
    return {
      netlogRequest: lost[index] ? null : assigned[index][0],
      document: documents[index],
      startMs: lost[index] ? start + documentOffsetMs : assigned[index][0].begin,
      nextNetlogStartMs,
      lost: lost[index],
    };
  });
}
