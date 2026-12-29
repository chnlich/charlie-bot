const assert = require('node:assert/strict');
const {createHash} = require('node:crypto');
const test = require('node:test');
const vm = require('node:vm');

const {
  FakeElement,
  fakeEngineNode,
  makeEngineTimers,
  installEngineTimers,
  installScrollTopClamp,
  settle,
  distanceFromBottom,
  eMsg,
  eTurn,
} = require('./turn_engine_harness');
const {baseSessionContext, createChatSidebarContext, OFFLINE_PANEL_MARK} = require('./session_context_stub');
const {createFakeWebSocketClass} = require('./lib/browser_apis');
const {loadWebsocketModules} = require('./websocket_context_stub');
const {runIconModule, loadScripts} = require('./lib/static_sources');
const {jsonResponse} = require('./lib/fetch_mock');

// ---------------------------------------------------------------------------
// The session status surfaces (chat/status-panel.js) on a page of the real chat,
// sidebar, tab and WebSocket modules. The Status view panel (#status-panel) takes
// the message list's place while Status is selected in the Chat view toggle
// (chat/for-you.js). The waiting count shows on the toggle option's badge.
// Rows are read back by their data attributes, so a case asserts structure
// and the values the view carries, not the labels. The phone layout comes from a
// platform stub that switchLayout drives the way platform.js does: a mode change
// runs each onChange callback.
// ---------------------------------------------------------------------------

const STATUS = {
  goal: 'Ship the status panel',
  now: 'Frontend under review',
  remaining: [],
  waiting: [
    {text: 'Decide the sample size', link: 'https://example.com/plan'},
    {text: 'Approve the deploy', link: null},
  ],
  updated_at: '2026-10-16T20:00:00Z',
};

const NEWER = {
  goal: 'Ship the status panel',
  now: 'Tests running',
  remaining: [],
  waiting: [{text: 'Review the diff', link: null}],
  updated_at: '2026-10-16T21:00:00Z',
};

const OLDER = {
  goal: 'Ship the status panel',
  now: 'Planning',
  remaining: [],
  waiting: [],
  updated_at: '2026-10-16T19:00:00Z',
};

const CHILD_ID = 'child-aaaaaaaa-1111';
const OTHER_CHILD_ID = 'child-bbbbbbbb-2222';

const NOW_CHILDREN = [
  {session_id: CHILD_ID, name: 'Child one', now: 'Waiting for the sweep', updated_at: '2026-10-16T20:30:00Z'},
  {session_id: OTHER_CHILD_ID, name: 'Child two', now: 'Tests running', updated_at: '2026-10-16T20:10:00Z'},
];

function descendantRows(...counts) {
  return counts.map((n, i) => ({
    session_id: i === 0 ? CHILD_ID : OTHER_CHILD_ID,
    name: i === 0 ? 'Child one' : 'Child two',
    updated_at: '2026-10-16T20:30:00Z',
    waiting: Array.from({length: n}, (_, j) => ({text: `item ${i}.${j}`, link: null})),
  }));
}

// One page: the chat and sidebar modules, the WebSocket transport and core handlers,
// and a descendant GET answered from `page.descendants`.
function panelRig() {
  const root = new FakeElement('DIV', {id: 'messages', className: 'space-y-3'});
  const stream = new FakeElement('DIV', {id: 'streaming-msg'});
  root.appendChild(stream);
  // The elements carry the template's classes (index.html), the way the page's markup builds them.
  const chat = new FakeElement('DIV', {id: 'tab-chat', className: 'flex-1 flex flex-col min-h-0 min-w-0 relative'});
  const panel = new FakeElement('DIV', {
    id: 'status-panel',
    className: 'hidden flex-1 min-h-0 min-w-0 overflow-y-auto bg-slate-900 p-4 text-xs space-y-1',
  });
  const badge = new FakeElement('SPAN', {id: 'status-waiting-count', className: 'hidden'});
  const chatButton = new FakeElement('BUTTON', {id: 'btn-chat', className: 'bg-blue-600/20 text-blue-300'});
  // The view toggle as index.html renders it: For you and Everything always, the
  // Status option hidden until a web session opens. The badge is the option's span.
  const toggles = ['foryou', 'everything', 'status'].map((option) => {
    const btn = new FakeElement('BUTTON', option === 'status' ? {className: 'hidden'} : {});
    btn.dataset.chatViewOption = option;
    if (option === 'status') btn.appendChild(badge);
    return btn;
  });
  const scrollButton = new FakeElement('BUTTON', {id: 'scroll-to-bottom', className: 'hidden'});
  const inputArea = new FakeElement('DIV', {id: 'input-area'});
  const elements = new Map([
    ['messages', root], ['streaming-msg', stream], ['tab-chat', chat], ['status-panel', panel],
    ['status-waiting-count', badge], ['btn-chat', chatButton],
    ['scroll-to-bottom', scrollButton], ['input-area', inputArea],
  ]);
  const page = {
    own_task_state: 'open', web_status: null, descendants: [], children: [], derived_waiting: [], login_waiting: [],
  };
  const statusGets = [];
  const posts = [];
  const postResults = [];
  const statusGetErrors = [];
  let postHandler = null;
  const statusTimers = {
    now: Date.now(),
    nextId: 1,
    jobs: new Map(),
    setTimeout(fn, delay) {
      const id = this.nextId++;
      this.jobs.set(id, {at: this.now + delay, fn});
      return id;
    },
    clearTimeout(id) {
      this.jobs.delete(id);
    },
    advance(ms) {
      this.now += ms;
      while (true) {
        const next = [...this.jobs.entries()].filter(([, job]) => job.at <= this.now)
          .sort((a, b) => a[1].at - b[1].at)[0];
        if (!next) return;
        this.jobs.delete(next[0]);
        next[1].fn();
      }
    },
  };
  const documentListeners = new Map();
  const windowListeners = new Map();
  const {context} = baseSessionContext();
  const layout = {mode: 'desktop', callbacks: []};
  context.platform = {
    get isMobile() { return layout.mode !== 'desktop'; },
    onChange(fn) { layout.callbacks.push(fn); },
  };
  context.document.createElement = (tag) => new FakeElement(tag);
  context.document.createElementNS = (_namespace, tag) => new FakeElement(tag);
  context.document.addEventListener = (type, fn) => {
    const listeners = documentListeners.get(type) || [];
    listeners.push(fn);
    documentListeners.set(type, listeners);
  };
  context.window.addEventListener = (type, fn) => {
    const listeners = windowListeners.get(type) || [];
    listeners.push(fn);
    windowListeners.set(type, listeners);
  };
  context.document.removeEventListener = (type, fn) => {
    documentListeners.set(type, (documentListeners.get(type) || []).filter((listener) => listener !== fn));
  };
  context.window.removeEventListener = (type, fn) => {
    windowListeners.set(type, (windowListeners.get(type) || []).filter((listener) => listener !== fn));
  };
  context.setTimeout = (fn, delay) => statusTimers.setTimeout(fn, delay);
  context.clearTimeout = (id) => statusTimers.clearTimeout(id);
  const RealDate = Date;
  context.Date = class StatusFakeDate extends RealDate {
    static now() { return statusTimers.now; }
  };
  context.document.createTreeWalker = () => ({});
  context.document.getElementById = (id) => elements.get(id) || null;
  context.document.querySelector = () => null;
  context.document.querySelectorAll = (selector) =>
    selector === '[data-chat-view-option]' ? toggles : [];
  const timers = makeEngineTimers();
  installEngineTimers(context, timers);
  context.setTimeout = (fn, delay) => statusTimers.setTimeout(fn, delay);
  context.clearTimeout = (id) => statusTimers.clearTimeout(id);
  context.setInterval = () => 0;
  context.clearInterval = () => {};
  context.fetch = async (url, options = {}) => {
    if (url.startsWith('/api/internal/web/status')) {
      statusGets.push(url);
      const error = statusGetErrors.shift();
      if (error) throw error;
      const sessionId = url.slice(url.indexOf('session_id=') + 'session_id='.length);
      return {ok: true, status: 200, json: async () => ({
        session_id: sessionId, own_task_state: page.own_task_state, web_status: page.web_status,
        descendants: page.descendants.map(normalizeDescendantRow), children: page.children,
        derived_waiting: page.derived_waiting, login_waiting: page.login_waiting,
      })};
    }
    if (url.startsWith('/api/chat/')) {
      const request = {url, options, body: JSON.parse(options.body)};
      posts.push(request);
      if (postHandler) await postHandler(request);
      const result = postResults.shift() || {status: 202};
      if (result instanceof Error) throw result;
      return {ok: result.status >= 200 && result.status < 300, status: result.status, json: async () => ({})};
    }
    return jsonResponse([]);
  };
  context.marked = {parse: (text) => text, Renderer: function Renderer() {}, use() {}};
  context.wsUrlWithToken = (path) => path;
  context.WebSocket = createFakeWebSocketClass();
  context.eventCursor = 0;
  context.reconnectDelay = 1000;
  // tabs.js loads in the connection layer, before the sidebar module that calls switchTab on it.
  vm.createContext(context);
  runIconModule(context);
  loadScripts(context, ['comment_post.js', 'tabs.js']);
  createChatSidebarContext(context);
  context.Chat.buildTurnEngineMessageNode = fakeEngineNode;
  loadWebsocketModules(context);
  // The message list is the other suites' subject: a live message lands there
  // through the stub, and the status panel reads the message it is handed.
  context.appendMessageObject = () => {};
  function fireDocument(type) {
    for (const fn of documentListeners.get(type) || []) fn({type});
  }
  function fireWindow(type) {
    for (const fn of windowListeners.get(type) || []) fn({type});
  }
  function removePanel() {
    elements.delete('status-panel');
    elements.delete('status-waiting-count');
  }
  return {context, root, stream, chat, panel, badge, toggles, scrollButton, inputArea, page, statusGets, posts,
    postResults, statusGetErrors, setPostHandler(fn) { postHandler = fn; }, layout, timers, statusTimers,
    fireDocument, fireWindow, removePanel, FakeWebSocket: context.WebSocket};
}

