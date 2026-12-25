const assert = require('node:assert/strict');
const test = require('node:test');

const {
  dockOf, stackOf, findChildByClass, shortcutButtons, shortcutButton, makeElement, clickElement, addBlockComment,
  flushPromises,
} = require('./artifact_comments_dom_stub');

const {loadArtifactCommentsContext} = require('./artifact_comments_vm_context');
const {createStorage} = require('./lib/dom_vm');
const {HEADING_11_12, REC_TEXT, Q1_TEXT, makeFork, makeForkPage} = require('./artifact_fork_fixture');
const {mulberry32} = require('./mulberry32');
const {jsonResponse} = require('./lib/fetch_mock');

const SESSION_270_PLAN_PATH =
  '/absolute_filepath/data/home/user/.charliebot/sessions/session-270/artifacts/plan.html';
const PATH_SESSION_PLAN_PATH =
  '/absolute_filepath/data/home/user/.charliebot/sessions/path-session/artifacts/plan.html';

function makeTextNode(text) {
  return {nodeType: 3, textContent: text};
}

// Build a block element that directly owns `text`, with optional child elements.
function makeBlock(text, {display = 'block', childNodes = []} = {}) {
  const el = makeElement();
  el.display = display;
  el.childNodes = text ? [makeTextNode(text), ...childNodes] : childNodes.slice();
  for (const child of el.childNodes) {
    if (child.nodeType === 1) child.parentElement = el;
  }
  return el;
}

function loadArtifactCommentsScript(pathname, framed = false, opts = {}) {
  const {context, window, head, body, documentElement, listeners} = loadArtifactCommentsContext({
    pathname,
    hash: opts.hash,
    innerWidth: opts.innerWidth,
    hover: opts.hover,
    setTimeout: opts.setTimeout,
    clearTimeout: opts.clearTimeout,
    framed,
    parent: opts.parent,
    serverSessionId: opts.serverSessionId,
    bodyChildren: opts.bodyChildren,
    sessionStorage: opts.sessionStorage,
    console: opts.console,
    fetch: opts.fetch,
    syncRaf: true,
  });
  return {context, window, head, body, documentElement, listeners};
}

// Records every fetch and answers that session's two endpoints: the name
// lookup and the chat POST target the tray sends to.
function sessionFetchStub(calls, sessionId, sessionName) {
  return async (url, options = {}) => {
    calls.push({url, method: options.method || 'GET'});
    if (url === '/api/sessions/' + sessionId) {
      return jsonResponse({name: sessionName});
    }
    if (url === '/api/chat/' + sessionId + '/message') {
      return jsonResponse({}, 202);
    }
    throw new Error('Unexpected fetch: ' + url);
  };
}

const FETCH_OK = async () => (jsonResponse({name: 'S'}));

function seedDraft(pathname, entries) {
  const artifactPath = decodeURIComponent(String(pathname || '').replace(/%2F/gi, '/'));
  const key = 'cbc-draft:' + artifactPath;
  const data = JSON.stringify(entries.map((e) => ({
    kind: e.kind || 'block',
    quote: String(e.quote == null ? '' : e.quote),
    context: String(e.context == null ? '' : e.context),
    comment: String(e.comment == null ? '' : e.comment),
  })));
  const storage = createStorage();
  storage.setItem(key, data);
  return storage;
}

test('resolveSessionId resolves the injected server session id and ignores the URL path', () => {
  // The pathname carries a different id on purpose: session identity is owned by the
  // server-injected value, never by the URL shape.
  const pathName = '/absolute_filepath/data/home/user/.charliebot/sessions/WRONG/artifacts/x.html';
  const {window} = loadArtifactCommentsScript(pathName, false, {serverSessionId: 'RIGHT'});
  const resolve = window.__cbcResolveSessionId;

  assert.equal(resolve(''), 'RIGHT');
});

test('resolveSessionId returns null with no injected id and no hash, ignoring the URL path', () => {
  // This assertion fails if a path parser is kept as a fallback: the path says WRONG,
  // and the resolved id must be null rather than WRONG.
  const pathName = '/absolute_filepath/data/home/user/.charliebot/sessions/WRONG/artifacts/x.html';
  const {window} = loadArtifactCommentsScript(pathName);
  const resolve = window.__cbcResolveSessionId;

  assert.equal(resolve(''), null);
});

test('resolveSessionId prefers a valid cbsession hash over the injected server session id', () => {
  const pathName = PATH_SESSION_PLAN_PATH;
  const {window} = loadArtifactCommentsScript(pathName, false, {
    hash: '#cbsession=view-session',
    serverSessionId: 'path-session',
  });
  const resolve = window.__cbcResolveSessionId;

  assert.equal(resolve('#cbsession=view-session'), 'view-session');
  assert.equal(resolve('#cbsession=%20view-session%20'), 'view-session');
});

test('resolveSessionId falls back to the injected id for malformed cbsession hashes', () => {
  const pathName = '/absolute_filepath/data/home/user/.charliebot/sessions/WRONG/artifacts/x.html';
  const {window} = loadArtifactCommentsScript(pathName, false, {serverSessionId: 'RIGHT'});
  const resolve = window.__cbcResolveSessionId;

  assert.equal(resolve('#cbsession='), 'RIGHT');
  assert.equal(resolve('#cbsession=%20'), 'RIGHT');
  assert.equal(resolve('#cbsession=bad%2Fsession'), 'RIGHT');
});

test('batch tray labels and POST target use the hash session when it resolves', async () => {
  const calls = [];
  const pathName = PATH_SESSION_PLAN_PATH;
  const {body} = loadArtifactCommentsScript(pathName, false, {
    hash: '#cbsession=view-session',
    innerWidth: 1400,
    fetch: sessionFetchStub(calls, 'view-session', 'Viewing Session'),
  });

  const shortcutBtn = shortcutButton(body, 'Improve');
  clickElement(shortcutBtn);
  await flushPromises(3);

  const tray = findChildByClass(stackOf(body), '__cbc-tray');
  const header = findChildByClass(tray, '__cbc-tray-header');
  const actions = findChildByClass(tray, '__cbc-tray-actions');
  const sendBtn = findChildByClass(actions, '__cbc-tray-send');
  assert.equal(header.textContent, 'Pending (1) \u2192 Viewing Session');
  assert.equal(sendBtn.textContent, 'Send 1 \u2192 Viewing Session');

  clickElement(sendBtn);
  await flushPromises(5);
  assert.ok(calls.some((call) => call.url === '/api/chat/view-session/message' && call.method === 'POST'));
});

test('hash session name 404 falls back to the injected server session id', async () => {
  const calls = [];
  const pathName = PATH_SESSION_PLAN_PATH;
  const {body} = loadArtifactCommentsScript(pathName, false, {
    hash: '#cbsession=missing-session',
    serverSessionId: 'server-session',
    innerWidth: 1400,
    console: {warn() {}, error() {}},
    fetch: async (url, options = {}) => {
      calls.push({url, method: options.method || 'GET'});
      if (url === '/api/sessions/missing-session') {
        return {ok: false, status: 404};
      }
      if (url === '/api/sessions/server-session') {
        return jsonResponse({name: 'Server Session'});
      }
      if (url === '/api/chat/server-session/message') {
        return jsonResponse({}, 202);
      }
      throw new Error('Unexpected fetch: ' + url);
    },
  });

  const shortcutBtn = shortcutButton(body, 'Improve');
  clickElement(shortcutBtn);
  await flushPromises(5);

  const tray = findChildByClass(stackOf(body), '__cbc-tray');
  const header = findChildByClass(tray, '__cbc-tray-header');
  const actions = findChildByClass(tray, '__cbc-tray-actions');
  const sendBtn = findChildByClass(actions, '__cbc-tray-send');
  assert.equal(header.textContent, 'Pending (1) \u2192 Server Session');
  assert.equal(sendBtn.textContent, 'Send 1 \u2192 Server Session');

  clickElement(sendBtn);
  await flushPromises(5);
  assert.ok(calls.some((call) => call.url === '/api/chat/server-session/message' && call.method === 'POST'));
  assert.equal(calls.some((call) => call.url === '/api/chat/missing-session/message'), false);
});

test('artifact comments script stays inert inside frames', () => {
  const {window, head, listeners} = loadArtifactCommentsScript(
    SESSION_270_PLAN_PATH,
    true
  );

  assert.equal(window.__cbcExtractSessionIdFromPath, undefined);
  assert.equal(window.__cbcResolveSessionId, undefined);
  assert.equal(window.__cbcBuildBatchMessage, undefined);
  assert.equal(window.__cbcBuildTrayItem, undefined);
  assert.equal(window.__cbcFindBlock, undefined);
  assert.equal(head.children.length, 0);
  assert.equal(listeners.length, 0);
});

test('buildBatchMessage combines pending comments into one numbered message', () => {
  const {window} = loadArtifactCommentsScript(
    SESSION_270_PLAN_PATH
  );

  const buildBatchMessage = window.__cbcBuildBatchMessage;
  assert.equal(typeof buildBatchMessage, 'function');

  const entries = [
    {quote: 'First quoted block text', context: 'Risks', comment: 'Looks risky'},
    {quote: 'Second quoted block text', context: 'Plan', comment: 'Add a step'},
  ];

  const message = buildBatchMessage(entries);

  assert.ok(message.includes('[Artifact comments \u00B7 '), 'header prefix');
  assert.ok(message.includes('] (2)'), 'header count');
  assert.ok(message.includes('1. \u25B8 Risks \u203A "First quoted block text"'), 'first numbered entry');
  assert.ok(message.includes('2. \u25B8 Plan \u203A "Second quoted block text"'), 'second numbered entry');
  assert.ok(message.includes('\u21B3 Looks risky'), 'first comment marker');
  assert.ok(message.includes('\u21B3 Add a step'), 'second comment marker');
});

test('buildBatchMessage preserves newline quote and comment content', () => {
  const artifactPath = SESSION_270_PLAN_PATH;
  const {window} = loadArtifactCommentsScript(artifactPath);
  const buildBatchMessage = window.__cbcBuildBatchMessage;
  const entries = [
    {
      quote: 'Checklist bullet\nRun fenced and gate hung.',
      context: 'Risks',
      comment: 'Comment on checklist row',
    },
    {
      quote: 'Second quoted block text',
      context: 'Plan',
      comment: 'First line\nsecond line',
    },
  ];

  const message = buildBatchMessage(entries);

  assert.equal(
    message,
    [
      '[Artifact comments \u00B7 ' + artifactPath + '] (2)',
      '',
      '1. \u25B8 Risks \u203A "Checklist bullet',
      '   Run fenced and gate hung."',
      '   \u21B3 Comment on checklist row',
      '',
      '2. \u25B8 Plan \u203A "Second quoted block text"',
      '   \u21B3 First line',
      '   second line',
    ].join('\n')
  );
  assert.equal(
    message.split('\n').filter((line) => line.trimStart().startsWith('\u21B3 ')).length,
    entries.length
  );
});

test('buildBatchMessage renders no-quote Improve entries with context only', () => {
  const artifactPath = SESSION_270_PLAN_PATH;
  const {window} = loadArtifactCommentsScript(artifactPath);
  const buildBatchMessage = window.__cbcBuildBatchMessage;
  const entries = [
    {
      kind: 'improve',
      quote: '',
      context: 'Improve',
      comment: 'Think from scratch, how to improve this?',
    },
  ];

  const message = buildBatchMessage(entries);

  assert.equal(
    message,
    [
      '[Artifact comments \u00B7 ' + artifactPath + '] (1)',
      '',
      '1. \u25B8 Improve',
      '   \u21B3 Think from scratch, how to improve this?',
    ].join('\n')
  );
});

function loadFindBlock() {
  const {window} = loadArtifactCommentsScript(
    SESSION_270_PLAN_PATH
  );
  assert.equal(typeof window.__cbcFindBlock, 'function');
  return window.__cbcFindBlock;
}

test('findBlock returns a block div that owns its own text', () => {
  const findBlock = loadFindBlock();
  const block = makeBlock('Hello world');
  assert.equal(findBlock(block), block);
});

test('findBlock skips a pure wrapper whose direct children are only blocks + whitespace', () => {
  const findBlock = loadFindBlock();
  const inner = makeBlock('Inner text');
  const wrapper = makeBlock('', {childNodes: [makeTextNode('\n  '), inner, makeTextNode('\n')]});
  const owner = makeBlock('Owner text', {childNodes: [wrapper]});

  // Hovering the wrapper itself: it owns no text, so the climb continues to the owner.
  assert.equal(findBlock(wrapper), owner);
});

