// ---------------------------------------------------------------------------
// The two creation entry points (session-view.js): New Session and a row's
// hover "+". Both POST the task creation body: client request key, parent id,
// manager profile, empty goal, the sidebar's backend choice. A child create
// opens its parent row before the list repaints; the welcome screen keeps its
// full-page load. Harness follows the switch tests (session_context_stub).
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');

const {baseSessionContext, bootstrapPayload, createChatSidebarContext, installSessionDocumentLookups,
  stubPageTimers} = require('./session_context_stub');
const {createElement} = require('./lib/dom_vm');
const {jsonResponse} = require('./lib/fetch_mock');

const CREATED = (n) => ({ok: true, status: 200, json: async () => (
  {id: 'task-new-' + n, name: 'Session 7', profile: 'manager', schema_version: 2, backend: 'claude-opus-4.6'})});

function buildHarness(overrides = {}) {
  const input = createElement({id: 'msg-input', value: ''});
  const messages = createElement({id: 'messages'});
  messages.clientHeight = 500;
  messages.scrollHeight = 100;
  messages.scrollTop = 0;
  const elements = new Map([
    ['messages', messages],
    ['header-session-name', createElement({id: 'header-session-name'})],
    ['backend-badge', createElement()],
    ['msg-input', input],
  ]);
  if (overrides.backendSelectValue !== undefined) {
    elements.set('new-session-backend',
      createElement({tagName: 'SELECT', id: 'new-session-backend', value: overrides.backendSelectValue}));
  }
  const h = {posts: [], renders: [], expanded: [], groupExpands: [], consoleErrors: [], pushes: []};
  const {context} = baseSessionContext({elements});
  context.SESSION_ID = overrides.sessionId !== undefined ? overrides.sessionId : 'session-a';
  context.DRAFT_KEY = context.SESSION_ID ? 'charliebot-draft-' + context.SESSION_ID : null;
  context.currentFilter = 'all';
  context.crypto = {randomUUID: () => 'req-' + (h.posts.length + 1)};
  context.console.error = (...args) => h.consoleErrors.push(args);
  context.history = {pushState: (state, title, url) => h.pushes.push(url)};
  installSessionDocumentLookups(context, elements, messages, []);
  const createResponse = overrides.createResponse || CREATED;
  context.fetch = async (url, opts = {}) => {
    if (url === '/api/sessions/' && opts.method === 'POST') {
      h.posts.push({url, body: JSON.parse(opts.body)});
      return createResponse(h.posts.length);
    }
    const boot = url.match(/\/api\/sessions\/([^/]+)\/bootstrap$/);
    if (boot) return jsonResponse(bootstrapPayload(boot[1], 0, false));
    return jsonResponse({});
  };
  stubPageTimers(context);
  h.windowListeners = {};
  context.window.addEventListener = (type, listener) => (h.windowListeners[type] ??= []).push(listener);
  createChatSidebarContext(context);
  // Page modules outside the chat/ and sidebar/ sets that the create flow
  // reaches at call time (websocket.js, utils.js, app.js wiring). The switch
  // seam already carries recorders from the base context.
  for (const name of ['hideStreaming', 'autoResize',
    'scheduleLazySessionDataLoad', 'saveDraftNow', 'setSidebarFilterPill', 'switchSidebarFilter']) {
    if (typeof context[name] !== 'function') context[name] = () => {};
  }
  context.renderSessionView = (data) => h.renders.push(data);
  context.Sidebar.expandTreeNode = (id) => h.expanded.push(id);
  context.Sidebar.expandSessionGroup = (key) => h.groupExpands.push(key);
  h.context = context;
  return h;
}

async function settle(rounds = 10) {
  for (let i = 0; i < rounds; i++) await new Promise((r) => setImmediate(r));
}

