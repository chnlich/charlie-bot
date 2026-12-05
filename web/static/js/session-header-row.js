// The session header's split row, for windows 769 to 964 px wide. styles.css lays the two rows out in that range and
// sets --split-header-row there, which this script reads as its range check. The first row holds the title, the
// backend switch and the running badge; the second row holds the usage cell, Compact, the events link and the tabs.
// The usage cell and the badge leave the controls group, so this script moves them into that order and measures the
// switch's width without the badge. The width goes to --backend-keep, so the badge takes its room from the title.
// Outside the range each node goes back to the place the page's markup gives it. The script keeps no state.
(() => {
  const header = document.querySelector('main > header');
  const title = header.querySelector(':scope > .flex-1.min-w-0');
  const usage = document.getElementById('usage-indicator');
  const backend = document.getElementById('backend-badge');
  const controls = header.querySelector(':scope > .header-controls');
  const badge = controls.querySelector(':scope > .cb-slot');
  const OBSERVED = {childList: true, subtree: true, characterData: true, attributes: true, attributeFilter: ['class']};

  function inSplitRange() {
    return getComputedStyle(document.documentElement).getPropertyValue('--split-header-row').trim() === '1';
  }

  function place() {
    // The moves and style writes below must not queue another run.
    observer.disconnect();
    if (inSplitRange()) {
      controls.prepend(usage);
      backend.after(badge);
      header.classList.add('header-row-split');
      // The switch's width with the badge absent, under the page's own flex rules: the title keeps its natural width.
      badge.style.display = 'none';
      title.style.flex = '1 1 auto';
      backend.style.flex = '1000 1 calc(100% - 40rem)';
      const keep = backend.getBoundingClientRect().width;
      title.style.flex = '';
      backend.style.flex = '';
      badge.style.display = '';
      header.style.setProperty('--backend-keep', `${keep}px`);
    } else {
      header.classList.remove('header-row-split');
      header.style.removeProperty('--backend-keep');
      title.after(usage);
      controls.append(badge);
    }
    observer.observe(header, OBSERVED);
  }

  const observer = new MutationObserver(place);
  let width = -1;
  // The header's width changes with the window and with the sidebar's resize handle, so the width is the trigger.
  new ResizeObserver(([entry]) => {
    if (entry.contentRect.width === width) return;
    width = entry.contentRect.width;
    place();
  }).observe(header);
})();