// A layout switch as platform.js makes it: the mode changes, then each callback runs with the new and old mode.
function switchLayout(rig, mode) {
  const previous = rig.layout.mode;
  rig.layout.mode = mode;
  rig.layout.callbacks.forEach((fn) => fn(mode, previous));
}

// The element and every element under it, in document order.
function allElements(el) {
  return [el, ...el.children.flatMap(allElements)];
}

// The descendant GET resolves in microtasks: a case reads the panel after one turn of the queue.
function settled() {
  return new Promise((resolve) => setImmediate(resolve));
}

// Selects the Status view the way the toggle's click does.
function selectStatus(rig) {
  rig.context.setChatView('status');
}

// The toggle's Status option, hidden until a web session opens.
function statusOption(rig) {
  return rig.toggles[2];
}

// Opens a session the way switchSession does: SESSION_ID first, then the render.
async function openSession(rig, session, messages = []) {
  const data = Object.assign({
    id: 'session-a',
    name: 'Session a',
    profile: 'manager',
    backend: 'claude-opus-4.6',
    round_ratings: {},
    task_parent_id: null,
  }, session);
  const historyStatus = messages.filter((message) => message.role === 'web_status')
    .map((message) => message.web_status).at(-1);
  rig.page.web_status = data.web_status ? normalizeStatus(data.web_status) : historyStatus ? normalizeStatus(historyStatus) : null;
  rig.context.SESSION_ID = data.id;
  rig.context.renderSessionView({
    session: data,
    messages,
    pending_draft: null,
    event_count: 0,
    oldest_message_ordinal: 0,
    active_backend: 'claude-opus-4.6',
    active_backend_type: '',
    switchable_backends: [],
    has_more: false,
  });
  await settled();
}

// The item id the server derives: the first 16 hex characters of the SHA-256 of the item's text, context and link,
// joined by NUL bytes, with an absent context or link read as empty.
function itemIdOf(text, context = '', link = null) {
  return createHash('sha256').update(`${text}\0${context || ''}\0${link || ''}`).digest('hex').slice(0, 16);
}

function withItemId(item) {
  return {...item, item_id: itemIdOf(item.text, item.context, item.link)};
}

function normalizeStatus(status) {
  return {
    ...status,
    waiting: status.waiting.map((item) => ({
      ...withItemId(item),
      since: item.since || status.updated_at,
      shown_since: item.shown_since || item.since || status.updated_at,
      answered: item.answered === true,
    })),
  };
}

// A descendant row as the status read answers it: each stored item with its id and its answered flag.
function normalizeDescendantRow(row) {
  return {
    ...row,
    waiting: row.waiting.map((item) => ({
      ...withItemId(item),
      answered: item.answered === true,
    })),
  };
}

// The Status view's rows, in order.
function viewKinds(panel) {
  return panel.children.map((el) => el.dataset.statusRow);
}

function viewRow(panel, kind) {
  return panel.children.find((el) => el.dataset.statusRow === kind);
}

function viewWaitingItems(panel) {
  return viewRow(panel, 'waiting').querySelectorAll('[data-waiting-item]');
}

function viewChildItems(panel) {
  return panel.querySelectorAll('[data-child-item]');
}

function viewChildNowItems(panel) {
  return panel.querySelectorAll('[data-child-now-item]');
}

// The done checkbox of an own stored item, by its place in the Waiting on you row.
function doneCheck(rig, index = 0) {
  return viewWaitingItems(rig.panel)[index].querySelector('[data-done-check]');
}

// A user's click on the checkbox: the box takes its new state, then its change event runs.
function toggleDone(rig, index = 0) {
  const box = doneCheck(rig, index);
  box.checked = !box.checked;
  box.onchange();
}

// Every button in the panel except the Context folds' toggles.
function nonFoldButtons(panel) {
  return allElements(panel).filter((el) => el.tagName === 'BUTTON' && !el.dataset.contextToggle);
}

function waitingHeaderControls(rig) {
  return viewRow(rig.panel, 'waiting').querySelector('[data-waiting-header-controls]');
}

// The socket of the open page: an open event, then one server frame.
async function deliver(rig, frame) {
  rig.context.connectWS();
  const socket = rig.FakeWebSocket.instances[rig.FakeWebSocket.instances.length - 1];
  socket.emitOpen();
  socket.emitMessage(frame);
  await settled();
}

test('the Status view badge carries this session\'s waiting count and hides at 0', async () => {
  const rig = panelRig();
  rig.page.descendants = descendantRows(2, 1);
  await openSession(rig, {web_status: STATUS});
  assert.equal(rig.badge.classList.contains('hidden'), false, 'two waiting items show the badge');
  assert.equal(rig.badge.textContent, '2');

  // A child session's waiting items stay out of the badge: the count is this
  // session's own Waiting on you list.
  await openSession(rig, {web_status: {...STATUS, waiting: []}});
  assert.equal(rig.badge.classList.contains('hidden'), true, 'an empty waiting list hides the badge');
  assert.equal(rig.badge.textContent, '');

  await openSession(rig, {web_status: null});
  assert.equal(rig.badge.classList.contains('hidden'), true, 'no status hides the badge');
});

test('the Status view panel scrolls by itself with no height cap', async () => {
  const rig = panelRig();
  rig.page.descendants = descendantRows(1);
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  assert.equal(rig.panel.classList.contains('overflow-y-auto'), true, 'the panel scrolls by itself');
  assert.equal(/max-h-/.test(rig.panel.className), false, 'no height cap cuts the waiting items off');
});

test('the Status view shows Goal, Now, Waiting on you, children and child Now rows in order', async () => {
  const rig = panelRig();
  rig.page.descendants = descendantRows(2, 1);
  rig.page.children = NOW_CHILDREN;
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  assert.equal(rig.panel.classList.contains('hidden'), false);
  assert.deepEqual(viewKinds(rig.panel), ['goal', 'now', 'waiting', 'children', 'children-now']);
  assert.equal(viewRow(rig.panel, 'goal').children[1].textContent, STATUS.goal);
});

test('the Status view lists the Remaining milestones in order between Goal and Now', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {...STATUS, remaining: ['Land the list', 'Read back the trial']}});
  selectStatus(rig);
  assert.deepEqual(viewKinds(rig.panel).slice(0, 4), ['goal', 'remaining', 'now', 'waiting']);
  const row = viewRow(rig.panel, 'remaining');
  assert.equal(row.querySelector('[data-remaining-count]').textContent, '2 left');
  assert.deepEqual(
    [...row.querySelectorAll('[data-remaining-item]')].map((el) => el.textContent),
    ['1. Land the list', '2. Read back the trial'],
  );
});

test('the Now row carries the full text and its update time', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  const row = viewRow(rig.panel, 'now');
  assert.equal(row.children[1].children[0].textContent, STATUS.now);
  assert.equal(row.querySelector('[data-status-updated]').dataset.statusUpdated, STATUS.updated_at);
});

test('own Waiting on you items show open Contexts; the empty list reads "Nothing"', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {
    ...STATUS,
    waiting: [{text: 'Decide the size', context: 'The sweep costs $5 an hour.', link: null}],
  }});
  selectStatus(rig);
  const item = viewWaitingItems(rig.panel)[0];
  const toggle = item.querySelector('[data-context-toggle]');
  const body = item.querySelector('[data-context-body]');
  assert.equal(toggle.getAttribute('aria-expanded'), 'true', 'an own item shows its Context open');
  assert.equal(body.classList.contains('hidden'), false);
  assert.equal(body.textContent, 'The sweep costs $5 an hour.');

  toggle.onclick();
  assert.equal(toggle.getAttribute('aria-expanded'), 'false');
  assert.equal(body.classList.contains('hidden'), true, 'the fold still closes on click');

  const empty = panelRig();
  await openSession(empty, {web_status: {...STATUS, waiting: []}});
  selectStatus(empty);
  assert.equal(viewRow(empty.panel, 'waiting').querySelectorAll('[data-waiting-empty]').length, 1);
  assert.equal(viewWaitingItems(empty.panel).length, 0);
});

test('a link inside an item context becomes an anchor through safeLink', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {
    ...STATUS,
    waiting: [{
      text: 'Decide the size',
      context: 'Evidence: https://example.com/plan and /absolute_filepath/tmp/page.html',
      link: null,
    }],
  }});
  selectStatus(rig);
  const body = viewWaitingItems(rig.panel)[0].querySelector('[data-context-body]');
  const anchors = allElements(body).filter((el) => el.tagName === 'A');
  assert.deepEqual(anchors.map((el) => el.href), ['https://example.com/plan', '/absolute_filepath/tmp/page.html']);
});

