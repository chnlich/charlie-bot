// The worker records of a rep: the per-transfer record of the service worker, the summary of its requests and its
// lifecycle. A rep holds them when ENABLE_WORKER_TRANSFER_RECORD is 1. Each is a list, read at the window's end:
//
// - workerTransfers: one row per request the worker sent since it attached, as {startMs, endMs, bytes, status, route,
//   urlKey, path, initiatorFunction, tab}. `route` is the routeTemplate of the request. `urlKey` is its exactUrlKey, so
//   rows with one key are repeats of one exact request; the row holds no URL. `path` is the closed tag of the product
//   function that issued it (WORKER_PATH_TAGS). `initiatorFunction` is the name of the innermost frame of its stack, or
//   null (initiatorFunctionOf); an install transfer is one whose initiatorFunction is INSTALL_INITIATOR. `tab` is the
//   name of the source that reported it: the service worker's record name, SERVICE_WORKER_RECORD.
// - workerRequestSummary: one entry per workerTransfers row, as {route, bytes}, largest bytes first. Its route is the
//   row's route template, so the entry holds no URL value either.
// - workerLifecycle: one row per worker event, as {atMs, event}. `event` is one of LIFECYCLE_EVENTS.
//
// Times are whole milliseconds from the window's start, on the window clock. A row holds no URL value, id, body,
// credential or stack. The rule in byte-records.mjs covers these rows as well.
//
// The path tags name functions of web/static/js/offline-shell-worker.js. The drift check in byte-records.test.mjs fails
// when one of them is renamed, so a rename cannot send every transfer to `other` without a failure.
//
// Known limits, each unverified until a run captures it:
// - install and activate come from ServiceWorker.workerVersionUpdated, which arrives once ServiceWorker.enable is sent.
// - abort is a proxy: an ERR_ABORTED on a transfer whose path is install or warm.
// - worker-restart is the second service_worker target of the origin. A version update creates a target too, so it
//   counts as a restart, and whether a stop reports a target is unverified. The restart is partial.

import { SERVICE_WORKER_RECORD, assertNoCredentialTexts, exactUrlKey, routeTemplate } from './byte-records.mjs';

// The event the page dispatches with the warm's outcome (web/static/js/offline-shell.js).
export const OFFLINE_SHELL_WARM_EVENT = 'charliebot:offline-shell-warm';

export const WORKER_PATH_TAGS = new Set([
  'install', 'warm', 'answerFile', 'navigationFallback', 'refresh', 'other', 'no-stack',
]);

// The product function that issues a worker transfer, and the path tag it gives. A transfer takes the tag of its
// outermost table function. installFetch is not listed: storeOnDemandFiles calls it, and warmShell reaches it through
// fetchShellAnswer, the one shell fetch that concurrent warms share, so the caller decides.
export const WORKER_PATH_FUNCTIONS = new Map([
  ['storeOnDemandFiles', 'install'],
  ['warmShell', 'warm'],
  ['answerFile', 'answerFile'],
  ['answerShell', 'navigationFallback'],
  ['fetchStaleNavigation', 'navigationFallback'],
  ['answerCopy', 'refresh'],
  ['networkAnswer', 'refresh'],
  ['refreshCopies', 'refresh'],
  ['refreshStoredCopies', 'refresh'],
]);

// The function that starts every install transfer. storeOnDemandFiles calls it, and warmShell reaches it through
// fetchShellAnswer, the shared shell fetch. A transfer whose innermost frame is this function is an install transfer.
// The drift check in byte-records.test.mjs covers its name.
export const INSTALL_INITIATOR = 'installFetch';

export const LIFECYCLE_EVENTS = new Set(['install', 'activate', 'warm', 'abort', 'worker-restart']);

// The event of a worker version's status: the first status a version reaches names its event.
const VERSION_EVENTS = new Map([['installing', 'install'], ['activating', 'activate']]);

// Chrome's error text for an aborted request. This module owns it; tabs.mjs imports it for its isAborted check.
export const ABORTED_ERROR = 'net::ERR_ABORTED';
// The transfers whose abort the lifecycle names: the install and the warm of the stored shell.
const ABORT_PATHS = new Set(['install', 'warm']);

// The path tag of a request from its initiator's stack, with the frames of its async parents. A request with no stack
// gives `no-stack`. A stack with no table function gives `other`.
export function workerPathOf(initiator) {
  const stack = initiator?.stack;
  if (!stack) {
    return 'no-stack';
  }
  // CDP lists the innermost frame first. Reversing the whole chain puts the outermost frame first.
  const frames = [];
  for (let current = stack; current; current = current.parent) {
    frames.push(...current.callFrames);
  }
  for (const frame of frames.reverse()) {
    const tag = WORKER_PATH_FUNCTIONS.get(frame.functionName);
    if (tag !== undefined) {
      return tag;
    }
  }
  return 'other';
}

