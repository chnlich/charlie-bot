// ---------------------------------------------------------------------------
// Shared comment-tray client helpers (the diff page and package pages). The request
// shape and the thrown messages are one contract: each caller catches errors
// and surfaces `err.message` in its own feedback.
// ---------------------------------------------------------------------------
function commentRequestBody(content, requestId) {
  return JSON.stringify({content, uploaded_files: [], request_id: requestId});
}

// A keepalive request outlives its page, so a post closed right after Send still reaches the server. The browser
// budgets 64 KiB of body across all keepalive requests in flight, and a larger body posts without keepalive.
const KEEPALIVE_BODY_BYTES = 65536;

// One POST. A keepalive request that the browser refuses (a full budget, or a body it will not hold) goes out at
// once without keepalive under the same request id; a throw from that plain request is a network error to the caller.
async function postCommentRequest(url, body, keepalive) {
  const init = {method: 'POST', headers: {'Content-Type': 'application/json'}, credentials: 'same-origin', body};
  if (keepalive) {
    try {
      return await fetch(url, {...init, keepalive: true});
    } catch (error) {
      console.warn('Comment post refused as keepalive, posting without it: ' + error);
    }
  }
  return fetch(url, {...init, keepalive: false});
}

// A network error or a 502, 503 or 504 is a lost connection or a server restart: the post retries with the same
// request_id, which the server dedupes. Every other failure throws at once, so the caller shows it and Send runs again.
// The text is in the pending-send store (chat/pending-send.js) from before the first POST until the server answers, so
// no work is left for the moment the page closes: the chat page returns the text once this page is gone.
async function postCommentMessage(sessionId, content) {
  const requestId = crypto.randomUUID();
  const body = commentRequestBody(content, requestId);
  const keepalive = new TextEncoder().encode(body).length <= KEEPALIVE_BODY_BYTES;
  const url = `/api/chat/${encodeURIComponent(sessionId)}/message`;
  const release = holdSendLock(requestId);
  try {
    recordPendingSend(sessionId, requestId, content);
    const response = await postUntilAnswered(url, body, keepalive);
    removePendingSend(sessionId, requestId);
    if (response.status === 401) throw new Error('log in to comment');
    if (!response.ok) throw new Error(`Comment post failed: HTTP ${response.status}`);
    return await response.json();
  } finally {
    release?.();
  }
}

// Posts until the server answers, backing off from 1 s to 30 s between tries, and returns that response.
async function postUntilAnswered(url, body, keepalive) {
  let retryDelay = 1000;
  while (true) {
    try {
      const response = await postCommentRequest(url, body, keepalive);
      if (response.status !== 502 && response.status !== 503 && response.status !== 504) return response;
    } catch (error) {
      console.warn('Comment post got no answer, retrying: ' + error);
    }
    await new Promise((resolve) => setTimeout(resolve, retryDelay));
    retryDelay = Math.min(retryDelay * 2, 30000);
  }
}

// One numbered click message: each reference keeps its own lines beneath the shared arrow markers. An entry's answer
// is one string or an array of them, and each answer gets its own arrow line.
function buildClickMessage(header, entries) {
  if (entries.length === 0) return header + '\n\n';
  const lines = [header, ''];
  for (let i = 0; i < entries.length; i++) {
    const referenceLines = entries[i].reference.split('\n');
    lines.push((i + 1) + '. ▸ ' + referenceLines[0]);
    for (let j = 1; j < referenceLines.length; j++) lines.push('   ' + referenceLines[j]);
    const answers = Array.isArray(entries[i].answer) ? entries[i].answer : [entries[i].answer];
    for (const answer of answers) {
      const answerLines = answer.split('\n');
      lines.push('   ↳ ' + answerLines[0]);
      for (let j = 1; j < answerLines.length; j++) lines.push('   ' + answerLines[j]);
    }
    if (i < entries.length - 1) lines.push('');
  }
  return lines.join('\n');
}

// One tray toast at a time: showing a new one removes the previous. Each tray
// passes its own CSS class prefix, mount (a page layer marks nodes through
// injectRoot; the diff page appends straight to body) and removal
// timeout.
function createCommentToast(prefix, mount, timeoutMs) {
  let toast = null;
  return (message, isError) => {
    if (toast) toast.remove();
    const node = document.createElement('div');
    node.className = `${prefix}-toast${isError ? ` ${prefix}-toast-error` : ''}`;
    node.textContent = message;
    mount(node);
    toast = node;
    window.setTimeout(() => {
      node.remove();
      if (toast === node) toast = null;
    }, timeoutMs);
  };
}

// Every inline comment editor shares one key contract: Escape cancels,
// Ctrl/Meta+Enter submits, and both keys consume the event.
function bindEditorKeys(textarea, onCancel, onSubmit) {
  textarea.addEventListener('keydown', (event) => {
    if (event.key === 'Escape') {
      event.preventDefault();
      onCancel();
    } else if ((event.ctrlKey || event.metaKey) && event.key === 'Enter') {
      event.preventDefault();
      onSubmit();
    }
  });
}

// Both trays' inline edit runs the same one-shot discipline: whichever of
// cancel/save fires first wins, an edit that is empty or whitespace counts as
// a cancel, and finish() runs after either end. commit receives the raw text —
// each tray applies its own trim rule (a suggestion edit keeps its whitespace).
function swapInInlineEditor(textarea, oldNode, commit, finish) {
  let done = false;
  const cancel = () => {
    if (done) return;
    done = true;
    finish();
  };
  const save = () => {
    if (done) return;
    if (!textarea.value.trim()) {
      cancel();
      return;
    }
    done = true;
    commit(textarea.value);
    finish();
  };
  bindEditorKeys(textarea, cancel, save);
  textarea.addEventListener('blur', save);
  oldNode.parentNode.replaceChild(textarea, oldNode);
  textarea.focus();
  textarea.select();
}
