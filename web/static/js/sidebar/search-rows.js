// ---------------------------------------------------------------------------
// The search list's rows, painted in chunks
// ---------------------------------------------------------------------------
// A search list paints its first screen's rows at once and appends the rest in later tasks. Building, parsing and
// laying out 122 title rows held the main thread for about 0.6 s under load before the first row showed
// (reports/search_demo_v2/timing.md). Every paint of the list and every note that replaces it cancels the rows still to
// come (cancelSearchRowsPaint, called by renderSessionList, renderSearchNote and the archived view's reset), so a
// superseded search never appends its rows under a newer list, a newer note or the archived view.

// Rows that paint before the first task yields. A screen holds 12 to 15 rows once the compact rows land, so 16 covers
// the first screen at either row height.
const SEARCH_FIRST_CHUNK_ROWS = 16;
// Rows per later task. A task this size leaves the main thread free for a keystroke or a click between two of them.
const SEARCH_LATER_CHUNK_ROWS = 24;

let searchRowsPaintSeq = 0;

// Ends the rows still to come from an earlier paint of the list.
function cancelSearchRowsPaint() {
  searchRowsPaintSeq += 1;
}

// Paints `head`, the first chunk of `sessions` rows through `renderRow`, then `tail` (one element, or ''). The first
// chunk and `tail` are in the DOM when this returns. The rows still to come insert above `tail` in later tasks, unless
// another paint of the list cancels them first.
function paintSearchRows(nav, head, sessions, renderRow, tail) {
  cancelSearchRowsPaint();
  const seq = searchRowsPaintSeq;
  let next = Math.min(sessions.length, SEARCH_FIRST_CHUNK_ROWS);
  nav.innerHTML = head + sessions.slice(0, next).map(renderRow).join('') + tail;
  const tailEl = tail ? nav.lastElementChild : null;
  const appendNext = () => {
    if (seq !== searchRowsPaintSeq) return;
    const end = Math.min(sessions.length, next + SEARCH_LATER_CHUNK_ROWS);
    const html = sessions.slice(next, end).map(renderRow).join('');
    if (tailEl) tailEl.insertAdjacentHTML('beforebegin', html);
    else nav.insertAdjacentHTML('beforeend', html);
    next = end;
    if (next < sessions.length) setTimeout(appendNext, 0);
  };
  if (next < sessions.length) setTimeout(appendNext, 0);
}
