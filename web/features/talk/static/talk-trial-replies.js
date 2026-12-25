// The events view can place a talk line after its turn's separator. Read in event order so that a
// finished answer can be spoken while the back works on the next line.
//
// The record of told answers is per browser. The browser also keeps the request id of the last talk line the server took
// from it. When the newest talk line of the session is another one, another browser has talked since, and every answer
// before that line counts as told.
//
// The browser keeps the answer last handed to the front too. One that is handed over a second time, in this talk or a
// later one, was cut off before the listener had it.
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

function createTalkReplies(deps, sessionId) {
  const key = `charliebot-talk-trial-told-${sessionId}`;
  const told = talkToldIds(deps.storage, key);
  const known = new Set(told);
  const queue = [];
  let floor = null;
  const handedKey = `charliebot-talk-trial-handed-${sessionId}`;
  let handed = null;
  try {
    handed = deps.storage?.getItem(handedKey) ?? null;
  } catch {
    // The next talk then hands a cut answer over as a new one.
  }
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

  function save() {
    try {
      const recent = [...told].slice(-TALK_REPLY_LIMIT);
      deps.storage?.setItem(key, JSON.stringify(recent));
    } catch {
      // Keep deduplicating in memory if the browser refuses the write.
    }
  }

  function enqueue(message, text) {
    // A running turn's message takes the index of each tool call or thought that joins it; its timestamp stays.
    // A talk line ends that growth, so an answer finished before the line keeps an index below the line's.
    const index = message.timestamp || message.event_index;
    if (!text || text === '-' || known.has(index)) return;
    known.add(index);
    // Recorded, so it stays told after this browser's own line becomes the newest.
    if (message.event_index <= elsewhere) {
      told.add(index);
      save();
      return;
    }
    queue.push({index, text});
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
      let marked = false;
      let last = null;
      for (const message of messages) {
        if (message.role === 'assistant') {
          last = message;
          // A later poll can add the mark to a message we already saw.
          if (typeof message.answer === 'string') {
            marked = true;
            enqueue(message, message.answer.trim());
          }
        }
        if (message.role !== 'separator') continue;
        if (!marked && last && message.event_index > floor) enqueue(last, last.content.trim());
        marked = false;
        last = null;
      }
    },
    next: () => (queue.length ? {...queue[0], again: String(queue[0].index) === handed} : null),
    handed() {
      handed = String(queue[0].index);
      try {
        deps.storage?.setItem(handedKey, handed);
      } catch {
        // Keep it in memory if the browser refuses the write.
      }
    },
    // Persist only after playback. A reload must recover anything still in the queue.
    told() {
      const item = queue.shift();
      if (!item) return;
      told.add(item.index);
      save();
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
