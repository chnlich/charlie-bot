// ---------------------------------------------------------------------------
// The pending-send store: the texts this browser has not proved the server holds
// ---------------------------------------------------------------------------
// This file owns the store's key and entry format. Its readers and writers are the chat page's composer
// (chat/input.js), Talk (talk-send.js) and the comment posts of diff pages, artifact pages and the Status panel
// (comment_post.js). A sender takes the send lock of its request id, records the text and the id under
// charliebot-pending-send-<session>, and only then posts. The entry leaves the list on the first proof the
// server holds the message: the POST response, the socket echo of its request id, or a loaded history that
// carries the id. The chat page also reads the server's newest events for the id before it returns a text to its
// composer (chat/input.js dropTakenSends). A comment post or a Talk send also removes it when the server refuses the message, since its
// page shows the refusal. Until then the record is the only copy the browser keeps: the composer, the bubble
// and the comment tray live in the page, so a reload, a closed tab or a crash loses the text they hold. The
// chat page returns the record to its composer once the sending page is gone.
//
// A stored value that cannot be read (not a JSON list, or an item that is not {request_id, content}) is
// never overwritten. Reads leave it in place. A write first appends its unreadable text to the session's
// charliebot-pending-send-unreadable-<session> key, then stores the well-formed entries. The chat page
// shows a notice while that text is kept, and its action puts the text into the message box.
const PENDING_SEND_KEY_PREFIX = 'charliebot-pending-send-';
const PENDING_SEND_UNREADABLE_KEY_PREFIX = 'charliebot-pending-send-unreadable-';

function pendingSendKey(sessionId) {
  return PENDING_SEND_KEY_PREFIX + sessionId;
}

function pendingSendUnreadableKey(sessionId) {
  return PENDING_SEND_UNREADABLE_KEY_PREFIX + sessionId;
}

function isPendingSendEntry(entry) {
  return Boolean(entry) && typeof entry.request_id === 'string' && typeof entry.content === 'string';
}

// The stored value split into its well-formed entries and the text of what could not be read: the whole value
// when it is not a JSON list, else the JSON of each item that is not an entry, one per line. Nothing is written.
function splitPendingSends(sessionId) {
  const key = pendingSendKey(sessionId);
  const raw = localStorage.getItem(key);
  if (raw === null) return {entries: [], unreadable: ''};
  let list;
  try {
    list = JSON.parse(raw);
  } catch (error) {
    console.error('Pending-send store ' + key + ' is malformed, its text is not read: ' + error);
    return {entries: [], unreadable: raw};
  }
  if (!Array.isArray(list)) {
    console.error('Pending-send store ' + key + ' is malformed, expected a list of {request_id, content}');
    return {entries: [], unreadable: raw};
  }
  const badItems = list.filter((item) => !isPendingSendEntry(item));
  if (badItems.length) {
    console.error('Pending-send store ' + key + ' has ' + badItems.length + ' malformed entries, not read');
  }
  return {
    entries: list.filter(isPendingSendEntry),
    unreadable: badItems.map((item) => JSON.stringify(item)).join('\n'),
  };
}

function readPendingSends(sessionId) {
  return splitPendingSends(sessionId).entries;
}

// Stores the entries: the list, or no key when there are none. A write that may overwrite unreadable text goes
// through writePendingSends.
function storePendingSends(sessionId, entries) {
  const key = pendingSendKey(sessionId);
  if (entries.length) localStorage.setItem(key, JSON.stringify(entries));
  else localStorage.removeItem(key);
}

function writePendingSends(sessionId, entries) {
  const {unreadable} = splitPendingSends(sessionId);
  if (unreadable) {
    const unreadableKey = pendingSendUnreadableKey(sessionId);
    const setAside = localStorage.getItem(unreadableKey);
    localStorage.setItem(unreadableKey, setAside ? setAside + '\n' + unreadable : unreadable);
  }
  storePendingSends(sessionId, entries);
}

// The text the store holds that could not be read: what earlier writes set aside, then what the stored value
// holds now. '' when there is none.
function unreadablePendingSendText(sessionId) {
  const setAside = localStorage.getItem(pendingSendUnreadableKey(sessionId)) || '';
  const {unreadable} = splitPendingSends(sessionId);
  return [setAside, unreadable].filter(Boolean).join('\n');
}

// Takes the unreadable text out of the store for the user to put back: the text is returned, the set-aside key is
// removed, and the store keeps its well-formed entries.
function takeUnreadablePendingSends(sessionId) {
  const text = unreadablePendingSendText(sessionId);
  if (!text) return '';
  storePendingSends(sessionId, splitPendingSends(sessionId).entries);
  localStorage.removeItem(pendingSendUnreadableKey(sessionId));
  return text;
}

// Queue the lock before publishing the record. A sleeping tab keeps it. Destroying the document
// releases it even when the POST never settles or the session switch still holds the action.
function sendLockName(requestId) {
  return 'charliebot-send-' + requestId;
}

const SENDER_TAB_PREFIX = 'charliebot-sender-tab-';
let senderTabLock;

function holdSendLock(requestId) {
  if (!globalThis.navigator?.locks) return;
  // A successful POST releases its send lock before another tab necessarily sees the storage update.
  // Only the browser releases this lock, when the sender document goes away.
  if (!senderTabLock) {
    senderTabLock = SENDER_TAB_PREFIX + crypto.randomUUID();
    navigator.locks.request(senderTabLock, () => new Promise(() => {})).catch(console.error);
  }
  let release;
  const done = new Promise((resolve) => { release = resolve; });
  navigator.locks.request(sendLockName(requestId), () => done).catch(console.error);
  return release;
}

const waitingForSender = new Map();

// An unanswered ownership check leaves the text in the store for a later render.
async function recoverableSendIds(sessionId, entries, onRelease) {
  if (!globalThis.navigator?.locks) return new Set();
  let locks;
  try {
    locks = await navigator.locks.query();
  } catch (error) {
    console.error(error);
    return new Set();
  }
  const active = new Map([...locks.pending, ...locks.held].map((lock) => [lock.name, lock.clientId]));
  const tabs = new Map(locks.held.filter((lock) => lock.name.startsWith(SENDER_TAB_PREFIX))
    .map((lock) => [lock.clientId, lock.name]));
  const available = new Set();
  for (const {request_id: id} of entries) {
    const name = sendLockName(id);
    if (!active.has(name)) {
      available.add(id);
      continue;
    }
    // Wait once per sender and session so its records return together in click order.
    const owner = tabs.get(active.get(name)) || name;
    const key = owner + ':' + sessionId;
    if (!waitingForSender.has(key)) {
      const ids = new Set();
      waitingForSender.set(key, ids);
      navigator.locks.request(owner, () => onRelease(ids)).catch(console.error)
        .finally(() => waitingForSender.delete(key));
    }
    waitingForSender.get(key).add(id);
  }
  return available;
}

function recordPendingSend(sessionId, requestId, content) {
  const entries = readPendingSends(sessionId);
  entries.push({request_id: requestId, content});
  writePendingSends(sessionId, entries);
}

function removePendingSend(sessionId, requestId) {
  const entries = readPendingSends(sessionId);
  const remaining = entries.filter((entry) => entry.request_id !== requestId);
  if (remaining.length !== entries.length) writePendingSends(sessionId, remaining);
}
