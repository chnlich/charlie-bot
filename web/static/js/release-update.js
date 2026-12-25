// ---------------------------------------------------------------------------
// The release update's click path: switch to the stored new-version page once it is ready
// ---------------------------------------------------------------------------
// A version mismatch warms the new release's shell in the background: the version-mismatch listener below starts
// the warm and keeps one prepare per version. The notice's Update now click then takes one of three paths: the
// stored page when the warm for the version the server last reported has finished, a preparing state that switches
// by itself when the warm lands, or today's reload past the stored shell when no stored page can serve the update
// (no service worker, a warm that failed, a protocol notice, or a server back on this page's version). A preparing
// wait that runs out its 30 s gives the button back: the next click takes today's reload while the warm still runs,
// and the stored page once it lands, and nothing switches without a click. The stored page is only ever the version
// the page last received: the warm's reply names its release, and the navigation carries that version so only that
// release's worker serves its stored shell.

// The version the server last reported lives in websocket.js (noteServerAssetVersion on a catch-up frame's
// asset_version, and the mismatch listener below on a version check's peer); lastServerAssetVersion() reads it.

// One warm per version the server reported, with the state its reply settled into: 'warming' until the worker
// answers, 'stored' when the shell is held for that release, 'failed' when it is not.
const releaseShellPrepares = new Map();

function prepareReleaseShell(version) {
  const existing = releaseShellPrepares.get(version);
  if (existing) return existing;
  const entry = {state: 'warming', promise: null};
  entry.promise = warmReleaseShell(version).then(
      (reply) => {
        entry.state = reply && reply.stored === true ? 'stored' : 'failed';
        return reply;
      },
      (error) => {
        entry.state = 'failed';
        console.warn('release update: the stored shell warm failed:', error);
        return null;
      })
    .then(settleUpdateSwitchSafely);
  releaseShellPrepares.set(version, entry);
  return entry;
}

// Every version mismatch warms the peer's shell once and records the peer as the version the server last
// reported, however many checks report it.
document.addEventListener('charliebot:version-mismatch', (event) => {
  const peer = event.detail ? event.detail.peer_version : null;
  noteServerAssetVersion(peer);
  if (typeof peer === 'string' && peer !== '') prepareReleaseShell(peer);
});

// The notice button's click goes through release-reload.js's releaseUpdateClick, which falls back to the reload
// past the stored shell on a page that never registered this handler; the rebuilt notice's preparing-state
// handoff goes through its adoptPreparingUpdateButton the same way.
if (typeof registerReleaseUpdateClick === 'function') registerReleaseUpdateClick(releaseUpdateNow);
if (typeof registerAdoptPreparingUpdateButton === 'function') registerAdoptPreparingUpdateButton(adoptPreparingButton);

const UPDATE_NOW_LABEL = 'Update now';
const UPDATE_PREPARING_LABEL = 'Preparing…';
// A click's preparing wait ends when the warm answers; a warm that never does gives the button back after this.
const UPDATE_PREPARING_WAIT_MS = 30000;

// The button whose preparing state waits on the stored page, if a click started one, and the timer that gives the
// wait up. updateWaitExpired marks a wait that ran out: the next click takes today's reload instead of a new wait.
let preparingUpdateButton = null;
let preparingWaitTimer = null;
let updateWaitExpired = false;

// The notice rebuilds its button on every report (release-notice.js), so a wait in progress takes the new one. The
// protocol notice's button stays enabled: its click reloads at once.
function adoptPreparingButton(kind, button) {
  if (preparingUpdateButton === null || kind === 'protocol') return;
  preparingUpdateButton = button;
  showUpdatePreparing(button);
}

