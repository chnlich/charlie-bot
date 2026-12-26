// ---------------------------------------------------------------------------
// The archive confirmation's unfinished-items check (session-actions.js). A
// manager row's Archive opens the dialog at once; the status read
// (GET /api/internal/web/status) fills a list under the session's name — the
// unanswered waiting items, then the open Remaining milestones, of the
// session and of the open descendants the archive also closes. An item a
// descendant holds names that session. Until the read answers, Archive (its
// button and Enter) waits; a failed or over-3-second read says the items
// could not be read and frees Archive; Cancel and Escape work the whole
// time, and an answer that arrives after the dialog closed or reopened
// changes nothing. A row of a kind that stores no status opens the dialog
// as it always did, with no read.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {runIconModule, loadScripts} = require('./lib/static_sources');
const {escapeHtml} = require('./lib/sandbox_globals');
const {jsonResponse} = require('./lib/fetch_mock');

// One element of the harness document. Writing innerHTML parses each tag's id
// into a child element a test can reach through querySelector('#id'); the
// class list, the disabled flag and the click/key listeners behave as the
// DOM's do. A session row carries its .session-name title and its
// [data-profile] settings marker through _nameEl and _profileEl.
function makeElement(tagName = 'div') {
  const listeners = new Map();
  const idChildren = new Map();
  const classNames = new Set();
  let html = '';
  let text = '';
  const element = {
    tagName: tagName.toUpperCase(),
    id: '',
    dataset: {},
    disabled: false,
    removed: false,
    parentNode: null,
    children: [],
    _nameEl: null,
    _profileEl: null,
    classList: {
      add: (...names) => names.forEach((name) => classNames.add(name)),
      remove: (...names) => names.forEach((name) => classNames.delete(name)),
      contains: (name) => classNames.has(name),
    },
    get className() {
      return [...classNames].join(' ');
    },
    set className(value) {
      classNames.clear();
      String(value).split(/\s+/).filter(Boolean).forEach((name) => classNames.add(name));
    },
    get innerHTML() {
      return html;
    },
    set innerHTML(value) {
      html = String(value);
      idChildren.clear();
      for (const match of html.matchAll(/<([a-zA-Z]+)([^>]*)>/g)) {
        const idMatch = /\bid="([^"]+)"/.exec(match[2]);
        if (!idMatch) continue;
        const child = makeElement(match[1]);
        child.id = idMatch[1];
        const classMatch = /\bclass="([^"]*)"/.exec(match[2]);
        if (classMatch) child.className = classMatch[1];
        idChildren.set('#' + child.id, child);
      }
    },
    get textContent() {
      return text;
    },
    set textContent(value) {
      text = String(value);
    },
    appendChild(child) {
      child.parentNode = element;
      element.children.push(child);
      return child;
    },
    remove() {
      element.removed = true;
      if (element.parentNode) {
        const siblings = element.parentNode.children || [];
        const index = siblings.indexOf(element);
        if (index !== -1) siblings.splice(index, 1);
      }
      element.parentNode = null;
    },
    addEventListener(type, handler) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(handler);
    },
    removeEventListener(type, handler) {
      const list = listeners.get(type) || [];
      const index = list.indexOf(handler);
      if (index !== -1) list.splice(index, 1);
    },
    fire(type, event = {}) {
      const target = event.target || element;
      (listeners.get(type) || []).forEach((handler) => handler({
        preventDefault() {},
        stopPropagation() {},
        ...event,
        target,
      }));
    },
    querySelector(selector) {
      if (selector.startsWith('#')) return idChildren.get(selector) || null;
      if (selector === '.session-name') return element._nameEl;
      if (selector === '[data-profile]') return element._profileEl;
      return null;
    },
    querySelectorAll() {
      return [];
    },
  };
  return element;
}

// The page's CustomEvent: the archive announces the session it archived on document.
class FakeCustomEvent {
  constructor(type, init) {
    this.type = type;
    this.detail = init?.detail;
  }
}

// The harness document: getElementById answers the mounted confirmation and the session rows the test paints;
// keydown listeners are recorded so a test presses keys on the document.
function makeDocument(rows) {
  const mounted = new Map();
  const keyListeners = [];
  const body = {
    children: [],
    appendChild(element) {
      mounted.set(element.id, element);
      element.parentNode = body;
      body.children.push(element);
      return element;
    },
  };
  return {
    body,
    createElement: (tagName) => makeElement(tagName),
    getElementById(id) {
      const open = mounted.get(id);
      if (open && !open.removed) return open;
      return rows.get(id) || null;
    },
    querySelectorAll: () => [],
    dispatchEvent: () => true,
    addEventListener(type, handler) {
      if (type === 'keydown') keyListeners.push(handler);
    },
    removeEventListener(type, handler) {
      if (type !== 'keydown') return;
      const index = keyListeners.indexOf(handler);
      if (index !== -1) keyListeners.splice(index, 1);
    },
    pressKey(key, init = {}) {
      [...keyListeners].forEach((handler) => handler({key, repeat: false, preventDefault() {}, ...init}));
    },
  };
}

