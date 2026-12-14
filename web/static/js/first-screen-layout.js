// ---------------------------------------------------------------------------
// First-screen layout: the last answer of each piece beside the chat column
// ---------------------------------------------------------------------------
// A warm open paints the session's first screen from the stored copy, before the live answers land. Three pieces of
// that screen are not in the copy: the external usage strip (#ext-usage-strip), the session's usage cell
// (#usage-indicator) and the pending triggers tray (#pending-triggers-tray). Each live answer that lands after the copy's
// paint moves the rows below it. So each piece keeps its last answer here, in the browser's storage, and the open renders
// those answers in the same run as the copy. A live answer that differs from the stored one changes its row once, when
// it arrives.
//
// The owners write and render their pieces: ext_usage.js the strip, session-view.js and session-open.js the usage cell,
// and chat/triggers-tray.js the tray. This file holds the answers and loads the strip's and the tray's modules before a
// stored answer renders, because each module renders its own piece. The keys and paths below are the owners' own:
// loadPageScripts and loadPageStyles memoize by key, so each call returns the owner's load and starts no second one.
//
// Offline, the pieces show what they show offline (the usage cell and the tray their offline mark, the strip nothing),
// so no stored answer renders then. A 401 drops every stored answer, as it drops the stored copies (offline-shell.js).

const FIRST_SCREEN_LAYOUT_KEY = 'charliebot-first-screen-layout';
// The sessions whose usage cell and tray answers stay stored. The session rendered least recently goes first.
const FIRST_SCREEN_LAYOUT_SESSIONS = 20;
let firstScreenStorageRefused = false;

// Storage that refuses a read or a write leaves the page without stored answers, as the page has none on a first visit.
// The refusal is logged once, since every later answer would refuse the same way.
function refuseFirstScreenStorage(error) {
  if (firstScreenStorageRefused) return;
  firstScreenStorageRefused = true;
  console.warn('first screen layout: storage refused, no answer is kept for the next open: ' + error.message);
}

function readFirstScreenLayout() {
  let raw;
  try {
    raw = localStorage.getItem(FIRST_SCREEN_LAYOUT_KEY);
  } catch (error) {
    refuseFirstScreenStorage(error);
    return {strip: null, sessions: {}};
  }
  return raw === null ? {strip: null, sessions: {}} : JSON.parse(raw);
}

function writeFirstScreenLayout(layout) {
  try {
    localStorage.setItem(FIRST_SCREEN_LAYOUT_KEY, JSON.stringify(layout));
  } catch (error) {
    refuseFirstScreenStorage(error);
  }
}

// The session's entry, moved to the newest place in the order and created with no answers when it is new.
function touchSessionLayout(layout, sessionId) {
  const entry = layout.sessions[sessionId] ?? {usage: null, triggers: null};
  delete layout.sessions[sessionId];
  layout.sessions[sessionId] = entry;
  for (const id of Object.keys(layout.sessions).slice(0, -FIRST_SCREEN_LAYOUT_SESSIONS)) {
    delete layout.sessions[id];
  }
  return entry;
}

function storedStripAnswer() {
  return readFirstScreenLayout().strip;
}

function storeStripAnswer(data) {
  const layout = readFirstScreenLayout();
  layout.strip = data;
  writeFirstScreenLayout(layout);
}

function storedSessionUsage(sessionId) {
  return readFirstScreenLayout().sessions[sessionId]?.usage ?? null;
}

function storeSessionUsage(sessionId, usage) {
  const layout = readFirstScreenLayout();
  touchSessionLayout(layout, sessionId).usage = usage;
  writeFirstScreenLayout(layout);
}

function storedSessionTriggers(sessionId) {
  return readFirstScreenLayout().sessions[sessionId]?.triggers ?? null;
}

function storeSessionTriggers(sessionId, records) {
  const layout = readFirstScreenLayout();
  touchSessionLayout(layout, sessionId).triggers = records;
  writeFirstScreenLayout(layout);
}

function dropFirstScreenLayout() {
  try {
    localStorage.removeItem(FIRST_SCREEN_LAYOUT_KEY);
  } catch (error) {
    refuseFirstScreenStorage(error);
  }
}

// A 401 drops the stored answers with the stored copies: the key rotated or was revoked, so no stored answer may render.
// config.js announces every 401 on the window.
window.addEventListener('charliebot:unauthorized', () => dropFirstScreenLayout());

// Resolves once the modules that the session's stored answers render with have loaded, so the open renders them with
// its copy. A load that fails logs its error, and the open then renders without that piece, as the page does without it.
function firstScreenLayoutReady(sessionId) {
  if (pageIsOffline()) return Promise.resolve();
  const layout = readFirstScreenLayout();
  const loads = [];
  if (layout.strip !== null) {
    loads.push(loadPageStyles('ext-usage', ['/static/features/usage/usage.css'])
        .catch((error) => console.error('external usage: ' + error.message))
        .then(() => loadPageScripts('ext-usage', ['/static/features/usage/ext_usage.js'])));
  }
  if ((layout.sessions[sessionId]?.triggers ?? []).length > 0) {
    loads.push(loadPageStyles('chat-triggers-tray', ['/static/css/triggers-tray.css'])
        .catch((error) => console.error(error.message))
        .then(() => loadPageScripts('chat-triggers-tray', ['/static/js/chat/triggers-tray.js'])));
  }
  return Promise.all(loads.map((load) => load.catch((error) => console.error(
      'first screen layout: ' + error.message)))).then(() => undefined);
}
