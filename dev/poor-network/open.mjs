// The open scenario: the cases of plan 2 section 3, A (this browser opened the session before), B (it opened a chat
// page before, but not this session) and C (it never opened one), under the link's conditions. Every cell runs in a
// fresh browser profile behind a fresh proxy. The CDN files cross the shaped link, from the CDN stand-in (cdn.mjs), as
// the page's own bytes do. A cell's five repetitions share the warm profile of their case; each repetition copies it.
//
// The cells run in this order. A reference cell (A, link, CPU rate 1) comes first, and its CPU tail sets the CPU rate
// of the cells that follow. The other conditions come next, at that rate. The release cells come last, because each
// one changes the server's resource version and the warm profile of its case is built at the version it then serves.

import fs from 'node:fs';
import path from 'node:path';

import { launchBrowser, chromeBinary } from './chrome.mjs';
import { cdnRoutes } from './cdn.mjs';
import { documentRecords } from './document-record.mjs';
import { LINK, OPEN, LIVE_CPU_TAIL } from './profile.mjs';
import { assertSameTargetAsBefore, newestRowMessage, targetIdentity } from './newest-row.mjs';
import { ShapingProxy } from './proxy.mjs';
import { appendReleaseMark } from './release-mark.mjs';
import { percentile } from './report.mjs';
import { assertNoAccessKeyFiles } from './secret-scan.mjs';
import { NETWORK_CHANGED_ERROR, PAGE_REPORT_BINDING, Tabs, sleep } from './tabs.mjs';
import { OFFLINE_SHELL_WARM_EVENT } from './worker-records.mjs';

const CONDITIONS = ['link', 'held', 'reset', 'flaps', 'offline'];
const CASES = ['A', 'B', 'C'];
// The conditions a run selects with --open-conditions: the link conditions, then the release cells, then the
// stored-copy rows. The stored-copy rows run case A only: each asks what an opened session's browser shows, and
// only case A has opened the session its profile reads.
export const OPEN_CONDITIONS = Object.freeze([...CONDITIONS, 'release', 'release-offline', 'replied-offline']);
const STORED_COPY_CONDITIONS = Object.freeze(['release-offline', 'replied-offline']);
// The measured document's worker state, read after its navigation: whether a worker controlled the document, whether a
// worker answered its navigation (workerStart is 0 when none did), the registration's worker states and the cache
// names. A stored-copy open that reads the network names the worker that failed to answer it.
const DOCUMENT_WORKER_STATE = `(async () => {
  const entry = performance.getEntriesByType('navigation')[0] ?? null;
  const registration = await navigator.serviceWorker.getRegistration(location.href);
  return {
    controlled: navigator.serviceWorker.controller !== null,
    workerStart: entry === null ? null : entry.workerStart,
    active: registration?.active?.state ?? null,
    waiting: registration?.waiting?.state ?? null,
    installing: registration?.installing?.state ?? null,
    caches: await caches.keys(),
  };
})()`;
const REFERENCE = Object.freeze({ id: 'reference A link rate 1', case: 'A', condition: 'link', rate: 1 });
const SETTLE_MS = 300000;
// The warm's report arrives when the service worker has stored the release's shell and files, which takes the link's
// transfer time after the page settles. A page that carries the shell and never reports times out here.
const WARM_REPORT_TIMEOUT_MS = 300000;
// A reply turn's end and its stored-copy refresh's report wait at most this long. The turn is one message and the
// stub's reply, whose transfer takes the link's time; a turn that outlives the bound failed the run that saw it.
const REPLY_TIMEOUT_MS = 300000;
// Keeps the page's warm report and its on-demand file store report on the window, before the page's own scripts run,
// so the bench reads them after the load.
export const WARM_REPORT_INIT =
  "document.addEventListener('charliebot:offline-shell-warm', (event) => { window.__warmReport = event.detail; });\n" +
  "document.addEventListener('charliebot:offline-shell-files-stored', (event) => { " +
  "window.__filesStored = event.detail; });";
// Keeps the page's stored-copy refresh report on the window the same way: the reply prep waits on it, because the
// measured offline open must read a copy that already carries the reply.
const COPY_REFRESH_INIT =
  "document.addEventListener('charliebot:offline-shell-copies-refreshed', (event) => { " +
  "window.__copyRefresh = event.detail; });";
export const PREP_INIT = `${WARM_REPORT_INIT}\n${COPY_REFRESH_INIT}`;
// The request a browser makes before a repetition to open a connection that stays idle in its pool. A and B have
// opened CharlieBot before, so their browsers hold such a connection; C's does not, so it holds none.
const PRECONNECT_PATH = '/api/concurrency/now';
const RELEASE_MARK = 'bench release';

function randomTag() {
  return Math.random().toString(16).slice(2, 10);
}

// The median of a list of numbers, or null when no value is there: a cell whose repetitions all missed the
// newest message has no median. The bench's medians are nearest-rank, so an even count takes its lower middle value.
export function median(values) {
  const sorted = values.filter((value) => value !== null).sort((a, b) => a - b);
  return sorted.length === 0 ? null : percentile(sorted, 0.5);
}

// The CPU rate that makes the bench's CPU tail match the live one. A rate below 1 would speed the browser up, so the
// rate is at least 1.
export function cpuRateFrom(liveTailMs, referenceTailMs) {
  if (!(referenceTailMs > 0)) {
    throw new Error(`the reference CPU tail is ${referenceTailMs} ms; the rate cannot be derived from it`);
  }
  return Math.max(1, Math.round((liveTailMs / referenceTailMs) * 100) / 100);
}

