// The events view can place a talk line after its turn's separator. Read in event order so that a
// finished answer can be spoken while the back works on the next line.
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

  function enqueue(message, text) {
    // A running turn's message takes the index of each tool call or thought that joins it; its timestamp stays.
    const index = message.timestamp || message.event_index;
    if (!text || text === '-' || known.has(index)) return;
    known.add(index);
    queue.push({index, text});
  }

  return {
    async poll() {
      const page = await talkEvents(deps.fetchFn, sessionId, TALK_REPLY_LIMIT, TALK_NEWEST_BEFORE);
      const messages = page.messages.slice().sort((a, b) => a.event_index - b.event_index);
      // Only the fallback for turns without a result uses the old talk boundary.
      if (floor === null) {
        const talk = messages.findLast((m) => m.role === 'user' && m.input_mode === 'talk');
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
    next: () => queue[0] || null,
    // Persist only after playback. A reload must recover anything still in the queue.
    told() {
      const item = queue.shift();
      if (!item) return;
      told.add(item.index);
      try {
        const recent = [...told].slice(-TALK_REPLY_LIMIT);
        deps.storage?.setItem(key, JSON.stringify(recent));
      } catch {
        // Keep deduplicating in memory if the browser refuses the write.
      }
    },
  };
}