test('waiting links and context answer to the holder without changing the stored link', async () => {
  const rig = panelRig();
  rig.context.URL = URL;
  rig.context.window.location = new URL('https://site.test/');
  const link = '/absolute_filepath/s/owner/artifacts/a.html?diff=1';
  const item = {text: 'Choose', link: link + '#old', context: link};
  rig.page.descendants = [{session_id: CHILD_ID, name: 'Child', waiting: [item]}];
  const auth = '/host-auth#sudo:123';
  await openSession(rig, {web_status: {...STATUS, waiting: [item, {text: 'Authorize', link: auth}]}});
  selectStatus(rig);
  const [own, login] = viewWaitingItems(rig.panel);
  for (const [row, id] of [[own, 'session-a'], [viewChildItems(rig.panel)[0], CHILD_ID]]) {
    const expected = link + '#cbsession=' + id;
    assert.equal(row.querySelector('[data-open-link]').href, expected + '&section=old');
    const body = row.querySelector('[data-context-body]');
    assert.equal(allElements(body).find((el) => el.tagName === 'A').href, expected);
  }
  assert.equal(login.querySelector('[data-open-link]').href, auth);
  assert.equal(rig.page.web_status.waiting[0].link, link + '#old');
});

test('an item without context renders no fold', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {...STATUS, waiting: [{text: 'Approve the deploy', link: null}]}});
  selectStatus(rig);
  assert.equal(viewWaitingItems(rig.panel)[0].querySelectorAll('[data-context]').length, 0);
});

test('descendant items group by session with the id cut to eight characters and their Contexts folded', async () => {
  const rig = panelRig();
  rig.page.descendants = [{
    session_id: CHILD_ID,
    name: 'Child one',
    updated_at: '2026-10-16T20:30:00Z',
    waiting: [{text: 'Decide the size', context: 'Why the decision comes now.', link: null}],
  }, {
    session_id: OTHER_CHILD_ID,
    name: 'Child two',
    updated_at: '2026-10-16T20:30:00Z',
    waiting: [{text: 'Child two item', link: null}],
  }];
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  const row = viewRow(rig.panel, 'children');
  const headers = row.querySelectorAll('[data-child-group]');
  assert.deepEqual(headers.map((el) => el.textContent),
    ['Child one · ' + CHILD_ID.slice(0, 8), 'Child two · ' + OTHER_CHILD_ID.slice(0, 8)]);
  const items = viewChildItems(rig.panel);
  assert.equal(items.length, 2, 'one line per descendant item under its group');
  const body = items[0].querySelector('[data-context-body]');
  assert.equal(items[0].querySelector('[data-context-toggle]').getAttribute('aria-expanded'), 'false',
      'a descendant context stays folded');
  assert.equal(body.classList.contains('hidden'), true);
  assert.equal(body.textContent, 'Why the decision comes now.');
  const link = items[0].querySelectorAll('[data-open-link]');
  assert.equal(link.length, 1);
  assert.equal(link[0].href, '/?session=' + CHILD_ID, 'the item links to its child session page');
});

test('every Waiting on you item of the session shows in its panel, the user-act ones included', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {
    ...STATUS,
    waiting: [
      {text: 'Decide the size', link: null},
      {text: 'Log into the admin console', link: null},
    ],
  }});
  selectStatus(rig);
  const items = viewWaitingItems(rig.panel).map((el) => el.textContent);
  assert.equal(items.length, 2);
  assert.ok(items[1].includes('Log into the admin console'), items[1]);
  assert.deepEqual(viewKinds(rig.panel), ['goal', 'now', 'waiting']);
  assert.equal(rig.badge.textContent, '2');
});

test('descendant items show in their session group, the user-act ones included', async () => {
  const rig = panelRig();
  rig.page.descendants = [{
    session_id: CHILD_ID,
    name: 'Child one',
    updated_at: '2026-10-16T20:30:00Z',
    waiting: [
      {text: 'Log into the release console', link: null},
      {text: 'Decide the size', link: null},
    ],
  }];
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  const items = viewChildItems(rig.panel).map((el) => el.textContent);
  assert.equal(items.length, 2);
  assert.ok(items[0].includes('Log into the release console'), items[0]);
  assert.ok(items[1].includes('Decide the size'), items[1]);
});

test('a derived item shows under its holder: the session\'s own in Waiting on you, a child\'s in its group', async () => {
  const rig = panelRig();
  rig.page.descendants = [{session_id: OTHER_CHILD_ID, name: 'Child two', updated_at: '2026-10-16T20:30:00Z', waiting: []}];
  rig.page.derived_waiting = [{
    session_id: 'session-a',
    text: 'Approve the ssh login to synthetic-login-host on /host-auth',
    context: 'Synthetic login check',
    link: '/host-auth',
    since: '2026-11-01T21:43:00-07:00',
  }, {
    session_id: OTHER_CHILD_ID,
    text: 'Approve the ssh login to synthetic-other-host on /host-auth',
    context: 'Synthetic login check',
    link: '/host-auth',
    since: '2026-11-01T21:43:00-07:00',
  }];
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  const own = viewWaitingItems(rig.panel).map((el) => el.textContent);
  assert.equal(own.length, 3, 'the two stored items and the derived one');
  assert.ok(own[2].includes('synthetic-login-host'), own[2]);
  const child = viewChildItems(rig.panel).map((el) => el.textContent);
  assert.equal(child.length, 1);
  assert.ok(child[0].includes('synthetic-other-host'), child[0]);
  assert.equal(rig.badge.textContent, '3', 'the badge counts the session\'s own host wait, and not the child\'s');
});

// A login item as the status read stores it: login_target names the login row its link points at.
const LOGIN_LINK = '/host-auth#login:rancher';
const LOGIN_SINCE = '2026-12-04T09:10:00Z';

function loginStored() {
  return {
    ...withItemId({text: 'Rancher approval', context: 'Approve the login in the browser', link: LOGIN_LINK}),
    since: LOGIN_SINCE,
    answered: false,
    login_target: 'rancher',
  };
}

// One merged login row of the read: the session's own item, a child's item and a cron task's derived item.
function loginRowFixture(ownItem) {
  return {
    login: 'rancher',
    link: LOGIN_LINK,
    text: 'Rancher approval',
    context: 'Approve the login in the browser',
    since: LOGIN_SINCE,
    own_item: ownItem,
    sources: [
      {kind: 'session', session_id: 'session-a', name: 'Session a', task: null},
      {kind: 'session', session_id: OTHER_CHILD_ID, name: 'Child two', task: null},
      {kind: 'cron', session_id: 'session-a', name: 'Session a', task: 'nightly'},
    ],
  };
}

test('a login item leaves the ordinary rows and shows as one merged login row with its link and sources', async () => {
  const rig = panelRig();
  const ownLogin = loginStored();
  rig.page.descendants = [{
    session_id: OTHER_CHILD_ID,
    name: 'Child two',
    updated_at: '2026-10-16T20:30:00Z',
    waiting: [{text: 'Rancher approval', context: 'Approve the login in the browser', link: LOGIN_LINK,
      since: LOGIN_SINCE, login_target: 'rancher'}],
  }];
  rig.page.derived_waiting = [{
    session_id: 'session-a', text: 'rancher needs login', context: null, link: LOGIN_LINK,
    since: LOGIN_SINCE, task: 'nightly', login_target: 'rancher',
  }];
  rig.page.login_waiting = [loginRowFixture(ownLogin)];
  await openSession(rig, {web_status: {...STATUS, waiting: [ownLogin, {text: 'Decide the size', link: null}]}});
  selectStatus(rig);
  const plain = viewWaitingItems(rig.panel);
  assert.equal(plain.length, 1, 'only the ordinary item is an ordinary row');
  assert.match(plain[0].textContent, /Decide the size/);
  assert.equal(viewChildItems(rig.panel).length, 0, 'a child login item shows only in the merged row');
  const rows = rig.panel.querySelectorAll('[data-login-item]');
  assert.equal(rows.length, 1, 'the login items of the tree merge into one row');
  const row = rows[0];
  assert.equal(row.dataset.loginItem, 'rancher');
  assert.equal(row.querySelector('[data-open-link]').href, LOGIN_LINK, 'the row opens its login on /host-auth');
  assert.equal(row.querySelector('[data-login-sources]').textContent,
    'Affects 3 items: Session a, Child two, cron task nightly');
  assert.ok(row.querySelector('[data-done-check]'), 'the own item keeps its done checkbox');
  assert.equal(rig.badge.textContent, '2', 'the badge counts the stored items, login items included');
});

test('a merged login row\'s checkbox sends its own item\'s click once the undo window closes', async () => {
  const rig = panelRig();
  const ownLogin = loginStored();
  rig.page.login_waiting = [loginRowFixture(ownLogin)];
  await openSession(rig, {web_status: {...STATUS, waiting: [ownLogin]}});
  selectStatus(rig);
  const box = rig.panel.querySelector('[data-login-item]').querySelector('[data-done-check]');
  box.checked = true;
  box.onchange();
  assert.equal(rig.posts.length, 0, 'the click waits its undo window');
  rig.statusTimers.advance(5000);
  await settled();
  assert.equal(rig.posts.length, 1, 'the closed window posts one click');
  assert.ok(rig.posts[0].body.content.includes(ownLogin.item_id), 'the click names the own item\'s id');
});

test('a login row with one source and no own item shows no checkbox and no sources line', async () => {
  const rig = panelRig();
  rig.page.login_waiting = [{
    login: 'okta',
    link: '/host-auth#login:okta',
    text: 'Okta approval',
    context: null,
    since: LOGIN_SINCE,
    own_item: null,
    sources: [{kind: 'session', session_id: OTHER_CHILD_ID, name: 'Child two', task: null}],
  }];
  await openSession(rig, {web_status: {...STATUS, waiting: []}});
  selectStatus(rig);
  const row = rig.panel.querySelector('[data-login-item]');
  assert.equal(row.dataset.loginItem, 'okta');
  assert.equal(row.querySelector('[data-done-check]'), null, 'a descendant\'s login has no checkbox here');
  assert.equal(row.querySelector('[data-login-sources]'), null, 'one source needs no sources line');
  assert.equal(row.querySelector('[data-open-link]').href, '/host-auth#login:okta');
});