// The CPU tail of a reference repetition: DOMContentLoaded minus responseEnd, the parse and the blocking scripts. The
// tail holds that work only when the document's bytes arrive together, as the revalidated copy of case A's cached page
// does (a 304: the page's whole body comes from the cache after one round trip). A document that crosses the link in
// full is parsed while it arrives, and its tail keeps only the last chunk's work: about 10 ms at rate 1, against 83 ms
// for the same page from the cache, which once put the rate at 24.55 instead of 3.56. Such a repetition gives no
// rate, and the run stops.
export function referenceTail(rep) {
  const { documentTransferBytes: transfer, documentBodyBytes: body } = rep;
  if (rep.tailMs === null || transfer === null || body === null || !(transfer < body)) {
    throw new Error(
      `reference repetition ${rep.rep} gives no CPU tail: its document arrived ` +
        `${transfer === null ? 'nowhere' : `with ${transfer} B on the wire for a ${body} B body`}` +
        `${rep.navigationError === null ? '' : ` (${rep.navigationError})`}, not from case A's cached page`,
    );
  }
  return rep.tailMs;
}

// The CPU record of an open run: the rate the invocation's cells run at — the shared rate when the invocation
// passes one, so two sides compare at one CPU speed — beside the inputs. `derivedRate` is what this side's own
// reference tail gives, so a side that ran at a shared rate shows the gap.
export function openCpuRecord(sharedCpuRate, referenceReps) {
  const referenceTails = referenceReps.map(referenceTail);
  const referenceTailMedian = median(referenceTails);
  const derivedRate = cpuRateFrom(LIVE_CPU_TAIL.medianMs, referenceTailMedian);
  return {
    rate: sharedCpuRate ?? derivedRate,
    derivedRate,
    rateSource: sharedCpuRate === null ? "this side's reference cell" : 'the rate the invocation passed',
    liveTailMs: LIVE_CPU_TAIL.medianMs,
    liveDevice: LIVE_CPU_TAIL.device,
    liveLoads: LIVE_CPU_TAIL.loads,
    referenceTailMedianMs: referenceTailMedian,
    referenceTails,
  };
}

// The cause a repetition names when the host spoiled it, or null when the repetition is a page result. Chrome drops
// every connection when the host's interfaces change and fails the requests in flight with `net::ERR_NETWORK_CHANGED`,
// a document cut mid-body included. A release open that a stall of the bench host pushed past OPEN.openByMs into the
// hold meets Chrome's idle check, which the cell does not name. Either repetition measures the host, not the page.
export function hostInterference(rep) {
  if (rep.openInHoldMs !== null && rep.openInHoldMs > OPEN.openByMs) {
    return `the open navigated ${rep.openInHoldMs} ms into the hold, past the ${OPEN.openByMs} ms its pooled ` +
      'connection allows: the bench host stalled';
  }
  if (rep.networkChanged.length > 0) {
    const named = rep.networkChanged.slice(0, 3).map((failure) => {
      const url = new URL(failure.url);
      return (url.pathname + url.search).slice(0, 60);
    });
    const rest = rep.networkChanged.length - named.length;
    return `Chrome dropped ${rep.networkChanged.length} request(s) on a host network change ` +
      `(${named.join(', ')}${rest > 0 ? `, ${rest} more` : ''})`;
  }
  if (rep.navigationError === NETWORK_CHANGED_ERROR) {
    return `the navigation failed with ${NETWORK_CHANGED_ERROR}`;
  }
  return null;
}

// One cell's repetitions. A repetition the host spoiled is rerun — at most
// OPEN.interferenceReruns times, and each rerun recorded — because it never counts as the page's result; any other
// failure is the rep's record, as before. A repetition that still meets the interference at the bound fails the run.
export async function runRepetitions(measure, repetitions, results = []) {
  for (let repetition = 1; repetition <= repetitions; repetition++) {
    const reruns = [];
    let rep = await measure(repetition);
    let interference = hostInterference(rep);
    while (interference !== null && reruns.length < OPEN.interferenceReruns) {
      reruns.push({ reranAt: new Date().toISOString(), cause: interference });
      process.stderr.write(`[open] host interference, rerunning (${reruns.length}/${OPEN.interferenceReruns}): ` +
        `${interference}\n`);
      rep = await measure(repetition);
      interference = hostInterference(rep);
    }
    if (interference !== null) {
      // Keep the failed repetition and every rerun in the side's JSON; the failed run never formats its medians.
      results.push({ ...rep, interferenceReruns: reruns, hostInterference: interference });
      throw new Error(`the repetition still met host interference after ${reruns.length} reruns: ${interference}`);
    }
    results.push({ ...rep, interferenceReruns: reruns });
  }
  return results;
}

// The resets of the repeated drops: the link is up for upSeconds, then down for downSeconds, until totalSeconds.
// Each down window resets every connection when it starts.
export function flapWindows({ upSeconds, downSeconds, totalSeconds }) {
  const windows = [];
  for (let start = upSeconds; start < totalSeconds; start += upSeconds + downSeconds) {
    windows.push({ at: start * 1000, seconds: Math.min(downSeconds, totalSeconds - start), mode: 'reset' });
  }
  return windows;
}

// The init script of a measured page. It runs before the page's own scripts, in every document of the tab, and reports
// through PAGE_REPORT_BINDING. Each report carries its document's time origin, so the reports of a reloaded tab sort
// into their documents (openRecord). A document reports where it starts: the localStorage record it starts from. Then
// the first time the newest message is in the chat, the first time the not-current mark is in the document, the
// DOMContentLoaded and load times, the open case read at the load, and the cause the page gives for a reload it starts.
// Only the top document reports: the page's frames (the chat's artifact iframes) run the same script, and their loads
// are not the page's. The newest message is the first screen's last message, named by its `data-message-id`: the page's
// own `newest_message_ms` definition (web/features/diag/templates/diag/client-events.js). A text marker goes stale: the
// scenarios that run before the open scenario send turns to the same session, so the seed's text no longer sits in the
// first screen.
function measuredInitScript(newestMessageId) {
  return `(() => {
    if (window !== window.top) return;
    const selector = '[data-message-id="' + CSS.escape(${JSON.stringify(String(newestMessageId))}) + '"]';
    const report = (kind, fields) => window.${PAGE_REPORT_BINDING}(
      JSON.stringify({ kind, timeOrigin: performance.timeOrigin, ...fields }));
    const seen = { newest: false, mark: false };
    report('document', { recordAtStart: localStorage.getItem('charliebot_opened_pages') });
    const scan = () => {
      if (!seen.newest && document.querySelector(selector) !== null) {
        seen.newest = true;
        report('newest', { at: Date.now() });
      }
      if (!seen.mark && document.querySelector('[data-freshness="not-current"]') !== null) {
        seen.mark = true;
        report('mark', {});
      }
    };
    new MutationObserver(scan).observe(document, { childList: true, subtree: true, characterData: true });
    document.addEventListener('DOMContentLoaded', () => report('dcl', { domContentLoadedMs: performance.now() }));
    document.addEventListener('charliebot:page-load-cause', (event) => report('cause', { cause: event.detail.cause }));
    window.addEventListener('load', () => report('load', {
      loadMs: performance.now(),
      openCase: typeof OpenedSessions === 'undefined' ? null : OpenedSessions.openCase(),
    }));
  })();`;
}