// The name of the innermost frame of an initiator's stack: the function that issued the request. A request with no
// stack, or whose innermost frame is anonymous, gives null.
export function initiatorFunctionOf(initiator) {
  return initiator?.stack?.callFrames[0]?.functionName || null;
}

// The whole-transfer bytes of a request of `source`: its encoded length once it finished, and the chunks it had
// received when it did not.
export function transferBytesOf(source, requestId, request) {
  return request.finishAt !== null ? request.bytes : (source.chunkBytes.get(requestId) ?? 0);
}

// The worker events of one message from the first tab's page session, as {versionId, event}. The versionId only tells
// a version's first status from its later ones, so the caller drops it. Any other message gives none.
export function lifecycleOf(message) {
  if (message.method !== 'ServiceWorker.workerVersionUpdated') {
    return [];
  }
  return message.params.versions
    .filter(({ status }) => VERSION_EVENTS.has(status))
    .map(({ versionId, status }) => ({ versionId, event: VERSION_EVENTS.get(status) }));
}

// The init script that reports the warm's outcome through the page report binding. `bindingName` is the binding the
// tab adds with Runtime.addBinding. The page's clock stamps the report.
export function workerWarmInit(bindingName) {
  return `document.addEventListener('${OFFLINE_SHELL_WARM_EVENT}', (event) => window.${bindingName}(` +
    `JSON.stringify({kind: 'warm', at: Date.now(), stored: event.detail.stored})));`;
}

// A transfer needs a URL and a byte count for its row and its summary entry. A request without either stops the record,
// and the error names the request by its id, never by its URL.
function assertTransferFields(requestId, request, bytes) {
  if (!request.url) {
    throw new Error(`worker request ${requestId} has no URL; the worker record fails`);
  }
  if (!Number.isFinite(bytes)) {
    throw new Error(`worker request ${requestId} has no byte count; the worker record fails`);
  }
}

// One entry per transfer, as {route, bytes}, largest bytes first. Equal sizes keep the request order of the transfers.
function requestSummaryOf(transfers) {
  return transfers
    .map(({ route, bytes }) => ({ route, bytes }))
    .sort((left, right) => right.bytes - left.bytes);
}

// The worker lists of a window that started at `windowStart`, from the tabs' record context: its sources (the worker's
// requests, the tabs' reports) and its lifecycle list. All of them are built from data the tabs already hold.
export function workerRecordFields(context, windowStart) {
  const relative = (at) => Math.round(at - windowStart);
  const worker = context.sources.find((source) => source.name === SERVICE_WORKER_RECORD);
  const requests = [...worker.requests.entries()];
  const transfers = requests.map(([requestId, request]) => {
    const endAt = request.finishAt ?? request.failedAt;
    const bytes = transferBytesOf(worker, requestId, request);
    assertTransferFields(requestId, request, bytes);
    return {
      startMs: relative(request.startAt),
      endMs: endAt === null ? null : relative(endAt),
      bytes,
      status: request.status,
      route: routeTemplate(request.method, request.url),
      urlKey: exactUrlKey(request.method, request.url),
      path: request.path,
      initiatorFunction: request.initiatorFunction,
      tab: request.tab,
    };
  });
  assertNoCredentialTexts('workerTransfers route', transfers.map(({ route }) => route));
  assertNoCredentialTexts('workerTransfers urlKey', transfers.map(({ urlKey }) => urlKey));
  assertNoCredentialTexts(
    'workerTransfers initiatorFunction',
    transfers.map(({ initiatorFunction }) => initiatorFunction).filter((name) => name !== null),
  );
  const aborts = requests
    .map(([, request]) => request)
    .filter((request) => request.failed !== null && request.failed.startsWith(ABORTED_ERROR))
    .filter((request) => ABORT_PATHS.has(request.path))
    .map((request) => ({ at: request.failedAt, event: 'abort' }));
  const warms = context.sources
    .flatMap((source) => source.reports)
    .filter((report) => report.kind === 'warm')
    .map((report) => ({ at: report.at, event: 'warm' }));
  const lifecycle = [...context.lifecycle, ...aborts, ...warms]
    .map(({ at, event }) => ({ atMs: relative(at), event }))
    .sort((left, right) => left.atMs - right.atMs);
  return { workerTransfers: transfers, workerRequestSummary: requestSummaryOf(transfers), workerLifecycle: lifecycle };
}