test('a login item alone leaves the sidebar mark off', async () => {
  const {rig, marker} = panelRigWithWaitingMark();
  const ownLogin = loginStored();
  const row = loginRowFixture(ownLogin);
  rig.page.login_waiting = [{...row, sources: row.sources.filter((source) => source.kind === 'session')}];
  await openSession(rig, {web_status: normalizeStatus({...STATUS, waiting: [ownLogin]})});
  selectStatus(rig);
  assert.equal(marker.classList.contains('hidden'), true, 'a stored login item with no held ask lights no sidebar mark');
});

test('an unchecked item beside a login item still shows the sidebar mark', async () => {
  const {rig, marker} = panelRigWithWaitingMark();
  const ownLogin = loginStored();
  rig.page.login_waiting = [loginRowFixture(ownLogin)];
  await openSession(rig, {web_status: normalizeStatus({...STATUS, waiting: [ownLogin, {text: 'Decide', link: null}]})});
  selectStatus(rig);
  assert.equal(marker.classList.contains('hidden'), false, 'the ordinary item lights the sidebar');
});

test('an own Waiting on you row holds its checkbox, text, age, buttons, Open link and Context fold', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {...STATUS, waiting: [{
    text: 'Decide the size',
    context: 'The sweep costs $5 an hour.',
    since: '2026-11-19T08:30:00Z',
    link: 'https://example.com/plan',
    forks: [CHOICE_QUESTION, SECOND_QUESTION],
  }]}});
  selectStatus(rig);
  const item = viewWaitingItems(rig.panel)[0];
  const line = item.children[0];
  assert.deepEqual(line.children.map((el) => el.tagName), ['INPUT', 'SPAN', 'SPAN', 'DIV'],
    'the checkbox leads, then the text, the age and the actions box');
  const actions = line.children[3];
  assert.ok(actions.children.length > 1, 'the actions box holds the shortcut buttons');
  assert.ok(actions.children.slice(0, -1).every((el) => el.tagName === 'BUTTON'), 'the shortcut buttons come first');
  assert.equal(actions.children.at(-1).tagName, 'A', 'the Open link ends the actions box');
  assert.equal(line.children[0].type, 'checkbox');
  assert.equal(item.querySelectorAll('[data-context]').length, 1, 'the Context fold follows the line');
  assert.deepEqual(nonFoldButtons(rig.panel).filter((el) => !el.dataset.shortcutLabel).map((el) => el.textContent), [],
    'no option button and no All as recommended renders, even for an item whose page has questions');
});

test('unchecking a done box inside the undo window sends nothing', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {
    ...STATUS,
    waiting: [{text: 'Wait', since: '2026-11-19T08:30:00Z', link: null}],
  }});
  selectStatus(rig);
  toggleDone(rig);
  assert.equal(doneCheck(rig).checked, true);
  rig.statusTimers.advance(2000);
  toggleDone(rig);
  assert.equal(doneCheck(rig).checked, false, 'the box shows unchecked again');
  rig.statusTimers.advance(5000);
  await settled();
  assert.equal(rig.posts.length, 0, 'an unchecked click sends nothing');
});

test('an answered item shows its box checked and disabled; a list change without the answer unchecks it', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {
    ...STATUS,
    waiting: [{text: 'Finished item', since: '2026-11-19T08:30:00Z', link: null, answered: true}],
  }});
  selectStatus(rig);
  assert.equal(doneCheck(rig).checked, true);
  assert.equal(doneCheck(rig).disabled, true);

  rig.page.web_status = normalizeStatus({...rig.page.web_status,
    waiting: [{text: 'New item', since: '2026-11-19T09:00:00Z', link: null}]});
  await deliver(rig, {type: 'message', message: {
    role: 'web_status', id: 'w-list', content: 'Status updated: Waiting on you', web_status: rig.page.web_status,
  }});
  assert.equal(doneCheck(rig).checked, false);
  assert.equal(doneCheck(rig).disabled, false);
});

test('a sibling added or edited keeps a clicked item checked, and its click names the same item id', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {...STATUS, waiting: [{text: 'Keep this', link: null}]}});
  selectStatus(rig);
  toggleDone(rig);
  rig.page.web_status = normalizeStatus({...rig.page.web_status, waiting: [
    {text: 'Keep this', link: null},
    {text: 'Added sibling', since: '2026-11-19T09:00:00Z', link: null},
  ]});
  await deliver(rig, {type: 'message', message: {
    role: 'web_status', id: 'w-add', content: 'Status updated: Waiting on you', web_status: rig.page.web_status,
  }});
  assert.equal(doneCheck(rig, 0).checked, true, 'adding a sibling keeps the mark');
  rig.page.web_status = normalizeStatus({...rig.page.web_status, waiting: [
    {text: 'Keep this', link: null},
    {text: 'Edited sibling', since: '2026-11-19T09:00:00Z', link: null},
  ]});
  await deliver(rig, {type: 'message', message: {
    role: 'web_status', id: 'w-edit', content: 'Status updated: Waiting on you', web_status: rig.page.web_status,
  }});
  assert.equal(doneCheck(rig, 0).checked, true, 'editing a sibling keeps the mark');
  rig.statusTimers.advance(5000);
  await settled();
  assert.equal(rig.posts.length, 1);
  assert.match(rig.posts[0].body.content,
    new RegExp('· item ' + itemIdOf('Keep this') + ' · since '));
});

test('an edit to the clicked item clears its check and sends no click for the old item', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {...STATUS, waiting: [{text: 'Old item', context: 'First reason', link: null}]}});
  selectStatus(rig);
  toggleDone(rig);
  rig.page.web_status = normalizeStatus({...rig.page.web_status,
    waiting: [{text: 'Old item', context: 'The reason changed', link: null, since: '2026-11-19T09:00:00Z'}]});
  await deliver(rig, {type: 'message', message: {
    role: 'web_status', id: 'w-ctx', content: 'Status updated: Waiting on you', web_status: rig.page.web_status,
  }});
  assert.equal(doneCheck(rig).checked, false, 'the edited item reads unchecked (T1663)');
  rig.statusTimers.advance(5000);
  await settled();
  assert.equal(rig.posts.length, 0, 'the click for the replaced item is not sent');
});

test('an item removed and re-added with the same content starts unchecked', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {...STATUS, waiting: [{text: 'Recurring item', link: null}]}});
  selectStatus(rig);
  toggleDone(rig);
  rig.statusTimers.advance(5000);
  await settled();
  assert.equal(rig.posts.length, 1, 'the first click is sent');

  rig.page.web_status = normalizeStatus({...rig.page.web_status, waiting: []});
  await deliver(rig, {type: 'message', message: {
    role: 'web_status', id: 'w-removed', content: 'Status updated: Waiting on you', web_status: rig.page.web_status,
  }});
  rig.page.web_status = normalizeStatus({...rig.page.web_status,
    waiting: [{text: 'Recurring item', since: '2026-11-20T09:00:00Z', link: null}]});
  await deliver(rig, {type: 'message', message: {
    role: 'web_status', id: 'w-readded', content: 'Status updated: Waiting on you', web_status: rig.page.web_status,
  }});
  assert.equal(doneCheck(rig).checked, false, 'the re-added item starts unchecked');
  assert.equal(doneCheck(rig).disabled, false, 'the re-added item can be clicked again');
});

test('descendant items show no checkbox, and an answered one reads Marked done', async () => {
  const rig = panelRig();
  rig.page.descendants = [{
    session_id: CHILD_ID,
    name: 'Child one',
    updated_at: '2026-10-16T20:30:00Z',
    waiting: [{text: 'Child finished', answered: true, link: null}, {text: 'Child open', link: null}],
  }];
  rig.page.derived_waiting = [{
    session_id: 'session-a', text: 'Derived host item', context: 'Host context', link: null,
  }];
  await openSession(rig, {web_status: {
    ...STATUS,
    waiting: [{text: 'Stored item', link: null}, {text: 'Second stored item', link: null}],
  }});
  selectStatus(rig);
  assert.ok(doneCheck(rig, 0), 'a stored own item has a done checkbox');
  assert.ok(doneCheck(rig, 1));
  assert.equal(viewWaitingItems(rig.panel)[2].querySelectorAll('[data-done-check]').length, 0,
    'a derived host item gets no checkbox');
  const [answered, open] = viewChildItems(rig.panel);
  assert.match(answered.textContent, /Marked done/);
  assert.equal(answered.querySelectorAll('[data-done-check]').length, 0, 'a child item has no checkbox');
  assert.equal(open.querySelectorAll('[data-done-check]').length, 0);
  assert.doesNotMatch(open.textContent, /Marked done/, 'an open child item shows no mark');
});

test('an Undo control shows while a done click waits, cancels it without a send, and leaves once the post begins', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {...STATUS, waiting: [{text: 'Undo me', link: null}]}});
  selectStatus(rig);
  assert.equal(rig.panel.querySelector('[data-undo-click]'), null, 'no click, no Undo');
  toggleDone(rig);
  const strip = rig.panel.querySelector('[data-undo-strip]');
  assert.ok(strip, 'the pending click opens a strip under the items');
  const undo = strip.querySelector('[data-undo-click]');
  assert.ok(undo, 'the strip offers Undo');
  undo.onclick();
  await settled();
  assert.equal(doneCheck(rig).checked, false, 'Undo clears the pending check');
  rig.statusTimers.advance(5000);
  await settled();
  assert.equal(rig.posts.length, 0, 'an undone click sends nothing');

  toggleDone(rig);
  rig.statusTimers.advance(5000);
  await settled();
  assert.equal(rig.posts.length, 1, 'a click left alone for five seconds sends once');
  assert.equal(rig.panel.querySelector('[data-undo-click]'), null, 'no Undo once the post begins');
});

