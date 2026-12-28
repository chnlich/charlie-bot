// ---------------------------------------------------------------------------
// A sidebar list refreshes the rows a task-tree frame names, not the whole
// list. These tests run the real page-timers, chat and sidebar modules and
// websocket.js with websocket-handlers.js, in index.html order, and drive them
// through a fake socket, a fake document and a recording fetch.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {
  readPackageStatic, chatModules, sidebarModules, runStaticModules, loadScripts, createVmContext,
} = require('./lib/static_sources');
const {createFakeWebSocketClass} = require('./lib/browser_apis');
const {standInForUsageJs, standInForOfflineShell} = require('./session_context_stub');
const {createElement} = require('./lib/dom_vm');
const {escapeHtmlText} = require('./lib/sandbox_globals');

// A network answer: no stored-copy header (view-requests.js isStoredResponse reads it).
const NO_STORED_COPY = {get: () => null};

const flush = () => new Promise((resolve) => setImmediate(resolve));

function abortError() {
  return Object.assign(new Error('aborted'), {name: 'AbortError'});
}

// One open page on the Workspace view. `painted` names the sessions the sidebar paints as rows.
function buildPage({painted = [], filter = 'all', partial = true} = {}) {
  const listeners = new Map();
  const nav = createElement();
  nav.scrollTop = 0;
  const elements = new Map([['session-list', nav]]);
  for (const sid of painted) elements.set('session-' + sid, {id: 'session-' + sid});
  const timers = [];
  const page = {elements, nav, requests: [], cronLoads: 0, reloads: 0, storage: new Map()};
  const document = {
    hidden: false,
    visibilityState: 'visible',
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    removeEventListener() {},
    dispatchEvent: () => true,
    dispatch(type) {
      (listeners.get(type) || []).forEach((fn) => fn());
    },
    getElementById: (id) => elements.get(id) || null,
    querySelector: () => null,
    querySelectorAll(selector) {
      if (selector === 'a[id^="session-"]') return painted.map((sid) => ({id: 'session-' + sid}));
      return [];
    },
    createElement: (tagName) => {
      const element = createElement({tagName: String(tagName).toUpperCase()});
      let textContent = '';
      Object.defineProperty(element, 'textContent', {
        get: () => textContent,
        set: (value) => {
          textContent = String(value ?? '');
          element.innerHTML = escapeHtmlText(textContent);
        },
      });
      return element;
    },
    body: {appendChild() {}, style: {}},
  };
  const context = {
    SESSION_ID: 'session-a',
    SESSION_NAME: 'Session A',
    // The page carries only its first screen of sidebar rows unless the caller says it painted them all.
    INITIAL_SESSIONS: {$screen: {partial}},
    eventCursor: 0,
    STATIC_ASSET_VERSION: 'stub-asset-version',
    WEB_PROTOCOL: 2,
    currentFilter: 'all',
    PAGE_HOSTNAME: 'localhost:8000',
    document,
    CustomEvent,
    AbortController,
    TextEncoder,
    URLSearchParams,
    console: {error() {}, warn() {}, log() {}},
    setInterval: () => 0,
    clearInterval() {},
    setTimeout: (fn) => {
      timers.push(fn);
      return timers.length;
    },
    clearTimeout() {},
    fetch: (url, options = {}) => new Promise((resolve, reject) => {
      // A request its signal aborts rejects the way fetch does, and its answer comes too late to count.
      if (options.signal) options.signal.addEventListener('abort', () => reject(abortError()));
      page.requests.push({
        url,
        signal: options.signal,
        respond: (body) => resolve({ok: true, headers: NO_STORED_COPY, json: async () => body}),
        fail: (error) => reject(error),
      });
    }),
    location: {href: '', protocol: 'http:', host: 'localhost', search: '', reload: () => { page.reloads += 1; }},
    reloadPastStoredShell: () => { page.reloads += 1; },
    localStorage: {getItem: () => null, setItem() {}, removeItem() {}},
    sessionStorage: {
      getItem: (key) => page.storage.get(key) ?? null,
      setItem: (key, value) => page.storage.set(key, value),
      removeItem: (key) => page.storage.delete(key),
    },
    WebSocket: createFakeWebSocketClass(),
    wsUrlWithToken: (path) => path,
    window: {addEventListener() {}, setInterval: () => 0, innerHeight: 800},
    marked: {parse: (text) => text},
    escapeHtml: (value) => String(value),
    relativeTime: (value) => String(value),
    updateRelativeTimes() {},
    platform: {isMobile: false, onChange() {}},
    switching: false,
    masterThinking: false,
    THINKING_SINCE: null,
    // The page always defines the label table; this page names no backend, so each id reads as itself.
    BACKEND_LABELS: {},
  };
  context.globalThis = context;
  createVmContext(context, ['reload-state.js', 'page-timers.js', 'view-requests.js']);
  runStaticModules(context, chatModules());
  standInForUsageJs(context);
  standInForOfflineShell(context);
  runStaticModules(context, sidebarModules());
  vm.runInContext(readPackageStatic('features', 'chat_threads', 'threads-filter.js'), context,
                  {filename: 'threads-filter.js'});
  loadScripts(context, ['release-notice.js', 'websocket.js', 'websocket-handlers.js']);
  context.registerWorkspaceBadge(() => {
    page.cronLoads += 1;
    return Promise.resolve('');
  });
  context.currentFilter = filter;

  const sockets = context.WebSocket.instances;
  page.context = context;
  page.document = document;
  page.connect = () => vm.runInContext('connectWS()', context);
  page.socket = () => sockets[sockets.length - 1];
  page.frame = (event) => page.socket().emitMessage(event);
  // The catch-up every opened socket completes with; the page holds its requests until it lands.
  // The catch-up's arrival: its batch ends the hold on the list re-read (page-timers.js), then completes.
  page.catchup = () => {
    page.context.endCatchupHold();
    page.socket().emitMessage({
      type: 'catchup_complete', session_id: 'session-a', subscription: 0,
      event_total: 0, asset_version: 'stub-asset-version', uptime_ms: 0});
  };
  page.runTimers = () => timers.splice(0).forEach((fn) => fn());
  page.hide = () => {
    document.hidden = true;
    document.visibilityState = 'hidden';
    document.dispatch('visibilitychange');
  };
  page.show = () => {
    document.hidden = false;
    document.visibilityState = 'visible';
    document.dispatch('visibilitychange');
  };
  page.urlsStarting = (prefix) => page.requests.map((request) => request.url).filter((url) => url.startsWith(prefix));
  page.rowUrls = () => page.urlsStarting('/api/sessions/?compact=1&screen=1&ids=');
  page.listLoadCount = () => page.requests.filter((request) => request.url === '/api/sessions/?compact=1&screen=1&active=session-a').length;
  return page;
}

