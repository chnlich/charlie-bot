// What the trial session has to tell: the last text of each finished turn, read from the session's messages. A running
// turn has no closing separator yet and gives nothing. A talk starts with the turns that ended after the session's
// newest `input_mode: talk` message, so a text that arrives while no talk is open is told at the next start and the
// phone stores no marker.

// The finished turns after the event index `after`: each {index, text}, where `index` is the closing separator's and
// `text` is the turn's last assistant text, or '' when it has nothing to tell (`-`).
function talkTrialTurns(messages, after) {
  const turns = [];
  let last = '';
  for (const message of messages) {
    if (message.role === 'assistant') last = message.content.trim();
    if (message.role !== 'separator') continue;
    if (message.event_index > after) turns.push({index: message.event_index, text: last === '-' ? '' : last});
    last = '';
  }
  return turns;
}

// The event index after which a talk's first read tells the turns. The newest talk message marks it. A session with
// no talk message in its whole log tells no old result.
function talkTrialToldUpTo(page, turns) {
  const talk = page.messages.filter((message) => message.role === 'user' && message.input_mode === 'talk').at(-1);
  if (talk) return talk.event_index;
  if (page.has_more) return -1;
  return turns.length ? turns.at(-1).index : -1;
}

// `deps`: fetchFn.
function createTalkReplies(deps, sessionId) {
  const queue = [];
  let seen = null;

  return {
    // Reads the newest messages and queues each new turn's text.
    async poll() {
      const page = await talkEvents(deps.fetchFn, sessionId, 60, TALK_NEWEST_BEFORE);
      if (seen === null) seen = talkTrialToldUpTo(page, talkTrialTurns(page.messages, -1));
      for (const turn of talkTrialTurns(page.messages, seen)) {
        seen = turn.index;
        if (turn.text) queue.push(turn);
      }
    },
    next: () => queue[0] || null,
    // The front has said the queue's first text.
    told() {
      queue.shift();
    },
  };
}
