// The events view can place a talk line after its turn's separator. Read in event order so that a
// finished answer can be spoken while the back works on the next line.
//
// The record of told answers is per browser. The browser also keeps the request id of the last talk line the server took
// from it. When the newest talk line of the session is another one, another browser has talked since, and every answer
// before that line counts as told.
//
// At opening, answers to him expire after ten minutes and news after twelve hours. Words addressed to the front
// retire the whole audible handover and the answers already waiting when he finished speaking. Unplayed news stays.
//
// An answer to a line of his is told before every other waiting text: the server's news and other sessions' messages
// wait until his answers are told.
//
// Waiting texts are handed to the front oldest first, a few at a time, the next few once the front has told those. A
// correction keeps its place in that order, so one past the handover of the text it corrects is told after that text.
// His answers and the news never share a handover. News is held while the back has a line of his and has not finished
// its turn for it, for TALK_TRIAL_NEWS_HOLD_MS at most.
const TALK_REPLY_LIMIT = 60;
// The most texts one handover holds. The front merges more into one sentence and drops their figures
// (dev/talk-score/handover.mjs). It can merge two as well; the notes beside a result ask it not to (talk-trial-frames.js).
const TALK_TRIAL_HANDOVER_TEXTS = 2;
// A single longer text goes alone.
const TALK_TRIAL_HANDOVER_CHARS = 750;
const TALK_TRIAL_NEWS_HOLD_MS = 40000;

// The oldest of `queue` that go in one handover: all his answers or all news.
function talkTrialHandover(queue, maxTexts = TALK_TRIAL_HANDOVER_TEXTS) {
  const items = [queue[0]];
  let chars = queue[0].text.length;
  for (const item of queue.slice(1, maxTexts)) {
    chars += item.text.length;
    if (item.him !== queue[0].him || chars > TALK_TRIAL_HANDOVER_CHARS) break;
    items.push(item);
  }
  return items;
}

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
    // Whether a line of his still waits for the end of its turn.
    open: () => lines.length > 0,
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
  const openedAt = Date.now();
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
  // Sent batches with a line of his that no poll has shown yet.
  const unseen = new Set();
  // Whether the newest poll showed a line of his whose turn still runs.
  let open = false;
  // Since when news has been held for his line, or null.
  let heldSince = null;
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
    const age = openedAt - Date.parse(message.timestamp);
    if (message.event_index <= elsewhere || age > (him ? 10 : 12 * 60) * 60000) {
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
        unseen.delete(message.request_id);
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
      open = groups.open();
    },
    // The handover due now, or null: {items, again}. `unsent` says a line of his has not reached the back yet.
    next(unsent = false) {
      const waits = unsent || open || unseen.size > 0;
      if (!waits) heldSince = null;
      if (!queue.length) return null;
      const {him} = queue[0];
      if (!him && waits) {
        heldSince ??= deps.now();
        if (deps.now() - heldSince < TALK_TRIAL_NEWS_HOLD_MS) return null;
      }
      const items = talkTrialHandover(queue);
      return {items, again: handed.has(queue[0].index)};
    },
    handed(index) {
      handed.add(index);
      save(handedKey, handed);
    },
    waitingAnswers: () => queue.filter((item) => item.him),
    told(index) {
      const at = queue.findIndex((item) => item.index === index);
      if (at < 0) return;
      queue.splice(at, 1);
      told.add(index);
      save(key, told);
      handed.delete(index);
      save(handedKey, handed);
    },
    sending(requestId, content) {
      sending.add(requestId);
      if (/^User: /m.test(content)) unseen.add(requestId);
    },
    refused: (requestId) => unseen.delete(requestId),
    sent(requestId) {
      try {
        deps.storage?.setItem(lineKey, requestId);
      } catch {
        // The next talk then counts this browser as not holding the newest one.
      }
    },
  };
}