// Answers every row request still in flight with the empty row set: the merge then has no painted list to repaint.
function answerRows(page) {
  page.requests
      .filter((request) => request.url.includes('ids='))
      .forEach((request) => request.respond({sessions: {}, gone: []}));
}

// One session row as the sidebar's listing carries it.
function row(id, overrides = {}) {
  return {
    id,
    name: 'Session ' + id,
    group: 'Work',
    updated_at: '2026-04-02T04:00:00Z',
    has_unread: false,
    has_running_tasks: false,
    has_pending_trigger: false,
    pending_trigger_count: 0,
    next_trigger_at: null,
    starred: false,
    backend: 'claude-opus-4.6',
    ...overrides,
  };
}

test('a waiting row under a thread enters and leaves the open Workspace with its ancestors and group count', async () => {
  const page = buildPage();
  const manager = row('a', {profile: 'manager'});
  const thread = row('thread', {profile: 'manager', channel_platform: 'slack'});
  const leaf = row('leaf', {task_parent_id: 'thread', has_waiting_items: true});
  page.context.renderSessionList([manager], 'all');
  page.connect();
  page.socket().emitOpen();
  for (const open of [true, false]) {
    page.frame({type: 'task_tree_changed', session_id: leaf.id});
    refreshes(page).at(-1).respond(open ? {sessions: [leaf], gone: []} : {sessions: {}, gone: [leaf.id]});
    await flush();
    listings(page).at(-1).respond(open ? [manager, thread, leaf] : [manager]);
    await flush();
    assert.equal(page.nav.innerHTML.includes('id="session-thread"'), open);
    assert.equal(page.nav.innerHTML.includes('id="session-leaf"'), open);
    assert.match(page.nav.innerHTML, new RegExp(`ml-auto">${open ? 3 : 1}</span>`));
  }
});

