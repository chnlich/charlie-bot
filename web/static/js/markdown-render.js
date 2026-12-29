// ---------------------------------------------------------------------------
// Memoized message-body parse for the chat message path.
//
// Every session switch rebuilds the turn engine, so the same page's message
// bodies re-run marked.parse on every re-entry (and every repeat render of an
// unchanged body). The parse is a pure function of the text — the renderer and
// tokenizer are registered once at load — so a bounded LRU serves repeat
// renders. Cap holds the 64 most recently rendered bodies: the tail pages a
// re-entry renders. The streaming draft paint (usage.js) stays off this memo
// on purpose: its content grows every delta, so it would only evict.
//
// A body's first parse defers the code highlight off the first paint. The
// highlight is pure per-block work. highlightAuto scores every registered
// language, ~0.26 s per 24 KB on the served common build, the dominant slice
// of a code-heavy page's cold render. The parse therefore emits escaped-plain
// blocks with data-hl markers, and the scheduled flush swaps the highlighted
// bytes into the DOM nodes and the memo entry, timeboxed across frames. A
// memo hit on a settled entry renders highlighted bytes directly; on a
// not-yet-flushed entry it re-emits the same markers, which the one pending
// flush covers.
// ---------------------------------------------------------------------------
const PROSE_PARSE_CACHE_CAP = 64;
const proseParseCache = new Map();

// The walk's input and output per body source, keyed on the same string the
// parse memo keys on (data-raw decodes back to it). The KaTeX walk is a pure
// function of the body's pre-walk HTML. A repeat message render (the session
// re-entry) therefore serves the walked bytes instead of re-running KaTeX
// over unchanged nodes. Same cap and recency rule as the parse cache; entries
// are strictly larger than their keys, so the cap bounds the pair together.
const PROSE_MATH_CACHE_CAP = 64;
const proseMathCache = new Map();

// `breaks` ends a line at every newline, as Slack, Discord and Feishu show a thread reply. That parse stays off the memo,
// which holds the bubbles' parse of the same text.
function renderProseMarkdown(text, breaks = false) {
  let html = breaks ? undefined : proseParseCache.get(text);
  if (html !== undefined) {
    proseParseCache.delete(text);
    proseParseCache.set(text, html);
    return html;
  }
  deferCodeHighlights = true;
  deferredBodyText = breaks ? null : text;
  try {
    html = marked.parse(fixNestedFences(text), breaks ? {breaks: true} : undefined);
  } finally {
    deferCodeHighlights = false;
  }
  if (!breaks) {
    proseParseCache.set(text, html);
    if (proseParseCache.size > PROSE_PARSE_CACHE_CAP) {
      proseParseCache.delete(proseParseCache.keys().next().value);
    }
  }
  scheduleCodeHighlightFlush();
  return html;
}

function scheduleCodeHighlightFlush(root) {
  // The turn-engine prerender post-processes detached fragments. A root handed
  // in here while records are pending joins the flush's sweep, so its markers
  // get the swap even before the fragment attaches.
  if (root && deferredBlocks.size) registerHighlightRoot(root);
  if (highlightFlushScheduled || !deferredBlocks.size) return;
  highlightFlushScheduled = true;
  const run = () => {
    highlightFlushScheduled = false;
    flushDeferredCodeHighlights();
  };
  // The rAF frame is the upgrade slot: the plain first paint is already on
  // screen, and the swap lands before the next one. setTimeout carries the
  // vm harnesses, which define no rAF.
  if (typeof requestAnimationFrame === 'function') requestAnimationFrame(run);
  else setTimeout(run, 0);
}

// Roots whose renders still carry unswapped markers. WeakRefs let a discarded
// render's tree be collected; the WeakSet dedupes repeated registrations of
// the same root.
var highlightRootRefs = new Set();
var highlightRootsSeen = new WeakSet();
var HIGHLIGHT_FLUSH_RETRY_MS = 250;
var HIGHLIGHT_FLUSH_MAX_ATTEMPTS = 120;

function registerHighlightRoot(root) {
  if (!root || highlightRootsSeen.has(root)) return;
  highlightRootsSeen.add(root);
  if (typeof WeakRef === 'function') highlightRootRefs.add(new WeakRef(root));
}