// Opens a measured tab: its init script, and the binding every document of the tab reports through. The binding is
// added before the tab navigates, so the first document's reports reach the tab.
export async function openMeasuredTab(tabs, newestMessageId) {
  const tab = await tabs.open('open', measuredInitScript(newestMessageId));
  await tab.page.send('Runtime.addBinding', { name: PAGE_REPORT_BINDING });
  return tab;
}

// The case the browser's record names for a session, from the record the page starts from.
function caseFromRecord(recordAtStart, sessionId) {
  if (recordAtStart === null) {
    return 'C';
  }
  return JSON.parse(recordAtStart).sessions[sessionId] === undefined ? 'B' : 'A';
}

// The asset version a chat page's body declares. The server folds the whitespace of an inlined script, so the
// declaration arrives as `const STATIC_ASSET_VERSION="…";`, and the match takes either spacing.
export function assetVersionOf(body) {
  const match = /const STATIC_ASSET_VERSION\s*=\s*("[^"]*")\s*;/.exec(body);
  if (match === null) {
    throw new Error('the chat page carries no STATIC_ASSET_VERSION');
  }
  return JSON.parse(match[1]);
}

// The asset version the server serves to a page of `sessionId`.
async function assetVersion(api, sessionId) {
  const { status, body } = await api.request('GET', `/?session=${sessionId}`);
  if (status !== 200) {
    throw new Error(`GET the chat page answered ${status}`);
  }
  return assetVersionOf(body);
}

// A release: the server's static asset version changes. The bench marks the served stylesheet of the trial's tree
// (release-mark.mjs), which the server digests into its version, then waits until the version it answers has moved.
async function release(ctx, sessionId) {
  const root = process.env.CHARLIEBOT_REPO_ROOT;
  if (!root) {
    throw new Error('CHARLIEBOT_REPO_ROOT must name the trial tree that the server serves static files from');
  }
  const before = await assetVersion(ctx.api, sessionId);
  ctx.releases += 1;
  appendReleaseMark(root, `${RELEASE_MARK} ${ctx.releases}`);
  const deadline = Date.now() + 15000;
  for (;;) {
    const after = await assetVersion(ctx.api, sessionId);
    if (after !== before) {
      return { before, after };
    }
    if (Date.now() > deadline) {
      throw new Error(`the release did not change the static asset version from ${before}`);
    }
    await sleep(250);
  }
}

// A warm profile: a browser that has opened the case's session (A) or another session (B) before, with its CDN files
// in the HTTP cache and its record in localStorage. The record is the browser state the case names. The page writes it
// when its client has the mechanism; the bench writes the same record when the side's client predates it, so both
// sides start from the same browser state. C has no profile: its browser starts empty.
//
// The service worker stores the release's shell and files after the first load, and it stores a session's copy when
// the first screen is fetched through the stored shell. The warm waits for the worker's report and for the page's
// on-demand file store, then opens the session a second time, so the profile holds the shell, the copies and the
// on-demand files that a measured open reads. On a page that carries the shell, a profile without them is an error: its
// open rows would measure the network path under a case that names the copies, or would fetch the on-demand files again
// in every open. A page without the shell (a release that predates it) stores nothing, so its warm waits for nothing.
// Returns the profile's directory, the asset version the server served when the build started, and the page's reports
// (null when the page carries no shell).
async function buildWarm(ctx, caseName) {
  const dir = path.join(ctx.runDir, `warm-${caseName}-${randomTag()}`);
  if (caseName === 'C') {
    fs.mkdirSync(dir, { recursive: true });
    return { dir, report: null, documents: [] };
  }
  const session = caseName === 'A' ? ctx.sessions.switchTarget : ctx.sessions.probes[0];
  const version = await assetVersion(ctx.api, session.id);
  const link = await startLink(ctx);
  const browser = await launchBrowser({
    binary: chromeBinary(), proxyPort: link.port, userDataDir: dir, logPath: `${ctx.runDir}/chrome.log`,
    trustedSpki: [ctx.trustedSpki, ctx.cdnSpki].filter(Boolean).join(","),
  });
  let carriesShell;
  let report;
  let filesStored;
  let documents;
  try {
    const tabs = new Tabs({
      browser, assets: ctx.assets, accessKey: ctx.api.accessKey, origin: ctx.origin, cdn: 'link',
    });
    const tab = await tabs.open('warm', WARM_REPORT_INIT);
    await tabs.navigate(tab, `/?session=${session.id}`);
    await tab.ready();
    await tabs.show(tab);
    await tabs.waitIdle(SETTLE_MS);
    // The page's own shell script dispatches the warm report, so a page that names the event carries the shell and
    // stores it. Only such a page's warm waits for the worker's report and the page's on-demand file store.
    carriesShell = await tab.evaluate(
      `document.documentElement.outerHTML.includes(${JSON.stringify(OFFLINE_SHELL_WARM_EVENT)})`);
    report = carriesShell ? await reportOnWindow(tab, '__warmReport', WARM_REPORT_TIMEOUT_MS) : null;
    filesStored = carriesShell ? await reportOnWindow(tab, '__filesStored', WARM_REPORT_TIMEOUT_MS) : null;
    const now = Date.now();
    const record = { first_open_ms: now, sessions: { [session.id]: now } };
    await tab.evaluate(`localStorage.setItem('charliebot_opened_pages', ${JSON.stringify(JSON.stringify(record))})`);
    await tabs.navigate(tab, `/?session=${session.id}`);
    await tab.ready();
    await tabs.show(tab);
    await tabs.waitIdle(SETTLE_MS);
    documents = documentRecords({ tab, worker: tabs.serviceWorker }, session.id);
    await tabs.close(tab);
  } finally {
    await browser.shutdown();
    await link.proxy.stop();
  }
  const failure = warmFailure({ carriesShell, caseName, report, filesStored });
  if (failure !== null) {
    throw new Error(failure);
  }
  return { dir, version, report, filesStored, documents };
}

