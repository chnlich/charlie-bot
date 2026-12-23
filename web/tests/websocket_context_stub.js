// ---------------------------------------------------------------------------
// vm-context loader for web/static/js/websocket.js, shared by the node
// --test websocket harnesses. It holds one base context: the page-load state
// globals, silent console, a fresh FakeWebSocket class per build, and the
// no-key wsUrlWithToken page-load order. Every hook websocket.js calls into the
// chat/sidebar modules is a no-op. The harness's own globals spread over that
// base (SESSION_ID, document, setTimeout, the recorders). Then comes one load
// sequence: createContext, page-timers.js, websocket.js, websocket-handlers.js. The load order
// both suites depend on lives in one place. A harness with a context of its own
// (the sidebar indicator harness loading the real status.js) takes the same load
// sequence through loadWebsocketModules.
// ---------------------------------------------------------------------------
const vm = require('node:vm');

const { createFakeWebSocketClass } = require('./lib/browser_apis');
const { loadScripts } = require('./lib/static_sources');

// websocket.js's connect deadline, one timer per connect attempt. Harnesses that record timers leave it out.
const CONNECT_DEADLINE_MS = 4000;

let timerIds = 0;

function loadWebsocketContext(extraContext) {
  const context = {
    eventCursor: 0,
    reconnectDelay: 1000,
    thinkingStart: null,
    // The page global index.html renders next to the ?v= script URLs; websocket.js
    // is compared with the catch-up's asset_version.
    STATIC_ASSET_VERSION: 'stub-asset-version',
    WEB_PROTOCOL: 2,
    document: {
      getElementById: () => null,
      // websocket.js announces socket closes, opens, replays and page-load
      // causes as page events; a harness asserts on these through
      // `dispatched` when it needs the announcements themselves.
      dispatchEvent: () => true,
    },
    CustomEvent,
    TextEncoder,
    sessionStorage: {getItem: () => null, setItem: () => {}, removeItem: () => {}},
    // chat/shared.js owns the separator role; this stub loads no chat module, so it carries the owner's value.
    Chat: {activeTurnEngineFor: () => null, SEPARATOR_ROLE: 'separator'},
    localStorage: {getItem: () => null},
    // No stored key: mirrors page-load order config.js → websocket.js on the no-key path.
    wsUrlWithToken: (path) => path,
    location: {protocol: 'http:', host: 'localhost:8000', reload: () => {}},
    console: {log: () => {}, error: () => {}},
    WebSocket: createFakeWebSocketClass(),
    // Timers that never fire: a harness that needs one fires it itself.
    setTimeout: () => ++timerIds,
    clearTimeout: () => {},
    hideStreaming: () => {},
    showStreaming: () => {},
    // The committed-reply handler asks the offline shell's worker (offline-shell.js); a harness that
    // asserts on the asks records them by overriding this.
    refreshStoredSessionCopies: () => {},
    showReleaseNotice: () => {},
    warmReleaseShell: () => Promise.resolve({stored: true}),
    appendMessage: () => {},
    appendMessageObject: () => {},
    observeWebStatusMessages: () => {},
    refreshSessionStatusPanel: () => {},
    startThinking: () => {},
    stopThinking: () => {},
    pollActiveSessionView: () => {},
    refreshSessionStatusNow: () => {},
    applyRunningChanged: () => {},
    setSessionPendingTriggerIndicator: () => {},
    updateSidebarSessionName: () => {},
    handleSidebarSearch: () => {},
    switchSidebarFilter: () => {},
    invalidateWorkspaceMemory: () => {},
    currentFilter: 'all',
    ...extraContext,
  };
  context.globalThis = context;
  vm.createContext(context);
  loadWebsocketModules(context);
  return {context, FakeWebSocket: context.WebSocket};
}

// The four-file load sequence on its own, for a harness whose vm context
// already exists: the page-timers registry (which websocket.js defers its
// hidden-tab work through), the streamed-draft accumulator, websocket.js's
// transport, then the core handlers whose registrations it accepts. The caller's context supplies the page
// globals the files read (SESSION_ID, WebSocket, wsUrlWithToken, the sidebar hooks).
function loadWebsocketModules(context) {
  prepareWebsocketGlobals(context);
  if (typeof context.recordPageLoadCause !== 'function') {
    loadScripts(context, ['reload-state.js']);
  }
  loadPageTimersOnce(context);
  loadScripts(context, ['stream-draft.js', 'websocket.js', 'websocket-handlers.js']);
}

// The page events websocket.js announces (socket closes, opens, replays and
// page-load causes) need a dispatching document, the event constructor and the
// replay byte counter. A harness that records the announcements asserts on
// them; the defaults drop them, like every other no-op page hook here.
function prepareWebsocketGlobals(context) {
  if (context.document && !context.document.dispatchEvent) context.document.dispatchEvent = () => true;
  if (!context.CustomEvent) context.CustomEvent = CustomEvent;
  if (!context.TextEncoder) context.TextEncoder = TextEncoder;
  // The catch-up batch's gzip inflate reads the platform stream globals; the vm context gets Node's.
  if (!context.Blob) context.Blob = Blob;
  if (!context.Response) context.Response = Response;
  if (!context.DecompressionStream) context.DecompressionStream = DecompressionStream;
}

// The page-timers registry websocket.js and the list refresh defer their hidden-tab work through. A context whose
// chat and sidebar modules already loaded it keeps that copy, since a second load would redeclare its bindings.
// page-timers.js listens for the tab's visibility at load, so a document without addEventListener gets a no-op one.
function loadPageTimersOnce(context) {
  if (context.document && !context.document.addEventListener) context.document.addEventListener = () => {};
  if (typeof context.deferWhileHidden !== 'function') {
    loadScripts(context, ['page-timers.js']);
  }
}

module.exports = {
  loadWebsocketContext, loadWebsocketModules, prepareWebsocketGlobals, loadPageTimersOnce, CONNECT_DEADLINE_MS,
};
