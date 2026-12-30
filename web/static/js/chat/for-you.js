(function() {
  const Chat = globalThis.Chat;
  const isErrorRow = Chat.isErrorRow;
  const threadReplyOf = Chat.threadReplyOf;
  const summonPlatformOf = Chat.summonPlatformOf;
  const SEPARATOR_ROLE = Chat.SEPARATOR_ROLE;

// ---------------------------------------------------------------------------
// The For-you view: the session page's reading layer for web and worker sessions.
//
// For you shows the user's messages, the agent's web replies (web_reply) and
// the web reply notices (web_reply_notice). It also shows the replies a chat
// thread received (thread_reply, or a legacy `Posted to <Platform>:` system
// line), the platform summons that started a thread (agent_message with a
// platform block), draft cards waiting for the user's click (draft), and error
// rows, and a refused send's rows (refused_send, input.js). Nothing else. It
// reads the store's order, never the segment order that Everything shows. A
// message that a later turn received moves to its receipt point in that order
// (shared.js placeMessageEntries), the same point the page load gives it. The
// shared span rule (shared.js splitTurnSpan) carries an input that arrives
// after a turn's first assistant message into the next turn. The segment order
// would put that input below the web replies that followed it. When none of
// them is in the store, one row offers Everything, which shows the whole
// record as the page always has.
//
// A manager session opens in For you, root or child, whether or not it is
// bound to a Slack, Discord or Feishu thread. So does a worker session. A
// worker's For you holds its one summary card (chat/worker-summary.js), the
// messages Chao sent to it, and the rows of its refused sends, nothing else. A
// refused send (input.js) shows in every session: its bubble, its failure line
// and its reason line carry refused_send, and For you shows those rows. A manual
// switch holds for that session until the page reloads.
//
// turn-engine.js builds the list from the store. This file holds the rules
// (what shows, the manager-session test and the default view), the empty-state
// row, the toggle and the one function that applies a session's view choice.
// ---------------------------------------------------------------------------
const FOR_YOU = 'foryou';
const EVERYTHING = 'everything';
const STATUS = 'status';
// The roles For you shows, from FOR_YOU_RULE (the store's for_you module).
const SHOWN_ROLES = FOR_YOU_RULE.roles;
// The manual view choice of each session on this page: the message view the
// engine mounts, and whether the Status view is selected on top of it. A reload
// empties the map, as the sidebar's expanded nodes reset.
const manualViews = new Map();
// The session this page shows, set by every open path (session-view.js
// renderSessionView). The worker's For you holds its summary card, the messages
// Chao sent to it and the rows of its refused sends. The row filter and the
// empty row need to know that, and the toggle's Status option shows for a
// manager session only.
let currentSession = null;
let summaryCardRenderer = null;

function setSession(session) {
  currentSession = session;
}

// A worker session's For you holds its one summary card, the messages Chao sent to it, the rows of its refused
// sends and its model fallback notices, and no empty-state row.
function isWorker() {
  return currentSession != null && currentSession.profile === 'worker';
}

// A later chat module registers the worker card renderer. The projection calls
// this only for worker sessions, after all page scripts have loaded.
function registerSummaryCardRenderer(renderer) {
  if (summaryCardRenderer) throw new Error('Worker summary card renderer is already registered');
  if (typeof renderer !== 'function') throw new Error('Worker summary card renderer must be a function');
  summaryCardRenderer = renderer;
}

// The page's document carries a loader that registers its own stand-in renderer
// before the card module lands. The module replaces it here.
function replaceSummaryCardRenderer(renderer) {
  if (typeof renderer !== 'function') throw new Error('Worker summary card renderer must be a function');
  summaryCardRenderer = renderer;
}

function summaryCard() {
  if (!summaryCardRenderer) throw new Error('Worker summary card renderer is not registered');
  return summaryCardRenderer();
}

// The rows of one refused send: the user's bubble, the failure line and the server's reason line. The send path
// sets refused_send on each (input.js); the store never holds them, so the flag is client-side only.
function isRefusedSendRow(msg) {
  return msg.refused_send === true;
}

// An agent reply: a web reply, or the reply a chat thread received, a legacy line included. The roles come from
// FOR_YOU_RULE, and threadReplyOf reads the legacy line.
function isAgentReply(msg) {
  return FOR_YOU_RULE.reply_roles.includes(msg.role) || SHOWN_KINDS.legacy_thread_reply(msg);
}

// Every kind of row a manager's For you shows, by name. chat_round_buttons.integration.test.js walks these names, and
// each one must be listed there as an agent reply or as another row.
const SHOWN_KINDS = {
  ...Object.fromEntries(SHOWN_ROLES.map((role) => [role, (msg) => msg.role === role])),
  error: isErrorRow,
  legacy_thread_reply: (msg) => msg.role !== FOR_YOU_RULE.thread.reply_role && threadReplyOf(msg) !== null,
  summon: (msg) => summonPlatformOf(msg) !== null,
  refused_send: isRefusedSendRow,
};

function showsInForYou(msg) {
  return Object.values(SHOWN_KINDS).some((isKind) => isKind(msg));
}

// The entries the last projection was handed. The engine passes every entry of the session to items()
// before it asks for the empty row, so the row knows whether the session holds any message at all.
let lastEntryCount = 0;

// The empty-state row, the line inside it, and whether that line names the composer. The engine builds
// the row once per session and keeps that node, so items() swaps the line when the session's entry count
// changes. A session that starts empty and later receives messages For you hides must offer Everything,
// where those messages are.
let emptyRow = null;
let emptyRowLine = null;
let emptyRowNamesComposer = null;

// The reply gate's stale-thread refusal (chat_threads listener/reply.rs). The record's text is written to the agent, so
// For you drops the row once a reply went to the thread the record names, and until then says so in the reader's words.
// A record that names no thread cannot be paired, so its line claims neither outcome.
const STALE_THREAD_PREFIX = FOR_YOU_RULE.error.prefix + 'stale_thread:';
const UNSENT_REPLY_TEXT = 'Reply not sent: the thread has new messages. The agent will read them first.';
const HELD_REPLY_TEXT = 'A reply was held because the thread had new messages. The agent reads them before replying.';
const rewordedEntries = new WeakMap();

// `shown` with each stale-thread refusal dropped or reworded. The reworded row is an entry of its own, so Everything
// keeps the record's text.
function settleRefusals(shown, entries) {
  return shown.flatMap((entry) => {
    const msg = entry.msg;
    if (!isErrorRow(msg) || !msg.content.startsWith(STALE_THREAD_PREFIX)) return [entry];
    const sent = msg.thread && entries.some(({msg: reply}) => reply.role === FOR_YOU_RULE.thread.reply_role
      && reply.thread === msg.thread && reply.event_index > msg.event_index);
    if (sent) return [];
    if (!rewordedEntries.has(msg)) {
      const content = msg.thread ? UNSENT_REPLY_TEXT : HELD_REPLY_TEXT;
      rewordedEntries.set(msg, {msg: {...msg, content}, node: null, ready: false});
    }
    return [rewordedEntries.get(msg)];
  });
}

// The store's entries that For you shows, in order. A worker session shows the user's messages, its refused
// sends' rows and its model fallback notices that name no models.
function items(entries) {
  lastEntryCount = entries.length;
  if (emptyRow && emptyRowNamesComposer !== (lastEntryCount === 0)) renderEmptyRow();
  // A message a later turn received is drawn at its receipt, as the page load draws it (shared.js placeMessageEntries).
  const ordered = placeMessageEntries(entries);
  if (isWorker()) {
    return ordered.filter((entry) => entry.msg.role === 'user' || entry.msg.role === 'model_fallback_notice'
      || isRefusedSendRow(entry.msg));
  }
  return settleRefusals(ordered.filter((entry) => showsInForYou(entry.msg)), ordered);
}

// The round-end message of every agent reply in a completed round, keyed by the
// reply's entry: each of those replies carries the round's button group in its
// bubble. The entries are the head rows followed by the store's rows, in order.
// A round still running has no end event, so its replies carry no group. A
// run-end round is nobody's to rate, so its replies carry none either.
function roundButtonRows(entries) {
  const rows = new Map();
  if (isWorker()) return rows;

  let replies = [];
  entries.forEach((entry) => {
    const msg = entry.msg;
    if (isAgentReply(msg)) replies.push(entry);
    if (msg.role !== SEPARATOR_ROLE) return;
    if (msg.kind !== 'run_end' && msg.id && msg.event_index != null) {
      replies.forEach((reply) => rows.set(reply, msg));
    }
    replies = [];
  });
  return rows;
}

// The row an empty For you shows, built once per session. A session with no message at all has nothing
// for the Everything view to show, so the row names the composer instead of opening a blank pane. A
// session whose messages For you hides keeps one button that switches to Everything, where those
// messages are. The line names that view, because it is the pane's only pointer to the record. The button
// is the row's one action: styles.css draws it as a filled control in the active-tab blue, so it reads as
// the next step without a hover, on a touch screen too.
function buildEmptyLine() {
  emptyRow = document.createElement('div');
  emptyRow.className = 'for-you-empty block w-full';
  emptyRowLine = null;
  emptyRowNamesComposer = null;
  renderEmptyRow();
  return emptyRow;
}

// The row's line for the session's current entry count.
function renderEmptyRow() {
  if (emptyRowLine) emptyRow.removeChild(emptyRowLine);
  emptyRowNamesComposer = lastEntryCount === 0;
  if (emptyRowNamesComposer) {
    const line = document.createElement('p');
    line.className = 'block w-full py-2 text-sm text-slate-400 text-center';
    line.textContent = 'No messages yet · send one below';
    emptyRowLine = emptyRow.appendChild(line);
    return;
  }
  const btn = document.createElement('button');
  btn.type = 'button';
  btn.className = 'for-you-empty-action block w-full';
  btn.innerHTML = 'Nothing for you yet &middot; <span class="underline">open Everything</span>';
  btn.onclick = () => setChatView(EVERYTHING);
  emptyRowLine = emptyRow.appendChild(btn);
}

// A manager session, bound to a chat thread or not. The Status view and the
// For you default read this one test.
function isManagerSession(session) {
  return session.profile === 'manager';
}

// A manager or worker session opens in For you. Any other session opens in Everything.
function defaultView(session) {
  return isManagerSession(session) || session.profile === 'worker' ? FOR_YOU : EVERYTHING;
}

// What a session shows: the message view the engine mounts, and whether the
// Status view is selected on top of it. A session with no manual choice reads
// its default.
function shownFor(session) {
  return manualViews.get(session.id) || {view: defaultView(session), status: false};
}

// The message view the engine mounts for a session.
function viewFor(session) {
  return shownFor(session).view;
}

// The toggle's buttons carry aria-pressed, and their styles follow it. The
// Status option shows for a manager session only: a worker session toggles
// between For you and Everything.
function renderToggle(view, statusShown) {
  const statusAllowed = currentSession != null && isManagerSession(currentSession);
  document.querySelectorAll('[data-chat-view-option]').forEach((btn) => {
    const isStatus = btn.dataset.chatViewOption === STATUS;
    btn.classList.toggle('hidden', isStatus && !statusAllowed);
    const selected = isStatus ? statusShown
      : !statusShown && btn.dataset.chatViewOption === view;
    btn.setAttribute('aria-pressed', String(selected));
  });
  globalThis.syncAskAside?.();
}

// The one function that applies a session's two view values: the message view
// the engine mounts, and whether the Status view is selected. It sets the
// visibility of the list, the scroll-to-bottom button and the status panel
// together. setChatView and the session-switch path (session-view.js) both go
// through it, so the engine only ever receives a For you or Everything view.
// Selecting the Status view calls no engine.setView, so the list keeps its
// nodes. Its zero height under display:none holds the engine's projection while
// the panel shows, and the return restores the reader's place through the
// engine's hidden-container path.
function applyChatView(sessionId, view, statusShown, engine) {
  const wasStatusShown = Boolean(manualViews.get(sessionId)?.status);
  manualViews.set(sessionId, {view, status: statusShown});
  const messages = document.getElementById('messages');
  const panel = document.getElementById('status-panel');
  const scrollButton = document.getElementById('scroll-to-bottom');
  // The panel and the scroll button are chrome a harness may mount without,
  // as status-panel.js's renderPanel reads them.
  if (panel) panel.classList.toggle('hidden', !statusShown);
  messages.classList.toggle('hidden', statusShown);
  if (statusShown) {
    // The button points at the hidden list. The return restores it from the
    // engine's pin state.
    if (scrollButton) scrollButton.classList.add('hidden');
  } else if (engine) {
    if (engine.view !== view) engine.setView(view);
    else if (wasStatusShown) {
      // The hidden-container return projects on the engine's ResizeObserver,
      // which delivers a frame or two after the unhide. Until it runs, a reader
      // who returns with arrived content already in the list sits at the stale
      // position over the grown list. This unhide is the size recovery, so it
      // runs the same resize projection here, synchronously. A pinned reader is
      // at the bottom in the return's first frame, and a history reader's
      // anchor restores before the first paint.
      engine.handleResize();
    }
    if (scrollButton) scrollButton.classList.toggle('hidden', engine.pinnedIntent);
  }
  renderToggle(view, statusShown);
}

// The session-switch path (session-view.js): the caller mounted the session's
// message view, and this applies the Status selection the session remembers on
// top of it. A re-open of a session left at the Status view shows the panel
// again, before a page reload.
function applySessionChatView(session, view, engine) {
  applyChatView(session.id, view, shownFor(session).status, engine);
}

// The toggle's switch. The choice holds for this session until the page reloads.
function setChatView(view) {
  const engine = Chat.activeTurnEngineFor(document.getElementById('messages'));
  if (!engine) throw new Error('No turn engine is mounted for the chat view');
  // Status rides on the message view the engine already mounts, so a selection
  // of it never remounts the list. The panel's code travels after the document
  // and the selection is its first need.
  if (view === STATUS) Chat.loadStatusPanel?.();
  applyChatView(SESSION_ID, view === STATUS ? engine.view : view, view === STATUS, engine);
}

// The turn engine projects these rules, so they register with it. The page reads the same object as
// Chat.ForYou.
const ForYou = {
  FOR_YOU,
  EVERYTHING,
  setSession,
  items,
  SHOWN_KINDS,
  roundButtonRows,
  isWorker,
  registerSummaryCardRenderer,
  replaceSummaryCardRenderer,
  summaryCard,
  buildEmptyLine,
  isManagerSession,
  defaultView,
  viewFor,
  applySessionChatView,
};
Chat.registerForYouRules(ForYou);
Chat.wire({setChatView}, {ForYou});

})();