test('a done click keeps its undo timer through redraw and sends the exact text at five seconds', async () => {
  const rig = panelRig();
  const since = '2026-11-19T08:30:00Z';
  await openSession(rig, {web_status: {
    ...STATUS,
    waiting: [{text: 'Private item text', context: 'Private context', since, link: null}],
  }});
  selectStatus(rig);
  toggleDone(rig);
  assert.equal(doneCheck(rig).checked, true);
  assert.equal(doneCheck(rig).disabled, false, 'the click is still undoable');
  assert.equal(rig.posts.length, 0, 'the click is still undoable');

  rig.page.web_status = normalizeStatus({...rig.page.web_status, now: 'A redraw', updated_at: '2026-10-16T22:00:00Z'});
  rig.context.observeWebStatusMessages([{role: 'web_status', web_status: rig.page.web_status}]);
  await settled();
  assert.equal(doneCheck(rig).checked, true, 'the pending box survives a redraw');
  rig.statusTimers.advance(4999);
  await settled();
  assert.equal(rig.posts.length, 0, 'nothing is sent before five seconds');
  rig.statusTimers.advance(1);
  await settled();
  const post = rig.posts[0];
  assert.equal(rig.posts.length, 1, 'one click sends one request');
  assert.equal(post.url, '/api/chat/session-a/message');
  assert.equal(post.body.request_id, 'status-done-session-a-' + post.body.request_id.slice('status-done-session-a-'.length));
  assert.match(post.body.request_id, /^status-done-session-a-\d+$/);
  assert.equal(post.body.content,
    '[Status · Waiting on you]\n\n1. ▸ Waiting on you · session session-a · item ' +
      itemIdOf('Private item text', 'Private context') + ' · since ' + since + '\n   ↳ Done');
  assert.equal(post.body.content.includes('Private item text'), false);
  assert.equal(post.body.content.includes('Private context'), false);
  assert.equal(post.options.keepalive, false, 'a click sent when its window closes is not keepalive');
  assert.match(waitingHeaderControls(rig).textContent, /Sent: the item changed/,
    'a 202 readback without the answered mark reports that the item changed');
});

test('an answered readback marks the item done after a 202', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {...STATUS, waiting: [{text: 'Finish this', link: null}]}});
  rig.setPostHandler(() => {
    rig.page.web_status = normalizeStatus({...rig.page.web_status, waiting: [
      {...rig.page.web_status.waiting[0], answered: true},
    ]});
  });
  selectStatus(rig);
  toggleDone(rig);
  rig.statusTimers.advance(5000);
  await settled();
  assert.equal(doneCheck(rig).checked, true);
  assert.equal(doneCheck(rig).disabled, true, 'the answered box is disabled');
  assert.equal(rig.statusGets.length, 2, 'the server status is read again after 202');
});

// Two open questions of one page, as the status read gives them: the first names a recommendation, the second has
// options and a recommendation too.
const CHOICE_QUESTION = {
  n: '1',
  options: [
    {name: 'keep', text: '「keep」: keep the file.'},
    {name: 'drop', text: '「drop」: drop the file.'},
  ],
  rec: 'keep',
};
const SECOND_QUESTION = {
  n: '2',
  options: [
    {name: 'now', text: '「now」: act now.'},
    {name: 'later', text: '「later」: act later.'},
  ],
  rec: 'later',
};

test('a replaced item moves its pending checkbox to the header and leaves it unsent', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {...STATUS, waiting: [{text: 'Old item', link: null}]}});
  selectStatus(rig);
  toggleDone(rig);
  rig.page.web_status = normalizeStatus({...rig.page.web_status,
    waiting: [{text: 'New item', since: '2026-11-19T09:00:00Z', link: null}]});
  await deliver(rig, {type: 'message', message: {
    role: 'web_status', id: 'w-replaced', content: 'Status updated: Waiting on you', web_status: rig.page.web_status,
  }});
  assert.equal(waitingHeaderControls(rig).querySelectorAll('[data-done-check]')[0].checked, true,
    'the header keeps the pending box');
  assert.match(viewWaitingItems(rig.panel)[0].textContent, /New item/);
  rig.statusTimers.advance(5000);
  await settled();
  assert.equal(rig.posts.length, 0, 'the click names an item the list no longer holds, so nothing is sent');
  assert.equal(waitingHeaderControls(rig).querySelectorAll('[data-done-check]').length, 0,
    'the header box leaves once the click has failed');
});

test('a Now-only push refreshes status without changing the pending click item or timer', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: {...STATUS, waiting: [{text: 'Keep this', link: null}]}});
  selectStatus(rig);
  toggleDone(rig);
  rig.page.web_status = normalizeStatus({...rig.page.web_status, now: 'Now changed', updated_at: '2026-10-16T22:00:00Z'});
  const getsBefore = rig.statusGets.length;
  await deliver(rig, {type: 'message', message: {
    role: 'web_status', id: 'w-now', content: 'Status updated: Now', web_status: rig.page.web_status,
  }});
  assert.equal(rig.statusGets.length, getsBefore + 1);
  assert.equal(viewRow(rig.panel, 'now').children[1].children[0].textContent, 'Now changed');
  assert.equal(doneCheck(rig).checked, true);
  rig.statusTimers.advance(5000);
  await settled();
  assert.match(rig.posts[0].body.content, new RegExp('· item ' + itemIdOf('Keep this') + ' · since '));
});

test('a leave inside the undo window sends the click once with keepalive; Undo sends nothing', async (t) => {
  const makePending = async () => {
    const rig = panelRig();
    await openSession(rig, {web_status: {...STATUS, waiting: [{text: 'Wait', link: null}]}});
    selectStatus(rig);
    toggleDone(rig);
    return rig;
  };
  await t.test('pagehide posts at once to the owner session, keepalive, and the window timer adds no second post',
    async () => {
      const rig = await makePending();
      const getsBefore = rig.statusGets.length;
      rig.fireWindow('pagehide');
      assert.equal(rig.posts.length, 1, 'the leave posts without waiting for the window');
      assert.equal(rig.posts[0].url, '/api/chat/session-a/message');
      assert.equal(rig.posts[0].options.keepalive, true, 'the post outlives the page');
      rig.statusTimers.advance(5000);
      await settled();
      assert.equal(rig.posts.length, 1, 'exactly one post');
      assert.equal(rig.statusGets.length, getsBefore + 1, 'the flushed click reads its owner status back once');
    });
  await t.test('a session switch posts once to the owner session, keepalive, after the panel shows the next session',
    async () => {
      const rig = await makePending();
      rig.fireDocument('charliebot:session-view-teardown');
      await openSession(rig, {id: 'session-b'});
      rig.statusTimers.advance(5000);
      await settled();
      assert.equal(rig.posts.length, 1, 'exactly one post');
      assert.equal(rig.posts[0].url, '/api/chat/session-a/message', 'the click goes to the session it was made in');
      assert.equal(rig.posts[0].options.keepalive, true, 'the post outlives the switch');
      assert.ok(rig.statusGets.some((url) => url.endsWith('session_id=session-a')),
        'the flushed click reads its owner status back after the switch');
    });
  await t.test('Undo, then a later pagehide, sends nothing', async () => {
    const rig = await makePending();
    toggleDone(rig);
    assert.equal(doneCheck(rig).checked, false);
    rig.fireWindow('pagehide');
    rig.statusTimers.advance(5000);
    await settled();
    assert.equal(rig.posts.length, 0, 'an undone click sends nothing, also when the reader leaves');
  });
  await t.test('a leave flushed after the panel is removed from the DOM settles without errors', async () => {
    const rig = await makePending();
    const childrenBefore = [...rig.panel.children];
    rig.postResults.push(new Error('network down'));
    rig.statusGetErrors.push(new Error('network down'));
    rig.removePanel();
    rig.fireDocument('charliebot:session-view-teardown');
    rig.context.clearSessionStatusPanel();
    await settled();
    assert.equal(rig.posts.length, 1);
    assert.equal(rig.posts[0].options.keepalive, true);
    assert.deepEqual(rig.panel.children, childrenBefore,
      'no render touches the removed view after teardown');
  });
});

