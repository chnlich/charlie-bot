// The shortcut table: one row per shortcut button, read by every surface that shows the buttons. The artifact
// page's comment tray reads it now, and the Status view reads it when its buttons land.
//
// A row holds the button's internal kind, its label, and one request sentence per target the button appears on:
// page (an artifact page's comment tray), item (one Waiting on you item in Status), list (the whole Waiting on
// you list) and status (the whole Status). A target a row does not name has no button there. A sentence is sent
// word for word: the session reads it as the user's request.
var REPLY_SHORTCUTS = [
  {
    kind: 'improve',
    label: 'Improve',
    page: 'Keep this page\'s goal and resolved choices fixed; raise doubts about them as ' +
      'questions. Think from scratch for a better implementation: compare each candidate ' +
      'with the current design, adopt one that wins, otherwise keep the current design.',
  },
  {
    kind: 'shorten',
    label: 'Shorten',
    page: 'This plan is too long. Rewrite it to state the key points concretely; ' +
      'delete anything that is not a key point or demote it into the Other Details list.',
  },
  {
    kind: 'verify',
    label: 'Verify',
    page: 'Delegate a fresh verify worker for this plan and report its findings.',
  },
  {
    kind: 'rewrite',
    label: 'Rewrite',
    item: 'Rewrite what this item links to as a new version, from scratch and from my side: what I see, ' +
      'what I do, what I get. Keep my earlier answers. Say in one sentence what changed, link the old version, ' +
      'and point this item to the new one.',
    page: 'Rewrite this page as a new version, from scratch and from my side: what I see, what I do, what I get. ' +
      'Use my comments in this message, and keep my earlier answers. Say in one sentence what changed, ' +
      'and link this version.',
  },
  {
    kind: 'explain',
    label: 'Explain',
    item: 'I could not follow this item. Explain it on a separate page in plain words: what you need from me ' +
      'and why, with one example or figure, a before and after for each change, and full names for codes and ' +
      'pronouns. Then point this item to that page.',
    page: 'I could not follow this page. Explain it on a separate page in plain words: what you need from me ' +
      'and why, with one example or figure, a before and after for each change, and full names for codes and ' +
      'pronouns. Explain each block I comment on, and link the new page from this one.',
  },
  {
    kind: 'consolidate',
    label: 'Consolidate',
    list: 'Merge every open Waiting on you item of this session and its child sessions into one page that I ' +
      'answer once. Settle what my earlier choices already answer, each with its undo reply; give options and a ' +
      'recommendation for the rest. Leave one item that links to the page.',
    page: 'Merge this page and the other open pages of the same work into one page. Settle what my earlier ' +
      'choices already answer, each with its undo reply; keep each remaining question once, with options and a ' +
      'recommendation. Name the pages it replaces.',
  },
  {
    kind: 'update',
    label: 'Update',
    status: 'Check the live state of this session\'s work and its child sessions now. Bring the Status up to date, ' +
      'and drop each item that is no longer needed. Reply in at most five lines: what changed since the last ' +
      'update, and what waits on me.',
  },
];

// The rows that show a button on one target, in table order. The target is 'page', 'item', 'list' or 'status'.
function replyShortcutsFor(target) {
  return REPLY_SHORTCUTS.filter(function(row) { return row[target] !== undefined; });
}