test('a gone id that a partial Workspace does not hold re-reads no listing', async () => {
  const page = buildPage();
  const managers = Array.from({length: 20}, (_, i) => row('m' + i, {profile: 'manager'}));
  page.context.renderSessionList(managers, 'all', {listing: {partial: true, counts: {Work: 21}}});
  page.connect();
  page.socket().emitOpen();
  page.frame({type: 'task_tree_changed', session_id: 'quiet-thread'});
  refreshes(page).at(-1).respond({sessions: {}, gone: ['quiet-thread']});
  await flush();
  assert.equal(listings(page).length, 0);
});

test('a row refresh keeps the platform badge on a thread-bound manager', async () => {
  const page = buildPage();
  const thread = row('thread-a', {profile: 'manager', channel_platform: 'slack'});
  page.context.renderSessionList([thread], 'all');
  assert.match(page.nav.innerHTML, />Slack<\/span>/, 'the first Workspace paint has the platform badge');

  page.connect();
  page.socket().emitOpen();
  page.frame({type: 'task_tree_changed', session_id: thread.id});
  assert.deepEqual(page.rowUrls(), ['/api/sessions/?compact=1&screen=1&ids=thread-a']);
  page.requests.at(-1).respond({sessions: [thread], gone: []});
  await flush();

  assert.match(page.nav.innerHTML, />Slack<\/span>/, 'the refreshed Workspace row keeps the platform badge');
});

// A worker whose task closed is archived by the server, and the page learns it from the task_tree_changed frame
// broadcast for it. Only a network close closes the page's socket now, so the reopen path is the network one; the
// switch's own window serves the sidebar frames through its frame drop.
test('a row archived while the socket was closed leaves the list when it reopens', async () => {
  const page = buildPage();
  const manager = row('b', {profile: 'manager', updated_at: '2026-04-02T10:00:00Z'});
  const worker = row('w', {profile: 'worker', task_parent_id: 'b', updated_at: '2026-04-02T09:00:00Z'});
  page.context.renderSessionList([manager, worker], 'all');
  assert.match(page.nav.innerHTML, /id="session-w"/);

  page.connect();
  page.socket().emitOpen();
  assert.equal(page.listLoadCount(), 0, 'a page load\'s first socket reloads nothing');

  // The network close, and the reopen its backoff lands.
  page.socket().emitClose({code: 1006});
  page.runTimers();
  page.socket().emitOpen();
  page.catchup();
  assert.equal(page.listLoadCount(), 1, 'the reopen reloads the list the gap could have changed');

  page.requests
      .filter((request) => request.url === '/api/sessions/?compact=1&screen=1&active=session-a')
      .forEach((request) => request.respond([manager]));
  await flush();
  assert.doesNotMatch(page.nav.innerHTML, /id="session-w"/, 'the archived row left the list');
});