test('post errors refresh status, keep confirmed marks, report failures and never retry', async (t) => {
  async function sendWith(postResult, {answered = false, refetchError = null} = {}) {
    const rig = panelRig();
    await openSession(rig, {web_status: {...STATUS, waiting: [{text: 'Retry not allowed', link: null}]}});
    if (answered) {
      rig.setPostHandler(() => {
        rig.page.web_status = normalizeStatus({...rig.page.web_status, waiting: [
          {...rig.page.web_status.waiting[0], answered: true},
        ]});
      });
    }
    if (refetchError) rig.statusGetErrors.push(refetchError);
    rig.postResults.push(postResult);
    selectStatus(rig);
    toggleDone(rig);
    rig.statusTimers.advance(5000);
    await settled();
    return rig;
  }
  for (const status of [401, 503]) {
    await t.test('HTTP ' + status, async () => {
      const rig = await sendWith({status});
      assert.equal(rig.posts.length, 1, 'the failed request is never retried');
      assert.match(viewWaitingItems(rig.panel)[0].textContent, /Not sent: HTTP/);
      assert.equal(doneCheck(rig).checked, false);
      assert.equal(doneCheck(rig).disabled, false, 'the unanswered item remains available to mark');
      assert.equal(rig.statusGets.length, 2, 'status is re-read after the failure');
    });
  }
  await t.test('network failure', async () => {
    const rig = await sendWith(new Error('offline'));
    assert.equal(rig.posts.length, 1);
    assert.match(viewWaitingItems(rig.panel)[0].textContent, /Not sent: offline/);
    assert.equal(doneCheck(rig).disabled, false);
  });
  await t.test('confirmed despite the post error', async () => {
    const rig = await sendWith({status: 401}, {answered: true});
    assert.equal(doneCheck(rig).checked, true);
    assert.equal(doneCheck(rig).disabled, true);
    assert.doesNotMatch(viewWaitingItems(rig.panel)[0].textContent, /Not sent/);
  });
  await t.test('status read also fails', async () => {
    const rig = await sendWith({status: 503}, {refetchError: new Error('read offline')});
    assert.match(viewWaitingItems(rig.panel)[0].textContent, /Status unknown: read offline/);
    assert.equal(doneCheck(rig).checked, false, 'unknown status shows no mark');
    assert.equal(doneCheck(rig).disabled, true, 'unknown status cannot send a second click');
  });
});

// A page that shows session 'session-a' with a sidebar row for it: the row's own waiting mark element answers the
// status-panel module's paints.
function panelRigWithWaitingMark() {
  const rig = panelRig();
  const marker = new FakeElement('SPAN', {id: 'waiting-marker-session-a'});
  const lookup = rig.context.document.getElementById;
  rig.context.document.getElementById = (id) => (id === 'waiting-marker-session-a' ? marker : lookup(id));
  return {rig, marker};
}

test('the shown session\'s sidebar mark follows its done boxes: the last check clears it at once', async () => {
  const {rig, marker} = panelRigWithWaitingMark();
  await openSession(rig, {web_status: normalizeStatus({...STATUS, waiting: [{text: 'Only item', link: null}]})});
  selectStatus(rig);
  assert.equal(marker.classList.contains('hidden'), false, 'an unchecked item shows the mark');

  toggleDone(rig);
  assert.equal(marker.classList.contains('hidden'), true,
      'the mark goes as the box is checked, inside the five-second window and before the click lands');

  // The window closes and the server records the click, so the readback after the post reports the item answered.
  rig.setPostHandler(() => {
    rig.page.web_status = normalizeStatus({...rig.page.web_status, waiting: [
      {...rig.page.web_status.waiting[0], answered: true},
    ]});
  });
  rig.statusTimers.advance(5000);
  await settled();
  assert.equal(rig.posts.length, 1, 'the closed window posts the one click');
  assert.equal(marker.classList.contains('hidden'), true, 'the sent click keeps the mark off');
});

test('unchecking inside the undo window brings the shown session\'s sidebar mark back', async () => {
  const {rig, marker} = panelRigWithWaitingMark();
  await openSession(rig, {web_status: normalizeStatus({...STATUS, waiting: [{text: 'Only item', link: null}]})});
  selectStatus(rig);
  toggleDone(rig);
  assert.equal(marker.classList.contains('hidden'), true, 'the mark goes with the check');

  toggleDone(rig);
  assert.equal(marker.classList.contains('hidden'), false, 'the undone check brings the mark back');
  rig.statusTimers.advance(5000);
  await settled();
  assert.equal(rig.posts.length, 0, 'an undone click posts nothing');
  assert.equal(marker.classList.contains('hidden'), false, 'the item is still unchecked');
});

test('a failed done click brings the shown session\'s sidebar mark back', async () => {
  const {rig, marker} = panelRigWithWaitingMark();
  rig.postResults.push({status: 503});
  await openSession(rig, {web_status: normalizeStatus({...STATUS, waiting: [{text: 'Only item', link: null}]})});
  selectStatus(rig);
  toggleDone(rig);
  assert.equal(marker.classList.contains('hidden'), true, 'the mark goes with the check');
  rig.statusTimers.advance(5000);
  await settled();
  assert.equal(marker.classList.contains('hidden'), false, 'the unsent click puts the mark back');
});

test('a session whose items the server reports answered opens with no sidebar mark', async () => {
  const {rig, marker} = panelRigWithWaitingMark();
  await openSession(rig, {web_status: normalizeStatus({...STATUS, waiting: [
    {text: 'First', link: null, answered: true},
    {text: 'Second', link: null, answered: true},
  ]})});
  assert.equal(marker.classList.contains('hidden'), true, 'every item answered leaves no mark');
});

test('the child Now rows list each open child with its Now, update time and Open link', async () => {
  const rig = panelRig();
  rig.page.children = NOW_CHILDREN;
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  const items = viewChildNowItems(rig.panel);
  assert.equal(items.length, 2, 'one row per child');
  assert.equal(items[0].children[0].textContent, 'Child one · ' + CHILD_ID.slice(0, 8) + ': Waiting for the sweep');
  assert.equal(items[0].querySelectorAll('[data-status-updated]').length, 1, 'the row carries its update time');
  const link = items[0].querySelectorAll('[data-open-link]');
  assert.equal(link.length, 1);
  assert.equal(link[0].href, '/?session=' + CHILD_ID, 'the row links to its child session page');
});

test('without children rows the Status view ends at Waiting on you', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  assert.deepEqual(viewKinds(rig.panel), ['goal', 'now', 'waiting']);
});

test('a session with no status names what the Status view reports, with the child rows beside it', async () => {
  const rig = panelRig();
  rig.page.descendants = descendantRows(1);
  await openSession(rig, {web_status: null});
  selectStatus(rig);
  assert.deepEqual(viewKinds(rig.panel), ['goal', 'none', 'children']);
  assert.equal(viewRow(rig.panel, 'none').querySelectorAll('[data-status-none-note]').length, 1,
    'the empty row states what the view reports and what fills it');
});

test('an unread status shows the loading note after a short wait, and states nothing about the status', async () => {
  const rig = panelRig();
  let answer = null;
  const realFetch = rig.context.fetch;
  rig.context.fetch = async (url, options) => {
    await new Promise((resolve) => { answer = resolve; });
    return realFetch(url, options);
  };
  await openSession(rig, {web_status: null});
  selectStatus(rig);
  assert.deepEqual(viewKinds(rig.panel), [], 'a quick read draws no loading text');
  rig.statusTimers.advance(400);
  assert.deepEqual(viewKinds(rig.panel), ['loading']);
  answer();
  await settled();
  assert.deepEqual(viewKinds(rig.panel), ['goal', 'none'], 'the server answered that there is no status');
});

// What the Status option shows beside its word, and the name it gives that mark.
function badgeState(rig) {
  return rig.badge.classList.contains('hidden')
    ? null : [rig.badge.textContent, rig.badge.getAttribute('aria-label'), rig.badge.getAttribute('title')];
}

// Holds each status read until the returned function is called.
function holdStatusReads(rig) {
  const held = [];
  const realFetch = rig.context.fetch;
  rig.context.fetch = async (url, options) => {
    if (url.startsWith('/api/internal/web/status')) await new Promise((resolve) => held.push(resolve));
    return realFetch(url, options);
  };
  return async () => {
    held.splice(0).forEach((resolve) => resolve());
    await settled();
  };
}

const LOADING_BADGE = ['\u2026', 'Loading the status...', 'Loading the status...'];
const FAILED_BADGE = ['!', 'Could not read the status.', 'Could not read the status.'];
const COUNT_BADGE = ['2', null, null];

test('the badge marks a slow first read, and the answer puts the count back', async () => {
  const rig = panelRig();
  const release = holdStatusReads(rig);
  await openSession(rig, {web_status: STATUS});
  assert.equal(badgeState(rig), null, 'a quick read draws no sign');
  rig.statusTimers.advance(400);
  assert.deepEqual(badgeState(rig), LOADING_BADGE);
  rig.context.navigator.onLine = false;
  switchLayout(rig, 'desktop');
  assert.equal(badgeState(rig), null, 'the offline page shows no sign');
  rig.context.navigator.onLine = true;
  rig.context.openSessionStatusPanel({id: 'session-w', profile: 'worker'});
  await release();
  assert.equal(badgeState(rig), null, 'an answer for the session shown before changes nothing');
  await openSession(rig, {web_status: STATUS});
  rig.statusTimers.advance(400);
  await release();
  assert.deepEqual(badgeState(rig), COUNT_BADGE);
});

test('the badge marks a failed first read until a good one, and keeps the count after it', async () => {
  const rig = panelRig();
  rig.statusGetErrors.push(new Error('down'));
  await openSession(rig, {web_status: STATUS});
  assert.deepEqual(badgeState(rig), FAILED_BADGE);
  await rig.context.refreshSessionStatusPanel();
  assert.deepEqual(badgeState(rig), COUNT_BADGE);
  rig.statusGetErrors.push(new Error('down'));
  await rig.context.refreshSessionStatusPanel();
  assert.deepEqual(badgeState(rig), COUNT_BADGE);
});

test('a failed first read says so and is repeated by one timer until it succeeds', async () => {
  const rig = panelRig();
  rig.statusGetErrors.push(new Error('down'), new Error('down'));
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  assert.deepEqual(viewKinds(rig.panel), ['read-failed']);
  rig.context.refreshSessionStatusPanel();
  await settled();
  const gets = rig.statusGets.length;
  rig.statusTimers.advance(3000);
  await settled();
  assert.equal(rig.statusGets.length, gets + 1, 'two failures leave one retry timer');
  assert.deepEqual(viewKinds(rig.panel), ['goal', 'now', 'waiting']);
  rig.statusTimers.advance(60000);
  await settled();
  assert.equal(rig.statusGets.length, gets + 1, 'the retries stop after a successful read');
});