// A session row as renderSessionRowShell paints it: the name span's title and
// the settings button's data-profile. profile '' or 'worker' is a kind that
// stores no status.
function sessionRow(id, {name = 'A session', profile = 'manager'} = {}) {
  const row = makeElement('a');
  row.id = 'session-' + id;
  row._nameEl = {title: name, textContent: name};
  row._profileEl = {dataset: {profile}};
  return row;
}

// The timers the check arms: run(3000) is the read running past its bound.
function makeTimers() {
  const timers = [];
  let nextId = 1;
  return {
    timers,
    setTimeout: (fn, ms) => {
      const timer = {id: nextId++, fn, ms, cleared: false};
      timers.push(timer);
      return timer.id;
    },
    clearTimeout: (id) => {
      const timer = timers.find((entry) => entry.id === id);
      if (timer) timer.cleared = true;
    },
    run(ms) {
      timers.filter((timer) => !timer.cleared && timer.ms === ms)
        .forEach((timer) => {
          timer.cleared = true;
          timer.fn();
        });
    },
    pending() {
      return timers.filter((timer) => !timer.cleared);
    },
  };
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return {promise, resolve, reject};
}

function buildContext({respond, rows, showToastImpl = () => {}, chat}) {
  const timers = makeTimers();
  const fetchCalls = [];
  const context = {
    console,
    fetch: async (url, opts) => {
      fetchCalls.push({url, opts});
      return respond(url, opts);
    },
    fetchCalls,
    JSON_HEADERS: {'Content-Type': 'application/json'},
    crypto: {randomUUID: () => 'archive-request-id'},
    escapeHtml,
    escapeHtmlAttr: (value) => escapeHtml(value == null ? '' : String(value)),
    showToast: showToastImpl,
    setTimeout: timers.setTimeout,
    clearTimeout: timers.clearTimeout,
    SESSION_ID: 'other-session',
    updateSidebarHighlight: () => {},
    switchSession: async () => {},
    renderNoActiveSessionView: () => {},
    archivedForgetSession: () => {},
    forgetSessionFacts: () => {},
    switchSidebarFilter: () => {},
    document: makeDocument(rows),
    CustomEvent: FakeCustomEvent,
  };
  if (chat !== undefined) context.Chat = chat;
  context.globalThis = context;
  vm.createContext(context);
  runIconModule(context);
  loadScripts(context, ['sidebar/namespace.js']);
  loadScripts(context, ['utils.js']);
  context.Sidebar.removeSessionFromRenderedList = () => true;
  loadScripts(context, ['sidebar/session-actions.js']);
  return {context, timers, fetchCalls};
}

const defaultRows = () => new Map([
  ['session-mgr-1', sessionRow('mgr-1', {name: 'Fix the backup script'})],
  ['session-child-1', sessionRow('child-1', {name: 'Backup drill'})],
]);

// The status read's answer: the manager's own stored status, one open
// descendant with a waiting item and a milestone, and nothing derived.
function statusBody(overrides = {}) {
  return {
    session_id: 'mgr-1',
    own_task_state: 'open',
    web_status: {
      goal: 'Ship the fix',
      now: 'working',
      updated_at: '2026-01-01T00:00:00Z',
      waiting: [
        {item_id: 'w-1', answered: false, text: 'Approve the rollback plan?'},
        {item_id: 'w-2', answered: true, text: 'Already answered?'},
      ],
      remaining: ['Write the report', 'Ship the fix'],
    },
    derived_waiting: [],
    login_waiting: [],
    descendants: [
      {
        session_id: 'child-1',
        name: 'Backup drill',
        updated_at: '2026-01-01T00:00:00Z',
        waiting: [{item_id: 'cw-1', answered: false, text: 'Child waiting item?'}],
        remaining: ['Child milestone'],
      },
    ],
    children: [],
    ...overrides,
  };
}

const archiveOk = async () => jsonResponse({archived: ['mgr-1']});

// A respond that answers the status read from `statusGate` and the archive POST at once.
function statusThenArchive(statusGate) {
  return async (url) => {
    if (url.startsWith('/api/internal/web/status')) return statusGate.promise;
    if (url.endsWith('/archive')) return archiveOk();
    return jsonResponse({});
  };
}

const settle = () => new Promise((resolve) => setImmediate(resolve));

const statusCalls = (context) => context.fetchCalls
  .filter((call) => call.url.startsWith('/api/internal/web/status'));
