// ---------------------------------------------------------------------------
// Stored answers of the rows beside the first screen
// ---------------------------------------------------------------------------
// Three rows beside the chat fetch their own answers: the external usage strip (features/usage/static/ext_usage.js),
// the pending-triggers tray (chat/triggers-tray.js) and the open session's usage cell (sidebar/session-view.js). A first
// screen that paints from its stored copy would then change after its paint when those answers land. So each row keeps
// its last answer under its URL in the copy (offline-shell-worker.js), and the first screen paints every stored row in
// the same task as its own render. A live answer still lands: a row whose data changed changes once when it arrives.
//
// This file names the rows' URLs and moves their answers between the page and the copy. Each row's owner renders it.

const EXT_USAGE_PATH = '/api/ext-usage';

function pendingTriggersPath(sessionId) {
  return '/api/sessions/' + sessionId + '/pending-triggers';
}

function sessionUsagePath(sessionId) {
  return '/api/sessions/' + sessionId + '/usage';
}

// Stores the answer a row rendered. The worker keeps the last answer per URL. An answer that lands before the page's
// worker is registered and active waits for it, so the first load's answers are kept too.
function storePieceCopy(path, body) {
  if (!offlineShellSupported()) return;
  navigator.serviceWorker.ready.then((registration) => {
    registration.active.postMessage({type: 'store-piece', url: new URL(path, location.href).href, body});
  });
}

function storeExtUsageCopy(data) {
  storePieceCopy(EXT_USAGE_PATH, data);
}

function storePendingTriggersCopy(sessionId, records) {
  storePieceCopy(pendingTriggersPath(sessionId), records);
}

function storeSessionUsageCopy(sessionId, data) {
  storePieceCopy(sessionUsagePath(sessionId), data);
}

// A row whose module does not load paints nothing. The module's loader has logged why; this logs that the row was left.
function rowModuleLoaded(loading) {
  return loading.then(() => true, (error) => {
    console.error('a stored row was not painted: ' + error.message);
    return false;
  });
}

// One stored row's body, or null when the worker holds no copy of it. The worker answers from its copy alone.
async function readStoredRow(path) {
  const response = await fetch(path, {headers: storedOnlyHeaders()});
  if (response.status === 404) return null;
  if (!response.ok) throw new Error('stored row ' + path + ': HTTP ' + response.status);
  return response.json();
}

// The stored answers of the open session's rows: the strip, the tray and the usage cell, each the stored body or null.
// A row's module is loaded before this resolves, so the paint that follows runs in one task with the screen's render.
// A page the worker does not control holds no copy to read.
async function readStoredPieces(sessionId) {
  if (!offlineShellPresent()) return {ext: null, triggers: null, usage: null};
  const [ext, triggers, usage] = await Promise.all(
      [EXT_USAGE_PATH, pendingTriggersPath(sessionId), sessionUsagePath(sessionId)].map(readStoredRow));
  const extPainted = ext !== null && await rowModuleLoaded(globalThis.extUsageLoaded);
  // An empty stored tray needs no module: the tray stays hidden either way.
  let trayPainted = triggers !== null;
  if (trayPainted && triggers.length > 0) {
    trayPainted = await rowModuleLoaded(globalThis.loadPendingTriggersTray());
  }
  return {ext: extPainted ? ext : null, triggers: trayPainted ? triggers : null, usage};
}
