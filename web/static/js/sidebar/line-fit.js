// What a sidebar row's second line shows when it is short. The line (.session-line) holds the date, the clock, the
// model label and the listener note, and never wraps. Its parts give way in one order: the note, the pool name together
// with its arrow, the clock, the date. The model name is cut only when it alone is wider than the line.
//
// The note and the pool name are flex items that shrink (styles.css). The pool name with its arrow, the clock and the
// date each go whole, and CSS cannot express that without leaving their width blank, so this module measures each line
// and names the parts that went in its data-drop attribute, which styles.css hides. The pool name goes once less than
// MIN_POOL_PX is left for it, where its ellipsis would draw a sliver of one letter. A pool name that is only shortened
// keeps its arrow.
(function() {
  const MIN_POOL_PX = 24;

  function fitSessionLines(lines) {
    // Every write comes before every read, so one pass costs the page one layout.
    for (const line of lines) line.removeAttribute('data-drop');
    const drops = lines.map(droppedParts);
    lines.forEach((line, i) => {
      if (drops[i]) line.setAttribute('data-drop', drops[i]);
    });
  }

  function droppedParts(line) {
    // A line with no box (a folded subtree, a closed drawer) is fitted when the resize observer sees it get one. A
    // label the phone's tap shows whole wraps in the room the other parts leave, so they all stay.
    if (!line.clientWidth || line.querySelector('.session-backend--full')) return '';
    const width = (selector) => line.querySelector(selector)?.getBoundingClientRect().width || 0;
    const model = line.querySelector('.session-backend-member') || line.querySelector('.session-backend');
    const space = parseFloat(getComputedStyle(line.querySelector('.session-time'), '::after').width) || 0;
    const clock = width('.session-clock');
    const arrow = width('.session-backend-arrow');
    const date = width('.session-date') + space;
    const poolName = line.querySelector('.session-backend-pool')?.scrollWidth || 0;
    let need = date + clock + arrow + (model ? model.scrollWidth : 0);
    const room = line.clientWidth;
    const dropped = [];
    // Half a pixel of rounding in the parts' widths does not drop a part that fits.
    if (poolName && room + 0.5 - need < Math.min(poolName, MIN_POOL_PX)) {
      dropped.push('pool');
      need -= arrow;
    }
    for (const [part, partWidth] of [['clock', clock], ['date', date]]) {
      if (need <= room + 0.5) break;
      dropped.push(part);
      need -= partWidth;
    }
    return dropped.join(' ');
  }

  const list = document.getElementById('session-list');
  if (!list || typeof ResizeObserver !== 'function') return;
  // A line's width changes with the sidebar, and from nothing when its row first shows.
  const resized = new ResizeObserver((entries) => fitSessionLines(entries.map((entry) => entry.target)));
  // A paint adds lines, the time sweep rewrites a line's text, and the phone's tap toggles a label's class. The
  // callback runs before the next frame, so a line never shows unfitted. Of the attributes only class is watched: the
  // fit writes data-drop.
  const fitChanged = (roots) => {
    const lines = new Set();
    for (const root of roots) {
      const around = root.closest('.session-line');
      if (around) lines.add(around);
      root.querySelectorAll('.session-line').forEach((line) => lines.add(line));
    }
    lines.forEach((line) => resized.observe(line));
    fitSessionLines([...lines]);
  };
  new MutationObserver((records) => {
    fitChanged(records.flatMap((record) => [record.target, ...record.addedNodes]).filter((node) => node.closest));
  }).observe(list, {childList: true, subtree: true, attributeFilter: ['class']});
  fitChanged([list]);
})();
