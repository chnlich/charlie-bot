// The open sessions the page reads, and the messages of each that are new. The task tree is paged: every page's cursor
// is followed to its end, and every session with children is walked the same way, so a session under any parent is
// listed. A closed session is not listed.
const TALK_EVENT_PAGE = 40;

// The open sessions, as the tree's rows: each with `id`, `name`, `has_unread`, `task_state` and `child_count`.
async function talkOpenSessions(fetchFn) {
  const open = [];
  const parents = [null];
  while (parents.length) {
    const parent = parents.shift();
    let cursor = null;
    do {
      const page = await talkTreePage(fetchFn, parent, cursor);
      for (const row of page.items) {
        if (row.task_state === 'open') open.push(row);
        if (row.child_count > 0) parents.push(row.id);
      }
      cursor = page.next_cursor;
    } while (cursor);
  }
  return open;
}

// The baseline of a session the page first sees after it started: the newest event index of its messages that arrived
// before the start, or -1 when all of them came after it. The server's timestamps are compared with the page's start
// time, so a reply that came before the first poll that saw the session is still new. Pages run from the newest back,
// so the first page with an older message holds the newest such index; the pages go back as far as that takes.
async function talkBaselineAt(fetchFn, sessionId, startedAtMs) {
  let before = TALK_NEWEST_BEFORE;
  for (;;) {
    const page = await talkEvents(fetchFn, sessionId, TALK_EVENT_PAGE, before);
    let baseline = null;
    for (const message of page.messages) {
      if (Date.parse(message.timestamp) < startedAtMs) baseline = Math.max(baseline ?? -1, message.event_index);
    }
    if (baseline !== null) return baseline;
    if (!page.has_more) return -1;
    before = page.next_before;
  }
}

// The session's messages whose event index is after `after`, paging back from the newest until it reaches `after`. A
// session with any number of new messages is read to that point: its replies are all queued, none is skipped.
async function talkMessagesAfter(fetchFn, sessionId, after) {
  const collected = [];
  let before = TALK_NEWEST_BEFORE;
  for (;;) {
    const page = await talkEvents(fetchFn, sessionId, TALK_EVENT_PAGE, before);
    let reachedBase = false;
    for (const message of page.messages) {
      if (message.event_index <= after) reachedBase = true;
      else collected.push(message);
    }
    if (!page.has_more || reachedBase) return collected.sort((a, b) => a.event_index - b.event_index);
    before = page.next_before;
  }
}
