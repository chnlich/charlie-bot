// ---------------------------------------------------------------------------
// The displayed session
// ---------------------------------------------------------------------------
// One owner of the session this page displays — the session the header names.
// The header name and the tab title are written here and nowhere else. The
// template renders both before any script runs, and this module takes them
// over from the server-rendered globals.
// Every path that changes the page's session reports through
// setDisplayedSession: a sidebar click, a new session and the archive back to
// the welcome page. A render and the two rename writers refresh the name
// through refreshDisplayedSessionName, which repaints only the displayed
// session and never moves it.
//
// The module also holds the composer actions pressed while their session was
// still loading. bindComposerAction runs an action at once when its session is
// the loaded one, and holds it otherwise. The switch's landing runs a held
// action through runHeldComposerActions. A switch that will never land
// resolves it through abandonHeldComposerActions. A held message posts to the
// session it bound, while a held Stop or attachment is dropped with a note.

const DISPLAYED_WELCOME_TITLE = 'CharlieBot@' + PAGE_HOSTNAME;

let displayedSessionId = SESSION_ID;
let displayedSessionName = SESSION_NAME;
let displayedSessionPlatform = null;

// The header's platform slot. A package registers a renderer that answers the slot's HTML for the displayed
// session, or '' when it has none to show. The first renderer that answers wins; the chat-thread platform badge is
// the fallback.
const headerSlotRenderers = [];

function registerHeaderSlot(render) {
  if (typeof render !== 'function') throw new Error('Invalid header slot registration');
  if (headerSlotRenderers.includes(render)) throw new Error('Duplicate header slot registration');
  headerSlotRenderers.push(render);
}

// The composer actions waiting for their session's switch to land. Each
// carries the session it binds. Kind says how a switch that never lands
// treats it: 'message' posts, 'interrupt' drops.
let heldComposerActions = [];

function paintDisplayedSession() {
  const headerName = document.getElementById('header-session-name');
  if (headerName) {
    headerName.textContent = displayedSessionName;
    // The heading's line rule is the stylesheet's: up to 768px it wraps, so the whole name shows; from 769px it
    // keeps one line, and a name longer than that line ends in an ellipsis. Its hover text carries the full
    // name at every width, as the events heading and the sidebar rows do.
    headerName.title = displayedSessionName || '';
  }
  const headerPlatform = document.getElementById('header-session-platform');
  if (headerPlatform) {
    const slot = headerSlotRenderers.map((render) => render()).find((html) => html) ?? '';
    const badge = displayedSessionPlatform !== null ? globalThis.Chat.platformBadgeHtml(displayedSessionPlatform) : '';
    headerPlatform.className = (slot || badge) ? 'flex-shrink-0' : 'hidden flex-shrink-0';
    headerPlatform.innerHTML = slot || badge;
  }
  document.title = displayedSessionName
    ? displayedSessionName + ' · CharlieBot@' + PAGE_HOSTNAME
    : DISPLAYED_WELCOME_TITLE;
  // The header row places the nodes this paint wrote before anything reads the header's height (session-header-row.js).
  document.dispatchEvent(new CustomEvent('charliebot:displayed-header-painted'));
}

// The one writer of the displayed session. A click that moves on resolves the
// composer actions the previous click held first, so a held message posts
// before this click swaps the composer to the new draft. A click on the
// session already pending keeps its held actions for that switch's landing.
function setDisplayedSession(sessionId, sessionName) {
  if (sessionId !== displayedSessionId) abandonHeldComposerActions(displayedSessionId);
  displayedSessionId = sessionId;
  displayedSessionName = sessionName;
  displayedSessionPlatform = null;
  paintDisplayedSession();
}

// Repaints the header's platform slot, for a package whose slot answer changed.
function repaintDisplayedSessionHeader() {
  paintDisplayedSession();
}

function setDisplayedSessionPlatform(platform) {
  displayedSessionPlatform = platform ?? null;
  paintDisplayedSession();
}

function getDisplayedSessionPlatform() {
  return displayedSessionPlatform;
}

// A render refreshes the displayed session's name. The two rename writers
// come through here too. A rename of another session repaints nothing.
function refreshDisplayedSessionName(sessionId, sessionName) {
  if (sessionId !== displayedSessionId) return;
  displayedSessionName = sessionName;
  paintDisplayedSession();
}

// The session a composer action binds at press: the one the page displays.
function composerTargetSession() {
  return {id: displayedSessionId, name: displayedSessionName};
}

// Runs a composer action at once when its session is the loaded one,
// returning the action's promise, and holds it for the switch's landing
// otherwise. kind is 'message' for an action that posts a message (a send,
// /compact) and 'interrupt' for one that needs the session loaded (Stop,
// attach).
function bindComposerAction(sessionId, kind, run, drop) {
  if (sessionId === SESSION_ID) {
    return run();
  }
  heldComposerActions.push({sessionId, kind, run, drop});
}

// The switch to sessionId landed: the actions bound to it run now, against
// the freshly rendered view.
function runHeldComposerActions(sessionId) {
  const due = heldComposerActions.filter((held) => held.sessionId === sessionId);
  heldComposerActions = heldComposerActions.filter((held) => held.sessionId !== sessionId);
  due.forEach((held) => held.run());
}

// The switch to sessionId will never land. A newer click took the view, the
// bootstrap failed and left its retry placeholder, or the page moved to the
// welcome view. A held message posts to the session it bound. A held Stop or
// attachment is dropped with a note.
function abandonHeldComposerActions(sessionId) {
  const due = heldComposerActions.filter((held) => held.sessionId === sessionId);
  heldComposerActions = heldComposerActions.filter((held) => held.sessionId !== sessionId);
  due.forEach((held) => {
    if (held.kind === 'message') held.run();
    else if (held.kind === 'interrupt') held.drop();
    else throw new Error('Unknown composer action kind: ' + held.kind);
  });
}