test('findBlock climbs from an inline span that owns text to the nearest owning block', () => {
  const findBlock = loadFindBlock();
  const span = makeBlock('inline fragment', {display: 'inline'});
  const block = makeBlock('Block text', {childNodes: [span]});

  assert.equal(findBlock(span), block);
});

test('findBlock keeps a td commentable even when it contains a display:block child (regression)', () => {
  const findBlock = loadFindBlock();
  const small = makeBlock('note', {display: 'block'});
  const td = makeBlock('KR text', {display: 'table-cell', childNodes: [small]});

  assert.equal(findBlock(td), td);
  // The display:block <small> owns its own text, so it is independently commentable.
  assert.equal(findBlock(small), small);
});

test('findBlock returns pre for nested code and td for blank-area target in a code-only table cell', () => {
  const findBlock = loadFindBlock();
  const code = makeBlock('git status --short', {display: 'inline'});
  const pre = makeBlock('', {childNodes: [code]});
  pre.tagName = 'PRE';
  const td = makeBlock('', {display: 'table-cell', childNodes: [pre]});
  td.tagName = 'TD';

  assert.equal(findBlock(code), pre);
  assert.equal(findBlock(pre), pre);
  assert.equal(findBlock(td), td);
});

test('findBlock still returns pre and li blocks that own text', () => {
  const findBlock = loadFindBlock();
  const pre = makeBlock('code line');
  const li = makeBlock('list item');

  assert.equal(findBlock(pre), pre);
  assert.equal(findBlock(li), li);
});

test('resolveEntryDraft returns default comment lines when no draft override', () => {
  const {window} = loadArtifactCommentsScript(
    SESSION_270_PLAN_PATH
  );

  const resolveEntryDraft = window.__cbcResolveEntryDraft;
  assert.equal(typeof resolveEntryDraft, 'function');

  const entry = {quote: 'quoted text', context: 'Context', comment: 'comment text'};
  const draft = resolveEntryDraft(entry);
  assert.equal(draft.reference, 'Context › "quoted text"');
  assert.equal(draft.answer, 'comment text');
});

function cssRule(styleText, selector) {
  const start = styleText.indexOf(selector + '{');
  assert.notEqual(start, -1, selector + ' rule exists');
  const end = styleText.indexOf('}', start);
  assert.notEqual(end, -1, selector + ' rule closes');
  return styleText.slice(start, end + 1);
}

test('tray item layout keeps controls in normal flow beside bounded preview text', () => {
  const {window, head} = loadArtifactCommentsScript(
    SESSION_270_PLAN_PATH
  );
  const buildTrayItem = window.__cbcBuildTrayItem;
  assert.equal(typeof buildTrayItem, 'function');

  const entry = {
    quote: 'A very long quote '.repeat(20),
    context: 'Context',
    comment: 'A very long outbound comment preview '.repeat(30),
  };
  const item = buildTrayItem(0, entry);

  assert.equal(item.className, '__cbc-tray-item');
  assert.equal(item.children.length, 1);
  const main = item.children[0];
  assert.equal(main.className, '__cbc-tray-item-main');
  assert.equal(main.children.length, 2);

  const body = main.children[0];
  const controls = main.children[1];
  assert.equal(body.className, '__cbc-tray-item-body');
  assert.equal(controls.className, '__cbc-tray-item-controls');
  assert.deepEqual(
    controls.children.map((child) => child.className),
    ['__cbc-tray-remove', '__cbc-tray-edit-btn']
  );

  const draft = body.querySelector('.__cbc-tray-item-comment');
  assert.ok(draft, 'draft preview exists in the text column');
  assert.equal(draft.textContent, entry.comment);

  const styleText = head.children[0].textContent;
  assert.match(cssRule(styleText, '.__cbc-tray-item-main'), /display:flex/);
  assert.match(cssRule(styleText, '.__cbc-tray-item-body'), /min-width:0/);
  assert.doesNotMatch(cssRule(styleText, '.__cbc-tray-item-comment'), /-webkit-line-clamp/);
  assert.match(cssRule(styleText, '.__cbc-tray-item-comment'), /overflow-wrap:anywhere/);
  assert.doesNotMatch(cssRule(styleText, '.__cbc-tray-edit-btn'), /position:absolute/);
  assert.doesNotMatch(cssRule(styleText, '.__cbc-tray-remove'), /position:absolute/);

  const quoteRule = cssRule(styleText, '.__cbc-tray-item-quote');
  const commentRule = cssRule(styleText, '.__cbc-tray-item-comment');
  for (const token of ['line-clamp', 'max-height', 'nowrap', 'text-overflow']) {
    assert.doesNotMatch(quoteRule, new RegExp(token), 'quote rule omits ' + token);
    assert.doesNotMatch(commentRule, new RegExp(token), 'comment rule omits ' + token);
  }
  assert.match(quoteRule, /overflow-wrap:anywhere/, 'quote rule still wraps long words');
});

test('tray item rule refuses to shrink so cards keep natural height and the list scrolls', () => {
  const {head} = loadArtifactCommentsScript(
    SESSION_270_PLAN_PATH
  );
  const styleText = head.children[0].textContent;
  const itemRule = cssRule(styleText, '.__cbc-tray-item');
  assert.match(itemRule, /flex-shrink:0/, 'tray item carries a no-shrink declaration');
  const listRule = cssRule(styleText, '.__cbc-tray-list');
  assert.match(listRule, /max-height:320px/, 'list keeps the 320px cap');
  assert.match(listRule, /overflow:auto/, 'list keeps overflow:auto so it scrolls');
});

// ---------------------------------------------------------------------------
// Panel review marker guard change (C3)
// ---------------------------------------------------------------------------

test('comment tray activates inside a framed page when the fragment carries the panel marker', () => {
  const {window, head, listeners} = loadArtifactCommentsScript(
    SESSION_270_PLAN_PATH,
    true,
    {hash: '#cbsession=session-270&cbpanel=1'}
  );

  // The path parser is gone on both sides; identity comes from the injected id or the hash.
  assert.equal(window.__cbcExtractSessionIdFromPath, undefined);
  assert.equal(typeof window.__cbcResolveSessionId, 'function');
  assert.equal(typeof window.__cbcBuildBatchMessage, 'function');
  assert.equal(typeof window.__cbcBuildTrayItem, 'function');
  assert.equal(typeof window.__cbcFindBlock, 'function');
  assert.ok(head.children.length > 0, 'styles are installed');
  assert.ok(listeners.length > 0, 'listeners are installed');
});

test('comment tray stays inactive inside a framed page without the panel marker', () => {
  const {window, head, listeners} = loadArtifactCommentsScript(
    SESSION_270_PLAN_PATH,
    true,
    {hash: '#cbsession=session-270'}
  );

  assert.equal(window.__cbcExtractSessionIdFromPath, undefined);
  assert.equal(window.__cbcResolveSessionId, undefined);
  assert.equal(window.__cbcBuildBatchMessage, undefined);
  assert.equal(head.children.length, 0);
  assert.equal(listeners.length, 0);
});

test('comment tray is active when not framed regardless of marker (unchanged)', () => {
  const {window, head} = loadArtifactCommentsScript(
    SESSION_270_PLAN_PATH,
    false
  );

  // The session id comes from the server-injected global or the #cbsession= fragment;
  // the URL path is never read for it.
  assert.equal(window.__cbcExtractSessionIdFromPath, undefined);
  assert.equal(typeof window.__cbcResolveSessionId, 'function');
  assert.ok(head.children.length > 0, 'styles are installed');
});

test('resolveSessionId extracts the session from a fragment with the panel marker', () => {
  const pathName = PATH_SESSION_PLAN_PATH;
  const {window} = loadArtifactCommentsScript(pathName, false, {
    hash: '#cbsession=marker-session&cbpanel=1',
  });
  const resolve = window.__cbcResolveSessionId;

  assert.equal(resolve('#cbsession=marker-session&cbpanel=1'), 'marker-session');
});

test('resolveSessionId still extracts the session from a plain cbsession fragment without marker', () => {
  const pathName = PATH_SESSION_PLAN_PATH;
  const {window} = loadArtifactCommentsScript(pathName);
  const resolve = window.__cbcResolveSessionId;

  assert.equal(resolve('#cbsession=plain-session'), 'plain-session');
});

// ---------------------------------------------------------------------------
// Framed live-target routing: when embedded in the plan panel, the tray must
// POST to window.parent.planPanel.currentSessionId() (the live active session)
// whenever it returns a truthy value. Otherwise it falls back to the
// artifact-URL-derived session. The displayed label must always agree with the
// POST target.
// ---------------------------------------------------------------------------

function pendingTrayParts(body) {
  const shortcutBtn = shortcutButton(body, 'Improve');
  clickElement(shortcutBtn);
  const tray = findChildByClass(stackOf(body), '__cbc-tray');
  return {
    header: findChildByClass(tray, '__cbc-tray-header'),
    sendBtn: findChildByClass(findChildByClass(tray, '__cbc-tray-actions'), '__cbc-tray-send'),
  };
}

// The label the tray shows and the session it POSTs to follow the section rule
// above. Keep the two checks and the send together, so a test cannot drift one
// without the other.
async function expectTrayPostsTo(body, calls, sessionId, sessionName, postMessage) {
  const {header, sendBtn} = pendingTrayParts(body);
  await flushPromises(5);
  assert.equal(header.textContent, 'Pending (1) \u2192 ' + sessionName);
  assert.equal(sendBtn.textContent, 'Send 1 \u2192 ' + sessionName);

  clickElement(sendBtn);
  await flushPromises(5);
  assert.ok(calls.some((call) => call.url === '/api/chat/' + sessionId + '/message' && call.method === 'POST'),
    postMessage);
}

test('the side pane keeps the child item target while the parent session is active', async () => {
  const calls = [];
  const {body, window} = loadArtifactCommentsScript(PATH_SESSION_PLAN_PATH, true, {
    hash: '#cbsession=child&cbpanel=1',
    parent: {planPanel: {currentSessionId: () => 'parent'}},
    innerWidth: 1400,
    fetch: sessionFetchStub(calls, 'child', 'Child'),
  });
  window.frameElement = {id: 'side-pane-frame'};
  await expectTrayPostsTo(body, calls, 'child', 'Child', 'the child receives the answer');
});

test('framed tray POSTs to the live parent session when it differs from the artifact-URL session', async () => {
  const calls = [];
  const pathName = PATH_SESSION_PLAN_PATH;
  const {body} = loadArtifactCommentsScript(pathName, true, {
    hash: '#cbsession=path-session&cbpanel=1',
    parent: {planPanel: {currentSessionId: () => 'live-session'}},
    innerWidth: 1400,
    fetch: sessionFetchStub(calls, 'live-session', 'Live Session'),
  });

  await expectTrayPostsTo(body, calls, 'live-session', 'Live Session',
    'POST targets the live parent session');
  assert.equal(calls.some((call) => call.url === '/api/chat/path-session/message'), false,
    'POST does not target the stale artifact-URL session');
});

test('framed tray falls back to the artifact session when window.parent.planPanel is absent', async () => {
  const calls = [];
  const pathName = PATH_SESSION_PLAN_PATH;
  const {body} = loadArtifactCommentsScript(pathName, true, {
    hash: '#cbsession=path-session&cbpanel=1',
    // No opts.parent → window.parent is the bare {} from the harness default.
    innerWidth: 1400,
    fetch: sessionFetchStub(calls, 'path-session', 'Path Session'),
  });

  await expectTrayPostsTo(body, calls, 'path-session', 'Path Session',
    'POST falls back to the artifact-URL session');
});

test('framed tray falls back to the artifact session when currentSessionId throws', async () => {
  const calls = [];
  const pathName = PATH_SESSION_PLAN_PATH;
  const {body} = loadArtifactCommentsScript(pathName, true, {
    hash: '#cbsession=path-session&cbpanel=1',
    parent: {planPanel: {currentSessionId: () => { throw new Error('cross-window boom'); }}},
    innerWidth: 1400,
    console: {warn() {}, error() {}, log() {}},
    fetch: sessionFetchStub(calls, 'path-session', 'Path Session'),
  });

  await expectTrayPostsTo(body, calls, 'path-session', 'Path Session',
    'POST falls back when the live accessor throws');
});

