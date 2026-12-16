// The session header's split row, for windows 769 to 964 px wide. styles.css lays the two rows out in that range and
// sets --split-header-row there, which this script reads as its range check. The first row holds the title, the
// backend switch and the running badge; the second row holds the usage cell, Compact, the events link and the tabs.
// The usage cell and the badge leave the controls group, so this script moves them into that order. A session's
// listener pill (listener-ui.js, its `.listener-pill`) joins the second row beside the usage cell, so the backend switch
// keeps its width on the first row. It also measures the badge's slot, its margin and its box, into --badge-slot:
// styles.css caps the title by that width.
// The displayed session's header paint (charliebot:displayed-header-painted) places the nodes at once, so the header's
// height is final before the caller reads the list's layout; the observer places the rest of the changes.
// Outside the range each node goes back to the place the page's markup gives it. The script keeps no state.
(() => {
  const header = document.querySelector('main > header[data-session-header]');
  if (!header) return;
  const title = header.querySelector(':scope > .flex-1.min-w-0');
  const usage = document.getElementById('usage-indicator');
  const backend = document.getElementById('backend-badge');
  const controls = header.querySelector(':scope > .header-controls');
  const badge = controls.querySelector(':scope > .cb-slot');
  const platform = document.getElementById('header-session-platform');
  const OBSERVED = {childList: true, subtree: true, characterData: true, attributes: true, attributeFilter: ['class']};

  function inSplitRange() {
    return getComputedStyle(document.documentElement).getPropertyValue('--split-header-row').trim() === '1';
  }

  function place() {
    // The moves and style writes below must not queue another run.
    observer.disconnect();
    if (inSplitRange()) {
      controls.prepend(usage);
      if (platform.querySelector(':scope > .listener-pill')) controls.prepend(platform);
      else title.after(platform);
      backend.after(badge);
      header.classList.add('header-row-split');
      // The badge keeps its box when its content is hidden, so the slot is the same whether or not the badge shows.
      const slot = badge.getBoundingClientRect().width + parseFloat(getComputedStyle(badge).marginLeft);
      header.style.setProperty('--badge-slot', `${slot}px`);
    } else {
      header.classList.remove('header-row-split');
      header.style.removeProperty('--badge-slot');
      title.after(platform);
      platform.after(usage);
      controls.append(badge);
    }
    observer.observe(header, OBSERVED);
  }

  const observer = new MutationObserver(place);
  document.addEventListener('charliebot:displayed-header-painted', place);
  let width = -1;
  // The header's width changes with the window and with the sidebar's resize handle, so the width is the trigger.
  new ResizeObserver(([entry]) => {
    if (entry.contentRect.width === width) return;
    width = entry.contentRect.width;
    place();
  }).observe(header);
})();
