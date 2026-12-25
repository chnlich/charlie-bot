// The talk's lines on their way to the trial session: `User: ` or `Voice: `, one line for each finished utterance. They
// go through the chat message route with `input_mode: talk`, 2 s after the person's last words or when 20 s of talk have
// gathered. The lines and the batch on its way are kept on the phone under one key until the server takes them, and a
// retry sends the same batch under the same request id, so a lost network or a reload neither loses nor doubles a line.

const TALK_TRIAL_SEND_QUIET_MS = 2000;
const TALK_TRIAL_SEND_AGE_MS = 20000;
const TALK_TRIAL_RETRY_MAX_MS = 10000;
// Reopening a talk in this page transfers the session’s pending lines to the new outbox.
const talkNewestOutbox = new WeakMap();

// `deps`: storage (getItem/setItem), fetchFn, sleep(ms), now(), random(), onRefused(error, requestId),
// onSending(requestId, content), onSent(requestId).
function createTalkOutbox(deps, sessionId) {
  const key = `charliebot-talk-trial-outbox-${sessionId}`;
  let state = JSON.parse(deps.storage.getItem(key) || 'null') || {lines: [], batch: null};
  let firstAt = state.lines.length ? deps.now() : null;
  let sending = null;
  const owner = {};
  const sessions = talkNewestOutbox.get(deps.storage) ?? new Map();
  talkNewestOutbox.set(deps.storage, sessions);
  sessions.set(key, owner);
  const current = () => sessions.get(key) === owner;

  const persist = () => deps.storage.setItem(key, JSON.stringify(state));

  async function deliver() {
    deps.onSending(state.batch.requestId, state.batch.content);
    for (let attempt = 1; ; attempt++) {
      let response = null;
      try {
        response = await deps.fetchFn(`/api/chat/${encodeURIComponent(sessionId)}/message`, {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify({content: state.batch.content, request_id: state.batch.requestId, input_mode: 'talk'}),
        });
      } catch (error) {
        console.warn('talk: the lines could not be sent', error);
      }
      if (!current()) return;
      if (response && response.status < 500) {
        if (response.ok) deps.onSent(state.batch.requestId);
        else deps.onRefused(new Error(`HTTP ${response.status}`), state.batch.requestId);
        state.batch = null;
        persist();
        return;
      }
      await deps.sleep(Math.min(1000 * 2 ** (attempt - 1), TALK_TRIAL_RETRY_MAX_MS));
    }
  }

  // Sends the batch on its way and then the gathered lines. One send runs at a time.
  function flush() {
    if (sending) return sending;
    if (!state.batch && !state.lines.length) return Promise.resolve();
    if (!state.batch) {
      state.batch = {requestId: talkRequestId(deps.random), content: state.lines.join('\n')};
      state.lines = [];
      firstAt = null;
      persist();
    }
    sending = deliver().finally(() => { sending = null; });
    return sending;
  }

  return {
    add(speaker, text) {
      const line = text.replace(/\s+/g, ' ').trim();
      if (!line) return;
      state.lines.push(`${speaker}: ${line}`);
      if (firstAt === null) firstAt = deps.now();
      persist();
    },
    // Sends when the person has been quiet long enough (`lastWordsAt`, or null while they speak) or the lines are old.
    tick(lastWordsAt) {
      if (state.batch) return flush();
      if (firstAt === null) return Promise.resolve();
      const quiet = lastWordsAt !== null && deps.now() - lastWordsAt >= TALK_TRIAL_SEND_QUIET_MS;
      if (quiet || deps.now() - firstAt >= TALK_TRIAL_SEND_AGE_MS) return flush();
      return Promise.resolve();
    },
    // Sends everything as the talk closes, the lines behind a send on its way included: another device reads them.
    // Once a newer outbox holds those lines, they are its to send.
    async close() {
      await flush();
      if (current()) await flush();
    },
    flush,
    // Whether a line of the person's is still on the phone.
    holdsHis: () => [state.batch?.content ?? '', ...state.lines].some((text) => /^User: /m.test(text)),
  };
}