test('framed tray falls back to the artifact session when currentSessionId returns a falsy value', async () => {
  const calls = [];
  const pathName = PATH_SESSION_PLAN_PATH;
  const {body} = loadArtifactCommentsScript(pathName, true, {
    hash: '#cbsession=path-session&cbpanel=1',
    parent: {planPanel: {currentSessionId: () => null}},
    innerWidth: 1400,
    fetch: sessionFetchStub(calls, 'path-session', 'Path Session'),
  });

  await expectTrayPostsTo(body, calls, 'path-session', 'Path Session',
    'POST falls back when the live accessor returns null');
});

// ---------------------------------------------------------------------------
// Shortcut buttons: one per page row of the shortcut table, in two rows; each deduped on its own kind
// ---------------------------------------------------------------------------

function loadWithShortcuts(width = 1024, fetch = FETCH_OK) {
  return loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    innerWidth: width,
    serverSessionId: 'session-270',
    console: {warn() {}, error() {}},
    fetch,
  });
}

function trayItemCount(body) {
  const tray = findChildByClass(stackOf(body), '__cbc-tray');
  const list = findChildByClass(tray, '__cbc-tray-list');
  return list.children.filter((child) => child.className === '__cbc-tray-item').length;
}

test('shortcut tray shows two rows: Rewrite, Consolidate, Explain above Improve, Shorten, Verify', () => {
  const {body} = loadWithShortcuts();
  const rows = findChildByClass(stackOf(body), '__cbc-shortcuts').children;

  assert.deepEqual(rows.map((row) => row.children.map((button) => button.textContent).join(',')),
    ['Rewrite,Consolidate,Explain', 'Improve,Shorten,Verify']);
  for (const button of shortcutButtons(body)) {
    assert.ok(button.title.length > 0, 'button carries its sentence as the tooltip');
    assert.equal(button.attributes['aria-label'], button.title);
  }
});

test('the tray shows every page row of the shortcut table, and no row that names no page', () => {
  const {body, context} = loadWithShortcuts();
  // A plain copy: the table's arrays come from the vm context's realm, which deepEqual would reject.
  const onPage = JSON.parse(JSON.stringify(
    context.REPLY_SHORTCUTS.filter((row) => row.page !== undefined).map((row) => row.label)));

  assert.deepEqual(shortcutButtons(body).map((button) => button.textContent).sort(), onPage.sort());
});

test('each shortcut dedups on its own kind without blocking the other shortcuts', () => {
  const {body} = loadWithShortcuts(800);
  const improve = shortcutButton(body, 'Improve');
  const shorten = shortcutButton(body, 'Shorten');
  const verify = shortcutButton(body, 'Verify');

  clickElement(shorten);
  clickElement(shorten);
  assert.equal(trayItemCount(body), 1, 'a second Shorten click is a no-op');

  clickElement(verify);
  clickElement(improve);
  assert.equal(trayItemCount(body), 3, 'all three shortcuts coexist in one batch');

  clickElement(verify);
  clickElement(improve);
  assert.equal(trayItemCount(body), 3, 'repeat clicks stay deduped per kind');
});

test('a Rewrite click queues one entry, and Send posts it as the sentence beneath the name Rewrite', async () => {
  const posted = [];
  const fetch = async (url, options = {}) => {
    if (url === '/api/chat/session-270/message') {
      posted.push(JSON.parse(options.body).content);
      return jsonResponse({}, 202);
    }
    return jsonResponse({name: 'S'});
  };
  const {body, context} = loadWithShortcuts(1024, fetch);
  const rewrite = shortcutButton(body, 'Rewrite');

  clickElement(rewrite);
  clickElement(rewrite);
  assert.equal(trayItemCount(body), 1, 'a second Rewrite click adds nothing');

  const tray = findChildByClass(stackOf(body), '__cbc-tray');
  await flushPromises(5);
  clickElement(findChildByClass(findChildByClass(tray, '__cbc-tray-actions'), '__cbc-tray-send'));
  await flushPromises(5);

  const sentence = context.REPLY_SHORTCUTS.find((row) => row.kind === 'rewrite').page;
  assert.equal(posted.length, 1, 'one message');
  assert.equal(posted[0].split('\n').slice(2).join('\n'), `1. ▸ Rewrite\n   ↳ ${sentence}`);
});

// ---------------------------------------------------------------------------
// stackCards: pure greedy placement for the anchored comment gutter (part 1).
// Four properties must hold jointly: order preserved, no overlap, never floats
// up, and exact when uncontested. "no overlap" and "order preserved" are driven
// with 200 randomised anchor/height sets; the property is asserted, never a
// pixel literal.
// ---------------------------------------------------------------------------

function loadStackCards() {
  const {window} = loadArtifactCommentsScript(
    SESSION_270_PLAN_PATH
  );
  assert.equal(typeof window.__cbcStackCards, 'function', 'stackCards is exported');
  return window.__cbcStackCards;
}

function randomisedSets(rng, sets) {
  const out = [];
  for (let s = 0; s < sets; s++) {
    const n = 1 + Math.floor(rng() * 8);
    const anchors = [];
    const heights = [];
    for (let i = 0; i < n; i++) {
      anchors.push(Math.floor(rng() * 1000));
      heights.push(1 + Math.floor(rng() * 200));
    }
    const gap = Math.floor(rng() * 20);
    out.push({anchors, heights, gap});
  }
  return out;
}

function sortByAnchor(anchors, heights) {
  const pairs = anchors.map((a, i) => [a, heights[i]]).sort((x, y) => x[0] - y[0]);
  return {
    sortedAnchors: pairs.map((p) => p[0]),
    sortedHeights: pairs.map((p) => p[1]),
  };
}

test('stackCards preserves ascending-anchor order over 200 randomised sets', () => {
  const stackCards = loadStackCards();
  const rng = mulberry32(20260728);
  for (const {anchors, heights, gap} of randomisedSets(rng, 200)) {
    const tops = stackCards(anchors, heights, gap);
    // Output is in ascending-anchor order, so placed tops are non-decreasing.
    for (let i = 1; i < tops.length; i++) {
      assert.ok(tops[i] >= tops[i - 1], 'tops non-decreasing: ' + JSON.stringify({anchors, tops}));
    }
  }
});

test('stackCards prevents overlap over 200 randomised sets', () => {
  const stackCards = loadStackCards();
  const rng = mulberry32(20260729);
  for (const {anchors, heights, gap} of randomisedSets(rng, 200)) {
    const tops = stackCards(anchors, heights, gap);
    const {sortedHeights} = sortByAnchor(anchors, heights);
    for (let i = 1; i < tops.length; i++) {
      assert.ok(
        tops[i] >= tops[i - 1] + sortedHeights[i - 1] + gap,
        'no overlap: ' + JSON.stringify({anchors, heights, gap, tops})
      );
    }
  }
});

test('stackCards never floats a card above its own anchor', () => {
  const stackCards = loadStackCards();
  const rng = mulberry32(20260730);
  for (const {anchors, heights, gap} of randomisedSets(rng, 200)) {
    const tops = stackCards(anchors, heights, gap);
    const {sortedAnchors} = sortByAnchor(anchors, heights);
    for (let i = 0; i < tops.length; i++) {
      assert.ok(tops[i] >= sortedAnchors[i], 'top >= anchor: ' + JSON.stringify({anchors, tops, i}));
    }
  }
});

test('stackCards places an uncontested card exactly at its anchor', () => {
  const stackCards = loadStackCards();
  // Deterministic sanity: well-separated anchors never collide, so every card
  // lands on its own anchor (the "exact when uncontested" property, not a pixel
  // literal). Compared via JSON because the array is created inside the vm
  // context and has a different prototype than the test's outer Array.
  const detAnchors = [100, 500, 900];
  const detTops = stackCards(detAnchors, [40, 40, 40], 10);
  assert.equal(JSON.stringify(detTops), JSON.stringify(detAnchors));
  // Randomised: any card that does not collide with the previous lands on its anchor.
  const rng = mulberry32(20260731);
  for (const {anchors, heights, gap} of randomisedSets(rng, 200)) {
    const tops = stackCards(anchors, heights, gap);
    const {sortedAnchors, sortedHeights} = sortByAnchor(anchors, heights);
    for (let i = 1; i < tops.length; i++) {
      if (sortedAnchors[i] >= tops[i - 1] + sortedHeights[i - 1] + gap) {
        assert.equal(tops[i], sortedAnchors[i], 'uncontested at anchor: ' + JSON.stringify({anchors, heights, gap, tops, i}));
      }
    }
  }
});

// ---------------------------------------------------------------------------
// fitColumn: the margin column's pure fit, exported as window.__cbcFitColumn alongside __cbcStackCards.
// Properties are asserted over seeded randomised sets, never pixel literals.
// Adjacent pairs stay at least gap apart, and the last card lies wholly inside
// the band. The cap only ever raises a card, and the chosen width fits with a
// gap on both sides and lands in [240,300]. The width never narrows as the
// window widens. fitColumn's input contract is the document-space stack in
// sorted anchor order, with bands large enough for the anchored regime (band >=
// total).
// ---------------------------------------------------------------------------

function loadFitColumn() {
  const {window} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH);
  assert.equal(typeof window.__cbcStackCards, 'function', 'stackCards is exported');
  assert.equal(typeof window.__cbcFitColumn, 'function', 'fitColumn is exported');
  return {
    stackCards: window.__cbcStackCards,
    fitColumn: window.__cbcFitColumn,
  };
}

// Anchored-regime inputs: anchors and heights sorted together into anchor
// order, a band at least as tall as the whole stack, and any scroll offset.
function randomisedAnchoredSets(rng, sets) {
  const out = [];
  for (let s = 0; s < sets; s++) {
    const {anchors, heights, gap} = randomisedSets(rng, 1)[0];
    const {sortedAnchors, sortedHeights} = sortByAnchor(anchors, heights);
    let total = 0;
    for (let i = 0; i < sortedHeights.length; i++) total += sortedHeights[i] + (i ? gap : 0);
    out.push({
      anchors: sortedAnchors,
      heights: sortedHeights,
      gap,
      band: total + Math.floor(rng() * 400),
      scrolled: Math.floor(rng() * 2000) - 500,
    });
  }
  return out;
}

test('fitColumn keeps every adjacent pair at least gap apart over 300 randomised sets', () => {
  const {stackCards, fitColumn} = loadFitColumn();
  const rng = mulberry32(20260732);
  for (const {anchors, heights, gap, band, scrolled} of randomisedAnchoredSets(rng, 300)) {
    const docTops = stackCards(anchors, heights, gap);
    const tops = fitColumn(docTops, heights, gap, band, scrolled);
    for (let i = 1; i < tops.length; i++) {
      assert.ok(
        tops[i] >= tops[i - 1] + heights[i - 1] + gap - 1e-9,
        'adjacent pair kept >= gap apart: ' + JSON.stringify({anchors, heights, gap, band, scrolled, tops, i})
      );
    }
  }
});

test('fitColumn leaves the last card wholly inside the band over 300 randomised sets', () => {
  const {stackCards, fitColumn} = loadFitColumn();
  const rng = mulberry32(20260733);
  for (const {anchors, heights, gap, band, scrolled} of randomisedAnchoredSets(rng, 300)) {
    const docTops = stackCards(anchors, heights, gap);
    const tops = fitColumn(docTops, heights, gap, band, scrolled);
    const last = tops.length - 1;
    // The cap makes room from the bottom edge. There is deliberately no floor
    // on the top edge: an anchor scrolled above the band takes its card with it.
    assert.ok(
      tops[last] + heights[last] <= band + 1e-9,
      'last card bottom inside the band: ' + JSON.stringify({anchors, heights, gap, band, scrolled, tops})
    );
  }
});

test('fitColumn only ever raises a card, never lowers it, over 300 randomised sets', () => {
  const {stackCards, fitColumn} = loadFitColumn();
  const rng = mulberry32(20260734);
  for (const {anchors, heights, gap, band, scrolled} of randomisedAnchoredSets(rng, 300)) {
    const docTops = stackCards(anchors, heights, gap);
    const tops = fitColumn(docTops, heights, gap, band, scrolled);
    for (let i = 0; i < tops.length; i++) {
      assert.ok(
        tops[i] <= docTops[i] - scrolled + 1e-9,
        'the cap never pushed a card down: ' + JSON.stringify({anchors, heights, gap, band, scrolled, docTops, tops, i})
      );
    }
  }
});

