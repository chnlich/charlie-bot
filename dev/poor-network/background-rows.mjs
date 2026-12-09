// The background rows of one window: three rows that split the browser's bytes around the install. An install transfer
// is a request whose innermost frame is installFetch (INSTALL_INITIATOR, worker-records.mjs). E is the end of the
// latest-ending install transfer of the rep.
//
// Two clocks read the rows, each in milliseconds from its own origin: the page-load clock, from the page load's start,
// and the window clock, from the window's start. The install span is on the page-load clock; E and the steady and
// preInstall spans are on the window clock.
//
// - install: the whole-transfer bytes of the install transfers, per tab (stream), in KB per page load, and their span
//   on the page-load clock, from the first install transfer's start to E. It has no target.
// - steady: the chunk bytes that arrive in [E, window end] from non-install transfers, and the proxy's sent bytes in
//   that span, in KB per minute, on the window clock. The 75 KB/min target applies to these two values.
// - preInstall: the chunk bytes that arrive in [window start, E) from non-install transfers, in KB per minute, on the
//   window clock. It has no target.
//
// A chunk counts in a span when it arrives within the span (byte-records.mjs). The preInstall span is half-open at E,
// so a chunk at exactly E counts in steady alone, and the three parts sum to the window's chunk bytes. E must lie
// strictly inside the window; otherwise the rows refuse.

import { BACKGROUND_ROWS_DEFINITION } from './background-definition.mjs';
import { arrivedBytes, routeKbPerMin } from './byte-records.mjs';
import { INSTALL_INITIATOR, transferBytesOf } from './worker-records.mjs';

const isInstall = (arrival) => arrival.initiatorFunction === INSTALL_INITIATOR;
const isNotInstall = (arrival) => !isInstall(arrival);
// The non-install arrivals that come before E: the preInstall span is [window start, E).
const beforeEndOf = (installEnd) => (arrival) => isNotInstall(arrival) && arrival.at < installEnd;

// The install transfers of the context: every request whose innermost frame is installFetch, in every source, as
// {tab, startAt, endAt, bytes}. endAt is null while the transfer is open.
function installTransfers(context) {
  return context.sources.flatMap((source) => [...source.requests.entries()]
    .filter(([, request]) => request.initiatorFunction === INSTALL_INITIATOR)
    .map(([requestId, request]) => ({
      tab: request.tab,
      startAt: request.startAt,
      endAt: request.finishAt ?? request.failedAt,
      bytes: transferBytesOf(source, requestId, request),
    })));
}

// E, the end of the latest-ending install transfer. A rep with no install transfer has no E. A transfer still open at
// the window's end ends after the window, so E is not inside it.
function installEndOf(transfers, startAt, endAt) {
  if (transfers.length === 0) {
    throw new Error(
      'the rep has no install transfer, so E, the end of its last install transfer, is not defined; the run refuses',
    );
  }
  if (transfers.some(({ endAt: transferEnd }) => transferEnd === null)) {
    throw new Error(
      `an install transfer is still open at the window's end [${startAt}, ${endAt}], so E is after the window ` +
        '(E is not inside the window); the run refuses',
    );
  }
  return Math.max(...transfers.map(({ endAt: transferEnd }) => transferEnd));
}

// The install row: the whole-transfer bytes of the transfers per tab in KB, their total, their count, and their span on
// the page-load clock, from the first install transfer's start to E.
function installRow(transfers, loadStartAt, installEnd) {
  const bytesByTab = {};
  for (const { tab, bytes } of transfers) {
    bytesByTab[tab] = (bytesByTab[tab] ?? 0) + bytes;
  }
  return {
    kbByTab: Object.fromEntries(Object.entries(bytesByTab).map(([tab, bytes]) => [tab, bytes / 1000])),
    totalKb: transfers.reduce((total, { bytes }) => total + bytes, 0) / 1000,
    transfers: transfers.length,
    spanMs: {
      fromMs: Math.min(...transfers.map(({ startAt }) => startAt)) - loadStartAt,
      toMs: installEnd - loadStartAt,
    },
  };
}

// The sum check: the window's chunk bytes are the steady and preInstall parts plus the chunk bytes of the install
// transfers that arrive in the window.
function assertSplitSums(context, startAt, endAt, installEnd) {
  const whole = arrivedBytes(context, startAt, endAt);
  const parts = arrivedBytes(context, installEnd, endAt, isNotInstall)
    + arrivedBytes(context, startAt, installEnd, beforeEndOf(installEnd))
    + arrivedBytes(context, startAt, endAt, isInstall);
  if (whole !== parts) {
    throw new Error(
      `the window's ${whole} chunk bytes are not the ${parts} bytes of its three rows; the split is wrong`,
    );
  }
}

// The three rows of the window [startAt, endAt]. `sentBetween(fromMs, toMs)` is the proxy's sent bytes in that span.
// `loadStartAt` is the wall-clock milliseconds at which the page load started, the origin of the page-load clock, and
// `startAt` is the window's start, the origin of the window clock.
export function backgroundRows({ context, sentBetween, loadStartAt, startAt, endAt }) {
  const transfers = installTransfers(context);
  const installEnd = installEndOf(transfers, startAt, endAt);
  if (!(installEnd > startAt && installEnd < endAt)) {
    throw new Error(
      `E, the end of the last install transfer at ${installEnd} ms, is not inside the window [${startAt}, ${endAt}] ` +
        '(it ends before the window starts or after it ends); the run refuses',
    );
  }
  assertSplitSums(context, startAt, endAt, installEnd);
  const steadyMinutes = (endAt - installEnd) / 60000;
  const preMinutes = (installEnd - startAt) / 60000;
  const sumOf = (rates) => Object.values(rates).reduce((total, rate) => total + rate, 0);
  // steady.startMs and preInstall.endMs are E on the window clock; install.spanMs is on the page-load clock.
  return {
    definition: BACKGROUND_ROWS_DEFINITION,
    install: installRow(transfers, loadStartAt, installEnd),
    steady: {
      startMs: installEnd - startAt,
      minutes: steadyMinutes,
      receivedKbPerMin: sumOf(routeKbPerMin(context, installEnd, endAt, steadyMinutes, isNotInstall)),
      sentKbPerMin: sentBetween(installEnd, endAt) / 1000 / steadyMinutes,
    },
    preInstall: {
      endMs: installEnd - startAt,
      minutes: preMinutes,
      receivedKbPerMin: sumOf(routeKbPerMin(context, startAt, installEnd, preMinutes, beforeEndOf(installEnd))),
    },
  };
}