function flushDeferredCodeHighlights() {
  if (!deferredBlocks.size) return;
  if (!highlightReady()) {
    requestHighlight(scheduleCodeHighlightFlush);
    return;
  }
  // The flush swaps the highlighted bytes into every marker the document and
  // the registered roots still hold. The turn-engine prerenders atoms detached
  // and holds the fragment alive until the segment materializes, so a root
  // sweep settles the block before it ever attaches. The 8 ms timebox bounds
  // each pass's highlight work: highlightAuto on one block can exceed it, so
  // the deadline is checked between records. A record no sweep finds retries
  // on a bounded backoff (the attach can land much later, on a scroll) and
  // gives up after HIGHLIGHT_FLUSH_MAX_ATTEMPTS. The memo entry settles on the
  // first pass either way, so every later render serves the settled bytes.
  const deadline = performance.now() + 8;
  const roots = [];
  for (const ref of highlightRootRefs) {
    const root = ref.deref();
    if (root) roots.push(root);
    else highlightRootRefs.delete(ref);
  }
  for (const [id, rec] of deferredBlocks) {
    // The settled bytes build once per record, and the retries only re-sweep
    // for markers. A pass that finds none repeats up to
    // HIGHLIGHT_FLUSH_MAX_ATTEMPTS times. Re-running the block build and the
    // memo swap per pass would turn every bounded retry into that work again.
    // The memo swap rides the same first build: plainBlock embeds the record's
    // unique id, so a later pass can never find it again.
    if (rec.settledBlock === undefined) {
      // The deferred render kept the raw language, because no library existed to resolve it then.
      const lang = (rec.lang && hljs.getLanguage(rec.lang)) ? rec.lang : '';
      const run = () => (lang
        ? hljs.highlight(rec.code, { language: lang }).value
        : hljs.highlightAuto(rec.code).value);
      rec.highlighted = cachedHighlight(lang, rec.code, run);
      rec.settledBlock = codeBlockHtml(rec.displayLang, rec.isMarkdown, rec.highlighted, null);
      const cached = proseParseCache.get(rec.text);
      if (cached !== undefined && cached.includes(rec.plainBlock)) {
        // The replacer function keeps the highlighted bytes literal: String's
        // replacement string would read $$/$&/$`/$' patterns out of them.
        const settled = cached.replace(rec.plainBlock, () => rec.settledBlock);
        proseParseCache.set(rec.text, settled);
        // The walked pair holds the same plain block in both halves, because
        // the walk never touches code blocks. The same swap therefore keeps
        // the pair on the settled bytes and the next render born-walked.
        const memo = proseMathCache.get(rec.text);
        if (memo !== undefined) {
          proseMathCache.set(rec.text, {
            pre: memo.pre.includes(rec.plainBlock) ? memo.pre.replace(rec.plainBlock, () => rec.settledBlock) : memo.pre,
            walked: memo.walked.includes(rec.plainBlock) ? memo.walked.replace(rec.plainBlock, () => rec.settledBlock) : memo.walked,
          });
        }
      }
    }
    const selector = `code[data-hl="${id}"]`;
    let found = false;
    for (const el of document.querySelectorAll(selector)) {
      // Same wrap codeBlockHtml applied to the settled memo bytes: the DOM
      // write and the memo entry stay byte-identical.
      el.innerHTML = wrapWideCharsCached(rec.highlighted);
      el.removeAttribute('data-hl');
      found = true;
    }
    for (const root of roots) {
      for (const el of root.querySelectorAll(selector)) {
        el.innerHTML = wrapWideCharsCached(rec.highlighted);
        el.removeAttribute('data-hl');
        found = true;
      }
    }
    if (found) deferredBlocks.delete(id);
    else rec.attempts = (rec.attempts || 0) + 1;
    if (performance.now() >= deadline && deferredBlocks.size) {
      scheduleCodeHighlightFlush();
      return;
    }
  }
  let retry = false;
  for (const [id, rec] of deferredBlocks) {
    if ((rec.attempts || 0) >= HIGHLIGHT_FLUSH_MAX_ATTEMPTS) deferredBlocks.delete(id);
    else retry = true;
  }
  if (retry) {
    highlightFlushScheduled = true;
    setTimeout(() => {
      highlightFlushScheduled = false;
      flushDeferredCodeHighlights();
    }, HIGHLIGHT_FLUSH_RETRY_MS);
  }
}