test('fitColumn keeps the r7 regression input at least gap apart (no floor guard)', () => {
  const {stackCards, fitColumn} = loadFitColumn();
  // r7 pinned the top card to 0 here and drove it 42px into its neighbour;
  // fitColumn must have no floor guard, and adding one reintroduces that bug.
  const tops = fitColumn(stackCards([-50, 5], [100, 50], 8), [100, 50], 8, 600, 0);
  assert.ok(
    tops[1] - (tops[0] + 100) >= 8,
    'the two cards stay at least gap apart: tops=' + JSON.stringify(tops)
  );
});

// ---------------------------------------------------------------------------
// comment-gutter: at >=1360px the rail is a right-hand column, and its gutter holds the anchored cards
// beside their blocks. Unanchored entries stay in the tray list in either mode.
// ---------------------------------------------------------------------------

function fireResize(listeners) {
  for (const l of listeners) {
    if (l.target === 'window' && l.type === 'resize') l.handler();
  }
}

test('the rail is a right column in a wide window and the bottom strip in a narrow one', async () => {
  const block = makeBlock('anchored section');
  block.getBoundingClientRect = () => ({left: 0, top: 200, right: 640, bottom: 250, width: 640, height: 50});
  const {window, body, documentElement, listeners} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren: [block],
    innerWidth: 1400,
    serverSessionId: 'session-270',
    fetch: FETCH_OK,
  });
  addBlockComment(body, listeners, block, 'cmt');
  await flushPromises(3);
  const dock = dockOf(body);
  const gutter = findChildByClass(body, '__cbc-gutter');
  assert.equal(dock.classList.contains('__cbc-dock-side'), true, 'a 1400 px window takes the side');
  assert.equal(documentElement.style['--cbc-rail-w'], '320px', 'the side rail reserves its column');
  assert.equal(documentElement.style['--cbc-rail-h'], '0px', 'the side rail reserves no strip');
  assert.equal(gutter.style.left, (1400 - 320 + 12) + 'px', 'the anchored column sits inside the rail');
  assert.equal(gutter.style.width, '296px', 'the anchored column is the rail less its padding');

  window.innerWidth = 1300;
  // A strip's layout height is fractional; the body must end exactly where the strip begins.
  dock.getBoundingClientRect = () => ({left: 0, top: 500.5, right: 1300, bottom: 754.7, width: 1300, height: 254.2});
  fireResize(listeners);
  assert.equal(dock.classList.contains('__cbc-dock-bottom'), true, 'a 1300 px window takes the bottom strip');
  assert.equal(documentElement.style['--cbc-rail-w'], '0px', 'the strip reserves no column');
  assert.equal(documentElement.style['--cbc-rail-h'], '254.2px', 'the strip reserves its exact layout height');
  assert.equal(gutter.style.display, 'none', 'the strip has no column');
});

test('the rail writes no inline style of the artifact: only its own nodes and the rail properties', async () => {
  const block = makeBlock('anchored section');
  block.getBoundingClientRect = () => ({left: 0, top: 200, right: 640, bottom: 250, width: 640, height: 50});
  const {window, body, documentElement, listeners} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren: [block],
    innerWidth: 1400,
    serverSessionId: 'session-270',
    fetch: FETCH_OK,
  });
  addBlockComment(body, listeners, block, 'cmt');
  await flushPromises(3);
  window.innerWidth = 1300;
  fireResize(listeners);
  assert.deepEqual(Object.keys(body.style), [], 'the body carries no inline style of the layer');
  assert.deepEqual(Object.keys(block.style), [], 'an artifact block carries no inline style of the layer');
  assert.deepEqual(Object.keys(documentElement.style).sort(),
    ['--cbc-body-ml', '--cbc-body-mr', '--cbc-body-pr', '--cbc-rail-h', '--cbc-rail-w'],
    'the root carries only the rail properties and the body box properties');
});

test('an ultra-wide window leaves a centred 860 px page where its own CSS puts it', async () => {
  const block = makeBlock('anchored section');
  block.getBoundingClientRect = () => ({left: 0, top: 200, right: 640, bottom: 250, width: 640, height: 50});
  const {body, documentElement, listeners} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren: [block],
    innerWidth: 5120,
    serverSessionId: 'session-270',
    fetch: FETCH_OK,
  });
  // The page's own `margin: 2em auto` centres an 860 px column: its left edge is (5120 - 860) / 2.
  body.getBoundingClientRect = () => ({left: 2130, top: 0, right: 2990, bottom: 700, width: 860, height: 700});
  body.marginLeftPx = '2130px';
  fireResize(listeners);
  await flushPromises(3);
  assert.equal(documentElement.style['--cbc-body-ml'], '2130px',
    'the comment layer keeps the content\'s left edge where the page centres it');
  assert.equal(documentElement.style['--cbc-body-mr'], '360px', 'the right strip is the rail width plus the trigger strip');
});

test('a narrow window moves the page left only by the part that the right strip covers', async () => {
  const block = makeBlock('anchored section');
  block.getBoundingClientRect = () => ({left: 0, top: 200, right: 640, bottom: 250, width: 640, height: 50});
  const {body, documentElement, listeners} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren: [block],
    innerWidth: 1400,
    serverSessionId: 'session-270',
    fetch: FETCH_OK,
  });
  // A 1400 px window centres the 1160 px column at left 120. The strip takes 360 px, so the column's right edge (1280)
  // runs 240 px past the strip's edge (1040). The free margin beside it is 120 px, so the page moves left by those
  // 120 px and no more: its left margin reaches 0, and the rest of the overlap is left to the body's width.
  body.getBoundingClientRect = () => ({left: 120, top: 0, right: 1280, bottom: 700, width: 1160, height: 700});
  body.marginLeftPx = '120px';
  fireResize(listeners);
  await flushPromises(3);
  assert.equal(documentElement.style['--cbc-body-ml'], '0px',
    'the page moves left by its free margin (120 px) and no further');
  assert.equal(documentElement.style['--cbc-body-mr'], '360px', 'the strip keeps its full width');
});

// The strip holds the comment trigger, which appears only on hover. A touch device reserves none, so its page keeps
// the full width; a device that hovers keeps the strip inside the body as right padding.
test('a touch device gives the page its full width, and a hovering device keeps the trigger room inside it', async () => {
  const touchBlock = makeBlock('touch section');
  touchBlock.getBoundingClientRect = () => ({left: 0, top: 200, right: 375, bottom: 250, width: 375, height: 50});
  const touch = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren: [touchBlock],
    innerWidth: 411,
    hover: false,
    serverSessionId: 'session-270',
    fetch: FETCH_OK,
  });
  touch.body.getBoundingClientRect = () => ({left: 0, top: 0, right: 411, bottom: 700, width: 411, height: 700});
  fireResize(touch.listeners);
  await flushPromises(3);
  assert.equal(touch.documentElement.style['--cbc-body-mr'], '0px', 'a touch device reserves no margin');
  assert.equal(touch.documentElement.style['--cbc-body-pr'], '0px', 'a touch device adds no padding');
  const touchMouseover = touch.listeners.find((l) => l.target === 'document' && l.type === 'mouseover').handler;
  touchMouseover({target: touchBlock});
  const touchTrigger = findChildByClass(touch.body, '__cbc-trigger');
  assert.ok(!touchTrigger || touchTrigger.style.display !== 'flex', 'a touch device shows no trigger');

  const hoverBlock = makeBlock('hover section');
  hoverBlock.getBoundingClientRect = () => ({left: 0, top: 200, right: 375, bottom: 250, width: 375, height: 50});
  const hover = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren: [hoverBlock],
    innerWidth: 411,
    serverSessionId: 'session-270',
    fetch: FETCH_OK,
  });
  hover.body.getBoundingClientRect = () => ({left: 0, top: 0, right: 411, bottom: 700, width: 411, height: 700});
  fireResize(hover.listeners);
  await flushPromises(3);
  assert.equal(hover.documentElement.style['--cbc-body-mr'], '0px', 'the bottom strip reserves no margin');
  assert.equal(hover.documentElement.style['--cbc-body-pr'], '40px',
    'a hovering device keeps the 40 px trigger room as right padding');
});

test('the comment trigger sits in the strip beside the page, level with its block', () => {
  const block = makeBlock('a commentable paragraph');
  block.getBoundingClientRect = () => ({left: 40, top: 200, right: 640, bottom: 250, width: 600, height: 50});
  const {body, listeners} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren: [block],
    innerWidth: 1400,
    serverSessionId: 'session-270',
    fetch: FETCH_OK,
  });
  body.getBoundingClientRect = () => ({left: 0, top: 0, right: 680, bottom: 700, width: 680, height: 700});
  const mouseover = listeners.find((l) => l.target === 'document' && l.type === 'mouseover').handler;
  mouseover({target: block});
  const trigger = findChildByClass(body, '__cbc-trigger');
  const left = parseFloat(trigger.style.left);
  assert.equal(trigger.style.display, 'flex', 'hovering a block shows the trigger');
  assert.ok(left >= 680 && left + 34 <= 680 + 40, 'the trigger sits in the strip the page leaves at its right edge');
  assert.equal(trigger.style.top, '204px', 'the trigger is level with the top of its block');
});

test('in the bottom strip the trigger sits inside the body\'s right padding, clear of text and scroll bar', () => {
  const block = makeBlock('a commentable paragraph');
  block.getBoundingClientRect = () => ({left: 40, top: 200, right: 640, bottom: 250, width: 600, height: 50});
  const {body, listeners} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren: [block],
    innerWidth: 964,
    serverSessionId: 'session-270',
    fetch: FETCH_OK,
  });
  // The body's border box reaches the window's right edge; a 15 px scroll bar leaves the scroll area at 949.
  body.getBoundingClientRect = () => ({left: 0, top: 0, right: 964, bottom: 700, width: 964, height: 700});
  body.clientWidth = 949;
  const mouseover = listeners.find((l) => l.target === 'document' && l.type === 'mouseover').handler;
  mouseover({target: block});
  const trigger = findChildByClass(body, '__cbc-trigger');
  const left = parseFloat(trigger.style.left);
  assert.equal(trigger.style.display, 'flex', 'hovering a block shows the trigger');
  assert.ok(left >= 909 && left + 34 <= 949,
    'the trigger sits in the 40 px strip inside the body, left of the scroll bar');
  assert.equal(trigger.style.top, '204px', 'the trigger is level with the top of its block');
});

test('the anchored column gives its card to the tray list when the rail has no band', async () => {
  const block = makeBlock('anchored section');
  block.getBoundingClientRect = () => ({left: 0, top: 200, right: 640, bottom: 250, width: 640, height: 50});
  const {body, listeners} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren: [block],
    innerWidth: 1400,
    serverSessionId: 'session-270',
    fetch: FETCH_OK,
  });
  addBlockComment(body, listeners, block, 'cmt');
  await flushPromises(3);

  const stack = findChildByClass(dockOf(body), '__cbc-stack');
  const gutter = findChildByClass(body, '__cbc-gutter');
  const trayList = body.querySelector('.__cbc-tray-list');
  assert.equal(gutter.children.length, 1, 'the card sits in the column while the rail leaves a band');

  // A stack that fills the rail leaves the column no band: the card moves to the tray list, which the rail
  // itself scrolls to, instead of being clipped into a few pixels.
  stack.getBoundingClientRect = () => ({left: 0, top: 12, right: 296, bottom: 710, width: 296, height: 698});
  fireResize(listeners);
  assert.equal(gutter.style.display, 'none', 'the column yields');
  assert.equal(gutter.children.length, 0, 'the column holds no card');
  assert.equal(trayList.children.length, 1, 'the card is in the tray list');

  // The band returns: the card goes back to its column.
  stack.getBoundingClientRect = () => ({left: 0, top: 400, right: 296, bottom: 710, width: 296, height: 310});
  fireResize(listeners);
  assert.equal(gutter.style.display, '', 'the column returns');
  assert.equal(gutter.children.length, 1, 'the card is back in the column');
  assert.equal(trayList.children.length, 0, 'the tray list is empty again');
});

