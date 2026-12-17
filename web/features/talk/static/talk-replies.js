// The reply reader's book: the replies each session has produced since the page started, and what became of each:
// queued, spoken, or left unread. A session is marked read only when each of its new replies was spoken. A reply left
// unread keeps its session unread, and is not read again. Message indices are the server's event indices; a session's
// baseline is the newest index of its messages that came before the page started (talkBaselineAt).
// Replies are read in the order they arrived, by the server's message timestamp.
function createReplyBook() {
  const baselines = new Map();
  const items = [];

  function itemKey(sessionId, index) {
    return `${sessionId}#${index}`;
  }

  return {
    // Records a session's newest message index once, at the page's start. Later messages are new.
    setBaseline(sessionId, index) {
      if (!baselines.has(sessionId)) baselines.set(sessionId, index);
    },
    baseline(sessionId) {
      return baselines.has(sessionId) ? baselines.get(sessionId) : -1;
    },
    // Queues the web replies of `messages` that come after the session's baseline. A message without a parseable
    // timestamp fails here, since its place in the arrival order is unknown.
    observe(sessionId, name, messages) {
      const base = this.baseline(sessionId);
      let added = 0;
      for (const message of messages) {
        if (message.role !== 'web_reply' || message.event_index <= base) continue;
        const key = itemKey(sessionId, message.event_index);
        if (items.some((item) => item.key === key)) continue;
        const at = Date.parse(message.timestamp);
        if (Number.isNaN(at)) throw new Error(`message ${key} has no readable timestamp: ${message.timestamp}`);
        items.push({key, sessionId, name, index: message.event_index, at, text: message.content, status: 'queued',
          cuts: 0});
        added += 1;
      }
      return added;
    },
    // The queued reply that arrived first. A tie keeps the reply observed first.
    next() {
      let first = null;
      for (const item of items) {
        if (item.status === 'queued' && (first === null || item.at < first.at)) first = item;
      }
      return first;
    },
    markSpoken(item) {
      item.status = 'spoken';
    },
    // Speech or noise cut the reading off, or it made no audio. The first cut keeps the reply queued for one more reading;
    // a second cut leaves it unread. Returns the reply's new status.
    cut(item) {
      if (item.cuts === 0) {
        item.cuts = 1;
        return 'queued';
      }
      this.markLeft(item);
      return 'left';
    },
    markLeft(item) {
      item.status = 'left';
    },
    queuedCount() {
      return items.filter((item) => item.status === 'queued').length;
    },
    hasQueued(sessionId) {
      return items.some((item) => item.sessionId === sessionId && item.status === 'queued');
    },
    hasLeft(sessionId) {
      return items.some((item) => item.sessionId === sessionId && item.status === 'left');
    },
    // Moves the session's baseline to the newest index it has read, and forgets its spoken items.
    advance(sessionId, index) {
      baselines.set(sessionId, Math.max(this.baseline(sessionId), index));
      for (let i = items.length - 1; i >= 0; i--) {
        if (items[i].sessionId === sessionId && items[i].status === 'spoken') items.splice(i, 1);
      }
    },
  };
}