const archivePosts = (context) => context.fetchCalls
  .filter((call) => call.opts && call.opts.method === 'POST' && call.url.endsWith('/archive'));

function openDialog(context, id = 'mgr-1') {
  context.archiveSession(id);
  const overlay = context.document.getElementById('confirm-overlay');
  assert.ok(overlay, 'the confirmation dialog is open');
  return overlay;
}

function checkBox(context) {
  const overlay = context.document.getElementById('confirm-overlay');
  return overlay && overlay.querySelector('#confirm-check');
}

function okButton(context) {
  const overlay = context.document.getElementById('confirm-overlay');
  return overlay && overlay.querySelector('#confirm-ok-btn');
}

test('the archive dialog lists the session\'s and its descendants\' unfinished items', async () => {
  const statusGate = deferred();
  const {context} = buildContext({
    respond: statusThenArchive(statusGate),
    rows: defaultRows(),
  });

  const overlay = openDialog(context);
  const box = checkBox(context);
  assert.ok(box, 'the check box is under the session name');
  assert.match(box.innerHTML, /Checking for unfinished items/);
  assert.equal(okButton(context).disabled, true, 'Archive waits for the read');

  statusGate.resolve(jsonResponse(statusBody()));
  await settle();
  await settle();

  const html = box.innerHTML;
  assert.match(html, /Waiting on you \(2\)/);
  assert.match(html, /Approve the rollback plan\?/);
  assert.doesNotMatch(html, /Already answered\?/, 'the answered item is left out');
  assert.match(html, /Child waiting item\?/);
  assert.match(html, /child session: Backup drill/);
  assert.match(html, /Remaining \(3\)/);
  assert.match(html, /Write the report/);
  assert.match(html, /Child milestone/);
  assert.equal(okButton(context).disabled, false, 'Archive is free once the read answers');
  assert.ok(overlay.querySelector('#confirm-dialog').classList.contains('confirm-dialog-wide'));

  overlay.querySelector('#confirm-ok-btn').fire('click');
  await settle();
  assert.deepEqual(archivePosts(context).map((call) => call.url), ['/api/sessions/mgr-1/archive']);
});

test('an item whose text carries markup cannot inject HTML', async () => {
  const statusGate = deferred();
  const body = statusBody();
  body.web_status.waiting = [{item_id: 'w-x', answered: false, text: 'Approve <img src=x onerror=alert(1)> now?'}];
  body.web_status.remaining = [];
  body.descendants = [];
  const {context} = buildContext({respond: statusThenArchive(statusGate), rows: defaultRows()});

  openDialog(context);
  statusGate.resolve(jsonResponse(body));
  await settle();
  await settle();

  const html = checkBox(context).innerHTML;
  assert.doesNotMatch(html, /<img/);
  assert.match(html, /Approve &lt;img src=x onerror=alert\(1\)&gt; now\?/);
});

test('a session with nothing unfinished gets the dialog as it was', async () => {
  const statusGate = deferred();
  const body = statusBody({
    web_status: {goal: '', now: '', updated_at: '2026-01-01T00:00:00Z', waiting: [], remaining: []},
    descendants: [],
  });
  const {context} = buildContext({respond: statusThenArchive(statusGate), rows: defaultRows()});

  openDialog(context);
  statusGate.resolve(jsonResponse(body));
  await settle();
  await settle();

  const box = checkBox(context);
  assert.equal(box.removed, true, 'the empty list leaves no box');
  const overlay = context.document.getElementById('confirm-overlay');
  assert.doesNotMatch(overlay.innerHTML, /Waiting on you/);

  overlay.querySelector('#confirm-ok-btn').fire('click');
  await settle();
  assert.deepEqual(archivePosts(context).map((call) => call.url), ['/api/sessions/mgr-1/archive']);
});

test('a read past three seconds says the items could not be read and frees Archive', async () => {
  const statusGate = deferred();
  const {context, timers} = buildContext({respond: statusThenArchive(statusGate), rows: defaultRows()});

  openDialog(context);
  assert.equal(okButton(context).disabled, true);

  timers.run(3000);
  await settle();

  const box = checkBox(context);
  assert.match(box.innerHTML, /Could not read the unfinished items/);
  assert.equal(okButton(context).disabled, false, 'Archive works again after the bound');

  // A late answer changes nothing.
  statusGate.resolve(jsonResponse(statusBody()));
  await settle();
  await settle();
  assert.match(checkBox(context).innerHTML, /Could not read the unfinished items/);

  context.document.getElementById('confirm-overlay').querySelector('#confirm-ok-btn').fire('click');
  await settle();
  assert.deepEqual(archivePosts(context).map((call) => call.url), ['/api/sessions/mgr-1/archive']);
});