// The side rail needs 1360 px: it keeps the text 1000 px beside it. Below that the rail is the bottom strip, the
// body reaches the window's right edge, and the trigger's room is the body's own right padding on a hovering
// device. A resize across the threshold ends in the same layout as a fresh load and keeps the draft.
test('the side rail starts at 1360 px; the bottom strip keeps the draft through resizes', async () => {
  const block = makeBlock('anchored section');
  block.getBoundingClientRect = () => ({left: 0, top: 200, right: 640, bottom: 250, width: 640, height: 50});
  const {window, body, documentElement, listeners} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren: [block],
    innerWidth: 964,
    sessionStorage: createStorage(),
    serverSessionId: 'session-270',
    fetch: FETCH_OK,
  });
  body.getBoundingClientRect = () => ({left: 0, top: 0, right: 964, bottom: 700, width: 964, height: 700});
  body.clientWidth = 949;
  addBlockComment(body, listeners, block, 'cmt');
  await flushPromises(3);
  const dock = dockOf(body);
  const gutter = findChildByClass(body, '__cbc-gutter');
  const trayList = body.querySelector('.__cbc-tray-list');
  const railMode = () => (dock.classList.contains('__cbc-dock-side') ? 'side' : 'bottom');
  const draftCount = () => window.__cbcLoadDraft(SESSION_270_PLAN_PATH).length;

  assert.equal(railMode(), 'bottom', 'a 964 px window takes the bottom strip');
  assert.equal(documentElement.style['--cbc-body-mr'], '0px', 'the body reaches the window\'s right edge');
  assert.equal(documentElement.style['--cbc-body-pr'], '40px', 'the trigger room is right padding inside the body');
  assert.equal(gutter.children.length, 0, 'the strip has no column');
  assert.equal(trayList.children.length, 1, 'the anchored card sits in the tray list');
  assert.equal(draftCount(), 1, 'the comment is drafted');

  window.innerWidth = 1359;
  fireResize(listeners);
  await flushPromises(2);
  assert.equal(railMode(), 'bottom', '1359 px still takes the bottom strip');
  assert.equal(draftCount(), 1, 'the draft survives the resize to 1359 px');

  window.innerWidth = 1360;
  fireResize(listeners);
  await flushPromises(2);
  assert.equal(railMode(), 'side', '1360 px takes the side rail');
  assert.equal(documentElement.style['--cbc-rail-w'], '320px', 'the side rail reserves its column');
  assert.equal(documentElement.style['--cbc-body-mr'], '360px', 'the side rail keeps rail plus trigger strip');
  assert.equal(gutter.children.length, 1, 'the anchored card moves to the column');
  assert.equal(trayList.children.length, 0, 'the tray list holds no anchored card');
  assert.equal(draftCount(), 1, 'the draft survives the resize up');

  window.innerWidth = 964;
  fireResize(listeners);
  await flushPromises(2);
  assert.equal(railMode(), 'bottom', 'back under the threshold takes the strip again');
  assert.equal(documentElement.style['--cbc-body-mr'], '0px');
  assert.equal(documentElement.style['--cbc-body-pr'], '40px');
  assert.equal(gutter.children.length, 0, 'the card returns to the tray list');
  assert.equal(trayList.children.length, 1);
  assert.equal(draftCount(), 1, 'the draft survives the resize down');
});

test('gutter cards are positioned by the stackCards pure function (render glue)', async () => {
  // Colliding anchors force stackCards to push cards apart; raw anchors would not match.
  const tops = [100, 110, 120];
  const blocks = tops.map((t) => {
    const b = makeBlock('section at ' + t);
    b.getBoundingClientRect = () => ({left: 0, top: t, right: 640, bottom: t + 50, width: 640, height: 50});
    return b;
  });
  const {window, head, body, listeners} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren: blocks,
    innerWidth: 1400,
    serverSessionId: 'session-270',
    fetch: FETCH_OK,
  });
  const stackCards = window.__cbcStackCards;
  const gap = window.__cbcGutterGap;

  for (const b of blocks) addBlockComment(body, listeners, b, 'cmt');
  await flushPromises(3);

  const gutter = body.children.find((c) => c.className === '__cbc-gutter');
  assert.ok(gutter, 'gutter is installed in gutter mode');
  const cards = gutter.children.filter((c) => c.className === '__cbc-tray-item');
  assert.equal(cards.length, blocks.length, 'one gutter card per anchored entry');

  const anchors = blocks.map((b) => b.getBoundingClientRect().top + (window.scrollY || 0));
  const heights = cards.map((c) => c.offsetHeight);
  const expected = stackCards(anchors, heights, gap);
  for (let i = 0; i < cards.length; i++) {
    assert.equal(cards[i].style.top, expected[i] + 'px', 'card ' + i + ' top is the stackCards output');
  }

  const styleText = head.children[0].textContent;
  const gutterCardRule = cssRule(styleText, '.__cbc-gutter .__cbc-tray-item');
  assert.doesNotMatch(gutterCardRule, /max-height/, 'gutter cards never cap their own height');
  assert.doesNotMatch(gutterCardRule, /overflow:hidden/, 'gutter cards never clip their own content');
});

// ---------------------------------------------------------------------------
// Re-anchor, hover, and click affordances (comment-gutter part 2b)
// ---------------------------------------------------------------------------

// Seeds `drafts` against the session-270 plan page, then loads the script
// there: sessionStorage carries the drafts, `children` are the body nodes the
// re-anchor pass scans, and fetch is FETCH_OK.
function loadWithDrafts(drafts, children) {
  return loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    sessionStorage: seedDraft(SESSION_270_PLAN_PATH, drafts),
    bodyChildren: children,
    // These fixtures exercise the anchored column, which the rail shows only in its side layout.
    innerWidth: 1400,
    fetch: FETCH_OK,
  });
}

// A block 640px wide at `top`: the anchor the gutter's cards are placed against.
function rectAt(top) {
  return () => ({left: 0, top, right: 640, bottom: top + 40, width: 640, height: 40});
}

test('re-anchor hit: restores el and marks the block when quote matches', () => {
  const block = makeBlock('Unique commentable text for reanchor hit');
  block.getBoundingClientRect = rectAt(200);
  const {body} = loadWithDrafts(
    [{kind: 'block', quote: 'Unique commentable text for reanchor hit', context: '', comment: 'test comment'}],
    [block]);
  assert.equal(block.classList.contains('__cbc-marked'), true, 'block carries __cbc-marked after re-anchor');
  const gutter = findChildByClass(body, '__cbc-gutter');
  assert.ok(gutter, 'gutter is active in gutter mode');
  assert.ok(gutter.children.length > 0, 'anchored card is placed in the gutter');
});

test('re-anchor miss: entry stays unanchored, no block is marked, nothing throws', () => {
  const block = makeBlock('some commentable text');
  const {body} = loadWithDrafts(
    [{kind: 'block', quote: 'quote that matches no block', context: '', comment: 'no match'}],
    [block]);
  assert.equal(block.classList.contains('__cbc-marked'), false, 'no block is marked on miss');
  const gutter = findChildByClass(body, '__cbc-gutter');
  assert.equal(gutter.children.length, 0, 'no entry is anchored, so the gutter holds no card');
});

test('re-anchor never mis-anchors to a prefix-sharing block', () => {
  const blockLong = makeBlock('common prefix text with extra tail');
  blockLong.getBoundingClientRect = rectAt(200);
  const blockShort = makeBlock('common prefix text');
  blockShort.getBoundingClientRect = rectAt(400);
  const {body} = loadWithDrafts(
    [{kind: 'block', quote: 'common prefix text', context: '', comment: 'should anchor to exact match'}],
    [blockLong, blockShort]);
  assert.equal(blockShort.classList.contains('__cbc-marked'), true, 'exact-match block is marked');
  assert.equal(blockLong.classList.contains('__cbc-marked'), false, 'prefix-sharing block is NOT marked');
});

test('re-anchor is idempotent: running twice does not change anchors or marks', () => {
  const block = makeBlock('idempotent reanchor text');
  block.getBoundingClientRect = rectAt(200);
  const {window, body} = loadWithDrafts(
    [{kind: 'block', quote: 'idempotent reanchor text', context: '', comment: 'test idempotence'}],
    [block]);
  assert.equal(block.classList.contains('__cbc-marked'), true, 'block is marked after first re-anchor');
  const gutterBefore = findChildByClass(body, '__cbc-gutter');
  assert.ok(gutterBefore, 'gutter exists after first re-anchor');
  const cardsBefore = gutterBefore.children.length;
  window.__cbcReanchor();
  assert.equal(block.classList.contains('__cbc-marked'), true, 'block is still marked after second re-anchor');
  const gutterAfter = findChildByClass(body, '__cbc-gutter');
  assert.ok(gutterAfter, 'gutter still exists after second re-anchor');
  assert.equal(gutterAfter.children.length, cardsBefore, 'card count unchanged after second re-anchor');
});

test('gutter mode routes anchored entries to the gutter and unanchored entries to the tray list', () => {
  const blockA = makeBlock('anchored block A for routing');
  blockA.getBoundingClientRect = rectAt(200);
  const blockB = makeBlock('anchored block B for routing');
  blockB.getBoundingClientRect = rectAt(400);
  const {body} = loadWithDrafts(
    [
      {kind: 'block', quote: 'anchored block A for routing', context: '', comment: 'matched A'},
      {kind: 'block', quote: 'nonexistent quote one matching nothing', context: '', comment: 'unmatched A'},
      {kind: 'block', quote: 'anchored block B for routing', context: '', comment: 'matched B'},
      {kind: 'block', quote: 'nonexistent quote two matching nothing', context: '', comment: 'unmatched B'},
    ],
    [blockA, blockB]);
  const gutter = findChildByClass(body, '__cbc-gutter');
  assert.ok(gutter, 'gutter is active in gutter mode');
  assert.equal(gutter.children.length, 2, 'gutter child count equals the anchored count');
  const trayList = body.querySelector('.__cbc-tray-list');
  assert.ok(trayList, 'tray list exists');
  assert.equal(trayList.children.length, 2, 'tray list card count equals the unanchored count');
});

test('gutter mode writes only stackCards tops to gutter children (single writer)', () => {
  const tops = [100, 110, 120];
  const blocks = tops.map((t) => {
    const b = makeBlock('single writer anchor ' + t);
    b.getBoundingClientRect = () => ({left: 0, top: t, right: 640, bottom: t + 50, width: 640, height: 50});
    return b;
  });
  const {window, body} = loadWithDrafts(
    [
      ...tops.map((t) => ({kind: 'block', quote: 'single writer anchor ' + t, context: '', comment: 'anchored ' + t})),
      {kind: 'block', quote: 'single writer unanchored one', context: '', comment: 'unanchored one'},
      {kind: 'block', quote: 'single writer unanchored two', context: '', comment: 'unanchored two'},
    ],
    blocks);
  const stackCards = window.__cbcStackCards;
  const gap = window.__cbcGutterGap;
  const gutter = findChildByClass(body, '__cbc-gutter');
  assert.ok(gutter, 'gutter is active');
  const cards = gutter.children.filter((c) => c.className === '__cbc-tray-item');
  assert.equal(cards.length, blocks.length, 'one gutter card per anchored entry');
  const trayList = body.querySelector('.__cbc-tray-list');
  assert.equal(trayList.children.length, 2, 'unanchored entries routed to the tray list');

  const anchors = blocks.map((b) => b.getBoundingClientRect().top + (window.scrollY || 0));
  const heights = cards.map((c) => c.offsetHeight);
  const expected = stackCards(anchors, heights, gap);
  const px = (s) => parseInt(String(s), 10);
  const actualTops = cards.map((c) => c.style.top);
  const expectedTops = expected.map((t) => t + 'px');
  assert.deepEqual(
    [...actualTops].sort((a, b) => px(a) - px(b)),
    [...expectedTops].sort((a, b) => px(a) - px(b)),
    'every gutter child top is a value produced by this render\'s stackCards output'
  );
});

test('hover affordance: hovering a card highlights its anchor block with a distinct class', () => {
  const block = makeBlock('hover affordance target block');
  block.getBoundingClientRect = rectAt(200);
  const {body} = loadWithDrafts(
    [{kind: 'block', quote: 'hover affordance target block', context: '', comment: 'hover test'}],
    [block]);
  const gutter = findChildByClass(body, '__cbc-gutter');
  assert.ok(gutter, 'gutter exists');
  const card = gutter.children[0];
  assert.ok(card, 'card exists in gutter');
  assert.equal(block.classList.contains('__cbc-marked'), true, 'block has persistent mark before hover');
  assert.equal(block.classList.contains('__cbc-card-hover'), false, 'block does not have hover class before hover');
  card._listeners.mouseenter[0]({});
  assert.equal(block.classList.contains('__cbc-card-hover'), true, 'block gains hover class on mouseenter');
  assert.equal(block.classList.contains('__cbc-marked'), true, 'persistent mark survives hover-in');
  card._listeners.mouseleave[0]({});
  assert.equal(block.classList.contains('__cbc-card-hover'), false, 'hover class removed on mouseleave');
  assert.equal(block.classList.contains('__cbc-marked'), true, 'persistent mark survives hover-out');
});

