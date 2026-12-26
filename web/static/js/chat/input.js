
(function() {
  const Chat = globalThis.Chat;

  // The composer's input mode: a package that fills the composer by other means
  // names its mode through setInputMode (null clears it). The next send carries
  // it as input_mode, and a send or an emptied composer clears it.
  let composerInputMode = null;

  function setInputMode(mode) {
    composerInputMode = mode;
  }

  const _msgInput = document.getElementById('msg-input');
  if (_msgInput) {
    _msgInput.addEventListener('input', () => {
      if (!_msgInput.value) composerInputMode = null;
    });
  }

// ---------------------------------------------------------------------------
// Send message
// ---------------------------------------------------------------------------
function postChatMessage(sessionId, content, extra, requestId) {
  return fetch(`/api/chat/${sessionId}/message`, {
    method: 'POST',
    headers: JSON_HEADERS,
    body: JSON.stringify(Object.assign({content}, extra || {}, {request_id: requestId || crypto.randomUUID()})),
  });
}

// The send-timing telemetry's page events: the click (with the session the send
// binds), each POST attempt's start, every retry, the POST's outcome and (in
// websocket-handlers.js) the socket echo of the same request id. The diag
// package assembles them into one client-event POST per send.
function reportSendStep(step, requestId, detail) {
  document.dispatchEvent(
      new CustomEvent('charliebot:client-send-' + step, {detail: Object.assign({request_id: requestId}, detail)}));
}

async function postChatMessageWithRetry(sessionId, content, extra, requestId) {
  let retryDelay = PAGE_REQUEST_RETRY_BASE_MS;
  while (true) {
    reportSendStep('post', requestId);
    let response;
    try {
      response = await postChatMessage(sessionId, content, extra, requestId);
    } catch (_error) {
      reportSendStep('retry', requestId);
      await waitForSendRetry(retryDelay);
      retryDelay = Math.min(retryDelay * 2, PAGE_REQUEST_RETRY_MAX_MS);
      continue;
    }
    if (response.status >= 500) {
      reportSendStep('retry', requestId);
      await waitForSendRetry(retryDelay);
      retryDelay = Math.min(retryDelay * 2, PAGE_REQUEST_RETRY_MAX_MS);
      continue;
    }
    if (response.status >= 400 && response.status < 500) {
      reportSendStep('response', requestId, {ok: false});
      const error = new Error(String(response.status));
      error.status = response.status;
      error.detail = await refusedSendReason(response);
      throw error;
    }
    if (!response.ok) {
      reportSendStep('response', requestId, {ok: false});
      throw new Error(String(response.status));
    }
    reportSendStep('response', requestId, {ok: true});
    return response.json();
  }
}

function waitForSendRetry(delay) {
  return new Promise((resolve) => setTimeout(resolve, delay));
}

// The sentence a refused send's JSON body names in `detail`, or null when the body names none. utils.js's
// refusalDetail(res, failedLabel) answers a different question (a label-led status line for every refusal), so
// the send path keeps its own helper under a name that no page script declares.
async function refusedSendReason(response) {
  try {
    const body = await response.json();
    return typeof body.detail === 'string' ? body.detail : null;
  } catch (error) {
    console.error('Refused send ' + response.status + ' has no JSON body: ' + error);
    return null;
  }
}

// ---------------------------------------------------------------------------
// The composer's use of the pending-send store (the store itself is chat/pending-send.js)
// ---------------------------------------------------------------------------
// The bubbles of this page instance's sends still in flight, by request id, with the session each was sent in. A
// page instance never puts its own sends back into the composer: while the POST is unresolved the text is still
// leaving, and one refused 4xx shows its bubble. A session render replaces the transcript, so each render draws
// these bubbles again unless the loaded history holds the message (reconcilePendingSends).
const inFlightSendBubbles = new Map();

// Draws a send's bubble, pending, in the session it was sent in, and registers it as in flight.
function showInFlightSend(sessionId, message) {
  inFlightSendBubbles.set(message.request_id, {sessionId, message});
  pendingUserRequestIds.add(message.request_id);
  appendMessageObject(message, sessionId, true);
}

// A session render's reconciliation: draws this page's in-flight sends again, drops the records the history proves,
// and recovers the rest. A stored copy's history is behind the server, so its recovery waits for page-current.
async function reconcilePendingSends(sessionId, messages, stored) {
  const historyIds = new Set(messages.filter((msg) => msg.request_id).map((msg) => msg.request_id));
  for (const [requestId, bubble] of inFlightSendBubbles) {
    if (bubble.sessionId === sessionId && !historyIds.has(requestId)) showInFlightSend(sessionId, bubble.message);
  }
  const entries = readPendingSends(sessionId);
  const kept = entries.filter((entry) => !historyIds.has(entry.request_id));
  if (kept.length !== entries.length) writePendingSends(sessionId, kept);
  if (!stored) await recoverPendingSends(sessionId);
}

// A storage event can arrive before the sender's lock is visible. Check again after storage and lock
// updates have had time to arrive. A sender that closed before either check leaves an unlocked record.
const SENDER_LOCK_VISIBLE_MS = 500;

window.addEventListener('storage', async (event) => {
  if (!SESSION_ID || event.key !== pendingSendKey(SESSION_ID) || !event.newValue) return;
  const sessionId = SESSION_ID;
  const available = await recoverableSendIds(
      sessionId, readPendingSends(sessionId), (ids) => returnPendingSends(sessionId, ids));
  if (!available.size) return;
  setTimeout(() => recoverPendingSends(sessionId, available), SENDER_LOCK_VISIBLE_MS);
});

// Returns to the composer, in click order, the records that neither this page nor another open tab is delivering.
async function recoverPendingSends(sessionId, ids) {
  const candidates = readPendingSends(sessionId).filter(({request_id}) =>
    (!ids || ids.has(request_id)) && !inFlightSendBubbles.has(request_id));
  if (!candidates.length) return;

  const recover = await recoverableSendIds(sessionId, candidates, (ids) => returnPendingSends(sessionId, ids));
  await returnPendingSends(sessionId, recover);
}

// The check reads this many of the session's newest events. A record in doubt was sent moments ago.
const TAKEN_SEND_CHECK_EVENTS = 40;
// The longest that the check keeps an unsent text out of the composer.
const TAKEN_SEND_CHECK_LIMIT_MS = 5000;

// Removes the records of the messages that the server holds. The browser can release a sender's lock before this page
// sees the sender's last store writes, and the page's history can lack the message too, so only the server can tell a
// taken message from a lost one. Without an answer every record stays: a text shown twice is better than a lost one.
async function dropTakenSends(sessionId) {
  try {
    const response = await fetch(
        `/api/sessions/${sessionId}/events?before=${Number.MAX_SAFE_INTEGER}&limit=${TAKEN_SEND_CHECK_EVENTS}`,
        {signal: AbortSignal.timeout(TAKEN_SEND_CHECK_LIMIT_MS)});
    if (!response.ok) throw new Error('HTTP ' + response.status);
    const {messages} = await response.json();
    for (const {request_id} of messages) {
      if (request_id) removePendingSend(sessionId, request_id);
    }
  } catch (error) {
    console.error('Taken-send check of session ' + sessionId + ' failed, no record is dropped: ' + error);
  }
}

async function returnPendingSends(sessionId, recover) {
  if (!recover.size) return;
  await dropTakenSends(sessionId);
  if (composerTargetSession().id !== sessionId) return;
  // A receipt or another render can consume a record while this page waits for a lock or for the server.
  const current = readPendingSends(sessionId);
  const returned = current.filter((entry) => recover.has(entry.request_id));
  if (!returned.length) return;
  putIntoComposer(returned.map((entry) => entry.content).join('\n'));
  writePendingSends(sessionId, current.filter((entry) => !recover.has(entry.request_id)));
}

// Puts text into the composer ahead of its draft; the combined text becomes the draft.
function putIntoComposer(text) {
  const input = document.getElementById('msg-input');
  const draft = input.value || (DRAFT_KEY ? localStorage.getItem(DRAFT_KEY) : null) || '';
  input.value = text + (draft ? '\n' + draft : '');
  autoResize(input);
  saveDraftNow();
}

// The notice above the composer shows while the rendered session's store holds text it could not read. Its button
// (onclick in index.html) puts that text into the composer and takes it out of the store. The notice element is read
// only when the notice changes, so a session with a readable store touches nothing here.
let noticeSessionId = null;

function renderPendingSendNotice(sessionId) {
  const unreadable = unreadablePendingSendText(sessionId) !== '';
  if (!unreadable && noticeSessionId === null) return;
  noticeSessionId = unreadable ? sessionId : null;
  document.getElementById('pending-send-notice').classList.toggle('hidden', !unreadable);
}

function putUnreadablePendingSendsBack() {
  const text = takeUnreadablePendingSends(noticeSessionId);
  if (text) putIntoComposer(text);
  renderPendingSendNotice(noticeSessionId);
}

// The socket echo of a send's request id (websocket-handlers.js) is the first proof of receipt. It ends
// the bubble's Sending… before the POST response does and clears the store entry.
document.addEventListener('charliebot:client-send-echo', (event) => {
  setMessageDeliveryStatus({request_id: event.detail.request_id}, 'Sent');
  removePendingSend(SESSION_ID, event.detail.request_id);
  inFlightSendBubbles.delete(event.detail.request_id);
});

// A session render is where the loaded history exists beside the composer: the reconciliation runs here
// (sidebar/session-open.js announces it).
document.addEventListener('charliebot:session-rendered', (event) => {
  reconcilePendingSends(event.detail.sessionId, event.detail.messages || [], event.detail.stored);
  renderPendingSendNotice(event.detail.sessionId);
});

// An open's catch-up has ended (sidebar/last-state.js): the replay has delivered what a stored copy lacked, and each
// replayed receipt has consumed its record (websocket-handlers.js).
document.addEventListener('charliebot:page-current', (event) => recoverPendingSends(event.detail.sessionId));

// A transcript reset repaints the open session without a session render (sidebar/session-view.js announces it): the
// sends still in flight are drawn again, as a render draws them.
document.addEventListener('charliebot:transcript-repainted', (event) => {
  reconcilePendingSends(event.detail.sessionId, event.detail.messages, false);
});

// A row a refused send adds to the list: a system line that For you shows in every session, as it shows the
// refused bubble (for-you.js isRefusedSendRow).
function refusedSendLine(content) {
  return {role: 'system', content, input_mode: null, timestamp: null, uploaded_files: null, refused_send: true};
}

// Resolves true when the server accepted the message and false when it refused it with a 4xx.
// The session is the one the message was typed in: a retry after a view switch still lands there.
async function submitUserMessage(sessionId, content, extra, requestId, optimisticMessage) {
  try {
    const response = await postChatMessageWithRetry(sessionId, content, extra, requestId);
    setMessageDeliveryStatus(optimisticMessage, 'Sent');
    removePendingSend(sessionId, requestId);
    inFlightSendBubbles.delete(requestId);
    if (response.dispatch_error) appendMessage('system', response.dispatch_error);
    return true;
  } catch (error) {
    if (!(error.status >= 400 && error.status < 500)) throw error;
    // A refused send keeps its store entry: the server never took the text, so the reload puts it back.
    pendingUserRequestIds.delete(requestId);
    inFlightSendBubbles.delete(requestId);
    // The flag goes on before the status and the lines land: the list's projection reads it when the lines append.
    optimisticMessage.refused_send = true;
    setMessageDeliveryStatus(optimisticMessage, 'Failed');
    appendMessageObject(refusedSendLine('Failed to send message'), sessionId, false);
    if (error.detail) appendMessageObject(refusedSendLine(error.detail), sessionId, false);
    return false;
  }
}

async function sendMessage() {
  if (blockIfUploadsInFlight()) return;
  const input = document.getElementById('msg-input');
  const content = input.value.trim();
  const uploadedFilesForPayload = getUploadedFilesForPayload();
  if ((!content && !uploadedFilesForPayload.length)) return;
  const target = composerTargetSession();
  if (!target.id) return;
  const payloadFiles = toPayloadFiles(uploadedFilesForPayload);
  clearSentUploadedFiles(uploadedFilesForPayload.map((file) => file.id));

  const inputMode = composerInputMode;
  const requestId = crypto.randomUUID();
  // The record lands before the composer clears: until a proof of receipt, it is the only copy the
  // browser keeps of this text (chat/pending-send.js).
  const release = content ? holdSendLock(requestId) : undefined;
  if (content) recordPendingSend(target.id, requestId, content);
  reportSendStep('click', requestId, {bound_session: target.id});

  // The send belongs to the session the page displays at press: the composer
  // and its draft are taken now, so later typing is the next message.
  input.value = '';
  input.style.height = 'auto';
  if (DRAFT_KEY) localStorage.removeItem(DRAFT_KEY);
  composerInputMode = null;

  // Optimistic UI: the user message shows at press, pending, and the sidebar row moves only when the refetched list
  // repaints.
  const optimisticMessage = outgoingMessage('user', content, inputMode, new Date().toISOString(), payloadFiles, requestId);
  const finish = async () => {
    // Start thinking indicator. keepSendEnabled leaves the button to the
    // in-flight lock, so a master run never locks typing.
    startThinking({keepSendEnabled: true});

    const accepted = await submitUserMessage(
        target.id, content, {uploaded_files: payloadFiles, input_mode: inputMode}, requestId, optimisticMessage);
    // Only a send that started the thinking round above ends it on refusal. /compact never starts one.
    if (!accepted) stopThinking();
  };
  return bindOutgoingMessage(target.id, optimisticMessage, () => finish().finally(release));
}

// A send or /compact binds to the session the page displays at press. Its bubble shows at once, pending, and the post
// waits for that session's load when the page is still loading it (a click that moves on posts it to the session it
// bound).
function bindOutgoingMessage(sessionId, message, post) {
  showInFlightSend(sessionId, message);
  return bindComposerAction(sessionId, 'message', post);
}

// ---------------------------------------------------------------------------
// Manual compaction (backends whose compact facts enable it, gated by #compact-btn's disabled attribute)
// ---------------------------------------------------------------------------
async function compactContext() {
  if (blockIfUploadsInFlight()) return;
  const usageTextEl = document.getElementById('usage-text');
  const contextReading = usageTextEl ? usageTextEl.textContent : 'unknown';
  const confirmed = confirm(
    'Current context: ' + contextReading + '. Compacting costs one model call, priced by the ' +
    'size of the current context. Compact now?'
  );
  if (!confirmed) return;

  const target = composerTargetSession();
  if (!target.id) return;
  const requestId = crypto.randomUUID();
  reportSendStep('click', requestId, {bound_session: target.id});
  const optimisticMessage = outgoingMessage('user', '/compact', null, new Date().toISOString(), null, requestId);
  const finish = async () => {
    await submitUserMessage(target.id, '/compact', {}, requestId, optimisticMessage);
  };
  return bindOutgoingMessage(target.id, optimisticMessage, finish);
}

const GLOBALS = {
  sendMessage,
  compactContext,
  putUnreadablePendingSendsBack,
};
const CHAT_ONLY = {
  postChatMessage,
  setInputMode,
};
Chat.wire(GLOBALS, CHAT_ONLY);

})();
