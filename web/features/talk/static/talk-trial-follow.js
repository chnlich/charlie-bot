// Keeps the talk's log at its newest line. A log that stood at its end goes back there after every change of its size:
// its box (a turned phone, a resized window, late styles) or its lines (a late font, a new or longer line, the side
// column drawn beside it). A log the user scrolled up stays where the user put it. This module owns every move of the
// log; a caller that changes the log or its room does so inside keep, which moves before the next frame.

(function talkTrialFollow() {
  const log = document.getElementById('talk-trial-log');
  // The welcome view carries no tab panels.
  if (!log) return;
  // Whether the log stood at its end when last looked at, and the sizes it had then. A position read at the same sizes
  // is the user's own; after a size change it is the layout's, and only the earlier answer counts.
  let pinned = true;
  let seen = '';

  function check() {
    // A hidden log measures nothing and may lose its position: it keeps its answer and moves when it shows again.
    if (!log.clientHeight) {
      seen = '';
      return;
    }
    const size = `${log.clientWidth} ${log.clientHeight} ${log.scrollHeight}`;
    if (size !== seen && pinned) log.scrollTop = log.scrollHeight;
    seen = size;
    pinned = log.scrollHeight - log.scrollTop - log.clientHeight < 8;
  }

  log.addEventListener('scroll', check, {passive: true});
  const resized = new ResizeObserver(check);
  resized.observe(log);
  // A font or text size change grows the lines inside a box that keeps its size.
  new MutationObserver((records) => {
    for (const record of records) {
      for (const node of record.addedNodes) resized.observe(node);
    }
  }).observe(log, {childList: true});

  window.talkTrialFollow = {
    keep(change) {
      check();
      change();
      // The change can leave the sizes equal (a line leaves as one arrives), so the end is taken again regardless.
      seen = '';
      check();
    },
  };
})();