// A warm profile answers from the page of the release it was built at. After a later release (an earlier open cell, or
// a restart row of the same invocation) its open downloads the whole page, so the cases that have a page are built
// again at the served version. The reference cell takes the new A build.
async function refreshWarms(ctx) {
  const { warm, reference } = ctx.prepared;
  const served = await assetVersion(ctx.api, ctx.sessions.switchTarget.id);
  const stale = ['A', 'B'].filter((caseName) => warm[caseName].version !== served);
  if (stale.length === 0) {
    return;
  }
  await settleOpenedPages(ctx);
  for (const caseName of stale) {
    warm[caseName] = await buildWarm(ctx, caseName);
  }
  reference.warmDir = warm[REFERENCE.case].dir;
}

// The value the page reports on the window as `name`, or null when it reports none within `timeoutMs`.
export async function reportOnWindow(tab, name, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const value = await tab.evaluate(`window.${name} ?? null`);
    if (value !== null || Date.now() >= deadline) {
      return value;
    }
    await sleep(Math.min(1000, Math.max(1, deadline - Date.now())));
  }
}

// Why a warm profile cannot serve its measured opens, or null when it can. A page that carries the offline shell must
// have its worker store the release's shell and copies, and its on-demand store must have answered without an error. A
// page without the shell has nothing to store, so its warm has nothing to check.
export function warmFailure({ carriesShell, caseName, report, filesStored }) {
  if (!carriesShell) {
    return null;
  }
  if (report === null || report.stored !== true) {
    return `the ${caseName} warm reported ${JSON.stringify(report)}, not stored copies; its rows are unmeasured`;
  }
  if (filesStored === null) {
    return `the ${caseName} warm closed before its on-demand files stored; every measured open would fetch them`;
  }
  if (filesStored.error !== undefined) {
    return `the ${caseName} warm's on-demand files failed to store: ${filesStored.error}`;
  }
  return null;
}

// One unmeasured online open at the version a release landed, in the measured browser's profile: the stored shell's
// revalidation answers 200 with the release's page, whose 4409 reload the page runs itself, and the release's worker
// activates. The open ends when the release's page has reported its warm, so the stored shell is the release's and
// the stored copies are the ones the measured open reads.
async function settleReleaseOnline(tabs, session, version) {
  const tab = await tabs.open('release-activate', PREP_INIT);
  try {
    await tabs.navigate(tab, `/?session=${session.id}`);
    await tab.ready();
    await tabs.show(tab);
    await tabs.waitIdle(SETTLE_MS);
    const deadline = Date.now() + WARM_REPORT_TIMEOUT_MS;
    for (;;) {
      const state = await tab.evaluate(
        "({version: typeof STATIC_ASSET_VERSION === 'undefined' ? null : STATIC_ASSET_VERSION, " +
        'warm: window.__warmReport ?? null})');
      if (state.version === version && state.warm !== null && state.warm.stored === true) {
        // The update's states (ms since the page's time origin) and the install fetches the page's priority held.
        process.stderr.write(`[takeover] ${version} ${JSON.stringify({
          update: state.warm.update,
          fetchHolds: state.warm.fetchHolds,
        })}\n`);
        return;
      }
      if (Date.now() > deadline) {
        throw new Error(`the release page reported ${JSON.stringify(state)}, not the release's stored shell`);
      }
      await sleep(1000);
    }
  } finally {
    await tabs.close(tab);
  }
}

// A reload or navigation of the reply tab after its send stops the rep: the reply would then be measured in a page
// that did not send it.
export function failIfNavigatedAfter(tab, sentAt) {
  const navigated = tab.navigations.filter((nav) => nav.at >= sentAt);
  if (navigated.length > 0) {
    throw new Error(`the reply tab navigated after its send: ${navigated.map((nav) => nav.url).join(' ')}`);
  }
}

// Waits until the page's warm report says the worker stored the release's shell: the warm stores the page's
// first-screen copies in the same step (`storePageCopies`, offline-shell-worker.js), so the session's copy exists
// when this returns.
async function waitForWarmStoredCopy(tab) {
  const deadline = Date.now() + WARM_REPORT_TIMEOUT_MS;
  for (;;) {
    const report = await tab.evaluate('window.__warmReport ?? null');
    if (report !== null && report.stored === true) {
      return;
    }
    if (Date.now() > deadline) {
      throw new Error(`the online open's warm reported ${JSON.stringify(report)}, not a stored shell and copies`);
    }
    await sleep(500);
  }
}