// markdown-renderer.js loads before this file and calls this flush through its registration entry.
registerCodeHighlightFlush(scheduleCodeHighlightFlush);

// KaTeX auto-render can only transform text around its four configured
// delimiters, and every one of them starts with '$', '\(' or '\['. Marked
// never synthesizes those characters, and escapeHtml never adds or removes
// them, so a source carrying none of the three renders byte-identically
// without the walk. But character references decode when the browser parses
// the rendered HTML, so an entity-encoded delimiter initial also reaches the
// walk's text nodes. Any numeric reference, or a named reference of the four
// delimiter characters (dollar/bsol/lpar/lparen/lsqb/lbrack), forces the
// walk. A false walk is the safe direction.
const MATH_ENTITY_RE = /&(?:#[0-9]|#[xX][0-9a-fA-F]|dollar|bsol|lparen|lpar|lsqb|lbrack)/;

function hasMathDelimiter(text) {
  return text.indexOf('$') !== -1 || text.indexOf('\\(') !== -1 || text.indexOf('\\[') !== -1
    || MATH_ENTITY_RE.test(text);
}

// The four delimiter pairs and the tags the walk leaves alone. One object, because the walk runs either at the
// render that asked for it or once the renderer lands for a render that asked too early.
const CHAT_MATH_WALK = Object.freeze({
  delimiters: [
    {left: '$$', right: '$$', display: true},
    {left: '\\[', right: '\\]', display: true},
    {left: '\\(', right: '\\)', display: false},
    {left: '$', right: '$', display: false},
  ],
  ignoredTags: ['script', 'noscript', 'style', 'textarea', 'pre', 'code', 'option'],
  ignoredClasses: ['code-block'],
  // Stray dollar amounts ("$5 ... $10") render as red inline text instead of breaking the whole bubble.
  throwOnError: false,
});

// The math renderer's files, on the pinned KaTeX release. A message with no math never walks, so a page whose
// messages carry none never downloads them; the first message that does starts the three together.
const CHAT_MATH_FILES = Object.freeze({
  styles: ['https://cdn.jsdelivr.net/npm/katex@0.16.21/dist/katex.min.css'],
  scripts: [
    'https://cdn.jsdelivr.net/npm/katex@0.16.21/dist/katex.min.js',
    'https://cdn.jsdelivr.net/npm/katex@0.16.21/dist/contrib/auto-render.min.js',
  ],
});

let chatMathLoad = null;
// The first-use loaders (utils.js), which this module takes by registration: it loads before them.
let chatMathLoaders = null;
// The elements that asked for the walk before the renderer arrived. The walk runs on the element's own bytes, so a
// body re-rendered while it waited keeps one entry and walks its newest paint once.
const chatMathPending = new Set();

// The page's loaders for a feature's stylesheet and scripts. A queue that filled before the registration walks as
// soon as it lands.
function registerChatMathLoader(loadStyles, loadScripts) {
  chatMathLoaders = {loadStyles, loadScripts};
  if (chatMathPending.size) startChatMathDownload();
}

// One download for every waiting body. A failure drops the entry so the next math message retries it, and keeps the
// queue: those bodies are still on screen with their source, and the retry walks them.
function startChatMathDownload() {
  if (chatMathLoad !== null || chatMathLoaders === null || chatMathPending.size === 0) return chatMathLoad;
  chatMathLoad = Promise.all([
    chatMathLoaders.loadStyles('chat-math', CHAT_MATH_FILES.styles),
    chatMathLoaders.loadScripts('chat-math', CHAT_MATH_FILES.scripts),
  ]).then(walkChatMathQueue, (error) => {
    chatMathLoad = null;
    console.error('the math renderer did not load: ' + error.message);
  });
  return chatMathLoad;
}

// The walk replay: each element walks on the bytes it holds now.
function walkChatMathQueue() {
  const pending = Array.from(chatMathPending);
  chatMathPending.clear();
  for (const el of pending) renderChatMath(el);
}

function renderChatMath(el, sourceText) {
  // The walk's source: the streamed paint passes the draft text; message
  // renders fall to data-raw, the message's own source. An element with
  // neither (raw backend output) keeps the unconditional walk.
  const raw = typeof sourceText === 'string' ? sourceText : el.dataset && el.dataset.raw;
  if (typeof raw === 'string' && !hasMathDelimiter(raw)) return;
  // The streamed paint passes sourceText and its HTML grows every delta — the
  // eviction shape the parse memo already excludes it for — so it stays off
  // the cache below. Elements without innerHTML (the gate suite's
  // plain-object stubs) keep the direct walk.
  const pre = typeof sourceText === 'string' ? null : el.innerHTML;
  const cacheable = typeof raw === 'string' && typeof pre === 'string';
  const memo = cacheable ? proseMathCache.get(raw) : undefined;
  if (memo !== undefined) {
    // Born walked: the parse memo served the upgraded entry, so the element
    // already carries the walked bytes and even the swap is skipped. A plain
    // parse (the entry evicted and re-parsed, or the flush still pending)
    // swaps them in without a re-walk. A mismatch with both halves is foreign
    // markup, and falls through to the walk. A hit is a use: the same
    // refresh-on-hit recency rule the parse memo runs keeps the working set
    // resident.
    if (pre === memo.walked || pre === memo.pre) {
      proseMathCache.delete(raw);
      proseMathCache.set(raw, memo);
      if (pre === memo.pre) el.innerHTML = memo.walked;
      return;
    }
  }
  // The renderer travels until the first message that needs it. This element keeps its source until the walk
  // runs, which the download's arrival starts.
  if (typeof renderMathInElement !== 'function') {
    chatMathPending.add(el);
    startChatMathDownload();
    return;
  }
  renderMathInElement(el, CHAT_MATH_WALK);
  if (cacheable) {
    const walked = el.innerHTML;
    proseMathCache.set(raw, { pre, walked });
    if (proseMathCache.size > PROSE_MATH_CACHE_CAP) {
      proseMathCache.delete(proseMathCache.keys().next().value);
    }
    // The parse memo hands every later render of this body its HTML; serving
    // the walked bytes from it is what makes the next render born-walked. The
    // identity check keeps foreign markup — a body not rendered through the
    // parse memo — out of the parse entry.
    const parsed = proseParseCache.get(raw);
    if (parsed !== undefined && parsed === pre) {
      proseParseCache.set(raw, walked);
    }
  }
}

// The rendered-markdown modal this file opens; the overlay's backdrop and
// close button call it (the old worker-description reader was the other user).
function closeTextModal() {
  const overlay = document.getElementById('text-modal-overlay');
  if (overlay) overlay.style.display = 'none';
}

// highlight.js compiles each grammar on first use, ~100 ms across the pinned
// 36-language common build. The cost lands inside the first paint that
// highlights code: a streamed turn's paint, or a committed render's highlight
// flush. One idle auto-highlight over a prose-plus-fence snippet makes the
// scorer compile the grammars chat content exercises (prose, fenced code) in
// one pass, off the render path. A real block then pays only its own scoring.
// Idle-callback scheduling only: a setTimeout fallback would land
// this warm in the same timer queue the deferred highlight flush drives.
// Environments without requestIdleCallback (the render-test vm harnesses)
// compile each block on first paint.
//
// The warm starts only once the page is current (last-state.js dispatches
// charliebot:page-current when an open's catch-up ends). An idle callback that
// starts while an open is still in flight holds the main thread — 538 ms on
// the bench's slowed CPU, starting 33 ms after DOMContentLoaded — while the
// open's copy answer queues behind it, and the open pays its 1 s paint window
// to the warm: the bench's A × offline open read its copy answer only after
// the warm ended. The prose render paints code plain and flushes the highlight
// after the paint, so the warm costs the open nothing by starting later, and
// no open can complete before this script runs (markdown-renderer.js loads
// before last-state.js, which is the only dispatcher).
(function warmHighlighterAtIdle() {
  if (typeof requestIdleCallback !== 'function') return;
  if (typeof document !== 'object' || typeof document.addEventListener !== 'function') return;
  document.addEventListener('charliebot:page-current', function() {
    // The library loads only when a code block asks for it (highlight-lazy.js). A page without one at page-current
    // warms nothing, and its first flush pays the grammar compile.
    if (!highlightReady()) return;
    requestIdleCallback(function() {
      hljs.highlightAuto('Some prose line here.\n\n```\nconst x = 1;\n```\n\nMore prose follows.\n');
    }, { timeout: 2000 });
  }, { once: true });
})();
