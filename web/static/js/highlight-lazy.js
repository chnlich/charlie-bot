// ---------------------------------------------------------------------------
// The highlight.js library, loaded by the first render that highlights code.
//
// The chat page loads marked in its head and not highlight.js, so a chat whose
// messages hold no code block never fetches the library. The first code block
// that needs it calls requestHighlight. The script is added once, and the
// callbacks given while it travels run when the library has run. A block
// rendered before then shows its code plain, and its record waits on the
// library: the flush the render registers settles it once the library is in
// (markdown-render.js). Only a growing streaming tail stays plain until its
// next paint.
//
// The library is highlight-11.9.0.min.js, the same file the diff page loads.
// Its build is the common one, which the highlighted bytes depend on.
// ---------------------------------------------------------------------------
const HIGHLIGHT_LIBRARY_SRC = '/static/vendor/highlight-11.9.0.min.js';
let highlightLoadWaiters = null;

function highlightReady() {
  return typeof hljs !== 'undefined' && typeof hljs.highlightAuto === 'function';
}

// Runs onReady once the library is loaded, now when it already is. A failed
// load clears the waiters, so the next request starts the load again.
function requestHighlight(onReady) {
  if (highlightReady()) {
    if (onReady) onReady();
    return;
  }
  if (highlightLoadWaiters) {
    if (onReady && !highlightLoadWaiters.includes(onReady)) highlightLoadWaiters.push(onReady);
    return;
  }
  highlightLoadWaiters = onReady ? [onReady] : [];
  const script = document.createElement('script');
  script.src = HIGHLIGHT_LIBRARY_SRC;
  script.onload = () => {
    const waiters = highlightLoadWaiters;
    highlightLoadWaiters = null;
    for (const run of waiters) run();
  };
  script.onerror = () => {
    highlightLoadWaiters = null;
    throw new Error('the highlight library did not load: ' + HIGHLIGHT_LIBRARY_SRC);
  };
  document.head.appendChild(script);
}
