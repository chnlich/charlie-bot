// ---------------------------------------------------------------------------
// The highlight.js library, loaded by the first render that highlights code.
//
// The chat page loads marked in its head and not highlight.js, so a chat whose
// messages hold no code block never fetches the library. The first code block
// that needs it calls requestHighlight. The script is added once, and the
// callbacks given while it travels run when the library has run. A block
// rendered before then shows its code plain: the deferred flush settles it
// once the library is in (markdown-render.js), and a direct render emits the
// plain form until its next paint.
//
// The library is highlight-11.9.0.min.js, the same file the diff page loads.
// Its build is the common one, which the highlighted bytes depend on.
// ---------------------------------------------------------------------------
const HIGHLIGHT_LIBRARY_SRC = '/static/vendor/highlight-11.9.0.min.js';
let highlightLoadWaiters = null;
// Set by the first load request and never cleared: a load that failed leaves the page's code on the fallback font.
let highlightLoadRequested = false;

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
  highlightLoadRequested = true;
  highlightLoadWaiters = onReady ? [onReady] : [];
  document.documentElement.classList.remove(CODE_FONT_CLASS);
  const script = document.createElement('script');
  script.src = HIGHLIGHT_LIBRARY_SRC;
  script.onload = () => {
    const waiters = highlightLoadWaiters;
    highlightLoadWaiters = null;
    for (const run of waiters) run();
    markCodeFontReady();
  };
  script.onerror = () => {
    highlightLoadWaiters = null;
    throw new Error('the highlight library did not load: ' + HIGHLIGHT_LIBRARY_SRC);
  };
  document.head.appendChild(script);
}

// ---------------------------------------------------------------------------
// The code font. styles.css draws Fira Code only under the class code-font-ready on the root element, so the font file
// is requested when text first draws in it. A library load that starts removes the class, so a block that waits for
// the library draws in the fallback. The class is set once the load's waiters have run, which schedules the deferred
// highlight. When the library is already in by DOMContentLoaded (USE_LAZY_HIGHLIGHT off), or a page reaches
// page-current with no load requested, no code block waits for the library, so the class is set at once. A load that
// failed leaves the class off, and the fallback stays.
// ---------------------------------------------------------------------------
const CODE_FONT_CLASS = 'code-font-ready';

function markCodeFontReady() {
  document.documentElement.classList.add(CODE_FONT_CLASS);
}

// The vm harnesses that run this script without a page have no document to listen on, so they skip the listener, as
// markdown-render.js skips its own page-current listener.
if (typeof document === 'object' && typeof document.addEventListener === 'function') {
  // USE_LAZY_HIGHLIGHT off loads the library in the head: it is in by DOMContentLoaded, so no block waits.
  document.addEventListener('DOMContentLoaded', () => {
    if (highlightReady()) markCodeFontReady();
  }, {once: true});
  document.addEventListener('charliebot:page-current', () => {
    if (!highlightLoadRequested) markCodeFontReady();
  }, {once: true});
}