// One reply the socket delivered, sent from a page of the measured browser's profile: the page shows the reply
// streaming, and the stored-copy refresh it asks for completes. The reply is the session's newest message when the
// measured open fetches its first screen, so the offline open must show it from the stored copy.
//
// `waitForStoredCopy` waits for the page's warm report before sending. A fresh profile's warm is what stores the
// session's first-screen copy, and the refresh after the reply only re-stores a copy the cache already holds
// (`refreshCopies` skips a URL with no copy). The open scenario's reply runs on a profile copied from a warm browser,
// where the copy is already there; the For-you offline cell starts fresh and passes the flag.
//
// Returns the sent message's tagged prefix, which no other message carries.
export async function deliverReplyOnline(tabs, session, repetition, {waitForStoredCopy = false} = {}) {
  const tab = await tabs.open('reply-send', PREP_INIT);
  try {
    await tabs.navigate(tab, `/?session=${session.id}`);
    await tab.ready();
    await tabs.show(tab);
    await tabs.waitIdle(SETTLE_MS);
    if (waitForStoredCopy) await waitForWarmStoredCopy(tab);
    const echo = `pn-reply ${repetition} ${randomTag()}`;
    const sentAt = await tab.sendText(`${echo} answer with the reply`);
    const deadline = Date.now() + REPLY_TIMEOUT_MS;
    for (;;) {
      failIfNavigatedAfter(tab, sentAt);
      if (tab.frames.some((frame) => frame.at >= sentAt && frame.type === 'master_done')) {
        break;
      }
      if (Date.now() > deadline) {
        throw new Error(`the reply to ${echo} did not finish within its bound`);
      }
      await sleep(500);
    }
    for (;;) {
      failIfNavigatedAfter(tab, sentAt);
      const report = await tab.evaluate('window.__copyRefresh ?? null');
      if (report !== null && report.refreshed >= 1) {
        return echo;
      }
      if (Date.now() > deadline) {
        throw new Error(`the reply's stored-copy refresh reported ${JSON.stringify(report)}, not a re-stored copy`);
      }
      await sleep(500);
    }
  } finally {
    await tabs.close(tab);
  }
}

async function startLink(ctx) {
  const proxy = new ShapingProxy({
    target: { host: '127.0.0.1', port: ctx.frontPort },
    routes: cdnRoutes(ctx.cdnPort),
  });
  const port = await proxy.start();
  return { proxy, port };
}

// The byte counter's value at `at` (wall-clock ms): the last sample taken at or before it.
function countersAt(timeline, at) {
  let found = timeline[0];
  for (const sample of timeline) {
    if (sample.t > at) {
      break;
    }
    found = sample;
  }
  return found.sent + found.received;
}

// One measured open: the browser, the link's conditions and the page's timings.
export function assertOpenTarget(ctx, cell, repetition, newestMessage, { checkTarget = true } = {}) {
  if (checkTarget && !STORED_COPY_CONDITIONS.includes(cell.condition)) {
    assertSameTargetAsBefore(ctx.expectedTargets, cell.id, repetition, targetIdentity(newestMessage));
  }
}