// The states a switch would lose that the draft save cannot carry: a voice run's audio, an upload or a chosen
// attachment still on the page, a held composer action, a send awaiting its echo, a Status reply, a side question
// awaiting its answer, unsent diff comments, text in any other field, a live talk, or a session switch in flight.
// Any one of them stops the switch that runs by itself; the user's own click takes the update regardless, as the
// reload it replaces always did.
function composerUpdateWouldLoseState() {
  return Boolean(
      (typeof activeVoiceRun !== 'undefined' && activeVoiceRun !== null) ||
      (typeof voiceInputBusy !== 'undefined' && voiceInputBusy) ||
      (typeof voiceInputStartPending !== 'undefined' && voiceInputStartPending) ||
      (typeof uploadsInFlight !== 'undefined' && uploadsInFlight > 0) ||
      (typeof inputWorkInFlight !== 'undefined' && inputWorkInFlight.size > 0) ||
      (typeof uploadedFiles !== 'undefined' && uploadedFiles.length > 0) ||
      (typeof heldComposerActions !== 'undefined' && heldComposerActions.length > 0) ||
      (typeof pendingUserRequestIds !== 'undefined' && pendingUserRequestIds.size > 0) ||
      (typeof switching !== 'undefined' && switching) ||
      talkSessionLive() ||
      statusReplyHeld() ||
      (typeof sideQuestionWaiting === 'function' && sideQuestionWaiting()) ||
      diffCommentsHeld(document) ||
      typedTextHeld(document, true));
}

const TEXT_FIELD_SELECTOR = 'textarea, input:not([type]), input[type="text"], input[type="search"], input[type="url"]';

// Text typed outside the composer, which no draft save carries: an open comment box, an inline edit, a form field.
// The side pane's frames are read too. A closed dialog of this document keeps its old values, so only its shown
// fields count; a frame removes a closed box, and its box under a hidden tab still holds the text.
function typedTextHeld(doc, shownOnly) {
  const typed = [...doc.querySelectorAll(TEXT_FIELD_SELECTOR)].some((field) =>
      field.id !== 'msg-input' && !field.readOnly && field.value !== field.defaultValue && field.value.trim() !== '' &&
      (!shownOnly || field.getClientRects().length > 0));
  // contentDocument is null for a sandboxed or cross-origin frame.
  return typed || [...doc.querySelectorAll('iframe')].some(
      (frame) => frame.contentDocument !== null && typedTextHeld(frame.contentDocument, false));
}

// Added diff comments live only in their diff page's memory, which runs in a frame of this page.
// contentDocument is null for a sandboxed or cross-origin frame.
function diffCommentsHeld(doc) {
  return [...doc.querySelectorAll('iframe')].some((frame) => frame.contentDocument !== null &&
      (frame.contentWindow.__cbdcHasPending?.() === true || diffCommentsHeld(frame.contentDocument)));
}

// A talk holds the microphone and a live session on the page; its panel's live section is unhidden while one runs,
// and the trial talk's section carries its running class.
function talkSessionLive() {
  const main = document.getElementById('talk-main');
  if (main !== null && !main.hidden) return true;
  const trial = document.getElementById('talk-trial');
  return trial !== null && trial.classList.contains('running');
}

// A Status reply box of any session, or a reply still posting, holds text the reload does not save. The Status
// scripts load on demand, so a page that never opened the view holds none.
function statusReplyHeld() {
  return typeof StatusShortcuts !== 'undefined' && StatusShortcuts.holdsReplyText();
}

// The element a preparing swap rewrites. A plain button swaps its own text; a button whose label is an element —
// the update mark's word, which data-update-label names — swaps that element's text, so the swap leaves the rest of
// its markup (the mark's dot and icon) in place. The attribute's value is the label the restore writes back; a
// button without one restores to UPDATE_NOW_LABEL.
function updateButtonLabel(button) {
  return button.querySelector?.('[data-update-label]') ?? button;
}

function showUpdatePreparing(button) {
  button.disabled = true;
  updateButtonLabel(button).textContent = UPDATE_PREPARING_LABEL;
  button.style.opacity = '0.55';
  button.style.cursor = 'default';
}

function restoreUpdateButton(button) {
  button.disabled = false;
  const label = updateButtonLabel(button);
  label.textContent = label.dataset?.updateLabel ?? UPDATE_NOW_LABEL;
  button.style.opacity = '';
  button.style.cursor = 'pointer';
}