test('click affordance: clicking a card scrolls its anchor block into view', () => {
  const block = makeBlock('click affordance target block');
  block.getBoundingClientRect = rectAt(200);
  let scrollCalls = 0;
  block.scrollIntoView = () => { scrollCalls++; };
  const {body} = loadWithDrafts(
    [{kind: 'block', quote: 'click affordance target block', context: '', comment: 'click test'}],
    [block]);
  const gutter = findChildByClass(body, '__cbc-gutter');
  assert.ok(gutter, 'gutter exists');
  const card = gutter.children[0];
  assert.ok(card, 'card exists in gutter');
  assert.equal(scrollCalls, 0, 'no scroll before click');
  let stopPropCalled = false;
  let preventDefaultCalled = false;
  card._listeners.click[0]({
    target: card,
    stopPropagation() { stopPropCalled = true; },
    preventDefault() { preventDefaultCalled = true; },
  });
  assert.equal(scrollCalls, 1, 'scrollIntoView called once on card click');
  assert.equal(stopPropCalled, true, 'click stops propagation to prevent re-entering capture path');
  assert.equal(preventDefaultCalled, true, 'click prevents default');
});

test('click affordance: clicking an unanchored card is a no-op for scroll but still blocks capture', () => {
  const block = makeBlock('some block text');
  let scrollCalls = 0;
  block.scrollIntoView = () => { scrollCalls++; };
  const {body} = loadWithDrafts(
    [{kind: 'block', quote: 'nonexistent quote', context: '', comment: 'unanchored'}],
    [block]);
  const trayList = body.querySelector('.__cbc-tray-list');
  assert.ok(trayList, 'tray list exists beside the gutter');
  const card = trayList.children[0];
  assert.ok(card, 'card exists in tray list');
  let stopPropCalled = false;
  let preventDefaultCalled = false;
  card._listeners.click[0]({
    target: card,
    stopPropagation() { stopPropCalled = true; },
    preventDefault() { preventDefaultCalled = true; },
  });
  assert.equal(scrollCalls, 0, 'no scroll for unanchored card');
  assert.equal(stopPropCalled, true, 'click still stops propagation');
  assert.equal(preventDefaultCalled, true, 'click still prevents default');
});

test('card click does not break the x button', () => {
  const block = makeBlock('block for remove test');
  block.getBoundingClientRect = rectAt(200);
  const {body} = loadWithDrafts(
    [{kind: 'block', quote: 'block for remove test', context: '', comment: 'remove test'}],
    [block]);
  const gutter = findChildByClass(body, '__cbc-gutter');
  assert.ok(gutter, 'gutter exists');
  const card = gutter.children[0];
  assert.ok(card, 'card exists');
  const removeBtn = card.querySelector('.__cbc-tray-remove');
  assert.ok(removeBtn, 'x button exists in card');
  assert.ok(removeBtn._listeners.click && removeBtn._listeners.click.length > 0, 'x button has click handler');
  clickElement(removeBtn);
  assert.equal(block.classList.contains('__cbc-marked'), false, 'block is unmarked after removing the only entry');
  assert.equal(gutter.children.length, 0, 'gutter is empty after removal');
});

// ---------------------------------------------------------------------------
// Review-layer invisibility: every node the layer injects into document.body is
// a recognised layer node (carries the __cbc-ui marker), so it can never be
// misidentified as an artifact block. The marker is placed by the single
// injectRoot entry point. The check here asserts the property over ALL injected
// children rather than naming the five container classes, so a sixth injected
// container that forgets the marker is caught too.
// ---------------------------------------------------------------------------

test('every injected body child carries the __cbc-ui marker even after trigger and popover exist', async () => {
  // A wide layout so the review UI's gutter can engage and the popover/trigger
  // paths are exercised, mirroring the gutter-mode fixtures above.
  const block = makeBlock('seeded artifact content');
  block.getBoundingClientRect = rectAt(200);
  const {body, listeners} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren: [block],
    innerWidth: 1400,
    serverSessionId: 'session-270',
    fetch: FETCH_OK,
  });

  // Drive the trigger and the popover into existence, as the layering code
  // would in real use, so every latent container is present for the check.
  const mouseover = listeners.find((l) => l.target === 'document' && l.type === 'mouseover');
  mouseover.handler({target: block});
  addBlockComment(body, listeners, block, 'cmt');
  await flushPromises(3);

  // Styles go to head, never body, so any body child not seeded via
  // bodyChildren is an injected layer root and must carry the marker.
  const bodyChildrenBefore = [block];
  for (const child of body.children) {
    if (bodyChildrenBefore.indexOf(child) !== -1) continue;
    assert.equal(child.classList.contains('__cbc-ui'), true,
      'injected body child carries the __cbc-ui marker: ' + (child.className || child.textContent || child.constructor));
  }
});

test('findBlock returns null for a block node planted inside the review layer', () => {
  const {window, body} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    fetch: FETCH_OK,
  });
  const dock = dockOf(body);
  const planted = makeBlock('<some text>');
  dock.appendChild(planted);

  assert.equal(window.__cbcFindBlock(planted), null,
    'a text-bearing block inside the layer is never identified as an artifact block');
});

test('re-anchor never marks a layer node, even when its text matches a draft quote', () => {
  const block = makeBlock('some artifact text');
  const {window, body} = loadWithDrafts(
    [{kind: 'block', quote: '<some text>', context: '', comment: 'quote targets the planted node'}],
    [block]);
  const dock = dockOf(body);
  const planted = makeBlock('<some text>');
  dock.appendChild(planted);

  window.__cbcReanchor();
  assert.equal(planted.classList.contains('__cbc-marked'), false,
    'a draft entry never anchors to a node inside the review layer');
});

// ---------------------------------------------------------------------------
// The locator names the item: the fork question segment and the (k of m)
// suffix. The fork fixture mirrors the 11-12 briefing page, where the same rec
// line in ten forks sent two byte-identical locators to the session.
// ---------------------------------------------------------------------------

// Records every fetch; the POST body lands in `calls` for the message assertions.
function capturePostFetch(calls, sessionId) {
  return async (url, options = {}) => {
    calls.push({url, method: options.method || 'GET', body: options.body});
    if (url === '/api/sessions/' + sessionId) {
      return jsonResponse({name: 'S'});
    }
    if (url === '/api/chat/' + sessionId + '/message') {
      return jsonResponse({}, 202);
    }
    throw new Error('Unexpected fetch: ' + url);
  };
}

// Comments on blocks through the real click flow and sends the batch; returns
// the message content the receiving session stored.
async function sendCommentsFor(bodyChildren, comments) {
  const calls = [];
  const {body, listeners} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren,
    serverSessionId: 'session-270',
    fetch: capturePostFetch(calls, 'session-270'),
  });
  for (const {block, text} of comments) {
    addBlockComment(body, listeners, block, text);
    await flushPromises(2);
  }
  const tray = findChildByClass(stackOf(body), '__cbc-tray');
  const sendBtn = findChildByClass(findChildByClass(tray, '__cbc-tray-actions'), '__cbc-tray-send');
  await clickElement(sendBtn);
  await flushPromises(6);
  const post = calls.find((call) => call.method === 'POST');
  assert.ok(post, 'the batch was posted');
  return JSON.parse(post.body).content;
}

test('the same rec line in two forks locates its own fork and needs no occurrence suffix', async () => {
  const page = makeForkPage();
  const content = await sendCommentsFor(page.children, [
    {block: page.fork1.rec, text: '做'},
    {block: page.fork2.rec, text: '不做'},
  ]);
  // The two question heads are the 11-12 page's, cut at 30 characters: the
  // locator alone must tell the session which item each reply belongs to.
  assert.equal(
    content,
    [
      '[Artifact comments · ' + SESSION_270_PLAN_PATH + '] (2)',
      '',
      '1. ▸ ' + HEADING_11_12 + ' › Q1 "要不要处理 Yuesheng 的请求：在 11/12（周四，…" › "' + REC_TEXT + '"',
      '   ↳ 做',
      '',
      '2. ▸ ' + HEADING_11_12 + ' › Q2 "要不要回应 FPT 的 CPU 容量答复：明年前没有容量，之…" › "' + REC_TEXT + '"',
      '   ↳ 不做',
    ].join('\n')
  );
});

test('two identical lines outside any fork under one heading get the (k of m) suffix', async () => {
  const heading = makeBlock('已做');
  heading.tagName = 'H2';
  const line1 = makeBlock('已记入当日清单');
  const line2 = makeBlock('已记入当日清单');
  const content = await sendCommentsFor([heading, line1, line2], [
    {block: line1, text: 'ok one'},
    {block: line2, text: 'ok two'},
  ]);
  assert.equal(
    content,
    [
      '[Artifact comments · ' + SESSION_270_PLAN_PATH + '] (2)',
      '',
      '1. ▸ 已做 › "已记入当日清单" (1 of 2)',
      '   ↳ ok one',
      '',
      '2. ▸ 已做 › "已记入当日清单" (2 of 2)',
      '   ↳ ok two',
    ].join('\n')
  );
});

test('a comment on the fork question line itself carries no question segment', async () => {
  const page = makeForkPage();
  const content = await sendCommentsFor(page.children, [
    {block: page.fork1.q, text: '问句本身'},
  ]);
  assert.equal(
    content,
    [
      '[Artifact comments · ' + SESSION_270_PLAN_PATH + '] (1)',
      '',
      '1. ▸ ' + HEADING_11_12 + ' › "1 ' + Q1_TEXT + '"',
      '   ↳ 问句本身',
    ].join('\n')
  );
  assert.ok(!content.includes('Q1 "'), 'the question line\'s quote already carries its number');
});

test('a page with no repeated lines keeps the pre-change locator byte for byte', async () => {
  const heading = makeBlock('Plan');
  heading.tagName = 'H2';
  const unique = makeBlock('Draft the coverage map.');
  const content = await sendCommentsFor([heading, unique], [
    {block: unique, text: 'note'},
  ]);
  assert.equal(
    content,
    [
      '[Artifact comments · ' + SESSION_270_PLAN_PATH + '] (1)',
      '',
      '1. ▸ Plan › "Draft the coverage map."',
      '   ↳ note',
    ].join('\n')
  );
});

// ---------------------------------------------------------------------------
// A row whose quote repeats is told apart by its (k of m) suffix alone: the
// message carries no before line. Pages here are synthetic; the whitespace
// between cells is a text node, as the page source has it.
// ---------------------------------------------------------------------------

function makeCell(text, tagName) {
  const cell = makeBlock(text);
  cell.tagName = tagName;
  return cell;
}

test('five cells of one text each get their own (k of m) locator and no before line', async () => {
  const table = makeElement();
  table.tagName = 'TABLE';
  const header = makeElement();
  header.tagName = 'TR';
  header.appendChild(makeCell('workspace', 'TH'));
  header.appendChild(makeTextNode(' '));
  header.appendChild(makeCell('最早', 'TH'));
  table.appendChild(header);
  table.appendChild(makeTextNode('\n'));
  const cells = [];
  for (const label of ['alpha-scheduler', 'beta-renderer-engine', 'gamma-indexer',
    'delta-cache-core', 'epsilon-kit-core']) {
    const row = makeElement();
    row.tagName = 'TR';
    row.appendChild(makeCell(label, 'TD'));
    row.appendChild(makeTextNode(' '));
    const cell = makeCell('09-30', 'TD');
    row.appendChild(cell);
    cells.push(cell);
    table.appendChild(row);
    table.appendChild(makeTextNode('\n'));
  }
  const content = await sendCommentsFor([table],
    cells.map((block, i) => ({block, text: 'c' + (i + 1)})));
  assert.equal(
    content,
    [
      '[Artifact comments · ' + SESSION_270_PLAN_PATH + '] (5)',
      '',
      '1. ▸ "09-30" (1 of 5)',
      '   ↳ c1',
      '',
      '2. ▸ "09-30" (2 of 5)',
      '   ↳ c2',
      '',
      '3. ▸ "09-30" (3 of 5)',
      '   ↳ c3',
      '',
      '4. ▸ "09-30" (4 of 5)',
      '   ↳ c4',
      '',
      '5. ▸ "09-30" (5 of 5)',
      '   ↳ c5',
    ].join('\n')
  );
});

