const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const { readStatic, readPackageStatic, runIconModule } = require('./read_static');

const DIFF_COMMENTS_JS = readPackageStatic('features', 'diff_view', 'diff_comments.js');
const DIFF_TRAY_BAR_JS = readPackageStatic('features', 'diff_view', 'diff_tray_bar.js');
const COMMENT_POST_JS = readStatic('comment_post.js');
// The page loads utils.js before diff_comments.js, whose session picker reads expandSessionColumns there.
const UTILS_JS = readStatic('utils.js');

function makeElement() {
  return {
    _innerHTML: '',
    _listeners: {},
    children: [],
    className: '',
    dataset: {},
    disabled: false,
    style: {setProperty() {}},
    textContent: '',
    value: '',
    classList: {
      add() {},
      remove() {},
      contains() { return false; },
    },
    append(...children) {
      for (const child of children) this.appendChild(child);
    },
    appendChild(child) {
      this.children.push(child);
      child.parentNode = this;
      return child;
    },
    addEventListener(type, handler) {
      this._listeners[type] = handler;
    },
    setAttribute() {},
    querySelectorAll() { return []; },
    remove() {},
    get innerHTML() { return this._innerHTML; },
    set innerHTML(value) {
      this._innerHTML = String(value);
      if (value === '') this.children = [];
    },
  };
}

// The session routes the page reads: the list in its column form, one detail row, and a 404 for a missing session.
function sessionResponse(url) {
  if (url === '/api/sessions/?compact=1') {
    return {ok: true, status: 200, async json() {
      return {$encoded: {id: 'uuid-b64', updated_at: 'delta'}, id: [], name: [], updated_at: []};
    }};
  }
  if (url === '/api/sessions/named') {
    return {ok: true, status: 200, async json() {
      return {id: 'named', name: 'Named session', updated_at: '2026-01-02T00:00:00Z'};
    }};
  }
  if (url === '/api/sessions/missing') return {ok: false, status: 404, async json() { return null; }};
  throw new Error(`unexpected session fetch: ${url}`);
}

function loadDiffCommentsScript(fetched = [], search = '', respond = sessionResponse) {
  const head = makeElement();
  const body = makeElement();
  const output = makeElement();
  const window = {
    __cbdiffPage: {getComparison() { return null; }},
    location: {search},
    addEventListener() {},
    confirm() { return true; },
    setTimeout() {},
  };
  const document = {
    head,
    body,
    getElementById(id) {
      assert.equal(id, 'diff-output');
      return output;
    },
    createElement() { return makeElement(); },
    createTextNode(text) { return {textContent: text}; },
    addEventListener() {},
  };
  window.document = document;
  const context = {
    URLSearchParams,
    console,
    document,
    fetch: async (url) => {
      fetched.push(url);
      return respond(url);
    },
    setTimeout,
    window,
  };
  vm.createContext(context);
  runIconModule(context);
  vm.runInContext(COMMENT_POST_JS, context, {filename: 'comment_post.js'});
  vm.runInContext(UTILS_JS, context, {filename: 'utils.js'});
  vm.runInContext(DIFF_TRAY_BAR_JS, context, {filename: 'diff_tray_bar.js'});
  vm.runInContext(DIFF_COMMENTS_JS, context, {filename: 'diff_comments.js'});
  return window;
}

function context() {
  return {
    repo: '/workspace/example',
    base: 'main',
    head: 'feature',
    mode: 'three-dot',
    headSha: 'abcdef0123456789',
  };
}

test('buildBatchMessage emits the exact sorted batch scaffold', () => {
  const window = loadDiffCommentsScript();
  const build = window.__cbdcBuildBatchMessage;
  const cappedQuote = 'x'.repeat(405);
  const message = build(context(), [
    {
      filePath: 'z.js',
      side: 'old',
      startLine: 10,
      endLine: 10,
      quote: cappedQuote,
      comment: 'Keep this behavior',
      isSuggestion: false,
    },
    {
      filePath: 'a.js',
      side: 'new',
      startLine: 2,
      endLine: 3,
      quote: 'old\ncode',
      comment: '  replacement\n\nlast',
      isSuggestion: true,
    },
  ], 'Batch context');

  assert.equal(
    message,
    [
      '[Diff comments · /workspace/example · main..feature @ abcdef0] (2)',
      'overall: Batch context',
      '',
      '1. a.js:2-3 (new) [suggestion]',
      '   ▸ "old',
      '      code"',
      '   ↳ suggested replacement:',
      '        replacement',
      '      ',
      '      last',
      '',
      '2. z.js:10 (old)',
      `   ▸ "${'x'.repeat(400)}"`,
      '   ↳ Keep this behavior',
    ].join('\n')
  );
  assert.ok(message.indexOf('1. a.js') < message.indexOf('2. z.js'), 'entries sort by file path');
  assert.ok(message.includes('\n\n2. z.js'), 'entries have one blank line between them');
  assert.equal(message.includes('x'.repeat(401)), false, 'quotes are capped at 400 characters');
});

test('buildBatchMessage omits the overall line when it is empty', () => {
  const window = loadDiffCommentsScript();
  const message = window.__cbdcBuildBatchMessage(context(), [{
    filePath: 'a.js',
    side: 'new',
    startLine: 7,
    endLine: 7,
    quote: 'line',
    comment: 'Comment',
    isSuggestion: false,
  }], '   ');

  assert.equal(message.includes('overall:'), false);
  assert.ok(message.startsWith(
    '[Diff comments · /workspace/example · main..feature @ abcdef0] (1)\n\n1. a.js:7 (new)'
  ));
});