test('a task_tree_changed frame inside a switch window still refreshes its row', async () => {
  const page = buildPage();
  const manager = row('b', {profile: 'manager', updated_at: '2026-04-02T10:00:00Z'});
  const worker = row('w', {profile: 'worker', task_parent_id: 'b', updated_at: '2026-04-02T09:00:00Z'});
  page.context.renderSessionList([manager, worker], 'all');
  page.connect();
  page.socket().emitOpen();

  // The switch's click holds the frames of the session it left; the sidebar frames name their own
  // session and keep flowing, so the archived worker's broadcast still reaches the row refresh.
  vm.runInContext('holdSessionFrames("c")', page.context);
  page.frame({type: 'message', message: {role: 'user', content: 'left session frame', event_index: 9}});
  page.frame({type: 'task_tree_changed', session_id: 'w'});
  assert.deepEqual(page.rowUrls(), ['/api/sessions/?compact=1&screen=1&ids=w'],
      'the switch window dropped the session frame and served the sidebar frame');
  page.requests.filter((request) => request.url.includes('&ids='))
      .forEach((request) => request.respond({sessions: {}, gone: ['w']}));
  await flush();
  assert.doesNotMatch(page.nav.innerHTML, /id="session-w"/, 'the archived row left the list mid-switch');
});

test('a row id queued during a search still leaves on the return to the Workspace', async () => {
  const page = buildPage();
  const manager = row('b', {profile: 'manager', updated_at: '2026-04-02T10:00:00Z'});
  const worker = row('w', {profile: 'worker', task_parent_id: 'b', updated_at: '2026-04-02T09:00:00Z'});
  page.context.renderSessionList([manager, worker], 'all');
  page.connect();
  page.socket().emitOpen();

  // One row fetch is in flight, and the worker's id queues behind it. The reader then searches, so the Workspace's
  // rows are no longer the list on screen when the in-flight fetch drains the queue.
  page.frame({type: 'task_tree_changed', session_id: 'b'});
  page.frame({type: 'task_tree_changed', session_id: 'w'});
  page.elements.set('sidebar-search', {value: 'needle'});
  page.requests.filter((request) => request.url.includes('&ids='))
      .forEach((request) => request.respond({sessions: {}, gone: []}));
  await flush();
  assert.equal(page.rowUrls().length, 1, 'the queued id is dropped, not fetched');

  // Clearing the search paints the Workspace from memory, then the row refresh of the ids the search recorded names
  // the worker as gone. The worker is in the memory, so the membership change re-reads the whole Workspace.
  page.elements.get('sidebar-search').value = '';
  page.context.handleSidebarSearch('');
  page.requests
      .filter((request) => request.url.includes('&ids='))
      .forEach((request) => request.respond({sessions: {}, gone: ['w']}));
  await flush();
  page.requests
      .filter((request) => request.url === '/api/sessions/?compact=1&screen=1&active=session-a')
      .forEach((request) => request.respond([manager]));
  await flush();
  assert.doesNotMatch(page.nav.innerHTML, /id="session-w"/, 'the return to the Workspace leaves no stale row');
});

test('a task-tree frame fetches its row, and frames that arrive in flight form the next request', async () => {
  const page = buildPage();
  page.connect();
  page.socket().emitOpen();

  page.frame({type: 'task_tree_changed', session_id: 'session-x'});
  assert.deepEqual(page.rowUrls(), ['/api/sessions/?compact=1&screen=1&ids=session-x']);

  page.frame({type: 'task_tree_changed', session_id: 'session-y'});
  page.frame({type: 'task_tree_changed', session_id: 'session-z'});
  assert.equal(page.rowUrls().length, 1, 'frames during the in-flight fetch wait for it');

  answerRows(page);
  await flush();
  assert.deepEqual(page.rowUrls(), [
    '/api/sessions/?compact=1&screen=1&ids=session-x',
    '/api/sessions/?compact=1&screen=1&ids=session-y,session-z',
  ]);
  assert.equal(page.listLoadCount(), 0, 'a task-tree frame never refetches the whole list');
});

test('a hidden tab requests no row or cron list until it is visible, then requests each once', async () => {
  const page = buildPage();
  page.connect();
  page.socket().emitOpen();
  page.hide();

  page.frame({type: 'task_tree_changed', session_id: 'session-x'});
  page.frame({type: 'task_tree_changed', session_id: 'session-y'});
  await flush();
  assert.deepEqual(page.requests, [], 'a hidden tab makes no request');
  assert.equal(page.cronLoads, 0);

  page.show();
  assert.deepEqual(page.rowUrls(), ['/api/sessions/?compact=1&screen=1&ids=session-x,session-y']);
  assert.equal(page.cronLoads, 1, 'the cron task list loads once for the two frames');
});

