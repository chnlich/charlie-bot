// What the trial session has to tell: the text of each answer the back finished in a closed turn, read from the
// session's messages. A `result` marks the assistant message that holds the answer's last text with `answer`; a turn
// no result marked gives its last assistant text, as before. `-` and empty text tell nothing. A running turn has no
// closing separator yet and gives nothing. A talk starts with the turns that ended after the session's newest
// `input_mode: talk` message, so a text that arrives while no talk is open is told at the next start and the phone
// stores no marker.

// The finished turns after the event index `after`: each {index, texts}, where `index` is the closing separator's
// and `texts` the answer texts to tell, in order.
function talkTrialTurns(messages, after) {
  const turns = [];
  let texts = [];
  let last = '';
  for (const message of messages) {
    if (message.role === 'assistant') {
      last = message.content.trim();
      if (typeof message.answer === 'string') texts.push(message.answer.trim());
    }
    if (message.role !== 'separator') continue;
    if (message.event_index > after) {
      const told = texts.length ? texts : [last === '-' ? '' : last];
      turns.push({index: message.event_index, texts: told.filter((text) => text && text !== '-')});
    }
    texts = [];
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
    // Reads the newest messages and queues each new turn's texts.
    async poll() {
      const page = await talkEvents(deps.fetchFn, sessionId, 60, TALK_NEWEST_BEFORE);
      if (seen === null) seen = talkTrialToldUpTo(page, talkTrialTurns(page.messages, -1));
      for (const turn of talkTrialTurns(page.messages, seen)) {
        seen = turn.index;
        turn.texts.forEach((text, at) => queue.push({index: `${turn.index}:${at}`, text}));
      }
    },
    next: () => queue[0] || null,
    // The front has said the queue's first text.
    told() {
      queue.shift();
    },
  };
}
