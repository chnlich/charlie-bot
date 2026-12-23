// ---------------------------------------------------------------------------
// The displayed session's owed read
// ---------------------------------------------------------------------------
// Unread content for the session the page displays does not read itself: a
// page left open on a screen with nobody at it would otherwise mark every
// reply read, and the server closes a finished session once its flag clears.
// The page owes a read exactly while that session's unread fact is set. A user
// sign posts the read, and only while the fact still stands. A sign is pointer
// movement or press, a key, a wheel, a touch, or the tab turning from hidden to
// visible. A script-driven scroll is no sign.
//
// oweDisplayedRead records the debt with the dot the row showed (pageDot, the
// value markSessionRead reports to the server; null for unread content that
// arrives in the displayed session). The sign listeners exist only while a read
// is owed, so pointer movement with nothing unread costs nothing. The first sign
// posts the read once. A sign that lands while a switch is in flight waits for
// the next one, and an owed session that is no longer displayed is dropped, not
// read. The debt lives exactly as long as the fact: when the owed session's
// unread fact clears or is forgotten, status.js calls dropOwedReadFor, and the
// listeners leave with it rather than at the next sign.
//
// A page load also owes a read on an already-read session, with no sign to wait for: the server counts it as the user's
// opening. oweLoadOpening records it as the first screen lands, and postLoadOpening posts it once the open is current
// and the page is visible. A signed read of the same session in between is that opening, so it ends the debt.
//
// The unread facts and the read POST are status.js's, and status.js loads
// after this file, so it hands them over at load through registerOwedReadDeps:
// this file names no status.js function, and core's load-order rule holds.
let owedRead = null;
// The session of a page load whose opening is not posted yet.
let loadOpeningOf = null;
let signListenersArmed = false;
let readDeps = null;

const USER_SIGN_EVENTS = ['pointermove', 'pointerdown', 'wheel', 'touchstart', 'keydown'];

function registerOwedReadDeps(deps) {
  readDeps = deps;
}

// A read is owed only while the session's unread fact is set: a catch-up that finds nothing unread adds no listener.
function oweDisplayedRead(sessionId, pageDot) {
  if (!readDeps.hasUnread(sessionId)) return;
  owedRead = {sessionId, pageDot};
  armUserSigns();
}

function dropOwedRead() {
  owedRead = null;
  disarmUserSigns();
}

// The unread fact of the owed session cleared or was forgotten: the debt ends
// with the fact, so the listeners leave now rather than at the next sign.
function dropOwedReadFor(sessionId) {
  if (owedRead && owedRead.sessionId === sessionId) dropOwedRead();
}

function fireOwedRead() {
  const owed = owedRead;
  if (!owed) return;
  if (owed.sessionId !== SESSION_ID || !readDeps.hasUnread(owed.sessionId)) {
    dropOwedRead();
    return;
  }
  if (switching) return;
  dropOwedRead();
  if (loadOpeningOf === owed.sessionId) loadOpeningOf = null;
  readDeps.markRead(owed.sessionId, owed.pageDot);
}

function onUserSign() {
  fireOwedRead();
}

function onVisibilitySign() {
  if (!document.hidden) fireOwedRead();
}

// The sign events listen on the document's capture phase, ahead of the page's
// own handlers, so a handler that stops propagation cannot hide a sign.
function armUserSigns() {
  if (signListenersArmed) return;
  signListenersArmed = true;
  for (const type of USER_SIGN_EVENTS) {
    document.addEventListener(type, onUserSign, true);
  }
  document.addEventListener('visibilitychange', onVisibilitySign);
}

function disarmUserSigns() {
  if (!signListenersArmed) return;
  signListenersArmed = false;
  for (const type of USER_SIGN_EVENTS) {
    document.removeEventListener(type, onUserSign, true);
  }
  document.removeEventListener('visibilitychange', onVisibilitySign);
}

// Takes a page load's first screen. The protocol recovery's reload records no opening. A network first screen that
// carries the unread flag leaves the read to the sign gate; a copy's flag may be out of date, so for a copy the unread
// fact alone decides, after the list refresh.
function oweLoadOpening({data, stored}) {
  if (isProtocolRecoveryLoad() || (!stored && data.session.has_unread)) return;
  loadOpeningOf = data.session.id;
}

// A session that has turned unread is the sign gate's, and one the page has left is not shown to the user.
function postLoadOpening(sessionId, pageDot) {
  if (loadOpeningOf !== sessionId) return;
  if (document.hidden) {
    const onShown = () => {
      if (document.hidden) return;
      document.removeEventListener('visibilitychange', onShown);
      postLoadOpening(sessionId, pageDot);
    };
    document.addEventListener('visibilitychange', onShown);
    return;
  }
  loadOpeningOf = null;
  if (sessionId !== SESSION_ID || switching || readDeps.hasUnread(sessionId)) return;
  readDeps.markRead(sessionId, pageDot);
}