test('a row fetch that answers after the tab hid starts no further request until it is visible', async () => {
  const page = buildPage();
  page.connect();
  page.socket().emitOpen();

  page.frame({type: 'task_tree_changed', session_id: 'session-x'});
  page.frame({type: 'task_tree_changed', session_id: 'session-y'});
  page.hide();
  answerRows(page);
  await flush();
  assert.equal(page.urlsStarting('/api/sessions/').length, 1, 'the hidden tab starts no follow-up request');

  page.show();
  assert.deepEqual(page.rowUrls(), [
    '/api/sessions/?compact=1&screen=1&ids=session-x',
    '/api/sessions/?compact=1&screen=1&ids=session-y',
  ]);
});

test('every reopen that follows a close reloads the list once', async () => {
  const page = buildPage();
  page.connect();
  page.socket().emitOpen();
  page.socket().emitClose({code: 1006});
  page.runTimers();
  page.socket().emitOpen();
  page.catchup();
  assert.equal(page.listLoadCount(), 1, 'the reopened socket reloads the list');
});

test('a stale-page close reloads a hidden tab when it becomes visible', () => {
  const page = buildPage();
  page.connect();
  page.socket().emitOpen();
  page.hide();

  page.socket().emitClose({code: 4409});
  assert.equal(page.reloads, 0, 'a hidden tab waits for visibility');
  page.show();
  assert.equal(page.reloads, 1, 'a visible stale-protocol page reloads');
});

test('a starred-view row change fetches that row alone from the starred view', async () => {
  const page = buildPage({filter: 'starred'});
  page.connect();
  page.socket().emitOpen();

  page.frame({type: 'task_tree_changed', session_id: 'session-x'});

  assert.deepEqual(page.urlsStarting('/api/sessions/starred'), ['/api/sessions/starred?ids=session-x'],
      'the starred view answers the named row alone');
  assert.equal(page.listLoadCount(), 0, 'a task-tree frame never refetches the whole list');
  assert.equal(page.urlsStarting('/api/sessions/starred').length, 1);
});

test('a threads-view row change fetches that row alone from the threads view', async () => {
  const page = buildPage({filter: 'threads'});
  page.context.currentFilter = 'threads';
  page.connect();
  page.socket().emitOpen();

  page.frame({type: 'task_tree_changed', session_id: 'session-x'});

  assert.deepEqual(page.urlsStarting('/api/sessions/chat-threads'), ['/api/sessions/chat-threads?ids=session-x'],
      'the Threads view answers the named row alone');
  assert.equal(page.listLoadCount(), 0, 'a task-tree frame never refetches the whole list');
});

test('a view change and a reconnect after a network loss still load the whole list', async () => {
  const page = buildPage({filter: 'starred'});
  page.connect();
  page.socket().emitOpen();
  page.socket().emitClose({code: 1006});
  page.runTimers();
  page.socket().emitOpen();
  page.catchup();
  assert.equal(page.urlsStarting('/api/sessions/starred').filter((url) => !url.includes('ids=')).length, 1,
      'the reopened socket reloads the starred list');
});

test('the status poll names the rows the page holds, so the answer carries those rows alone', async () => {
  const page = buildPage({painted: ['session-b']});

  vm.runInContext('pollSessionStatus()', page.context);
  assert.deepEqual(page.urlsStarting('/api/sessions/status'),
      ['/api/sessions/status?filter=all&ids=session-a,session-b&answer=ids'],
      'the open chat and the painted row ride in ids; answer=ids asks for those rows alone');
  page.requests.forEach((request) => request.respond({token: 'test-1', rows: {}, gone: []}));
  await flush();

  page.elements.set('sidebar-search', {value: 'needle'});
  vm.runInContext('pollSessionStatus()', page.context);
  assert.deepEqual(page.urlsStarting('/api/sessions/status').slice(1), ['/api/sessions/status?ids=session-a,session-b'],
      'a search names its rows by ids, since its rows are not the Workspace list');
});

