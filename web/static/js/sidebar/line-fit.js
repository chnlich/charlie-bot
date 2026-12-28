// What a sidebar row's second line shows when it is short. The line (.session-line) holds the date, the clock, the
// model label and the listener note, and never wraps. Its parts give way in one order: the note, the pool name together
// with its arrow, the clock, the date. The model name is cut only when it alone is wider than the line.
//
// The note and the pool name are flex items that shrink (styles.css). The pool name with its arrow, the clock and the
// date each go whole, and CSS cannot express that without leaving their width blank, so this module measures each line
// and names the parts that went in its data-drop attribute, which styles.css hides. The pool name goes once less than
// MIN_POOL_PX is left for it, where its ellipsis would draw a sliver of one letter. A pool name that is only shortened
// keeps its arrow.
//
// Only the note's place name shrinks with an ellipsis; its icon, scope words, count and dots would be cut mid-glyph. So
// the note goes whole once less is left for it than those parts and MIN_POOL_PX of the name. A note with no name, or
// with a count of pull requests, stays: the clock and the date give way to it (its name is still cut), and it goes only
// when the model name leaves it no room. A chat place beside such a count goes before the count does, and the icon and
// the count stay.
(function() {
  const MIN_POOL_PX = 24;

  function fitSessionLines(lines) {
    // Every write comes before every read, so one pass costs the page one layout.
    for (const line of lines) {
      line.removeAttribute('data-drop');
      line.querySelector('.listener-note')?.style.removeProperty('min-width');
    }
    const fits = lines.map(fitLine);
    lines.forEach((line, i) => {
      const {drop, noteMin} = fits[i];
      if (drop) line.setAttribute('data-drop', drop);
      if (noteMin) line.querySelector('.listener-note').style.minWidth = noteMin + 'px';
    });
  }

  // The parts a line drops, and the width its note must keep when it carries a count: without one the note, which
  // shrinks ahead of the pool name (styles.css), would be squeezed to nothing beside a long pool name.
  function fitLine(line) {
    // A line with no box (a folded subtree, a closed drawer) is fitted when the resize observer sees it get one. A
    // label the phone's tap shows whole wraps in the room the other parts leave, so they all stay.
    if (!line.clientWidth || line.querySelector('.session-backend--full')) return {drop: '', noteMin: 0};
    const width = (selector) => line.querySelector(selector)?.getBoundingClientRect().width || 0;
    const model = line.querySelector('.session-backend-member') || line.querySelector('.session-backend');
    const space = parseFloat(getComputedStyle(line.querySelector('.session-time'), '::after').width) || 0;
    const clock = width('.session-clock');
    const arrow = width('.session-backend-arrow');
    const date = width('.session-date') + space;
    const poolName = line.querySelector('.session-backend-pool')?.scrollWidth || 0;
    const modelWidth = model ? model.scrollWidth : 0;
    let need = date + clock + arrow + modelWidth;
    const room = line.clientWidth;
    const dropped = [];
    const note = line.querySelector('.listener-note');
    let noteMin = note ? noteMinWidth(note) : 0;
    const separator = note?.querySelector('.ln-sep');
    if (separator && modelWidth + noteMin > room + 0.5) {
      dropped.push('chat');
      noteMin = countMinWidth(note);
    }
    const noteStaysWhole = note !== null
      && (note.classList.contains('several') || note.querySelector('.ln-prs') !== null)
      && modelWidth + noteMin <= room + 0.5;
    if (noteStaysWhole) need += noteMin;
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
    const poolKept = poolName && !dropped.includes('pool') ? poolName : 0;
    if (note && !noteStaysWhole && room + 0.5 - need - poolKept < noteMin) dropped.push('note');
    const counted = noteStaysWhole && note.querySelector('.ln-prs') !== null;
    return {drop: dropped.join(' '), noteMin: counted ? noteMin : 0};
  }

  // The narrowest the note draws with no glyph cut. A gap precedes each child: styles.css gives the note a 1 px box of
  // its own before the first.
  function noteMinWidth(note) {
    let width = 1 + parseFloat(getComputedStyle(note).columnGap) * note.children.length;
    for (const part of note.children) {
      width += part.classList.contains('ln-text')
        ? Math.min(part.scrollWidth, MIN_POOL_PX)
        : part.getBoundingClientRect().width;
    }
    return width;
  }

  // The note without its chat part: the 1 px box, then the icon and the count with a gap before each.
  function countMinWidth(note) {
    return 1 + 2 * parseFloat(getComputedStyle(note).columnGap)
      + note.firstElementChild.getBoundingClientRect().width
      + note.querySelector('.ln-prs').getBoundingClientRect().width;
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
