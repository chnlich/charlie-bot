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

// The reader's place across a release navigation, carried the way the draft is: before the navigation the chat
// page's engine records its view and reading place (pin or anchor) under this key, and the next open of the same
// session restores them as its view and mount place instead of the open's own position. The key is consumed once, on the first open
// of a session, and expires after RELEASE_SCROLL_PLACE_TTL_MS, so a stale record cannot land on a later open.
const RELEASE_SCROLL_KEY = 'charliebot-release-scroll-place';
const RELEASE_SCROLL_PLACE_TTL_MS = 120000;

// Records the open session's reading place for the navigation about to run. A page without a mounted engine — the
// diff view — records nothing, and any failure leaves the open its own position: the record never stops a navigation.
function recordReleaseScrollPlace() {
  try {
    const container = typeof document === 'undefined' ? null : document.getElementById('messages');
    const engine = container && typeof Chat !== 'undefined' && Chat.activeTurnEngineFor
      ? Chat.activeTurnEngineFor(container)
      : null;
    if (!engine || engine.sessionId == null || typeof engine.readingPlace !== 'function') return;
    // A hidden list (the Status view, another tab) has no layout to read a place from.
    if (container.clientHeight === 0) return;
    sessionStorage.setItem(RELEASE_SCROLL_KEY, JSON.stringify({
      sessionId: engine.sessionId,
      view: engine.view,
      place: engine.readingPlace(),
      at: Date.now(),
    }));
  } catch (error) {
    console.warn('release navigation: the reading place was not stored:', error);
  }
}

// The stored view and place for `sessionId` as {view, options} with the place as mount options, consumed on read: the first open of a session takes the record
// whatever it holds. Answers null when nothing usable is stored. scrollToNewSince stays off so the marker's own
// scroll cannot move the restored place.
function takeReleaseScrollPlace(sessionId) {
  let raw = null;
  try {
    raw = sessionStorage.getItem(RELEASE_SCROLL_KEY);
    if (raw !== null) sessionStorage.removeItem(RELEASE_SCROLL_KEY);
  } catch (error) {
    return null;
  }
  if (raw === null) return null;
  let saved = null;
  try {
    saved = JSON.parse(raw);
  } catch (error) {
    return null;
  }
  const place = saved && saved.place;
  if (!saved || saved.sessionId !== sessionId || typeof saved.at !== 'number'
      || Date.now() - saved.at > RELEASE_SCROLL_PLACE_TTL_MS
      || !place || typeof place.pinned !== 'boolean') return null;
  return {
    view: saved.view,
    options: {pinned: place.pinned, readingAnchor: place.readingAnchor || null, scrollToNewSince: false},
  };
}

function reloadPastStoredShell() {
  const url = new URL(location.href);
  url.searchParams.set(RELOAD_PAST_SHELL_PARAM, '1');
  if (!('serviceWorker' in navigator)) {
    recordReleaseScrollPlace();
    location.replace(url.href);
    return;
  }
  navigator.serviceWorker.getRegistration()
      .then((registration) => registration?.update())
      .catch((err) => console.warn('offline shell: the update check failed:', err));
  const controller = navigator.serviceWorker.controller;
  if (!controller) {
    recordReleaseScrollPlace();
    location.replace(url.href);
    return;
  }
  const channel = new MessageChannel();
  channel.port1.onmessage = (event) => {
    if (event.data.error !== undefined) throw new Error('offline shell: the stale-shell mark failed: ' + event.data.error);
    recordReleaseScrollPlace();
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
