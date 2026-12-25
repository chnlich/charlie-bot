// The events view can place a talk line after its turn's separator. Read in event order so that a
// finished answer can be spoken while the back works on the next line.
//
// The record of told answers is per browser. The browser also keeps the request id of the last talk line the server took
// from it. When the newest talk line of the session is another one, another browser has talked since, and every answer
// before that line counts as told.
//
// The browser keeps the answers handed to the front and not yet told too. One that is handed over a second time, in
// this talk or a later one, was cut off before the listener had it.
//
// An answer to a line of his is told before every other waiting text: the server's news and other sessions' messages
// wait until his answers are told.
const TALK_REPLY_LIMIT = 60;

function talkToldIds(storage, key) {
  try {
    const saved = JSON.parse(storage?.getItem(key) || '[]');
    return new Set(Array.isArray(saved) ? saved : []);
  } catch {
    // Replay when the browser cannot recover what the listener heard.
    return new Set();
  }
}

// Which of the back's texts answer a line of his, from the events given oldest first: the inputs the turn, or its
// marked part of a running turn, took. A turn takes a line that arrives in it at the line's `received_index`; a line
// without one started a turn, unless another input or the back's output came first, and then it waits for the next.
function talkAnswerGroups() {
  let lines = [];
  let begun = false;
  const takes = (line, index) => (line.received != null ? line.received < index : line.starts);
  return {
    input(message) {
      if (message.role === 'user' && (message.input_mode !== 'talk' || /^User: /m.test(message.content))) {
        lines.push({received: message.received_index, starts: !begun});
      }
      if (message.role === 'user' || message.role === 'agent_message' || message.role === 'assistant') begun = true;
    },
    // Whether the answer that ends in `message` took a line of his. Each line counts for one answer.
    answersHim(message) {
      const before = lines.length;
      lines = lines.filter((line) => !takes(line, message.event_index));
      return lines.length < before;
    },
    turnEnd(separator) {
      lines = lines.filter((line) => !takes(line, separator.event_index))
        .map((line) => ({received: line.received, starts: true}));
      begun = lines.length > 0;
    },
  };
}

function createTalkReplies(deps, sessionId) {
  const key = `charliebot-talk-trial-told-${sessionId}`;
  const told = talkToldIds(deps.storage, key);
  const known = new Set(told);
  const queue = [];
  let floor = null;
  const handedKey = `charliebot-talk-trial-handed-${sessionId}`;
  const handed = talkToldIds(deps.storage, handedKey);
  const lineKey = `charliebot-talk-trial-line-${sessionId}`;
  // Read before this talk sends a line.
  let ownLine = null;
  try {
    ownLine = deps.storage?.getItem(lineKey) ?? null;
  } catch {
    // A browser that cannot say what it sent last counts as not holding the newest talk.
  }
  // The lines this talk sends say nothing about who held the talk before it.
  const sending = new Set();
  // Marked answers up to this event index were told by an earlier talk in another browser.
  let elsewhere = -1;

  function save(at, ids) {
    try {
      deps.storage?.setItem(at, JSON.stringify([...ids].slice(-TALK_REPLY_LIMIT)));
    } catch {
      // Keep the record in memory if the browser refuses the write.
    }
  }

  function enqueue(message, text, him) {
    // A running turn's message takes the index of each tool call or thought that joins it; its timestamp stays.
    // A talk line ends that growth, so an answer finished before the line keeps an index below the line's.
    const index = message.timestamp || message.event_index;
    if (!text || text === '-' || known.has(index)) return;
    known.add(index);
    // Recorded, so it stays told after this browser's own line becomes the newest.
    if (message.event_index <= elsewhere) {
      told.add(index);
      save(key, told);
      return;
    }
    const older = him ? queue.findIndex((item) => !item.him) : -1;
    queue.splice(older < 0 ? queue.length : older, 0, {index, text, him});
  }

  return {
    async poll() {
      const page = await talkEvents(deps.fetchFn, sessionId, TALK_REPLY_LIMIT, TALK_NEWEST_BEFORE);
      const messages = page.messages.slice().sort((a, b) => a.event_index - b.event_index);
      if (floor === null) {
        const talk = messages.findLast((m) => m.role === 'user' && m.input_mode === 'talk' && !sending.has(m.request_id));
        if (talk && talk.request_id !== ownLine) elsewhere = talk.event_index;
        const closed = messages.findLast((m) => m.role === 'separator');
        floor = talk?.event_index ?? (page.has_more ? -1 : closed?.event_index ?? -1);
      }
      const groups = talkAnswerGroups();
      let marked = false;
      let last = null;
      for (const message of messages) {
        groups.input(message);
        if (message.role === 'assistant') {
          last = message;
          // A later poll can add the mark to a message we already saw.
          if (typeof message.answer === 'string') {
            marked = true;
            enqueue(message, message.answer.trim(), groups.answersHim(message));
          }
        }
        if (message.role !== 'separator') continue;
        if (!marked && last && message.event_index > floor) enqueue(last, last.content.trim(), groups.answersHim(last));
        groups.turnEnd(message);
        marked = false;
        last = null;
      }
    },
    next: () => (queue.length ? {...queue[0], again: handed.has(queue[0].index)} : null),
    handed(index) {
      handed.add(index);
      save(handedKey, handed);
    },
    // Persist only after playback. A reload must recover anything still in the queue.
    told(index) {
      const at = queue.findIndex((item) => item.index === index);
      if (at < 0) return;
      queue.splice(at, 1);
      told.add(index);
      save(key, told);
      handed.delete(index);
      save(handedKey, handed);
    },
    sending: (requestId) => sending.add(requestId),
    sent(requestId) {
      try {
        deps.storage?.setItem(lineKey, requestId);
      } catch {
        // The next talk then counts this browser as not holding the newest one.
      }
    },
  };
}
