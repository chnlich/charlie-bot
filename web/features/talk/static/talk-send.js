// Sends one confirmed message to the chief, once. The request id is fixed before the first attempt, and the words stay
// on the phone (chat/pending-send.js) until the server takes them, so a retry or a reload sends the same message under
// the same id, and the server answers a repeated id with the first answer. A network error or a 5xx retries with
// backoff; a 4xx is refused and not retried.
const TALK_RETRY_BASE_MS = 1000;
const TALK_RETRY_MAX_MS = 30000;

function talkRetryDelay(attempt) {
  return Math.min(TALK_RETRY_BASE_MS * 2 ** (attempt - 1), TALK_RETRY_MAX_MS);
}

// The refusal text of a 4xx response. A body that is not JSON is an error of its own, raised with the status.
async function talkRefusalDetail(response) {
  let body;
  try {
    body = await response.json();
  } catch (error) {
    throw new Error(`HTTP ${response.status}, and the body is not JSON: ${error.message}`);
  }
  return body.detail || body.error || `HTTP ${response.status}`;
}

// `deps` carries fetchFn, sleep(ms) and onRetry(attempt, error). Resolves when the server has taken the message.
async function sendChiefMessage(deps, sessionId, requestId, content, stored) {
  const release = holdSendLock(requestId);
  try {
    if (!stored) recordPendingSend(sessionId, requestId, content);
    await postChiefMessage(deps, sessionId, requestId, content);
  } finally {
    release?.();
  }
}

async function postChiefMessage(deps, sessionId, requestId, content) {
  const path = `/api/chat/${encodeURIComponent(sessionId)}/message`;
  const init = {
    method: 'POST',
    headers: {'Content-Type': 'application/json'},
    body: JSON.stringify({content, request_id: requestId, input_mode: 'voice'}),
  };
  for (let attempt = 1; ; attempt++) {
    let response;
    try {
      response = await deps.fetchFn(path, init);
    } catch (error) {
      deps.onRetry(attempt, error);
      await deps.sleep(talkRetryDelay(attempt));
      continue;
    }
    if (response.status >= 500) {
      deps.onRetry(attempt, new Error(`HTTP ${response.status}`));
      await deps.sleep(talkRetryDelay(attempt));
      continue;
    }
    if (!response.ok) {
      removePendingSend(sessionId, requestId);
      throw new Error(await talkRefusalDetail(response));
    }
    removePendingSend(sessionId, requestId);
    return;
  }
}