async function measureOnce(ctx, cell, repetition, { checkTarget = true } = {}) {
  const session = ctx.sessions.switchTarget;
  const profile = path.join(ctx.runDir, `open-${cell.id.replace(/\W+/g, '-')}-${repetition}-${randomTag()}`);
  fs.cpSync(cell.warmDir, profile, { recursive: true });
  const link = await startLink(ctx);
  const timeline = [];
  const browser = await launchBrowser({
    binary: chromeBinary(), proxyPort: link.port, userDataDir: profile, logPath: `${ctx.runDir}/chrome.log`,
    trustedSpki: [ctx.trustedSpki, ctx.cdnSpki].filter(Boolean).join(","),
  });
  try {
    const tabs = new Tabs({
      browser, assets: ctx.assets, accessKey: ctx.api.accessKey, origin: ctx.origin, cdn: 'link',
    });
    if (cell.case !== 'C') {
      // The browser's previous visit leaves a connection in its pool. A reset in the blackout then ends that
      // connection.
      const warm = await tabs.open('precontact');
      await tabs.navigate(warm, PRECONNECT_PATH);
      await sleep(500);
      await tabs.close(warm);
    }

    let holdStart = null;
    if (cell.condition === 'held' || cell.condition === 'reset') {
      // The condition names the cell; the proxy's modes are hold and reset.
      const mode = cell.condition === 'held' ? 'hold' : 'reset';
      link.proxy.blackout({ seconds: LINK.blackoutSeconds, mode });
      await sleep(OPEN.blackoutLeadMs);
    } else if (cell.condition === 'release') {
      // The open goes at a fixed time into the hold, however long the release takes to land (profile.mjs names the
      // bound that time keeps).
      holdStart = Date.now();
      link.proxy.blackout({ seconds: LINK.blackoutSeconds, mode: 'hold' });
      await sleep(OPEN.releaseAtMs);
      await release(ctx, session.id);
      const openIn = holdStart + OPEN.openAfterMs - Date.now();
      if (openIn < 0) {
        throw new Error(`the release landed ${OPEN.openAfterMs - openIn} ms into the hold, after the open's ` +
          `${OPEN.openAfterMs} ms`);
      }
      await sleep(openIn);
    } else if (cell.condition === 'release-offline') {
      // A release lands, one online open activates the release's worker and revalidates the stored shell, and the
      // measured open then reads the stored copy offline: the release keeps an opened session's stored copy.
      const released = await release(ctx, session.id);
      await settleReleaseOnline(tabs, session, released.after);
    } else if (cell.condition === 'replied-offline') {
      // A reply the socket delivered, from a page of the same profile: its stored-copy refresh completes before
      // the measured open, so the offline reopen shows the newest reply the page received. The profile is copied
      // from the warm browser, so a release landed earlier in this invocation has moved the served version past
      // the profile's stored shell; the served version is settled into the profile first.
      await settleReleaseOnline(tabs, session, await assetVersion(ctx.api, session.id));
      await deliverReplyOnline(tabs, session, repetition);
    }

    // The newest message the measured open must show: the newest row the For you view paints on the first screen
    // (newest-row.mjs), fetched now, after the release condition has landed its turn. The request runs beside the link,
    // so it costs the measurement no bytes.
    const firstScreen = await ctx.api.json('GET', `/api/sessions/${session.id}/bootstrap`);
    const newestMessage = newestRowMessage(firstScreen.messages);
    if (newestMessage === null) {
      throw new Error(`the open target's first screen (${firstScreen.messages.length} messages) paints no For you row`);
    }
    // The segment probe runs before background work; openScenario's reference runs after it.
    assertOpenTarget(ctx, cell, repetition, newestMessage, { checkTarget });
    const tab = await openMeasuredTab(tabs, newestMessage.id);
    await tab.page.send('Emulation.setCPUThrottlingRate', { rate: cell.rate });
    await tabs.show(tab);
    // The offline open and the stored-copy rows' measured opens navigate with the network off: the stored shell and
    // the stored copies are all the open has.
    if (cell.condition === 'offline' || cell.condition.endsWith('-offline')) {
      await tab.page.send('Network.emulateNetworkConditions', {
        offline: true, latency: 0, downloadThroughput: -1, uploadThroughput: -1,
      });
    }

    if (cell.condition === 'flaps') {
      link.proxy.schedule(flapWindows(OPEN.flaps));
    }
    // The navigation is not awaited: a navigation inside a hold answers when the link does, and the bytes until then
    // must still be sampled. Its answer is read after the loop. The reports of every document of the tab arrive
    // through the binding, which a reload keeps, so the open's record is folded from all of them.
    let navigationError = null;
    const navStart = Date.now();
    timeline.push({ t: navStart, ...link.proxy.counters() });
    const navigated = tabs.navigate(tab, `/?session=${session.id}`).then((answer) => {
      navigationError = answer.errorText ?? null;
    });
    for (;;) {
      const now = Date.now();
      timeline.push({ t: now, ...link.proxy.counters() });
      const current = openRecord(navigationError === null ? tab.reports : []);
      const finished = openSettled(current, now);
      const offlineDone = navigationError !== null && now >= navStart + OPEN.offlineSettleMs;
      if (finished || offlineDone || now >= navStart + OPEN.capMs) {
        break;
      }
      await sleep(25);
    }
    const end = Date.now();
    timeline.push({ t: end, ...link.proxy.counters() });
    await navigated;

    const opened = openRecord(navigationError === null ? tab.reports : []);
    if (navigationError === null) {
      if (opened.startWall === null) {
        throw new Error(`${cell.id} reached no document before its cap`);
      }
      if (opened.openCase !== null && opened.openCase !== cell.case) {
        throw new Error(`the page of ${cell.id} opened as case ${opened.openCase}, not ${cell.case}`);
      }
      if (caseFromRecord(opened.recordAtStart, session.id) !== cell.case) {
        throw new Error(`the record ${cell.id} starts from does not name case ${cell.case}`);
      }
    }
    const catchup = tab.frames.find((frame) => frame.type === 'catchup_complete' && frame.at >= navStart) ?? null;
    const newestWall = opened.newestWall;
    const loadWallMs = opened.loadWall;
    // The final document's Navigation Timing, the document whose load ends the open: when its last byte arrived, and
    // how many bytes it moved on the wire against its body's size. A revalidated copy moves only its 304's headers.
    const navigation = navigationError === null
      ? await tab.evaluate("(() => { const entry = performance.getEntriesByType('navigation')[0]; return entry ? " +
          '{ responseEnd: entry.responseEnd, transferSize: entry.transferSize, encodedBodySize: entry.encodedBodySize } ' +
          ': null; })()')
      : null;
    // A stored-copy open is answered by the stored shell, so its document moves no bytes on the wire. The error names
    // the document's worker state, so a failed open shows whether a worker controlled it and answered its navigation.
    if (STORED_COPY_CONDITIONS.includes(cell.condition) && navigation?.transferSize !== 0) {
      // The probe runs only on this failure path; if it fails too, its message joins the open's error.
      const worker = await tab.evaluate(DOCUMENT_WORKER_STATE).catch((error) => `unreadable: ${error.message}`);
      throw new Error(`${cell.id} moved ${navigation?.transferSize ?? 'no'} document bytes on the wire; ` +
        `its open must read the stored shell (document worker state ${JSON.stringify(worker)})`);
    }
    const responseEnd = navigation === null ? null : navigation.responseEnd;
    const dclMs = opened.domContentLoadedMs;

    const frameTypes = {};
    for (const frame of tab.frames) {
      frameTypes[frame.type ?? 'unparsed'] = (frameTypes[frame.type ?? 'unparsed'] ?? 0) + 1;
    }
    // The page's own account of its socket and its failures: what `ws` the client holds, what it logged, and what it
    // threw. A missing catch-up time reads against these.
    const wsState = navigationError === null
      ? await tab.evaluate("typeof ws === 'undefined' ? 'no-ws' : ws === null ? 'null' : ws.readyState + ' " +
          "<' + ws.url.slice(ws.url.indexOf('//') + 2, 80)")
      : null;
    return {
      rep: repetition,
      navigationError,
      networkChanged: tab.networkChanged,
      newestTargetIdentity: targetIdentity(newestMessage),
      newestMs: newestWall === null ? null : newestWall - opened.startWall,
      catchupMs: catchup === null || opened.startWall === null ? null : catchup.at - opened.startWall,
      sockets: tab.sockets.length,
      frames: tab.frames.length,
      frameTypes,
      requests: tab.requests.size,
      trace: {
        ...tab.traceFrom(navStart),
        workers: tabs.workerTrace(navStart),
        // The link's bytes (both directions) at each proxy sample from the navigation on, as [ms, bytes].
        linkBytes: timeline.filter((sample) => sample.t >= navStart)
          .map((sample) => [sample.t - navStart, sample.sent + sample.received]),
      },
      wsState,
      consoleTail: tab.consoleLines.slice(-8).map((line) => line.text),
      pageErrors: tab.pageErrors.slice(-4).map((line) => line.text),
      loadMs: opened.loadMs,
      dclMs,
      responseEndMs: responseEnd,
      tailMs: dclMs === null || responseEnd === null ? null : dclMs - responseEnd,
      documentTransferBytes: navigation === null ? null : navigation.transferSize,
      documentBodyBytes: navigation === null ? null : navigation.encodedBodySize,
      bytesToNewest: newestWall === null ? null : countersAt(timeline, newestWall) - countersAt(timeline, navStart),
      bytesAfterLoad: loadWallMs === null
        ? null
        : countersAt(timeline, Math.min(end, loadWallMs + OPEN.postLoadWindowMs)) - countersAt(timeline, loadWallMs),
      markSeen: opened.markSeen,
      pageCase: opened.openCase,
      reloadCauses: opened.reloadCauses,
      openInHoldMs: holdStart === null ? null : navStart - holdStart,
      elapsedMs: end - navStart,
      // The chat page's requests in this open, with the headers each went out with and the answer it got.
      documents: documentRecords({ tab, worker: tabs.serviceWorker }, session.id),
    };
  } finally {
    await browser.shutdown();
    await link.proxy.stop();
    fs.rmSync(profile, { recursive: true, force: true });
  }
}

