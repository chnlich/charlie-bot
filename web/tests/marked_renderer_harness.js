// ---------------------------------------------------------------------------
// Marked harness shared by the chat markdown vm tests and the stream
// collectors. It loads the page's vendored marked build and renderer — import
// them instead of restating them.
// ---------------------------------------------------------------------------
const vm = require('node:vm');

const { runIconModule, FOR_YOU_RULE, loadScripts, readVendorScript } = require('./lib/static_sources');
const { buildRendererContext } = require('./renderer_vm_context');

// The marked build the page serves. A collector passes its CHECKOUT's web/ directory.
function readMarked(webRoot) {
  return readVendorScript('marked', webRoot);
}

// Load the REAL markdown-renderer.js against the REAL marked in a shared vm
// context, mirroring the browser page order. the marked build defines the global
// marked first, then markdown-renderer.js registers its renderer + tokenizer
// via marked.use. The renderer-context base stubs the non-marked globals
// (console, hljs, document): markdown-renderer.js touches hljs and document,
// and the marked build logs its error paths through console. A caller-passed
// hljs replaces the stub so tests can count or shape highlight calls.
async function loadRendererContext(hljs) {
  const markedSrc = readMarked();
  const context = buildRendererContext();
  if (hljs) context.hljs = hljs;
  vm.createContext(context);
  vm.runInContext(markedSrc, context, { filename: 'marked.min.js' });
  // The page's load order: math-scanner.js defines the mathSpan global the
  // renderer's math tokenizer reads.
  loadScripts(context, ['math-scanner.js']);
  loadScripts(context, ['markdown-renderer.js']);
  return context;
}

// The marked object of that same load, for tests that only parse.
async function loadRenderer(hljs) {
  return (await loadRendererContext(hljs)).marked;
}

// The same marked build with no repo renderer loaded, so its tokenizer is
// pristine stock: the control for tokenizer comparisons against loadRenderer().
async function loadStockMarked() {
  const markedSrc = readMarked();
  const context = { console };
  vm.createContext(context);
  vm.runInContext(markedSrc, context, { filename: 'marked.min.js' });
  return context.marked;
}

// One streaming paint over a loadRendererContext() context, the exact parse
// window usage.js's paintStreamDraft opens: streamPaintCodeTokens filled by
// parseStreamDraft's own token walk and closed after.
function paint(context, draft) {
  context.streamPaintCodeTokens = [];
  const html = context.parseStreamDraft(context.fixNestedFences(draft));
  context.streamPaintCodeTokens = null;
  return html;
}

// The REAL paintStreamDraft (usage.js) over the real renderer, with the chat
// seam it reads loaded in page order: namespace, then shared
// (thinkingToggleHtml, shouldAutoScroll), then scroll (restoreBottomPin).
// opts.document supplies the streaming-msg / streaming-content / messages
// elements the paint looks up; the caller installs an engine as
// Chat.activeTurnEngineFor's answer to drive the follow decision.
async function loadStreamPaintContext(opts) {
  const o = opts || {};
  const markedSrc = readMarked();
  const context = buildRendererContext();
  if (o.document) context.document = o.document;
  vm.createContext(context);
  vm.runInContext(markedSrc, context, { filename: 'marked.min.js' });
  loadScripts(context, ['math-scanner.js', 'markdown-renderer.js']);
  runIconModule(context);
  loadScripts(context, ['chat/namespace.js']);
  context.FOR_YOU_RULE = FOR_YOU_RULE;
  loadScripts(context, ['chat/shared.js', 'chat/scroll.js', 'usage.js']);
  return context;
}

module.exports = {
  readMarked,
  loadRenderer,
  loadRendererContext,
  loadStockMarked,
  paint,
  loadStreamPaintContext,
};