test('New Session posts the root task body with the dropdown backend and opens the node', async () => {
  const h = buildHarness({backendSelectValue: 'codex-o3'});

  h.context.createSession();
  await settle();

  assert.equal(h.posts.length, 1);
  assert.deepEqual(h.posts[0].body, {
    request_id: 'req-1', task_parent_id: null, profile: 'manager', task: {goal: ''}, backend: 'codex-o3',
  });
  assert.equal(h.context.SESSION_ID, 'task-new-1', 'the new node is the active session');
  assert.equal(h.renders.length, 1);
  assert.deepEqual(h.pushes, ['/?session=task-new-1']);
  assert.deepEqual(h.expanded, [], 'a root has no parent to open');
  assert.deepEqual(h.consoleErrors, []);
});

test('the hover "+" posts the same body under its parent and opens the parent row', async () => {
  const h = buildHarness({});

  h.context.createChildSession('parent-1');
  await settle();

  assert.equal(h.posts.length, 1);
  const body = h.posts[0].body;
  assert.equal(body.task_parent_id, 'parent-1');
  assert.equal(body.profile, 'manager');
  assert.deepEqual(body.task, {goal: ''});
  assert.equal(body.request_id, 'req-1');
  assert.equal('backend' in body, false, 'no dropdown, no backend override');
  assert.deepEqual(h.expanded, ['parent-1']);
  assert.equal(h.context.SESSION_ID, 'task-new-1');
});

test('the group header "+" posts the root body with the group and opens the group', async () => {
  const h = buildHarness({backendSelectValue: 'codex-o3'});

  h.context.createSessionInGroup('alpha');
  await settle();

  assert.equal(h.posts.length, 1);
  assert.deepEqual(h.posts[0].body, {
    request_id: 'req-1', task_parent_id: null, profile: 'manager', task: {goal: ''},
    backend: 'codex-o3', group: 'alpha',
  });
  assert.deepEqual(h.groupExpands, ['alpha'], 'the target group is expanded before the list repaints');
  assert.deepEqual(h.expanded, [], 'a root has no parent to open');
  assert.equal(h.context.SESSION_ID, 'task-new-1', 'the new node is the active session');
  assert.deepEqual(h.consoleErrors, []);
});

test('from the welcome screen a create lands through a full page load', async () => {
  const h = buildHarness({sessionId: null});

  h.context.createChildSession('parent-1');
  await settle();

  assert.equal(h.posts.length, 1);
  assert.equal(h.context.location.href, '/?session=task-new-1');
  assert.deepEqual(h.expanded, ['parent-1']);
  assert.equal(h.renders.length, 0);
});

test('a failed create logs, shows the refusal in the page toast and leaves the current session in place', async () => {
  const h = buildHarness({
    createResponse: () => (jsonResponse({detail: 'The task tree refused the node'}, 409)),
  });
  h.toasts = [];
  h.context.showToast = (msg, isError) => h.toasts.push([msg, isError]);

  h.context.createSession();
  await settle();

  assert.equal(h.context.SESSION_ID, 'session-a');
  assert.equal(h.consoleErrors.length, 1);
  assert.deepEqual(h.expanded, []);
  assert.deepEqual(h.toasts, [['The task tree refused the node', true]]);
});

test('a second click while a create is pending posts nothing, and the next click after the answer posts', async () => {
  const h = buildHarness({});

  h.context.createSession();
  h.context.createSession();
  await settle();
  assert.equal(h.posts.length, 1);

  h.context.createSession();
  await settle();
  assert.equal(h.posts.length, 2);
});

test('a welcome-screen create stays pending until Back restores the page, and then creates once more', async () => {
  const h = buildHarness({sessionId: null});

  h.context.createSession();
  await settle();
  h.context.createSession();
  await settle();
  assert.equal(h.posts.length, 1);

  for (const listener of h.windowListeners.pageshow) listener({persisted: true});
  h.context.createSession();
  await settle();
  assert.equal(h.posts.length, 2);
});