// Ends the preparing wait: the warm's answer, the wait's own limit, or a settle that throws all come through here,
// so a later wait never inherits this one's timer.
function endPreparingWait() {
  if (preparingWaitTimer !== null) {
    clearTimeout(preparingWaitTimer);
    preparingWaitTimer = null;
  }
  preparingUpdateButton = null;
}

// The wait's limit: a warm that has not answered by now may never answer (the browser can stop the worker), so the
// button comes back instead of preparing forever. The prepare stays in its map: a late answer still stores the
// shell, and the next click takes it, but nothing switches without a click.
function abandonPreparingWait() {
  const button = preparingUpdateButton;
  if (button === null) return;
  endPreparingWait();
  updateWaitExpired = true;
  restoreUpdateButton(button);
}

// The stored-page navigation: the update mark names the version last received, and that release's worker answers it
// from the shell the warm stored (offline-shell-worker.js answerUpdate). The reader's place rides the navigation the
// way the draft does (release-reload.js recordReleaseScrollPlace).
function switchToStoredShell() {
  const url = new URL(location.href);
  url.searchParams.delete(RELOAD_PAST_SHELL_PARAM);
  url.searchParams.set(UPDATE_SHELL_PARAM, lastServerAssetVersion());
  recordReleaseScrollPlace();
  location.replace(url.href);
}

// A settle that throws must not strand the button in its preparing state.
function settleUpdateSwitchSafely() {
  try {
    settleUpdateSwitch();
  } catch (error) {
    console.warn('release update: the stored-shell switch failed:', error);
    const button = preparingUpdateButton;
    endPreparingWait();
    if (button !== null) restoreUpdateButton(button);
  }
}

// Runs when a prepare settles, for the button a click left preparing. The switch follows the version the server
// last reported: a newer report's own prepare keeps the wait going, a failed or absent prepare and a server back on
// this page's version return the button to Update now, and lossy page state does the same so the user clicks again.
function settleUpdateSwitch() {
  const button = preparingUpdateButton;
  if (button === null) return;
  const target = lastServerAssetVersion();
  if (target === null || target === STATIC_ASSET_VERSION) {
    endPreparingWait();
    restoreUpdateButton(button);
    return;
  }
  const prepare = prepareReleaseShell(target);
  if (prepare.state === 'warming') return;
  endPreparingWait();
  if (prepare.state === 'failed' || composerUpdateWouldLoseState()) {
    restoreUpdateButton(button);
    return;
  }
  saveDraftNow();
  switchToStoredShell();
}

// The notice button's click. The protocol notice keeps today's reload: its page cannot wait for a shell. Every
// other kind takes the stored page when the warm for the server's last reported version has finished; a warm still
// running holds the button in its preparing state and the switch runs by itself when it lands, until the wait's 30 s
// run out; a warm that failed or never ran takes today's reload, so an upgrade is always possible. A wait that ran
// out leaves updateWaitExpired set, so the next click on a still-warming prepare takes today's reload instead of a
// new wait, while a prepare that landed meanwhile still takes the stored page.
function releaseUpdateNow(kind, button) {
  if (button.disabled) return;
  saveDraftNow();
  if (kind === 'protocol') {
    reloadPastStoredShell();
    return;
  }
  const target = lastServerAssetVersion();
  if (!offlineShellSupported() || target === null || target === STATIC_ASSET_VERSION) {
    reloadPastStoredShell();
    return;
  }
  const prepare = prepareReleaseShell(target);
  if (prepare.state === 'failed') {
    reloadPastStoredShell();
    return;
  }
  if (prepare.state === 'stored') {
    switchToStoredShell();
    return;
  }
  if (updateWaitExpired) {
    reloadPastStoredShell();
    return;
  }
  preparingUpdateButton = button;
  showUpdatePreparing(button);
  preparingWaitTimer = setTimeout(abandonPreparingWait, UPDATE_PREPARING_WAIT_MS);
}
