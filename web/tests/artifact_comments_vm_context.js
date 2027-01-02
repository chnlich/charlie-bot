// ---------------------------------------------------------------------------
// One home for the vm scaffold both artifact-comments suites load the real
// scripts into. Every option exists only where the two suites genuinely
// diverge. A member the scripts read but the harness lacks throws inside the
// vm and fails the loading test (same contract as artifact_comments_dom_stub).
// ---------------------------------------------------------------------------

const vm = require('node:vm');
const {TextEncoder} = require('node:util');

const { readPackageStatic, readArtifactCommentsParts, runIconModule, loadScripts } = require('./lib/static_sources');
const { makeElement } = require('./artifact_comments_dom_stub');
const { NoopObserver } = require('./lib/dom_vm');

const ARTIFACT_COMMENTS_PARTS = readArtifactCommentsParts();
const FORK_COUNTS_JS = readPackageStatic('features', 'artifacts', 'fork-counts.js');

function loadArtifactCommentsContext(opts = {}) {
  const listeners = [];
  let requestSequence = 0;
  const window = {
    location: {pathname: opts.pathname, hash: opts.hash || ''},
    innerWidth: opts.innerWidth !== undefined ? opts.innerWidth : 1024,
    innerHeight: 768,
    addEventListener(type, handler, options) {
      listeners.push({target: 'window', type, handler, options});
    },
    removeEventListener(type, handler) {
      const index = listeners.findIndex((listener) =>
        listener.target === 'window' && listener.type === type && listener.handler === handler);
      if (index !== -1) listeners.splice(index, 1);
    },
    setTimeout() {},
    clearTimeout() {},
    // A test sets marginLeftPx, marginRightPx or paddingRightPx to the value the page's own CSS gives the element; the fake has
    // no auto margins.
    getComputedStyle(el) {
      return {
        display: el.display || 'block',
        marginLeft: el.marginLeftPx || '0px',
        marginRight: el.marginRightPx || '0px',
        paddingRight: el.paddingRightPx || '0px',
      };
    },
    // The one media query the layer reads is the hover check. A device hovers unless a test names a touch device.
    matchMedia(query) {
      if (query !== '(hover: hover)') throw new Error(`the harness has no answer for the media query ${query}`);
      return {matches: opts.hover !== false, media: query};
    },
  };
  // Every tray refresh reflows the rail on the next frame. A synchronous frame keeps that callback on the same tick
  // as the triggering call.
  window.requestAnimationFrame = (fn) => { fn(); return 0; };
  window.self = window;
  window.parent = opts.framed ? (opts.parent || {}) : window;
  // The server's inline tag, reproduced by the tests that own a session identity.
  if (opts.serverSessionId !== undefined) window.__cbcServerSessionId = opts.serverSessionId;

  const head = makeElement();
  const body = makeElement();
  for (const child of opts.bodyChildren || []) {
    body.appendChild(child);
  }
  // documentElement rides along so tests can assert the layer never writes it.
  const documentElement = makeElement();
  documentElement.tagName = 'HTML';
  documentElement.clientWidth = window.innerWidth;
  // Not enumerable, so a test that lists the root's written properties sees only the properties the layer sets.
  Object.defineProperty(documentElement.style, 'setProperty', {
    value: (name, value) => { documentElement.style[name] = String(value); },
  });
  const document = {
    documentElement,
    head,
    body,
    images: [],
    createElement() {
      return makeElement();
    },
    addEventListener(type, handler, options) {
      listeners.push({target: 'document', type, handler, options});
    },
    removeEventListener(type, handler) {
      const index = listeners.findIndex((listener) =>
        listener.target === 'document' && listener.type === type && listener.handler === handler);
      if (index !== -1) listeners.splice(index, 1);
    },
    querySelectorAll(selector) {
      return body.querySelectorAll(selector);
    },
    querySelector(selector) {
      return body.querySelectorAll(selector)[0] || null;
    },
  };

  const context = {
    window,
    document,
    console: opts.console || console,
    // The comment-order sort reads both direction bits. The comments suite's
    // old context carried only FOLLOWING, so a PRECEDING mask bit read as
    // undefined and fell through. nodePreceding stays off there to preserve
    // that exact fall-through.
    Node: opts.nodePreceding
        ? {DOCUMENT_POSITION_FOLLOWING: 4, DOCUMENT_POSITION_PRECEDING: 2}
        : {DOCUMENT_POSITION_FOLLOWING: 4},
    // Every page reads its kept Ask now answers once it is on screen; the stub's server keeps none.
    fetch: function (url, init) {
      if (String(url).startsWith('/api/artifacts/page-ask?')) {
        return Promise.resolve({ok: true, status: 200, json: () => Promise.resolve({records: [], open: []})});
      }
      if (!opts.fetch) throw new Error('fetch should not run while loading artifact-comments.js');
      return opts.fetch(url, init);
    },
    crypto: {randomUUID: () => `artifact-comment-request-${++requestSequence}`},
    TextEncoder,
    // The pending-send store a Send writes; no suite reads it here.
    localStorage: {getItem: () => null, setItem: () => {}, removeItem: () => {}},
    // The rail's stack is observed in a browser. The stub never reports a size change: a test drives each reflow.
    ResizeObserver: NoopObserver,
    MutationObserver: NoopObserver,
    // The stub page is on screen and online as soon as it loads, so the read that waits for both runs at once.
    IntersectionObserver: class {
      constructor(callback) { this.callback = callback; }
      observe(target) { this.callback([{isIntersecting: true, target}]); }
      disconnect() {}
    },
    navigator: {onLine: true},
    // Timers run at once unless a suite supplies its own clock, as the pick undo tests do.
    setTimeout: opts.setTimeout || ((callback) => { callback(); return 1; }),
    clearTimeout: opts.clearTimeout || (() => {}),
  };
  if (opts.sessionStorage !== undefined) {
    context.sessionStorage = opts.sessionStorage;
  }
  vm.createContext(context);
  runIconModule(context);
  loadScripts(context, ['chat/pending-send.js', 'comment_post.js', 'reply_shortcuts.js']);
  vm.runInContext(FORK_COUNTS_JS, context, {filename: 'fork-counts.js'});
  for (const part of ARTIFACT_COMMENTS_PARTS) vm.runInContext(part.source, context, {filename: part.name});
  return {context, window, head, body, documentElement, listeners};
}

module.exports = {loadArtifactCommentsContext};