test('a failed read keeps the status read before and is repeated when the socket connects', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  rig.statusGetErrors.push(new Error('down'));
  await rig.context.refreshSessionStatusPanel();
  assert.deepEqual(viewKinds(rig.panel), ['read-failed', 'goal', 'now', 'waiting']);
  rig.fireDocument('charliebot:client-socket-open');
  await settled();
  assert.deepEqual(viewKinds(rig.panel), ['goal', 'now', 'waiting']);
});

test('showing another session ends the retries of the failed read', async () => {
  const rig = panelRig();
  rig.statusGetErrors.push(new Error('down'));
  await openSession(rig, {web_status: STATUS});
  rig.context.openSessionStatusPanel({id: 'session-w', profile: 'worker'});
  const gets = rig.statusGets.length;
  rig.statusTimers.advance(60000);
  await settled();
  assert.equal(rig.statusGets.length, gets);
});

// The Goal row of a manager that stores no Goal reads the muted not-written label, with a status or without one,
// in the browser's language.
test('a manager with no stored Goal shows the not-written label in the Goal row', async () => {
  for (const [language, label] of [['en-US', 'Goal not written yet'], ['zh-CN', '目标待写']]) {
    const rig = panelRig();
    rig.context.navigator.language = language;
    await openSession(rig, {web_status: {...STATUS, goal: null}});
    selectStatus(rig);
    const withStatus = viewRow(rig.panel, 'goal');
    assert.equal(withStatus.querySelector('[data-goal-not-written]').textContent, label, `${language} with a status`);

    const bare = panelRig();
    bare.context.navigator.language = language;
    await openSession(bare, {web_status: null});
    selectStatus(bare);
    const noStatus = viewRow(bare.panel, 'goal');
    assert.equal(noStatus.querySelector('[data-goal-not-written]').textContent, label, `${language} with no status`);
  }
});

test('waiting ages show for own items and for descendant items in the Status view', async () => {
  const rig = panelRig();
  const now = Date.now();
  const ownSince = new Date(now - 6.5 * 60 * 60 * 1000).toISOString();
  const childSince = new Date(now - 3.5 * 24 * 60 * 60 * 1000).toISOString();
  rig.page.descendants = [{
    session_id: CHILD_ID,
    name: 'Child one',
    updated_at: '2026-10-16T20:30:00Z',
    waiting: [{text: 'Child decision', link: null, since: childSince, shown_since: childSince, since_exact: false}],
  }];
  await openSession(rig, {web_status: {
    ...STATUS,
    waiting: [{text: 'Own decision', link: null, since: ownSince, since_exact: true}],
  }});
  selectStatus(rig);
  assert.equal(viewWaitingItems(rig.panel)[0].querySelector('[data-waiting-age]').textContent, '6h');
  assert.equal(viewChildItems(rig.panel)[0].querySelector('[data-waiting-age]').textContent, 'at least 3d');
});

test('a waiting age counts from the shown time, and the click still carries the item start', async () => {
  const rig = panelRig();
  const now = rig.statusTimers.now;
  const since = new Date(now - 9 * 24 * 60 * 60 * 1000).toISOString();
  const shownSince = new Date(now - 2 * 60 * 60 * 1000).toISOString();
  await openSession(rig, {web_status: {
    ...STATUS,
    waiting: [{text: 'Private item text', context: 'Private context', since, shown_since: shownSince, link: null}],
  }});
  selectStatus(rig);
  assert.equal(viewWaitingItems(rig.panel)[0].querySelector('[data-waiting-age]').textContent, '2h',
    'the age counts from the last confirmation, not from the item start');
  toggleDone(rig);
  rig.statusTimers.advance(5000);
  await settled();
  assert.equal(rig.posts.length, 1, 'one click sends one request');
  assert.ok(rig.posts[0].body.content.includes(' · since ' + since + '\n   ↳ Done'),
    'the click names the item start, not the shown time');
});

test('a confirm notice redraws each age from the new shown time of the item', async () => {
  const rig = panelRig();
  const now = rig.statusTimers.now;
  const since = new Date(now - 9 * 24 * 60 * 60 * 1000).toISOString();
  await openSession(rig, {web_status: {...STATUS, waiting: [{text: 'Decide', link: null, since, shown_since: since}]}});
  selectStatus(rig);
  assert.equal(viewWaitingItems(rig.panel)[0].querySelector('[data-waiting-age]').textContent, '9d');

  const confirmedAt = new Date(now - 60 * 60 * 1000).toISOString();
  rig.page.web_status = normalizeStatus({...rig.page.web_status, confirmed_at: confirmedAt,
    waiting: [{text: 'Decide', link: null, since, shown_since: confirmedAt}]});
  await deliver(rig, {type: 'web_status_subtree', source_session_id: rig.context.SESSION_ID});
  assert.equal(viewWaitingItems(rig.panel)[0].querySelector('[data-waiting-age]').textContent, '1h',
    'the notice re-reads the status and the age counts from the confirmation');
});

test('a live web_status message redraws the badge and the shown Status view', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: STATUS});
  rig.page.web_status = normalizeStatus(NEWER);
  const beforePush = rig.statusGets.length;
  await deliver(rig, {
    type: 'message',
    message: {role: 'web_status', id: 'w1', content: 'Status updated: Now, Waiting on you', web_status: OLDER,
      timestamp: '2026-10-16T21:00:00Z'},
  });
  assert.equal(rig.statusGets.length, beforePush + 1, 'the own-session notice triggers a status read');
  assert.equal(rig.badge.textContent, '1', 'the badge follows the live status');
  selectStatus(rig);
  assert.equal(viewRow(rig.panel, 'now').children[1].children[0].textContent, NEWER.now);

  await deliver(rig, {
    type: 'message',
    message: {role: 'web_status', id: 'w2', content: 'Status updated: Now', web_status: OLDER, timestamp: 't2'},
  });
  assert.equal(viewRow(rig.panel, 'now').children[1].children[0].textContent, NEWER.now,
      'an older message does not move the Status view back');
});

test('a web_status message from history replaces the status only when it is newer', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: NEWER}, [
    {role: 'web_status', id: 'w0', content: 'Status updated: Now', web_status: OLDER, timestamp: 't0'},
  ]);
  selectStatus(rig);
  assert.equal(viewRow(rig.panel, 'now').children[1].children[0].textContent, NEWER.now,
      'an older message in history does not move the view back');

  const other = panelRig();
  await openSession(other, {id: 'session-b', web_status: null}, [
    {role: 'web_status', id: 'w1', content: 'Status updated: Now', web_status: OLDER, timestamp: 't1'},
    {role: 'web_status', id: 'w2', content: 'Status updated: Now', web_status: NEWER, timestamp: 't2'},
  ]);
  selectStatus(other);
  assert.equal(viewRow(other.panel, 'now').children[1].children[0].textContent, NEWER.now,
      'the newest message in history sets the status');
});

test('a web_status_subtree notice triggers one GET and redraws the shown Status view', async () => {
  const rig = panelRig();
  rig.page.descendants = descendantRows(1);
  await openSession(rig, {web_status: STATUS});
  assert.equal(rig.statusGets.length, 1, 'the open fetches the child rows once');
  selectStatus(rig);
  assert.equal(viewChildItems(rig.panel).length, 1);

  rig.page.descendants = descendantRows(2, 2);
  await deliver(rig, {type: 'web_status_subtree', source_session_id: OTHER_CHILD_ID});
  assert.equal(rig.statusGets.length, 2, 'the notice triggers exactly one GET');
  assert.equal(viewChildItems(rig.panel).length, 4, 'the Status view redraws with the new rows');
});

test('a session left at Status re-opens with the panel shown and the list hidden', async () => {
  const rig = panelRig();
  rig.page.descendants = descendantRows(1);
  await openSession(rig, {id: 'session-a', web_status: STATUS});
  selectStatus(rig);
  assert.equal(rig.panel.classList.contains('hidden'), false, 'the panel takes the list\'s place');
  assert.equal(rig.root.classList.contains('hidden'), true, 'the list is display:none');
  assert.equal(rig.scrollButton.classList.contains('hidden'), true, 'the scroll-to-bottom button hides with the list');
  assert.equal(rig.inputArea.classList.contains('hidden'), false, 'the input box stays visible and usable');
  assert.equal(rig.context.Chat.activeTurnEngineFor(rig.root).view, 'foryou', 'the engine keeps its message view');

  rig.page.descendants = [];
  await openSession(rig, {id: 'session-b', web_status: NEWER});
  assert.equal(rig.panel.classList.contains('hidden'), true, 'the other session opens on its list');
  assert.equal(rig.root.classList.contains('hidden'), false, 'and shows the message list');
  assert.equal(rig.badge.classList.contains('hidden'), false, 'the new session\'s badge shows');
  assert.equal(rig.badge.textContent, String(NEWER.waiting.length), 'session-a\'s badge count is gone');

  await openSession(rig, {id: 'session-a', web_status: STATUS});
  assert.equal(rig.panel.classList.contains('hidden'), false, 'the re-open shows the panel again');
  assert.equal(rig.root.classList.contains('hidden'), true, 'and hides the list');
  selectStatus(rig);  // the toggle click that leaves Status
  assert.equal(rig.context.Chat.activeTurnEngineFor(rig.root).view, 'foryou',
      'leaving Status shows the message view chosen before Status');
  selectStatus(rig);
  assert.equal(viewRow(rig.panel, 'now').children[1].children[0].textContent, STATUS.now);
  assert.equal(viewChildItems(rig.panel).length, 0, 'the child rows of session-b are gone');
  assert.equal(rig.statusGets.length, 3);
});