// One open's record, folded from the reports its tab's documents sent, in arrival order. The open runs from the tab's
// first navigation, which is the first document's time origin: a reload inside the open stays part of it. The newest
// message is the first paint of it in whichever document shows it first. The case and the record the open started
// from are the first document's, since the first document is the one that finds the browser's state; the reloaded
// document reads the record the first one wrote. The load that ends the open is the last document's. Each reload
// names the cause its previous document reported, or null when that document reported none, so reloadCauses has one
// entry per reload.
export function openRecord(reports) {
  const documents = [];
  const byOrigin = new Map();
  for (const report of reports) {
    let doc = byOrigin.get(report.timeOrigin);
    if (doc === undefined) {
      doc = {
        timeOrigin: report.timeOrigin,
        recordAtStart: null,
        newestAt: null,
        markSeen: false,
        domContentLoadedMs: null,
        loadMs: null,
        openCase: null,
        cause: null,
      };
      byOrigin.set(report.timeOrigin, doc);
      documents.push(doc);
    }
    switch (report.kind) {
      case 'document':
        doc.recordAtStart = report.recordAtStart;
        break;
      case 'newest':
        doc.newestAt = report.at;
        break;
      case 'mark':
        doc.markSeen = true;
        break;
      case 'dcl':
        doc.domContentLoadedMs = report.domContentLoadedMs;
        break;
      case 'load':
        doc.loadMs = report.loadMs;
        doc.openCase = report.openCase;
        break;
      case 'cause':
        doc.cause = report.cause;
        break;
      default:
        throw new Error(`the page sent an unknown report kind ${JSON.stringify(report.kind)}`);
    }
  }
  const first = documents[0] ?? null;
  const last = documents.at(-1) ?? null;
  const newestTimes = documents.filter((doc) => doc.newestAt !== null).map((doc) => doc.newestAt);
  return {
    startWall: first === null ? null : first.timeOrigin,
    newestWall: newestTimes.length === 0 ? null : Math.min(...newestTimes),
    openCase: first === null ? null : first.openCase,
    recordAtStart: first === null ? null : first.recordAtStart,
    markSeen: documents.some((doc) => doc.markSeen),
    reloadCauses: documents.slice(0, -1).map((doc) => doc.cause),
    loadMs: last === null ? null : last.loadMs,
    loadWall: last === null || last.loadMs === null ? null : last.timeOrigin + last.loadMs,
    domContentLoadedMs: last === null ? null : last.domContentLoadedMs,
  };
}

// The open settles after its newest message has painted and the last document's byte window ends. When a navigation
// never reports load, the measured page has no load event to anchor that window, so the window starts at newest paint.
export function openSettled(record, now) {
  const settleWall = record.loadWall ?? record.newestWall;
  return record.newestWall !== null && now >= settleWall + OPEN.postLoadWindowMs;
}

async function runCell(ctx, cell, repetitions) {
  cell.reps = [];
  await runRepetitions(async (repetition) => {
    process.stderr.write(`[open] ${cell.id} repetition ${repetition}/${repetitions}\n`);
    // The trials that run beside a repetition share the host with it; the watch names them, as the other scenarios
    // do for their repetitions.
    const from = ctx.trials.mark();
    const rep = await ctx.unit('open', `${cell.id} ${repetition}`, () => measureOnce(ctx, cell, repetition));
    return {
      ...rep,
      startedAt: new Date(from).toISOString(),
      finishedAt: new Date().toISOString(),
      otherTrials: ctx.trials.since(from),
    };
  }, repetitions, cell.reps);
  return cell;
}

// Puts the server's chat pages of the two opened sessions in the state a warm build must cache.
async function settleOpenedPages(ctx) {
  // Case A's open revalidates the page its browser cached, and it is a 304 only while the server serves that copy's
  // entity tag. Two things would move the tag after a warm build, so both are settled here, before any warm build
  // caches a page:
  // - The page's sidebar rows carry each session's unread mark, and an opened page marks its session read. The seeded
  //   sessions start unread, so the warm builds' own reads would change the page's content. The sessions the opens
  //   read are marked read first.
  // - The server compresses a chat page whole until a second chat page shares the first one's tail, and as the
  //   request's head plus the shared tail from then on (`compressed_page` in rust/crates/app/server/src/routes/
  //   pages.rs). The tag hashes the compressed bytes, so the two forms of one page carry different tags, and a fresh
  //   trial's first chat page would be the A warm build's. The bench serves both opened sessions' pages first.
  // Without either step every A open downloads the whole page, and the reference cell gives no CPU tail.
  const opened = [ctx.sessions.switchTarget, ctx.sessions.probes[0]];
  for (const session of opened) {
    await ctx.api.markRead(session.id);
  }
  for (const session of opened) {
    const { status } = await ctx.api.request('GET', `/?session=${session.id}`);
    if (status !== 200) {
      throw new Error(`GET the chat page of ${session.id} answered ${status}`);
    }
  }
}

