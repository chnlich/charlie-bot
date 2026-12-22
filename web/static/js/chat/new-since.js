(function() {
  const Chat = globalThis.Chat;
  const isErrorRow = Chat.isErrorRow;

// ---------------------------------------------------------------------------
// "New since your last visit" — the open's reading marker.
//
// Each session metadata carries `last_seen_seq`: the event index of the newest
// message the page had rendered when it last reported the session read (the
// same POST that clears the unread dot, sidebar/status.js markSessionRead). The
// bootstrap's `session` object delivers the value stored before this open, so
// the marker draws against the previous visit even after this open's own read
// lands. A session with no stored position draws neither marker, and the open's
// read records the position for next time.
//
// The bootstrap also carries two numbers the marker reads:
//   - `new_since_seen_count`: the server's exact count of the rows after the
//     stored position, over the whole history (archived lines included). The
//     count is what decides the marker, never the rows the window happens to
//     hold.
//   - `event_count`: the index the next event takes. Rows at or past it arrived
//     after this open; the marker ignores them, so it stays as the open drew it.
// count 0 draws the nothing-new mark at once. count N draws a divider above the
// first new row, labelled with N. While the loaded rows hold fewer of the
// open's N than the count names, older pages load (the engine's seek) and the
// divider waits at the top of the loaded rows; once they hold them it moves
// above the first new row.
//
// "New" is the set the unread dot counts: the For-you rows that light it —
// web replies, reply notices and error rows. The reader's own messages, thread
// replies, subagent reports and tool rows never count.
//
// Chat.NewSince.noteOpen records the open's position, count and history state
// before the engine mounts; the engine reads stateFor(sessionId) at mount. The
// spec function is pure — the replay tool (dev/new-since-visit-replay) runs it
// over recorded opens without a DOM.
// ---------------------------------------------------------------------------

// The message roles the unread dot counts, from FOR_YOU_RULE's shown roles
// narrowed to the ones a reply path marks unread for.
const NEW_ROLES = new Set(['web_reply', 'web_reply_notice']);

const DIVIDER_LABEL = (count) => count + ' new since your last visit';
const NOTHING_NEW_TEXT = 'Nothing new since your last visit';

// Whether a message is one the unread dot counts: a web reply, a reply notice
// or an error row. thread_reply rows show in For you but never light the dot,
// and the reader's own messages are never new.
function isNewRow(msg) {
  return NEW_ROLES.has(msg.role) || isErrorRow(msg);
}

// The message of a list item: a message entry ({msg}) or a plain message.
function messageOf(item) {
  return item && item.msg ? item.msg : item;
}

// Whether a message is one the open counted: a new row past the stored position and before the index the open left
// next (openEnd null: no bound). Rows at or past openEnd arrived during the visit and never move the marker.
function isOpenNewRow(msg, lastSeen, openEnd) {
  if (msg.event_index == null || !isNewRow(msg)) return false;
  return msg.event_index > lastSeen && (openEnd == null || msg.event_index < openEnd);
}

// The loaded rows the open counted, in display order.
function openNewRows(items, lastSeen, openEnd) {
  const rows = [];
  for (const item of items) {
    const msg = messageOf(item);
    if (msg && isOpenNewRow(msg, lastSeen, openEnd)) rows.push(item);
  }
  return rows;
}

// The marker spec for one view's loaded items, in display order. `items` holds
// message entries ({msg}) or plain message objects; the anchor returned is the
// caller's own item, so the engine can match it by identity. `state` is
// {lastSeenSeq, seenCount, hasMoreOlder, openEnd}: the stored position, the
// server's count of new rows after it at the open, whether older pages remain
// unloaded, and the index the open left next (null when no open recorded one).
//
// Returns {kind: 'none'} without a stored position, {kind: 'icon'} when nothing
// is new, {kind: 'seek', count} while older pages still hold counted rows, and
// {kind: 'divider', anchor, count} once the loaded rows reach the first new one.
// A count the loaded rows contradict throws: the server and the page's rule
// disagree, which the replay tool reports before a change lands.
function spec(items, state) {
  const lastSeen = state ? state.lastSeenSeq : null;
  if (lastSeen == null) return {kind: 'none'};
  if (state.seenCount == null) {
    throw new Error('new-since: a stored position arrived without new_since_seen_count');
  }
  // The count is the server's count at the open. Rows past the open's index arrived during the visit and do not
  // move the marker: the divider keeps the open's count and anchor, and a 0 count keeps the nothing-new sign.
  const count = state.seenCount;
  const atOpen = openNewRows(items, lastSeen, state.openEnd);
  if (atOpen.length > count) {
    throw new Error(`new-since: ${atOpen.length} loaded new rows exceed the server's count ${count}`);
  }
  if (count === 0) return {kind: 'icon'};
  if (atOpen.length < count && state.hasMoreOlder) return {kind: 'seek', count};
  if (!atOpen.length) {
    throw new Error(`new-since: the server counts ${count} new rows, and none is loaded`);
  }
  return {kind: 'divider', anchor: atOpen[0], count};
}

// The page's call into spec. spec stays pure for the replay tool, which reads
// its throws; inside a projection a throw would stop the session page's
// render, so the engine asks through this form instead. A failure — the
// loaded rows contradicting the server's count — draws no marker and reports
// the mismatch once per session and message; the render goes on without it.
const reportedSpecErrors = new Set();

function specOrReport(items, state, sessionId) {
  try {
    return spec(items, state);
  } catch (error) {
    const key = sessionId + '\n' + error.message;
    if (!reportedSpecErrors.has(key)) {
      reportedSpecErrors.add(key);
      console.error('new-since marker failed for session ' + sessionId + ': ' + error.message);
    }
    return null;
  }
}

// The open's recorded state per session id: {lastSeenSeq, seenCount, hasMoreOlder, openEnd}.
// noteOpen overwrites it on every open render, so a switch or a re-render of
// the same open keeps one value; entries outlive the open only as long as the
// page does.
const openStates = new Map();

function noteOpen(sessionId, lastSeenSeq, seenCount, hasMoreOlder, openEnd) {
  openStates.set(sessionId, {
    lastSeenSeq: lastSeenSeq == null ? null : lastSeenSeq,
    seenCount: seenCount == null ? null : seenCount,
    hasMoreOlder: hasMoreOlder === true,
    openEnd: openEnd == null ? null : openEnd,
  });
}

// The open's recorded state, or null when no open recorded one — the engine's
// mount then falls back to its options, the harness's way to set the inputs.
function stateFor(sessionId) {
  return openStates.get(sessionId) || null;
}

// An older page landed or the history ended: the engine calls this before its
// prepend projection, and the registry copy keeps a remount's state honest.
function noteHasMore(sessionId, hasMoreOlder) {
  const state = openStates.get(sessionId);
  if (state) state.hasMoreOlder = hasMoreOlder === true;
}

// The event index of the newest message the engine holds — the value the read
// POST reports as seen_seq. Only the displayed session's engine counts: a read
// for another session (a stale owed read) reports nothing rather than a wrong
// position.
function maxSeenSeq(sessionId) {
  const container = typeof document === 'undefined' ? null : document.getElementById('messages');
  const engine = container && Chat.activeTurnEngineFor ? Chat.activeTurnEngineFor(container) : null;
  if (!engine || engine.sessionId !== sessionId || typeof engine.maxEventIndex !== 'function') return null;
  return engine.maxEventIndex();
}

// The divider row: hairline, label, hairline — the separator row's shape in the
// active-tab blue, so it reads as a marker and not as a round boundary. It
// carries the separator-line hooks, so a phone stacks the label the way a
// labelled round separator does (styles.css). The label is text, so the count
// is readable by screen readers and findable in a text search.
function buildDividerNode(ns) {
  const row = document.createElement('div');
  row.className = 'new-since-divider separator-line flex items-center gap-3 py-2 px-4';
  row.dataset.newSince = 'divider';
  const label = document.createElement('span');
  label.className = 'new-since-label separator-label text-xs text-blue-300 whitespace-nowrap';
  label.textContent = DIVIDER_LABEL(ns.count);
  row.appendChild(hairline());
  row.appendChild(label);
  row.appendChild(hairline());
  return row;
}

function hairline() {
  const line = document.createElement('div');
  line.className = 'new-since-hairline separator-hairline flex-1 border-t border-blue-400/40';
  return line;
}

// The nothing-new sign: a quiet check at the list's end, its meaning on hover
// and for screen readers. No text — the spec's "a small icon without text".
function buildMarkNode() {
  const row = document.createElement('div');
  row.className = 'new-since-mark flex justify-center py-1.5 px-4';
  row.dataset.newSince = 'mark';
  row.title = NOTHING_NEW_TEXT;
  row.setAttribute('role', 'img');
  row.setAttribute('aria-label', NOTHING_NEW_TEXT);
  row.innerHTML = cbIcon('done', 14, 'text-slate-500');
  return row;
}

Chat.NewSince = {
  isNewRow,
  isOpenNewRow,
  spec,
  specOrReport,
  noteOpen,
  stateFor,
  noteHasMore,
  maxSeenSeq,
  buildDividerNode,
  buildMarkNode,
};
// The turn engine files load before this one, so they take the module through
// the registration slot (chat/turn-engine-api.js registerNewSince) instead of
// naming Chat.NewSince — the same hand-off Chat.registerForYouRules gives.
Chat.registerNewSince(Chat.NewSince);

})();
