// ---------------------------------------------------------------------------
// The pending-send store: the texts this browser has not proved the server holds
// ---------------------------------------------------------------------------
// This file owns the store's key and entry format. Its readers and writers are the chat page's composer
// (chat/input.js) and each comment post that is still unanswered when its page closes (comment_post.js).
// A send records its text and request id under charliebot-pending-send-<session> before the composer
// clears, and its entry leaves the list on the first proof the server holds the message. That proof is
// the POST response, the socket echo of its request id, or a loaded history that carries the id. Until
// then the record is the only copy the browser keeps. The composer and the bubble live in the tab, so a
// reload, a closed tab or a crash in between loses the text. A plan or diff page whose post is still
// unanswered writes its record at pagehide, and its POST is not reconciled by this page; the chat page
// returns the record to its composer when it renders the session.
const PENDING_SEND_KEY_PREFIX = 'charliebot-pending-send-';

function pendingSendKey(sessionId) {
  return PENDING_SEND_KEY_PREFIX + sessionId;
}

function readPendingSends(sessionId) {
  const key = pendingSendKey(sessionId);
  const raw = localStorage.getItem(key);
  if (raw === null) return [];
  let list;
  try {
    list = JSON.parse(raw);
  } catch (error) {
    console.error('Pending-send store ' + key + ' is malformed, treated as empty: ' + error);
    return [];
  }
  const wellFormed = Array.isArray(list) &&
    list.every((entry) => entry && typeof entry.request_id === 'string' && typeof entry.content === 'string');
  if (!wellFormed) {
    console.error('Pending-send store ' + key + ' is malformed, treated as empty: '
      + 'expected a list of {request_id, content}');
    return [];
  }
  return list;
}

function writePendingSends(sessionId, entries) {
  const key = pendingSendKey(sessionId);
  if (entries.length) localStorage.setItem(key, JSON.stringify(entries));
  else localStorage.removeItem(key);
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
