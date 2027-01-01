// The back's texts that the front is to speak. The back marks a text the person should hear now with `TELL:`, or
// `TELL(thing):` (prompts/talk_session.md); every other text only reaches the page of facts. The controller takes one
// marked text at a time (talk-trial-client.js), and once the front's sound for it has begun it is told.
//
// The events view can place a talk line after its turn's separator, so the session is read in event order. The record of
// told texts is per browser. The browser also keeps the request id of the last talk line the server took from it. When
// the newest talk line of the session is another one, another browser has talked since, and every text before that line
// counts as told.
//
// A marked text is news: it is told within ten minutes of its arrival or not at all, and it stays on the page of facts
// (talk/facts.rs). A later text of the back that names the same thing, marked or not, takes its place. The newest
// answer to him goes first, then the others oldest first.
const TALK_REPLY_LIMIT = 60;
const TALK_REPLY_FRESH_MS = 600000;
const TALK_TRIAL_TELL = /^\s*TELL(?:\s*[(（]([^)）]*)[)）])?\s*[:：]\s*/;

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
  let queue = [];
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
  // Marked texts up to this event index were told by an earlier talk in another browser; null before the first poll.
  let elsewhere = null;
  const opened = Date.now();

  function markTold(index) {
    queue = queue.filter((item) => item.index !== index);
    told.add(index);
    try {
      deps.storage?.setItem(key, JSON.stringify([...told].slice(-TALK_REPLY_LIMIT)));
    } catch {
      // Keep the record in memory if the browser refuses the write.
    }
  }

  function enqueue(message, text, him) {
    // A running turn's message takes the index of each tool call or thought that joins it; its timestamp stays.
    const index = message.timestamp || message.event_index;
    const mark = TALK_TRIAL_TELL.exec(text);
    const words = text.slice(mark?.[0].length ?? 0).trim();
    const thing = mark?.[1]?.trim();
    for (const item of queue.filter((earlier) => earlier.index !== index && earlier.event < message.event_index
        && earlier.thing && (earlier.thing === thing || words.includes(earlier.thing)))) {
      markTold(item.index);
    }
    if (!mark || known.has(index)) return;
    known.add(index);
    if (!words || words === '-') return;
    if (message.event_index <= elsewhere) return markTold(index);
    // A running turn's timestamp is its start, so a text of a turn of this talk is as old as its first sight.
    const written = Date.parse(message.timestamp);
    const at = written < opened ? written : Date.now();
    queue.push({index, event: message.event_index, text: words, thing, him, at});
  }

  return {
    async poll() {
      const page = await talkEvents(deps.fetchFn, sessionId, TALK_REPLY_LIMIT, TALK_NEWEST_BEFORE);
      const messages = page.messages.slice().sort((a, b) => a.event_index - b.event_index);
      if (elsewhere === null) {
        const talk = messages.findLast((m) => m.role === 'user' && m.input_mode === 'talk' && !sending.has(m.request_id));
        elsewhere = talk && talk.request_id !== ownLine ? talk.event_index : -1;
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
            enqueue(message, message.answer, groups.answersHim(message));
          }
        }
        if (message.role !== 'separator') continue;
        if (!marked && last) enqueue(last, last.content, groups.answersHim(last));
        groups.turnEnd(message);
        marked = false;
        last = null;
      }
    },
    // Gives up every text still waiting: he told the front to stop or ended the talk.
    drop() {
      for (const item of [...queue]) markTold(item.index);
    },
    // The text to tell next, `{index, text, him}`, or null.
    next() {
      queue = queue.filter((item) => !(Date.now() - item.at > TALK_REPLY_FRESH_MS));
      return queue.findLast((item) => item.him) ?? queue[0] ?? null;
    },
    told: markTold,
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