test('a page that painted its whole view names the filter alone', async () => {
  const page = buildPage({painted: ['session-a', 'session-b'], partial: false});

  vm.runInContext('pollSessionStatus()', page.context);
  assert.deepEqual(page.urlsStarting('/api/sessions/status'), ['/api/sessions/status?filter=all'],
      'every row the page holds rides in the filter answer, so it names no ids');
});

test('a full listing after the first screen moves the poll back to the filter form', async () => {
  const page = buildPage({painted: ['session-b']});
  vm.runInContext('pollSessionStatus()', page.context);
  page.requests.forEach((request) => request.respond({token: 'test-1', rows: {}, gone: []}));
  await flush();

  // "Show all" paints the whole view, so the poll now holds a row the first screen did not carry.
  page.document.querySelectorAll = (selector) => selector === 'a[id^="session-"]'
    ? ['session-a', 'session-b', 'session-c'].map((sid) => ({id: 'session-' + sid})) : [];
  vm.runInContext('pollSessionStatus()', page.context);

  assert.deepEqual(page.urlsStarting('/api/sessions/status').slice(1), ['/api/sessions/status?filter=all'],
      'the filter answer carries every row the page paints once a full listing moved the row set');
});

test('a status poll falls back to the filter when the held rows outgrow one URL', async () => {
  const painted = Array.from({length: 400}, (_, index) => '00000000-0000-0000-0000-' + String(index).padStart(12, '0'));
  const page = buildPage({painted});

  vm.runInContext('pollSessionStatus()', page.context);
  assert.deepEqual(page.urlsStarting('/api/sessions/status'), ['/api/sessions/status?filter=all&ids=session-a'],
      'the filter names the painted rows, and the open chat rides as an id, when naming every held row would split the poll');
});

test('the status poll sends a stable URL for the same row set and the token of the answer before it', async () => {
  const page = buildPage({painted: ['session-b', 'session-c']});
  const urls = () => page.urlsStarting('/api/sessions/status');
  const rows = {'session-a': {}, 'session-b': {has_running_tasks: true}, 'session-c': {}};

  vm.runInContext('pollSessionStatus()', page.context);
  assert.deepEqual(urls(), ['/api/sessions/status?filter=all&ids=session-a,session-b,session-c&answer=ids']);
  page.requests.forEach((request) => request.respond({token: 'test-1', rows, gone: []}));
  await flush();

  // Two paints of the same rows in another order ask the same URL: the URL names a set, not a sequence.
  page.document.querySelectorAll = (selector) => selector === 'a[id^="session-"]'
    ? ['session-c', 'session-b'].map((sid) => ({id: 'session-' + sid})) : [];
  vm.runInContext('pollSessionStatus()', page.context);
  assert.deepEqual(urls().slice(1),
      ['/api/sessions/status?filter=all&since=test-1&ids=session-a,session-b,session-c&answer=ids'],
      'the same row set revalidates the answer the page holds, with the token it names');
});

// ---------------------------------------------------------------------------
// The clear after a search: the Workspace paints from memory, its row refresh names the rows the search recorded, and
// a row that entered or left the Workspace re-reads the whole list. A search start aborts the Workspace's requests.
// ---------------------------------------------------------------------------
const WORKSPACE_LISTING = '/api/sessions/?compact=1&screen=1&active=session-a';

// The search box as oninput drives it: the box holds the text, then the handler runs.
function type(page, text) {
  page.elements.set('sidebar-search', {value: text});
  page.context.handleSidebarSearch(text);
}

// The clear: the box empties, then the handler runs with the empty text.
function clearBox(page) {
  page.elements.get('sidebar-search').value = '';
  page.context.handleSidebarSearch('');
}

const searches = (page) => page.requests.filter((request) => request.url.startsWith('/api/sessions/search'));
const refreshes = (page) => page.requests.filter((request) => request.url.includes('&ids='));
const listings = (page) => page.requests.filter((request) => request.url === WORKSPACE_LISTING);