test('the same sentence under two numbered questions keeps each question label', async () => {
  const SAME = '两个问题下面的同一句话，只靠问题标签分开。';
  const page = {fork1: makeFork('1', SAME), fork2: makeFork('2', SAME)};
  const heading = makeBlock(HEADING_11_12);
  heading.tagName = 'H2';
  const content = await sendCommentsFor([heading, page.fork1.fork, page.fork2.fork], [
    {block: page.fork1.rec, text: '做'},
    {block: page.fork2.rec, text: '不做'},
  ]);
  assert.equal(
    content,
    [
      '[Artifact comments · ' + SESSION_270_PLAN_PATH + '] (2)',
      '',
      '1. ▸ ' + HEADING_11_12 + ' › Q1 "' + SAME + '" › "' + REC_TEXT + '"',
      '   ↳ 做',
      '',
      '2. ▸ ' + HEADING_11_12 + ' › Q2 "' + SAME + '" › "' + REC_TEXT + '"',
      '   ↳ 不做',
    ].join('\n')
  );
});

test('a whole-section comment does not gain before when its quote repeats on rows', () => {
  const quote = 'Synthetic shared section text';
  const section = makeElement();
  section.tagName = 'SECTION';
  section.appendChild(makeBlock(quote));
  const other = makeBlock(quote);
  const {window} = loadArtifactCommentsScript(SESSION_270_PLAN_PATH, false, {
    bodyChildren: [section, other],
    serverSessionId: 'session-270',
    fetch: FETCH_OK,
  });
  assert.equal(
    window.__cbcBuildBatchMessage([{kind: 'block', el: section, quote, context: '', comment: 'note'}]),
    [
      '[Artifact comments · ' + SESSION_270_PLAN_PATH + '] (1)',
      '',
      '1. ▸ "' + quote + '"',
      '   ↳ note',
    ].join('\n')
  );
});

// ---- Option picks on a plan page ----
const PICK_PAGE_PATH = '/absolute_filepath/data/home/user/.charliebot/sessions/owner/artifacts/plan_picks.html';

function makeOption(text, demo = null) {
  const li = makeElement();
  li.tagName = 'LI';
  li.childNodes = [makeTextNode(text)];
  if (demo) li.appendChild(demo);
  return li;
}

function makeDemo(text) {
  const demo = makeElement();
  demo.tagName = 'DIV';
  demo.classList.add('demo');
  demo.childNodes = [makeTextNode(text)];
  return demo;
}

// One fork of the plan grammar: the numbered question (p.q > span.fn), the option list and the recommendation.
function makePickFork(number, options, rec, {resolved = false} = {}) {
  const fork = makeElement();
  fork.tagName = 'DIV';
  fork.className = 'fork';
  const question = makeElement();
  question.tagName = 'P';
  question.className = 'q';
  const fn = makeElement();
  fn.tagName = 'SPAN';
  fn.className = 'fn';
  fn.childNodes = [makeTextNode(number)];
  question.appendChild(fn);
  question.childNodes.push(makeTextNode(' Which one?'));
  fork.appendChild(question);
  if (resolved) {
    const mark = makeElement();
    mark.tagName = 'P';
    mark.className = 'resolved';
    mark.childNodes = [makeTextNode('Resolved: keep.')];
    fork.appendChild(mark);
    return fork;
  }
  const list = makeElement();
  list.tagName = 'UL';
  for (const option of options) list.appendChild(option);
  fork.appendChild(list);
  if (rec) {
    const recLine = makeElement();
    recLine.tagName = 'P';
    recLine.className = 'rec';
    recLine.childNodes = [makeTextNode('Recommendation: ' + rec)];
    fork.appendChild(recLine);
  }
  return fork;
}

function pickFetchStub(calls, status = 202) {
  return async (url, options = {}) => {
    calls.push({url, method: options.method || 'GET', body: JSON.parse(options.body || 'null')});
    if (status !== 202) return {ok: false, status};
    return jsonResponse({}, 202);
  };
}

function pickButton(fork, name) {
  return findChildByClass(fork, '__cbc-picks').children.find((button) => button.textContent === name);
}

function pickForkOne() {
  return makePickFork('1', [
    makeOption('「keep」: keep the file.', makeDemo('Ann')),
    makeOption('「drop」: drop the file.'),
  ], '「keep」, the default.');
}

function pickForkTwo() {
  return makePickFork('2', [
    makeOption('「now」: act now.'),
    makeOption('「later」: act later.'),
  ], '「later」, to wait.');
}

test('a settled fork gets no option pick, and the pick line counts the open and the settled forks apart', () => {
  const calls = [];
  // A settled block by the class and a legacy one by its p.resolved alone: both are settled by the shared contract.
  const open = pickForkOne();
  const classed = makePickFork('2', [], null, {resolved: true});
  classed.className = 'fork resolved';
  const legacy = makePickFork('3', [], null, {resolved: true});
  const {body} = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
    hash: '#cbsession=viewer',
    bodyChildren: [open, classed, legacy],
    serverSessionId: 'owner',
    fetch: pickFetchStub(calls),
  });
  assert.ok(pickButton(open, 'keep'), 'the open fork keeps its option buttons');
  assert.equal(nodesWithClass(classed, '__cbc-picks').length, 0, 'a settled fork has no pick row');
  assert.equal(nodesWithClass(legacy, '__cbc-picks').length, 0, 'a legacy settled fork has no pick row');
  assert.equal(pickRowLabel(body), 'No pick on 1 of 1 open questions · 2 resolved');
});

test('a question inside a closed details or a demo is not a pick, all six genres have picks, and an unregistered page has none',
  () => {
    const calls = [];
    const folded = makeElement();
    folded.tagName = 'DETAILS';
    folded.appendChild(makeOption('「hidden」: hidden choice.'));
    const fork = makePickFork('1', [
      makeOption('「keep」: keep the file.'),
      makeOption('「drop」: drop the file.'),
    ], null);
    fork.appendChild(folded);
    loadArtifactCommentsScript(PICK_PAGE_PATH, false,
      {bodyChildren: [fork], serverSessionId: 'owner', fetch: pickFetchStub(calls)});
    assert.deepEqual(findChildByClass(fork, '__cbc-picks').children.map((b) => b.textContent), ['keep', 'drop']);

    for (const genre of ['plan', 'understanding', 'waiting', 'debug', 'explain', 'sitrep']) {
      const genreFork = pickForkOne();
      const {body: genreBody} = loadArtifactCommentsScript(
        `/absolute_filepath/data/home/user/.charliebot/sessions/owner/artifacts/${genre}_week.html`, false,
        {bodyChildren: [genreFork], serverSessionId: 'owner', fetch: pickFetchStub(calls)});
      assert.deepEqual(
        findChildByClass(genreFork, '__cbc-picks').children.map((b) => b.textContent),
        ['keep', 'drop', 'This should not be a questionRecommended: keep'],
        `${genre} offers picks and the not-a-question button`);
      const genreTray = findChildByClass(stackOf(genreBody), '__cbc-tray');
      assert.notEqual(findChildByClass(genreTray, '__cbc-tray-picks').style.display, 'none',
        `${genre} shows the pick row in the tray`);
    }

    const other = pickForkOne();
    const {body: otherBody} = loadArtifactCommentsScript(
      '/absolute_filepath/data/home/user/.charliebot/sessions/owner/artifacts/notes_week.html', false,
      {bodyChildren: [other], serverSessionId: 'owner', fetch: pickFetchStub(calls)});
    assert.equal(findChildByClass(other, '__cbc-picks'), undefined);
    const otherTray = findChildByClass(stackOf(otherBody), '__cbc-tray');
    assert.equal(findChildByClass(otherTray, '__cbc-tray-picks').style.display, 'none',
      'a page outside the six genres shows no pick row in the tray');
  });

// ---- The one tray: picks and comments share its list, its count, its Send and its one message ----

function forksOf(body) {
  return body.children.filter((child) => child.className === 'fork');
}

function trayOf(body) {
  return findChildByClass(stackOf(body), '__cbc-tray');
}

function traySend(body) {
  return findChildByClass(findChildByClass(trayOf(body), '__cbc-tray-actions'), '__cbc-tray-send');
}

function trayButton(body, label) {
  const actions = findChildByClass(trayOf(body), '__cbc-tray-actions');
  const pickRow = findChildByClass(trayOf(body), '__cbc-tray-picks');
  return [...actions.children, ...pickRow.children].find((button) => button.textContent === label);
}

function trayHeaderOf(body) {
  return findChildByClass(trayOf(body), '__cbc-tray-header').textContent;
}

function pickRowLabel(body) {
  return findChildByClass(findChildByClass(trayOf(body), '__cbc-tray-picks'), '__cbc-tray-picks-label').textContent;
}

// Every node under `node` with the class, in layer order. An entry shows in the rail's column or in its list.
function nodesWithClass(node, className, found = []) {
  if (node.className === className) found.push(node);
  for (const child of node.children || []) nodesWithClass(child, className, found);
  return found;
}

function trayItemsOf(body) {
  return nodesWithClass(body, '__cbc-tray-item');
}

function pressedOf(button) {
  return button.attributes['aria-pressed'] === 'true';
}

function postsOf(calls) {
  return calls.filter((call) => call.method === 'POST');
}

// A timer list the test runs by hand: the post's network-error and HTTP 502/503/504 retries wait on it, and the test
// decides when each retry runs.
function manualTimers() {
  const timers = [];
  return {
    timers,
    setTimeout: (callback) => { timers.push(callback); return callback; },
    clearTimeout: (callback) => {
      const at = timers.indexOf(callback);
      if (at !== -1) timers.splice(at, 1);
    },
  };
}

test('two picks and a comment share one tray and one Send, and that Send posts one message to the comment target',
  async () => {
    const calls = [];
    const block = makeBlock('A paragraph the reader comments on.');
    const {body, listeners} = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
      hash: '#cbsession=viewer',
      bodyChildren: [pickForkOne(), pickForkTwo(), block],
      serverSessionId: 'owner',
      fetch: pickFetchStub(calls),
    });
    const [fork1, fork2] = forksOf(body);
    clickElement(pickButton(fork1, 'keep'));
    clickElement(pickButton(fork2, 'now'));
    addBlockComment(body, listeners, block, 'Check this paragraph.');

    assert.equal(nodesWithClass(body, '__cbc-tray').length, 1, 'one tray');
    assert.equal(nodesWithClass(body, '__cbc-tray-send').length, 1, 'one Send');
    assert.equal(trayItemsOf(body).length, 3, 'the tray holds two picks and one comment');
    assert.match(trayHeaderOf(body), /^Pending \(3\)/);

    clickElement(traySend(body));
    await flushPromises(5);

    const posts = postsOf(calls);
    assert.deepEqual(posts.map((call) => call.url), ['/api/chat/viewer/message'], 'one message, to the comment target');
    const lines = posts[0].body.content.split('\n');
    assert.match(lines.splice(1, 1)[0], /owner/);
    assert.deepEqual(lines, [
      '[Artifact comments · ' + PICK_PAGE_PATH + '] (3)',
      '',
      '1. ▸ Q1',
      '   ↳ 「keep」: keep the file.',
      '',
      '2. ▸ Q2',
      '   ↳ 「now」: act now.',
      '',
      '3. ▸ "A paragraph the reader comments on."',
      '   ↳ Check this paragraph.',
    ]);
    assert.equal(trayItemsOf(body).length, 0, 'the sent entries leave the list');
    assert.equal(pickButton(fork1, 'keep').attributes['aria-pressed'], 'true', 'a sent question holds its answer');
  });

test('a page opened on its own sends its picks to the session named in its address', async () => {
  const calls = [];
  const {body} = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
    hash: '#cbsession=viewer',
    bodyChildren: [pickForkOne()],
    serverSessionId: 'owner',
    fetch: pickFetchStub(calls),
  });
  clickElement(pickButton(forksOf(body)[0], 'keep'));
  clickElement(traySend(body));
  await flushPromises(5);
  assert.deepEqual(postsOf(calls).map((call) => call.url), ['/api/chat/viewer/message']);
});