test('the toggle offers Status for every manager session, and its badge follows the session', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: STATUS});
  assert.equal(statusOption(rig).classList.contains('hidden'), false, 'a manager session shows the Status option');
  assert.equal(rig.badge.classList.contains('hidden'), false, 'the option\'s badge carries the count');

  await openSession(rig, {id: 'session-b', slack_origin: {team_id: 'T1', channel_id: 'C1', thread_ts: '1.5'}});
  assert.equal(statusOption(rig).classList.contains('hidden'), false,
      'a Slack thread-bound manager session shows the Status option');
  await deliver(rig, {
    type: 'message',
    message: {role: 'web_status', id: 'w1', content: 'Status updated: Now', web_status: NEWER, timestamp: 't'},
  });
  assert.equal(statusOption(rig).classList.contains('hidden'), false,
      'a web_status message keeps the option shown');

  // A worker session's open takes the status panel and applies its view choice; the choice hides the option.
  const worker = {id: 'session-c', profile: 'worker'};
  rig.context.openSessionStatusPanel(worker, []);
  rig.context.Chat.ForYou.setSession(worker);
  rig.context.Chat.ForYou.applySessionChatView(worker, 'foryou', null);
  assert.equal(statusOption(rig).classList.contains('hidden'), true, 'a worker session shows no Status option');
  assert.equal(rig.badge.classList.contains('hidden'), true, 'and no badge');
});

test('a child manager session shows the Status option, and a Discord thread-bound one does too', async () => {
  const rig = panelRig();
  await openSession(rig, {id: 'child-a', task_parent_id: 'parent-1', web_status: STATUS});
  assert.equal(statusOption(rig).classList.contains('hidden'), false,
      'a child manager session shows the Status option');
  await openSession(rig, {id: 'thread-d', discord_origin: {guild_id: 'G1', channel_id: 'C2', thread_id: 'th-2'}});
  assert.equal(statusOption(rig).classList.contains('hidden'), false,
      'a Discord thread-bound manager session shows the Status option');
});

test('selecting Status hides the list and shows the panel in its place', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  assert.equal(rig.panel.classList.contains('hidden'), false, 'the panel takes the list\'s place');
  assert.equal(rig.root.classList.contains('hidden'), true, 'the list is display:none, not covered');
  assert.equal(rig.scrollButton.classList.contains('hidden'), true, 'the scroll-to-bottom button hides');
  assert.equal(rig.inputArea.classList.contains('hidden'), false, 'the input box stays visible');

  rig.context.setChatView('everything');
  assert.equal(rig.panel.classList.contains('hidden'), true, 'leaving Status hides the panel');
  assert.equal(rig.root.classList.contains('hidden'), false, 'and shows the list');
  assert.equal(rig.context.Chat.activeTurnEngineFor(rig.root).view, 'everything',
      'the engine mounts the view the toggle names');
});

// The streaming paint restores the bottom pin after every draft render: a reader
// who is not at the bottom gets the jump button. While Status shows, the list is
// hidden and the button points at nothing, so it stays down; the return sets it
// from the engine's pin state.
test('a streaming paint while Status shows leaves the scroll-to-bottom button hidden', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  rig.context.restoreBottomPin(rig.root, false, false);
  assert.equal(rig.scrollButton.classList.contains('hidden'), true,
      'the hidden list raises no jump button over the panel');
});

// The live readback's failing arrival timing (sitrep_status_view_live_readback_v1,
// case 5, observations A and B): a bottom-pinned reader selects Status. The
// session's running turn then lands visible content in the hidden list. That
// content is a committed turn appended to the engine's store, and a
// streaming-draft update whose paint grows the list's streaming fixture, all
// before the reader leaves Status. After the return no event of any kind
// arrives, and the plan's bound is the bottom within two frames of the return.
// The engine's return projection rides the ResizeObserver's own frame
// scheduling, so the fake runs the return through the page's toggle path
// alone. On the unfixed code nothing reprojects at the unhide, and the reader
// stays off the bottom.
test('content that entered the hidden list pins the return at the bottom with no further event', async () => {
  const rig = panelRig();
  installScrollTopClamp(rig.root);
  rig.root.clientHeight = 300;
  await openSession(rig, {web_status: STATUS}, [...eTurn('h0_', 0), ...eTurn('h1_', 0)]);
  settle(rig.timers);
  // Everything is the readback's failing view: its streaming fixture lives in
  // the list, so a draft update grows the list the reader returns to.
  rig.context.setChatView('everything');
  settle(rig.timers);
  assert.equal(distanceFromBottom(rig.root), 0, 'the reader starts pinned at the bottom');

  selectStatus(rig);
  const engine = rig.context.Chat.activeTurnEngineFor(rig.root);
  // The browser's ResizeObserver marks the hidden list at the switch; the fake
  // runs that zero-height pass by hand before the arrivals.
  rig.root.clientHeight = 0;
  engine.handleResize();

  // Arrival kinds while Status shows, each the engine-facing effect of its page
  // path. The draft paint (usage.js paintStreamDraft) grows the fixture and
  // restores the pin, and the committed turn lands through appendMessage.
  const draftBlock = new FakeElement('DIV');
  draftBlock.__baseHeight = 80;
  rig.stream.appendChild(draftBlock);
  rig.context.restoreBottomPin(rig.root, engine.shouldFollow(), false);
  engine.appendMessage(eMsg('assistant', 'live-s0', 'a step streamed while Status showed'), false);
  engine.appendMessage(eMsg('web_reply', 'live-r0', 'the reply that arrived while Status showed'), false);
  engine.appendMessage(eMsg('separator', 'live-p0', '', {event_index: 5001}), false);

  // The reader leaves Status; nothing arrives afterwards.
  rig.root.clientHeight = 300;
  rig.context.setChatView('everything');
  assert.equal(rig.root.classList.contains('hidden'), false, 'the return shows the list');
  assert.equal(distanceFromBottom(rig.root), 0, 'the return is at the bottom with no further event');

  settle(rig.timers);
  assert.equal(distanceFromBottom(rig.root), 0, 'the bottom holds with no event to repair it');
  assert.ok(rig.root.querySelector('[data-message-id="live-r0"]'),
      'the turn that entered the hidden list is in the list after the return');
});

test('a web_status message renders as a system line in Everything', () => {
  const rig = panelRig();
  const fields = {id: 'x1', content: 'Status updated: Now', timestamp: '2026-10-16T21:00:00Z'};
  const status = rig.context.renderMessage({role: 'web_status', ...fields}, 'session-a');
  const system = rig.context.renderMessage({role: 'system', ...fields}, 'session-a');
  assert.equal(status, system.replace('data-message-role="system"', 'data-message-role="web_status"'));
});

test('a phone Status view stacks each label above its value, with no label column', async () => {
  const rig = panelRig();
  switchLayout(rig, 'mobile');
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  assert.equal(allElements(rig.panel).filter((el) => el.classList.contains('w-28')).length, 0);
  assert.equal(viewRow(rig.panel, 'goal').classList.contains('flex-col'), true);
  assert.equal(viewWaitingItems(rig.panel).length, 2);
});

test('a platform.onChange switch redraws the shown Status view in the new layout', async () => {
  const rig = panelRig();
  await openSession(rig, {web_status: STATUS});
  selectStatus(rig);
  assert.equal(viewRow(rig.panel, 'goal').classList.contains('flex-col'), false, 'desktop keeps a label column');

  const view = rig.panel;
  switchLayout(rig, 'mobile');
  assert.equal(rig.panel, view, 'the view element is the same');
  assert.equal(viewRow(rig.panel, 'goal').classList.contains('flex-col'), true,
      'a phone stacks each label above its value');

  switchLayout(rig, 'desktop');
  assert.equal(viewRow(rig.panel, 'goal').classList.contains('flex-col'), false, 'back to the label column');
});

test('offline, the status panel shows the offline label and asks the server for no status', () => {
  const rig = panelRig();
  rig.context.navigator = {userAgent: 'TestAgent/1.0', onLine: false};

  rig.context.openSessionStatusPanel({id: 'session-c', profile: 'worker'}, []);

  assert.equal(rig.panel.innerHTML, OFFLINE_PANEL_MARK);
  assert.deepEqual(rig.statusGets, [], 'no status request goes out while offline');
});

test('an empty Now keeps its update time flush and muted panel text stays on slate-400', async () => {
  const rig = panelRig();
  rig.page.children = NOW_CHILDREN;
  await openSession(rig, {
    web_status: {
      ...STATUS,
      now: '',
      waiting: [{text: 'Decide', link: null, since: '2026-10-16T19:00:00Z'}],
    },
  });
  selectStatus(rig);

  const nowRow = viewRow(rig.panel, 'now');
  const updated = nowRow.querySelector('[data-status-updated]');
  assert.equal(updated.classList.contains('ml-2'), false, 'an empty Now needs no separator margin');
  assert.equal(updated.classList.contains('text-slate-400'), true);
  assert.equal(rig.panel.querySelectorAll('[data-child-now-item]').length, NOW_CHILDREN.length);
  assert.equal(allElements(rig.panel).filter((el) => el.classList.contains('text-slate-500')).length, 0);

  const filled = panelRig();
  await openSession(filled, {web_status: STATUS});
  selectStatus(filled);
  assert.equal(viewRow(filled.panel, 'now').querySelector('[data-status-updated]').classList.contains('ml-2'), true);
});