test('a search start aborts the Workspace requests in flight, and a late listing paints nothing', async () => {
  const page = buildPage();
  const manager = row('b', {profile: 'manager'});
  page.context.renderSessionList([manager], 'all');
  const badgeSignals = [];
  page.context.registerWorkspaceBadge((signal) => new Promise((resolve, reject) => {
    badgeSignals.push(signal);
    signal.addEventListener('abort', () => reject(abortError()));
  }));
  page.connect();
  page.socket().emitOpen();

  // A group change re-reads the Workspace, and the reader types before its listing and badges answer.
  page.frame({type: 'session_group_changed', session_id: 'b'});
  type(page, 'needle');
  page.runTimers();
  assert.equal(listings(page)[0].signal.aborted, true, 'the typed search aborts the Workspace listing');
  assert.equal(badgeSignals[0].aborted, true, 'the badge loader gets the same abort');

  listings(page)[0].respond([manager, row('late')]);
  await flush();
  assert.match(page.nav.innerHTML, /Searching/, 'the late listing leaves the search note in place');
  assert.doesNotMatch(page.nav.innerHTML, /id="session-late"/, 'the late listing paints no Workspace row');
});

test('a clear paints the Workspace from memory at once, then refreshes the row the search recorded', async () => {
  const page = buildPage();
  const manager = row('b', {profile: 'manager'});
  page.context.renderSessionList([manager, row('w')], 'all');
  page.connect();
  page.socket().emitOpen();
  type(page, 'needle');
  page.runTimers();
  searches(page).forEach((request) => request.respond([manager]));
  await flush();

  // The row changes while the search holds the list, so its id waits for the restore.
  page.frame({type: 'task_tree_changed', session_id: 'b'});
  clearBox(page);
  assert.equal(listings(page).length, 0, 'the clear reads no listing');
  assert.match(page.nav.innerHTML, /id="session-w"/, 'the Workspace paints from memory before any answer');
  assert.equal(page.context.sidebarSearchCounters.stale_paints, 0, 'the restore paints no search row into the box');

  refreshes(page).forEach((request) => request.respond({
    sessions: [row('b', {updated_at: '2026-05-01T00:00:00Z'})],
    gone: [],
  }));
  await flush();
  assert.equal(refreshes(page).length, 1, 'the restore refreshes the recorded id once');
  assert.match(page.nav.innerHTML, /data-time="2026-05-01T00:00:00Z"/, 'the recorded row answers with its new state');
});

test('a session created during a search appears after the clear, once its row joins the Workspace', async () => {
  const page = buildPage();
  const manager = row('b', {profile: 'manager'});
  page.context.renderSessionList([manager], 'all');
  page.connect();
  page.socket().emitOpen();
  type(page, 'needle');
  page.runTimers();
  searches(page).forEach((request) => request.respond([manager]));
  await flush();

  page.frame({type: 'task_tree_changed', session_id: 'n'});
  clearBox(page);
  refreshes(page).forEach((request) => request.respond({sessions: [row('n', {name: 'Created'})], gone: []}));
  await flush();
  assert.equal(listings(page).length, 1, 'a row entering the Workspace re-reads the whole list');

  listings(page).forEach((request) => request.respond([manager, row('n', {name: 'Created'})]));
  await flush();
  assert.match(page.nav.innerHTML, /id="session-n"/, 'the created session shows after the clear');
});

test('a Workspace badge refresh a search held waits for the clear, then paints into the restored list', async () => {
  const page = buildPage();
  const manager = row('b', {profile: 'manager'});
  page.context.renderSessionList([manager], 'all');
  let badgeLoads = 0;
  page.context.registerWorkspaceBadge(() => {
    badgeLoads += 1;
    return Promise.resolve('<i id="badge-x"></i>');
  });
  page.connect();
  page.socket().emitOpen();
  type(page, 'needle');
  page.runTimers();
  searches(page).forEach((request) => request.respond([manager]));
  await flush();

  page.context.refreshWorkspaceBadges();
  assert.equal(badgeLoads, 0, 'no badge load goes out during a search');
  clearBox(page);
  await flush();
  assert.equal(badgeLoads, 1, 'the clear loads the badges once');
  assert.match(page.nav.innerHTML, /id="badge-x"/, 'the badges paint into the restored Workspace');
  assert.match(page.nav.innerHTML, /id="session-b"/, 'the Workspace rows stay under the badges');
});