test('a page shown inside the app sends its picks to the session the app shows, not the page owner', async () => {
  const calls = [];
  const {body} = loadArtifactCommentsScript(PICK_PAGE_PATH, true, {
    hash: '#cbsession=owner&cbpanel=1',
    bodyChildren: [pickForkOne()],
    serverSessionId: 'owner',
    parent: {planPanel: {currentSessionId: () => 'live'}},
    fetch: pickFetchStub(calls),
  });
  clickElement(pickButton(forksOf(body)[0], 'keep'));
  clickElement(traySend(body));
  await flushPromises(5);
  assert.deepEqual(postsOf(calls).map((call) => call.url), ['/api/chat/live/message']);
});

test('Rest as recommended picks only the questions that have no pick yet', () => {
  const calls = [];
  const {body} = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
    hash: '#cbsession=viewer',
    bodyChildren: [pickForkOne(), pickForkTwo()],
    serverSessionId: 'owner',
    fetch: pickFetchStub(calls),
  });
  const [fork1, fork2] = forksOf(body);
  clickElement(pickButton(fork1, 'drop'));
  assert.match(pickRowLabel(body), /\b1 of 2\b/, 'one question has no pick');
  clickElement(trayButton(body, 'Rest as recommended'));
  assert.match(pickRowLabel(body), /\b0 of 2\b/, 'no question is left without a pick');
  assert.equal(pressedOf(pickButton(fork1, 'drop')), true, 'the pick already made is kept');
  assert.equal(pressedOf(pickButton(fork1, 'keep')), false, 'the recommended option of a picked question is not added');
  assert.equal(pressedOf(pickButton(fork2, 'later')), true, 'the unpicked question takes its recommendation');
  assert.equal(trayItemsOf(body).length, 2);
});

test('a pick and a comment stay pending across a reload, each on its own question', () => {
  const storage = createStorage();
  const block = makeBlock('A paragraph.');
  const first = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
    hash: '#cbsession=viewer',
    bodyChildren: [pickForkOne(), block],
    serverSessionId: 'owner',
    sessionStorage: storage,
    fetch: pickFetchStub([]),
  });
  clickElement(pickButton(forksOf(first.body)[0], 'drop'));
  addBlockComment(first.body, first.listeners, block, 'A note.');

  const reloadedBlock = makeBlock('A paragraph.');
  const second = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
    hash: '#cbsession=viewer',
    bodyChildren: [pickForkOne(), reloadedBlock],
    serverSessionId: 'owner',
    sessionStorage: storage,
    fetch: pickFetchStub([]),
  });
  assert.equal(trayItemsOf(second.body).length, 2, 'the reloaded tray holds both entries');
  assert.equal(pressedOf(pickButton(forksOf(second.body)[0], 'drop')), true, 'the pick is back on its question');
});

test('a 503 holds the tray on Sending through the retry, then the entries leave and the question keeps its answer',
  async () => {
    const clock = manualTimers();
    let posts = 0;
    const fetch = async (url) => {
      if (!url.endsWith('/message')) return jsonResponse({name: ''});
      posts += 1;
      if (posts === 1) return {ok: false, status: 503};
      return jsonResponse({}, 202);
    };
    const {body} = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
      hash: '#cbsession=viewer',
      bodyChildren: [pickForkOne()],
      serverSessionId: 'owner',
      fetch,
      setTimeout: clock.setTimeout,
      clearTimeout: clock.clearTimeout,
    });
    const [fork] = forksOf(body);
    clickElement(pickButton(fork, 'keep'));
    clickElement(traySend(body));
    await flushPromises(3);
    assert.equal(posts, 1, 'the first post failed');
    assert.equal(traySend(body).disabled, true, 'the tray holds while the post retries');
    assert.equal(trayItemsOf(body).length, 1, 'the entry stays until the post lands');
    clock.timers.shift()();
    await flushPromises(5);
    assert.equal(posts, 2, 'the retry posts again');
    assert.equal(trayItemsOf(body).length, 0, 'the sent entry leaves the list');
    assert.equal(pickButton(fork, 'keep').attributes['aria-pressed'], 'true', 'the answered question holds its answer');
  });

test('a 4xx shows the error, keeps the entries pending, and lets Send run again', async () => {
  const fetch = async (url) => {
    if (!url.endsWith('/message')) return jsonResponse({name: ''});
    return {ok: false, status: 403};
  };
  const {body} = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
    hash: '#cbsession=viewer',
    bodyChildren: [pickForkOne()],
    serverSessionId: 'owner',
    fetch,
  });
  clickElement(pickButton(forksOf(body)[0], 'keep'));
  clickElement(traySend(body));
  await flushPromises(5);
  assert.equal(trayItemsOf(body).length, 1, 'the pick stays pending');
  assert.equal(traySend(body).disabled, false, 'Send runs again');
});

test('a 500 shows the error at once, posts once, and lets Send run again', async () => {
  const clock = manualTimers();
  let posts = 0;
  const fetch = async (url) => {
    if (!url.endsWith('/message')) return jsonResponse({name: ''});
    posts += 1;
    return {ok: false, status: 500};
  };
  const {body} = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
    hash: '#cbsession=viewer',
    bodyChildren: [pickForkOne()],
    serverSessionId: 'owner',
    fetch,
    setTimeout: clock.setTimeout,
    clearTimeout: clock.clearTimeout,
  });
  clickElement(pickButton(forksOf(body)[0], 'keep'));
  clickElement(traySend(body));
  await flushPromises(5);
  assert.equal(posts, 1, 'a 500 is not retried');
  assert.equal(clock.timers.length, 0, 'no retry is scheduled');
  assert.equal(trayItemsOf(body).length, 1, 'the pick stays pending');
  assert.match(
    findChildByClass(trayOf(body), '__cbc-tray-status').textContent,
    /Not sent: Comment post failed: HTTP 500\./,
    'the tray shows the error');
  assert.equal(traySend(body).disabled, false, 'Send runs again');
});

test('a landed pick refreshes the Status view of the framed page it sits in', async () => {
  const calls = [];
  let refreshes = 0;
  const {body} = loadArtifactCommentsScript(PICK_PAGE_PATH, true, {
    hash: '#cbsession=owner&cbpanel=1',
    bodyChildren: [pickForkOne()],
    serverSessionId: 'owner',
    parent: {
      planPanel: {currentSessionId: () => 'live'},
      refreshSessionStatusPanel: () => { refreshes += 1; },
    },
    fetch: pickFetchStub(calls),
  });
  clickElement(pickButton(forksOf(body)[0], 'keep'));
  clickElement(traySend(body));
  await flushPromises(5);
  assert.equal(refreshes, 1, 'the Status view refreshes once');
});

test('per-entry removal and Clear act on a pick as they do on a comment', () => {
  const calls = [];
  const block = makeBlock('A paragraph.');
  const {body, listeners} = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
    hash: '#cbsession=viewer',
    bodyChildren: [pickForkOne(), block],
    serverSessionId: 'owner',
    fetch: pickFetchStub(calls),
  });
  const [fork] = forksOf(body);
  clickElement(pickButton(fork, 'keep'));
  addBlockComment(body, listeners, block, 'A note.');
  const pickItem = trayItemsOf(body).find((item) => nodesWithClass(item, '__cbc-tray-item-quote')[0].textContent === 'Q1');
  clickElement(nodesWithClass(pickItem, '__cbc-tray-remove')[0]);
  assert.equal(pressedOf(pickButton(fork, 'keep')), false, 'removing the pick unpicks its option');
  assert.equal(trayItemsOf(body).length, 1, 'the comment stays');
  clickElement(trayButton(body, 'Clear'));
  assert.equal(trayItemsOf(body).length, 0, 'Clear empties the tray');
  assert.match(trayHeaderOf(body), /^Pending \(0\)/);
});

test('the tray draws the done icon on a picked option, and Rest draws no icon', () => {
  const calls = [];
  const {body, window} = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
    hash: '#cbsession=viewer',
    bodyChildren: [pickForkOne()],
    serverSessionId: 'owner',
    fetch: pickFetchStub(calls),
  });
  const [fork] = forksOf(body);
  const keep = pickButton(fork, 'keep');
  assert.equal(keep.children[0].innerHTML, '', 'an unpicked option draws no icon');
  clickElement(keep);
  assert.equal(keep.children[0].innerHTML, window.cbIcon('done', 12), 'a picked option draws the done icon');
  assert.equal(pickButton(fork, 'drop').children[0].innerHTML, '', 'the other option stays bare');
  assert.equal(trayButton(body, 'Rest as recommended').children.length, 1, 'Rest draws no icon');
});

test('the not-a-question pick toggles, stays mutually exclusive with option picks, and sends the full recommendation',
  async () => {
    const calls = [];
    const clock = manualTimers();
    const storage = createStorage();
    const {body} = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
      hash: '#cbsession=viewer',
      bodyChildren: [pickForkOne()],
      serverSessionId: 'owner',
      fetch: pickFetchStub(calls),
      setTimeout: clock.setTimeout,
      clearTimeout: clock.clearTimeout,
      sessionStorage: storage,
    });
    const [fork] = forksOf(body);
    const naq = findChildByClass(fork, '__cbc-picks').children.find(
      (b) => String(b.className).split(/\s+/).includes('__cbc-pick-naq'));
    assert.ok(naq, 'the not-a-question button renders');
    clickElement(naq);
    assert.equal(pressedOf(naq), true);
    assert.equal(trayItemsOf(body).length, 1);

    clickElement(pickButton(fork, 'drop'));
    assert.equal(pressedOf(naq), false, 'choosing an option clears the not-a-question pick');
    assert.equal(pressedOf(pickButton(fork, 'drop')), true);

    clickElement(naq);
    assert.equal(pressedOf(naq), true, 're-selecting not-a-question clears the option pick');
    assert.equal(pressedOf(pickButton(fork, 'drop')), false);

    // Reload with the same sessionStorage and verify the not-a-question pick re-anchors.
    const reloaded = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
      hash: '#cbsession=viewer',
      bodyChildren: [pickForkOne()],
      serverSessionId: 'owner',
      fetch: pickFetchStub(calls),
      setTimeout: clock.setTimeout,
      clearTimeout: clock.clearTimeout,
      sessionStorage: storage,
    });
    const reloadedNaq = findChildByClass(forksOf(reloaded.body)[0], '__cbc-picks').children.find(
      (b) => String(b.className).split(/\s+/).includes('__cbc-pick-naq'));
    assert.equal(pressedOf(reloadedNaq), true, 'the restored not-a-question pick stays pressed');

    clickElement(traySend(reloaded.body));
    await flushPromises(3);
    await flushPromises(5);
    assert.equal(postsOf(calls).length, 1);
    assert.ok(
      postsOf(calls)[0].body.content.includes('   ↳ This should not be a question → 「keep」: keep the file.'),
      'the message carries the full recommendation line');
  });

// An archived primary session takes a page send as a typed message does: the post names the session the page
// address names, the server reopens it, and the tray reports the send. The successor a session detail names plays no
// part in the send.
test('a send to an archived primary session posts to it and the tray reports the send', async () => {
  for (const successor of [null, 'next-session']) {
    const calls = [];
    const clock = manualTimers();
    const fetch = async (url, options = {}) => {
      calls.push({url, method: options.method || 'GET'});
      if (!url.endsWith('/message')) {
        return {
          ok: true,
          status: 200,
          async json() {
            return {name: 'Owner', archived: true, successor_session_id: successor};
          },
        };
      }
      return jsonResponse({}, 202);
    };
    const {body} = loadArtifactCommentsScript(PICK_PAGE_PATH, false, {
      bodyChildren: [pickForkOne()],
      serverSessionId: 'owner',
      fetch,
      setTimeout: clock.setTimeout,
      clearTimeout: clock.clearTimeout,
    });
    clickElement(pickButton(forksOf(body)[0], 'keep'));
    await flushPromises(3);
    clickElement(traySend(body));
    await flushPromises(5);
    assert.deepEqual(postsOf(calls).map((call) => call.url), ['/api/chat/owner/message'],
      'the send reaches the archived primary session itself');
    assert.equal(trayItemsOf(body).length, 0, 'the sent pick leaves the list');
    const status = findChildByClass(trayOf(body), '__cbc-tray-status');
    assert.match(status.textContent, /^Sent 1 to /, 'the tray status reports the send');
  }
});