test('resolveTargetSession prioritizes the query param and falls back after a 404', () => {
  const window = loadDiffCommentsScript();
  const resolve = window.__cbdcResolveTargetSession;

  assert.equal(resolve('query-session', 'dropdown-session', 'found'), 'query-session');
  assert.equal(resolve('query-session', 'dropdown-session', 'loading'), null);
  assert.equal(resolve('query-session', 'dropdown-session', 'missing'), 'dropdown-session');
  assert.equal(resolve(null, 'dropdown-session', 'none'), 'dropdown-session');
});

test('loading the page fetches no session list, so a visit that comments nothing never loads the corpus', () => {
  const fetched = [];
  loadDiffCommentsScript(fetched);
  assert.deepEqual(fetched, []);
});

test('a URL that names a session resolves it alone, and the list loads only when the picker opens', async () => {
  const fetched = [];
  const window = loadDiffCommentsScript(fetched, '?session=named');
  await window.__cbdcLoadTarget();
  assert.deepEqual(fetched, ['/api/sessions/named']);

  const tray = window.document.body.children.find((node) => node.className === 'cbdc-tray');
  const picker = tray.children.find((node) => node.className === 'cbdc-target').children[1];
  picker._listeners.focus();
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.deepEqual(fetched, ['/api/sessions/named', '/api/sessions/?compact=1']);
});

test('a URL that names a missing session falls back to the list', async () => {
  const fetched = [];
  const window = loadDiffCommentsScript(fetched, '?session=missing');
  await window.__cbdcLoadTarget();
  assert.deepEqual(fetched, ['/api/sessions/missing', '/api/sessions/?compact=1']);
});

test('a failed session list load is retried by the next picker open', async () => {
  const fetched = [];
  let listCalls = 0;
  const window = loadDiffCommentsScript(fetched, '', (url) => {
    if (url !== '/api/sessions/?compact=1') return sessionResponse(url);
    listCalls += 1;
    if (listCalls === 1) return {ok: false, status: 500, async json() { return null; }};
    return sessionResponse(url);
  });
  await window.__cbdcLoadTarget();
  const tray = window.document.body.children.find((node) => node.className === 'cbdc-tray');
  const picker = tray.children.find((node) => node.className === 'cbdc-target').children[1];
  picker._listeners.focus();
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.deepEqual(fetched, ['/api/sessions/?compact=1', '/api/sessions/?compact=1']);
});

test('a failed named-session load is retried by the next pending comment', async () => {
  const fetched = [];
  let namedCalls = 0;
  const window = loadDiffCommentsScript(fetched, '?session=named', (url) => {
    if (url !== '/api/sessions/named') return sessionResponse(url);
    namedCalls += 1;
    if (namedCalls === 1) return {ok: false, status: 500, async json() { return null; }};
    return sessionResponse(url);
  });
  await window.__cbdcLoadTarget();
  await window.__cbdcLoadTarget();
  assert.deepEqual(fetched, ['/api/sessions/named', '/api/sessions/named']);
});

test('mostRecentSessionId chooses the latest updated session', () => {
  const window = loadDiffCommentsScript();
  assert.equal(window.__cbdcMostRecentSessionId([
    {id: 'older', updated_at: '2026-01-01T00:00:00Z'},
    {id: 'newer', updated_at: '2026-02-01T00:00:00Z'},
  ]), 'newer');
  assert.equal(window.__cbdcMostRecentSessionId([]), null);
});

test('mostRecentSessionId reads epoch minutes from the column form and an ISO string from a detail row', () => {
  const window = loadDiffCommentsScript();
  // The listing's column rows carry updated_at as epoch minutes, and a query session's detail row carries an ISO
  // string. Reading the minutes as a date string would drop both to zero and pick the list's first row instead.
  assert.equal(window.__cbdcMostRecentSessionId([
    {id: 'older', updated_at: 29_566_074},
    {id: 'newer', updated_at: 29_566_090},
    {id: 'iso', updated_at: '2025-10-17T06:42:38Z'},
  ]), 'newer');
});

test('the pending tray folds to one line: Show list opens it, Hide list folds it, and an empty tray folds', () => {
  const window = loadDiffCommentsScript();
  const bar = window.__cbdcTrayBar;
  const tray = makeElement();
  let toggles = 0;
  const head = bar.mountHeader(makeElement(), () => { toggles += 1; });
  const button = head.children[1];
  const label = () => button.children[1].textContent;

  bar.sync(tray, 1);
  assert.equal(tray.dataset.cbdcMode, 'collapsed');
  assert.equal(label(), 'Show list');

  button._listeners.click();
  assert.equal(toggles, 1, 'Show list reports the toggle so an open editor is cleared of the tray');
  bar.sync(tray, 1);
  assert.equal(tray.dataset.cbdcMode, 'expanded');
  assert.equal(label(), 'Hide list');

  button._listeners.click();
  bar.sync(tray, 1);
  assert.equal(tray.dataset.cbdcMode, 'collapsed', 'Hide list folds the list again');

  button._listeners.click();
  bar.sync(tray, 0);
  assert.equal(tray.dataset.cbdcMode, 'collapsed', 'an empty tray folds, so the next comment shows one line');
});
