// ---------------------------------------------------------------------------
// The navigation marks a release change carries past or into the stored shell
// ---------------------------------------------------------------------------
// `reloading` sends a protocol recovery, an update the stored page cannot serve, and a back/forward restore whose
// release changed to the network, past the stored shell; `update` names the release a stored-shell switch asks
// for. The next page load then warms the current shell.

const RELOAD_PAST_SHELL_PARAM = 'reloading';
// The mark a stored-shell update navigation carries (release-update.js switchToStoredShell): the version the page last
// received, whose worker serves its stored shell for it.
const UPDATE_SHELL_PARAM = 'update';

function reloadPastStoredShell() {
  const url = new URL(location.href);
  url.searchParams.set(RELOAD_PAST_SHELL_PARAM, '1');
  if (!('serviceWorker' in navigator)) {
    location.replace(url.href);
    return;
  }
  navigator.serviceWorker.getRegistration()
      .then((registration) => registration?.update())
      .catch((err) => console.warn('offline shell: the update check failed:', err));
  const controller = navigator.serviceWorker.controller;
  if (!controller) {
    location.replace(url.href);
    return;
  }
  const channel = new MessageChannel();
  channel.port1.onmessage = (event) => {
    if (event.data.error !== undefined) throw new Error('offline shell: the stale-shell mark failed: ' + event.data.error);
    location.replace(url.href);
  };
  controller.postMessage({type: 'stale-shell', pageVersion: PAGE_ASSET_VERSION}, [channel.port2]);
}

// The marked navigations are the ones that loaded the current page; later navigations should answer from the
// stored shell.
function removeReloadPastShellParam() {
  const url = new URL(location.href);
  if (!url.searchParams.has(RELOAD_PAST_SHELL_PARAM) && !url.searchParams.has(UPDATE_SHELL_PARAM)) return;
  url.searchParams.delete(RELOAD_PAST_SHELL_PARAM);
  url.searchParams.delete(UPDATE_SHELL_PARAM);
  history.replaceState(history.state, '', url.href);
}

window.addEventListener('load', removeReloadPastShellParam);

// The notice button's click. The chat page's release update flow (release-update.js) registers its handler at
// load; a page without it — the diff view — keeps the reload past the stored shell.
let releaseUpdateClickHandler = null;

function registerReleaseUpdateClick(handler) {
  releaseUpdateClickHandler = handler;
}

function releaseUpdateClick(kind, button) {
  if (releaseUpdateClickHandler === null) reloadPastStoredShell();
  else releaseUpdateClickHandler(kind, button);
}

// The notice's rebuilt button taking over a preparing wait. The chat page's release update flow
// (release-update.js) registers its handler at load; a page without it — the diff view — has no wait to move.
let adoptPreparingUpdateButtonHandler = null;

function registerAdoptPreparingUpdateButton(handler) {
  adoptPreparingUpdateButtonHandler = handler;
}

function adoptPreparingUpdateButton(kind, button) {
  if (adoptPreparingUpdateButtonHandler !== null) adoptPreparingUpdateButtonHandler(kind, button);
}