// openPrepare(ctx, result): the open scenario's preparation, done once before the bench's first step: the sessions the
// opens read are marked read, their chat pages are served once, and the warm builds A, B and C are made. Fills the warm
// reports into `result` and returns { warm, reference }: the warm builds, and the reference cell that the CPU probes
// and the scenario's own reference cell run on.
export async function openPrepare(ctx, result) {
  await settleOpenedPages(ctx);
  const warm = { A: await buildWarm(ctx, 'A'), B: await buildWarm(ctx, 'B'), C: await buildWarm(ctx, 'C') };
  result.warmReports = Object.fromEntries(Object.entries(warm).map(([name, built]) => [name, built.report]));
  result.warmFilesStored = Object.fromEntries(Object.entries(warm).map(([name, built]) => [name, built.filesStored]));
  // The chat page's requests while each profile was built: the priming loads, and the probe read the page posted.
  result.warmDocuments = Object.fromEntries(Object.entries(warm).map(([name, built]) => [name, built.documents]));
  const reference = { ...REFERENCE, warmDir: warm[REFERENCE.case].dir };
  return { warm, reference };
}

// openProbe(ctx, reference): one repetition of the reference cell, the CPU probe a bench segment starts with. It runs
// at the reference rate, so its tail reads the host's CPU speed (open.mjs cpuRateFrom).
export async function openProbe(ctx, reference) {
  await refreshWarms(ctx);
  return measureOnce(ctx, reference, 1, { checkTarget: false });
}

// The open scenario. Fills `result`, the object the JSON keeps, cell by cell: a failure part-way leaves the cells
// measured so far in the side's JSON, as the per-repetition scenarios leave their repetitions. Returns `result`.
// `prepared` is openPrepare's return. Every repetition is a unit of the bench's (ctx.unit), so it is one step.
// The reference cell always runs: the CPU rate is derived from it. `conditions` selects the other cells.
// `sharedCpuRate`, when the invocation passes one, is the rate the before side derived, which this side's cells
// then run at.
export async function openScenario(ctx, repetitions, result, prepared, conditions = OPEN_CONDITIONS,
  sharedCpuRate = null) {
  ctx.releases = 0;
  result.releases = 0;
  result.cells = [];
  const { warm, reference } = prepared;
  await ctx.unit('open-warm', 'refresh', () => refreshWarms(ctx));
  result.reference = reference;
  await runCell(ctx, reference, repetitions);
  result.cpu = openCpuRecord(sharedCpuRate, reference.reps);
  const cpuRate = result.cpu.rate;

  for (const condition of CONDITIONS.filter((name) => conditions.includes(name))) {
    for (const caseName of CASES) {
      const cell = {
        id: `${caseName} ${condition}`, case: caseName, condition, rate: cpuRate, warmDir: warm[caseName].dir,
      };
      result.cells.push(cell);
      await runCell(ctx, cell, repetitions);
    }
  }
  for (const caseName of conditions.includes('release') ? CASES : []) {
    const built = await ctx.unit('open-warm', `release ${caseName}`, () => buildWarm(ctx, caseName));
    result.releaseWarmReports = { ...result.releaseWarmReports, [caseName]: built.report };
    const cell = { id: `${caseName} release`, case: caseName, condition: 'release', rate: cpuRate, warmDir: built.dir };
    result.cells.push(cell);
    await runCell(ctx, cell, repetitions);
  }
  // Main has no offline-copy client, so the stored-copy rows are defined only on the after side.
  if (ctx.side === 'after') {
    for (const condition of STORED_COPY_CONDITIONS.filter((name) => conditions.includes(name))) {
      const cell = { id: `A ${condition}`, case: 'A', condition, rate: cpuRate, warmDir: warm.A.dir };
      result.cells.push(cell);
      await runCell(ctx, cell, repetitions);
    }
  }
  // The run directory is the evidence: no file under it may hold the trial's access key (secret-scan.mjs).
  assertNoAccessKeyFiles(ctx.runDir);
  result.releases = ctx.releases;
  return result;
}

// The open scenario's table: one row per cell. Each time is the median, then the five values in repetition order; a
// value that was not reached is `-`. `reached` counts the repetitions that reached the newest message, and `reloads`
// counts the page reloads across the cell's repetitions.
export function formatOpen(open) {
  const ms = (value) => (value === null ? '-' : `${Math.round(value)}ms`);
  const bytes = (value) => (value === null ? '-' : `${Math.round(value)}B`);
  const lines = [
    `open scenario: CPU rate ${open.cpu.rate} (live CPU tail ${open.cpu.liveTailMs} ms from ${open.cpu.liveLoads} ` +
      `loads of ${open.cpu.liveDevice}; the reference cell's tail median ` +
        `${open.cpu.referenceTailMedianMs} ms at rate 1)`,
    'cell                  newest median  newest, five reps                   catchup median  ' +
      'bytes to newest  bytes after load  reached  reloads',
  ];
  for (const cell of [open.reference, ...open.cells]) {
    const newest = cell.reps.map((rep) => rep.newestMs);
    const catchup = cell.reps.map((rep) => rep.catchupMs);
    const toNewest = cell.reps.map((rep) => rep.bytesToNewest);
    const afterLoad = cell.reps.map((rep) => rep.bytesAfterLoad);
    const reached = newest.filter((value) => value !== null).length;
    const reloads = cell.reps.reduce((count, rep) => count + rep.reloadCauses.length, 0);
    lines.push([
      cell.id.padEnd(21),
      ms(median(newest)).padStart(13),
      `[${newest.map(ms).join(' ')}]`.padEnd(34),
      ms(median(catchup)).padStart(14),
      bytes(median(toNewest)).padStart(16),
      bytes(median(afterLoad)).padStart(17),
      `${reached}/${cell.reps.length}`.padStart(8),
      String(reloads).padStart(7),
    ].join('  '));
  }
  return lines.join('\n');
}