test('a row refresh a search aborts leaves its id for the restore after the clear', async () => {
  const page = buildPage();
  const manager = row('b', {profile: 'manager'});
  page.context.renderSessionList([manager], 'all');
  page.connect();
  page.socket().emitOpen();
  page.frame({type: 'task_tree_changed', session_id: 'b'});
  type(page, 'needle');
  page.runTimers();

  assert.equal(refreshes(page)[0].signal.aborted, true, 'the typed search aborts the row refresh in flight');
  await flush();
  clearBox(page);
  assert.equal(refreshes(page).length, 2, 'the restore asks for the aborted id again');
});

test('a group change during a search makes the clear re-read the whole Workspace', async () => {
  const page = buildPage();
  const manager = row('b', {profile: 'manager'});
  page.context.renderSessionList([manager], 'all');
  page.connect();
  page.socket().emitOpen();
  type(page, 'needle');
  page.runTimers();
  searches(page).forEach((request) => request.respond([manager]));
  await flush();

  page.frame({type: 'session_group_changed', session_id: 'b'});
  clearBox(page);
  assert.equal(refreshes(page).length, 0, 'the restore names no row');
  assert.equal(listings(page).length, 1, 'the clear reads the whole Workspace');
});

test('a reconnect during a search makes the clear re-read the whole Workspace', async () => {
  const page = buildPage();
  const manager = row('b', {profile: 'manager'});
  page.context.renderSessionList([manager], 'all');
  page.connect();
  page.socket().emitOpen();
  type(page, 'needle');
  page.runTimers();
  searches(page).forEach((request) => request.respond([manager]));
  await flush();

  page.socket().emitClose({code: 1006});
  page.connect();
  page.socket().emitOpen();
  page.catchup();
  clearBox(page);
  assert.equal(refreshes(page).length, 0, 'the restore names no row');
  assert.equal(listings(page).length, 1, 'the clear reads the whole Workspace');
});

test('the first status poll after a clear carries the token the page held before the search', async () => {
  const page = buildPage({painted: ['session-b', 'session-c']});
  page.context.renderSessionList([row('b'), row('c')], 'all');
  page.connect();
  page.socket().emitOpen();
  page.catchup();
  const polls = () => page.urlsStarting('/api/sessions/status');
  const rows = {'session-a': {}, 'session-b': {}, 'session-c': {}};
  vm.runInContext('pollSessionStatus()', page.context);
  page.requests.forEach((request) => request.respond({token: 'test-1', rows, gone: []}));
  await flush();

  type(page, 'needle');
  page.runTimers();
  searches(page).forEach((request) => request.respond([row('b')]));
  await flush();
  clearBox(page);
  vm.runInContext('pollSessionStatus()', page.context);
  assert.match(polls().at(-1), /since=test-1/, 'the restore keeps the token the Workspace poll held');
});

test('a session renamed during a search re-reads its row when the clear restores the Workspace', async () => {
  const page = buildPage();
  const manager = row('b', {profile: 'manager'});
  page.context.renderSessionList([manager], 'all');
  page.connect();
  page.socket().emitOpen();
  type(page, 'needle');
  page.runTimers();
  searches(page).forEach((request) => request.respond([manager]));
  await flush();

  page.frame({type: 'session_renamed', session_id: 'b', name: 'Renamed while searching'});
  clearBox(page);
  assert.deepEqual(refreshes(page).map((request) => request.url), ['/api/sessions/?compact=1&screen=1&ids=b'],
      'the clear re-reads the renamed row, since the Workspace memory still holds the old name');
});