test('a failed read says the items could not be read and frees Archive', async () => {
  const {context} = buildContext({
    respond: async (url) => {
      if (url.startsWith('/api/internal/web/status')) return jsonResponse({detail: 'no'}, 500);
      if (url.endsWith('/archive')) return archiveOk();
      return jsonResponse({});
    },
    rows: defaultRows(),
  });

  openDialog(context);
  await settle();
  await settle();

  assert.match(checkBox(context).innerHTML, /Could not read the unfinished items/);
  assert.equal(okButton(context).disabled, false);

  context.document.getElementById('confirm-overlay').querySelector('#confirm-ok-btn').fire('click');
  await settle();
  assert.deepEqual(archivePosts(context).map((call) => call.url), ['/api/sessions/mgr-1/archive']);
});

test('Enter before the answer sends nothing; Enter after it archives', async () => {
  const statusGate = deferred();
  const {context} = buildContext({respond: statusThenArchive(statusGate), rows: defaultRows()});

  openDialog(context);
  context.document.pressKey('Enter');
  await settle();
  assert.deepEqual(archivePosts(context), [], 'Enter waits for the read');

  statusGate.resolve(jsonResponse(statusBody()));
  await settle();
  await settle();
  context.document.pressKey('Enter');
  await settle();
  assert.deepEqual(archivePosts(context).map((call) => call.url), ['/api/sessions/mgr-1/archive']);
});

test('Cancel works while the read is pending, and its late answer changes nothing', async () => {
  const statusGate = deferred();
  const {context} = buildContext({respond: statusThenArchive(statusGate), rows: defaultRows()});

  const overlay = openDialog(context);
  overlay.querySelector('#confirm-cancel-btn').fire('click');
  await settle();
  assert.equal(context.document.getElementById('confirm-overlay'), null);

  statusGate.resolve(jsonResponse(statusBody()));
  await settle();
  await settle();
  assert.equal(context.document.getElementById('confirm-overlay'), null, 'the late answer opens nothing');
  assert.deepEqual(archivePosts(context), []);
});

test('an answer for a dialog since reopened for another session changes nothing', async () => {
  const firstGate = deferred();
  const secondGate = deferred();
  const {context} = buildContext({
    respond: async (url) => {
      if (url.includes('session_id=mgr-1')) return firstGate.promise;
      if (url.includes('session_id=child-1')) return secondGate.promise;
      if (url.endsWith('/archive')) return archiveOk();
      return jsonResponse({});
    },
    rows: defaultRows(),
  });

  openDialog(context, 'mgr-1');
  context.document.getElementById('confirm-overlay').querySelector('#confirm-cancel-btn').fire('click');
  await settle();

  openDialog(context, 'child-1');
  secondGate.resolve(jsonResponse(statusBody({session_id: 'child-1', descendants: []})));
  await settle();
  await settle();
  const box = checkBox(context);
  assert.match(box.innerHTML, /Waiting on you \(1\)/, 'the second dialog shows its own list');

  // The first session's late answer must not touch the open dialog.
  firstGate.resolve(jsonResponse(statusBody()));
  await settle();
  await settle();
  assert.match(checkBox(context).innerHTML, /Waiting on you \(1\)/);
  assert.doesNotMatch(checkBox(context).innerHTML, /Backup drill/);
});

test('a row of a kind that stores no status opens the dialog with no read', async () => {
  const rows = new Map([['session-w-1', sessionRow('w-1', {name: 'A worker', profile: 'worker'})]]);
  const {context} = buildContext({
    respond: async (url) => {
      if (url.endsWith('/archive')) return archiveOk();
      return jsonResponse({});
    },
    rows,
  });

  const overlay = openDialog(context, 'w-1');
  await settle();

  assert.equal(checkBox(context), null, 'no check box without a status read');
  assert.equal(statusCalls(context).length, 0, 'no status read for a statusless kind');
  assert.equal(okButton(context).disabled, false, 'Archive is free at once');

  overlay.querySelector('#confirm-ok-btn').fire('click');
  await settle();
  assert.deepEqual(archivePosts(context).map((call) => call.url), ['/api/sessions/w-1/archive']);
});

test('a done click still in flight keeps its item out of the list', async () => {
  const statusGate = deferred();
  const body = statusBody();
  body.descendants = [];
  const {context} = buildContext({
    respond: statusThenArchive(statusGate),
    rows: defaultRows(),
    chat: {
      statusItemChecked: (sessionId, itemId, answered) => answered === true
        || (sessionId === 'mgr-1' && itemId === 'w-1'),
    },
  });

  openDialog(context);
  statusGate.resolve(jsonResponse(body));
  await settle();
  await settle();

  const html = checkBox(context).innerHTML;
  assert.doesNotMatch(html, /Approve the rollback plan\?/, 'the pending done click reads checked');
  assert.match(html, /Remaining \(2\)/);
});
