// ---------------------------------------------------------------------------
// Inline-delete backfill for the sidebar's grouped views: archive and
// permanent-delete repaint the grouped list in place from the last-rendered
// list minus the session. So the preview window backfills, and the group
// header count and Show-all toggle resync to the remaining total, with zero
// list fetches. The archived tab and the search overlay keep node-only row
// removal, and deleting the viewed session keeps its switch/empty behavior.
// Harness follows test_archived_view.test.js (session_context_stub +
// createChatSidebarContext); timers run inline, so a delete-path fetch leak
// cannot hide behind a timer.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');

const { createElement } = require('./lib/dom_vm');
const { answerArchiveConfirmations, baseSessionContext, buildSidebarFilterElements, createChatSidebarContext,
  inlinePageTimers, loadCronPackage, makeSessionMeta, makeSidebarRow } = require('./session_context_stub');

// A network answer: no stored-copy header (view-requests.js isStoredResponse reads it).
const NO_STORED_COPY = {get: () => null};

function makeSession(id, overrides = {}) {
  return makeSessionMeta(id, {group: 'Work', status: 'active', ...overrides});
}

function rowStubs(ids) {
  return ids.map((id) => createElement({tagName: 'A', id: 'session-' + id}));
}

// Archive / permanent-delete succeed; every other URL (list fetches) throws,
// so a delete-flow refetch cannot pass silently.
function deleteOkFetch() {
  return async (url, opts = {}) => {
    if (opts.method === 'POST' && url.endsWith('/archive')) {
      return {ok: true, headers: NO_STORED_COPY, json: async () => ({})};
    }
    if (opts.method === 'DELETE' && url.endsWith('/permanent')) {
      return {ok: true, headers: NO_STORED_COPY, json: async () => ({})};
    }
    throw new Error('unexpected fetch ' + url);
  };
}

function buildContext({sessionId = 'session-live', rows = [], fetchHandler} = {}) {
  const fetchCalls = [];
  const nav = createElement();
  const elements = new Map([
    ['session-list', nav],
    ...buildSidebarFilterElements(),
  ]);
  rows.forEach((row) => elements.set(row.id, row));
  const {context} = baseSessionContext({elements});

  context.SESSION_ID = sessionId;
  context.INITIAL_SESSIONS = {};
  context.INITIAL_LOAD_ERRORS = [];
  inlinePageTimers(context);
  context.document.getElementById = (id) => elements.get(id) || null;
  context.document.querySelectorAll = (selector) => (selector === 'a[id^="session-"]' ? rows : []);
  context.document.querySelector = () => null;
  const switches = [];
  const recordSwitch = (id) => { switches.push(id); };
  context.switchSession = recordSwitch;
  const noActiveViews = [];
  const recordNoActiveView = () => { noActiveViews.push(true); };
  context.renderNoActiveSessionView = recordNoActiveView;
  context.confirm = () => true;
  context.alert = () => {};
  const innerFetch = fetchHandler || deleteOkFetch();
  context.fetch = async (url, opts = {}) => {
    fetchCalls.push(url);
    return innerFetch(url, opts);
  };
  createChatSidebarContext(context);
  loadCronPackage(context);
  // session-view.js wires its real switchSession/renderNoActiveSessionView
  // globals at load, so the stubs the delete path resolves at call time must
  // be re-installed over the wired ones.
  context.switchSession = recordSwitch;
  context.renderNoActiveSessionView = recordNoActiveView;
  // An archive selects its successor through openSession with userStarted false: the
  // successor was not opened by the user.
  const successorOpens = [];
  context.Sidebar.sessionViewParts.openSession = (sessionId, fromSessionId, userStarted) => {
    recordSwitch(sessionId);
    successorOpens.push({sessionId, userStarted});
  };
  answerArchiveConfirmations(context);
  return {context, nav, fetchCalls, switches, successorOpens, noActiveViews, elements};
}

const settle = () => new Promise(setImmediate);

async function paintGrouped(context, sessions) {
  context.renderSessionList(sessions, 'all');
  await settle();
}

async function paintGroupedWithBadge(context, sessions, options = {}) {
  context.currentFilter = 'all';
  context.renderSessionList(sessions, 'all', options);
  await settle();
}

function countRows(html) {
  return (html.match(/<a\b[^>]*id="session-/g) || []).length;
}

const at = (hour) => `2026-04-02T${String(hour).padStart(2, '0')}:00:00Z`;

function legacyRow(id, hour, overrides = {}) {
  return makeSession(id, {profile: null, updated_at: at(hour), ...overrides});
}

// A task-node child carries the manager profile (session-view.js create-task
// payload) and its parent's id in task_parent_id.
function taskNode(id, parent, hour, overrides = {}) {
  return makeSession(id, {profile: 'manager', task_parent_id: parent, updated_at: at(hour), ...overrides});
}

// A worker session child: profile worker, task_parent_id = parent id.
function workerLeaf(id, parent, hour, overrides = {}) {
  return makeSession(id, {
    profile: 'worker',
    task_parent_id: parent,
    updated_at: at(hour),
    ...overrides,
  });
}

function anchorIdsInOrder(html) {
  return [...html.matchAll(/<a\b[^>]*id="session-([^"]+)"/g)].map((m) => m[1]);
}

// A legacy parent P with two worker leaves, a task-node child C carrying its
// own child G, plus an unrelated root R. That covers every subtree shape the
// inline delete must take with the clicked row.
function taskFamilyRows() {
  return [
    legacyRow('p1', 10),
    workerLeaf('leaf1', 'p1', 9),
    workerLeaf('leaf2', 'p1', 8),
    taskNode('c1', 'p1', 7),
    taskNode('g1', 'c1', 6),
    makeSession('r1', {updated_at: at(5)}),
  ];
}

test('the delete repaint dispatcher is Sidebar-reachable only, never a bare onclick global', () => {
  const {context} = buildContext();
  assert.equal(context.removeSessionFromRenderedList, undefined);
  assert.equal(typeof context.Sidebar.removeSessionFromRenderedList, 'function');
});

test('archiving a visible row backfills the preview and resyncs count and toggle', async () => {
  const sessions = Array.from({length: 6}, (_, i) => makeSession(`s${i + 1}`));
  const {context, nav, fetchCalls} = buildContext();
  await paintGrouped(context, sessions);

  // Preview state before: 6 rows rendered, the 6th hidden, toggle present.
  assert.equal(countRows(nav.innerHTML), 6);
  assert.match(nav.innerHTML, /session-group-limit-extra hidden/);
  assert.match(nav.innerHTML, /Show all/);
  assert.ok(nav.innerHTML.includes('ml-auto">6</span>'));

  const baseline = fetchCalls.length;
  await context.archiveSession('s2');
  await settle();

  // Backfill: min(5, remaining) visible rows — the previously hidden s6 now
  // paints without any limit extras — and no toggle at the new total.
  assert.equal(countRows(nav.innerHTML), 5);
  assert.ok(nav.innerHTML.includes('Session s6'));
  assert.doesNotMatch(nav.innerHTML, /session-group-limit-extra/);
  assert.doesNotMatch(nav.innerHTML, /session-group-limit-toggle/);
  assert.doesNotMatch(nav.innerHTML, /Show all/);
  assert.ok(nav.innerHTML.includes('ml-auto">5</span>'));
  // No-refetch contract: the archive flow issued exactly one request.
  assert.deepEqual(fetchCalls.slice(baseline), ['/api/sessions/s2/archive']);
});

test('an expanded preview stays expanded across the delete repaint', async () => {
  const sessions = Array.from({length: 7}, (_, i) => makeSession(`s${i + 1}`));
  const {context, nav} = buildContext();
  await paintGrouped(context, sessions);

  context.toggleSessionGroupLimit('Work');
  await context.archiveSession('s2');
  await settle();

  // Six rows remain: still over the limit, and the repaint reads the module
  // limit state, so every row stays unhidden and the toggle reads "Show less".
  assert.equal(countRows(nav.innerHTML), 6);
  assert.doesNotMatch(nav.innerHTML, /session-group-limit-extra hidden/);
  assert.match(nav.innerHTML, /Show less/);
  assert.ok(nav.innerHTML.includes('ml-auto">6</span>'));
});

test('entering Workspace paints the badge and the list from one parallel fetch pair', async () => {
  const sessions = [makeSession('c1', {group: null}), makeSession('c2', {group: null})];
  const cronTasks = [
    {name: 'a-ok', cron: '0 9 * * *', prompt: 'p'},
    {name: 'z-broken', error: 'boom z', broken: true, path: '/h/z.yaml', enabled: null},
    {name: 'a-broken', error: 'boom a', broken: true, path: '/h/a.yaml', enabled: false},
  ];
  const {context, nav, fetchCalls} = buildContext({
    fetchHandler: async (url) => {
      if (url === '/api/sessions/?compact=1&screen=1&active=session-live') {
        return {ok: true, headers: NO_STORED_COPY, json: async () => sessions};
      }
      if (url === '/api/cron/tasks') return {ok: true, headers: NO_STORED_COPY, json: async () => cronTasks};
      throw new Error('unexpected fetch ' + url);
    },
  });

  context.switchSidebarFilter('all');
  await settle();

  assert.deepEqual(fetchCalls, ['/api/sessions/?compact=1&screen=1&active=session-live', '/api/cron/tasks']);
  assert.equal(countRows(nav.innerHTML), 2);
  // Broken entries reach the badge name-ordered; the click opens the first.
  assert.ok(nav.innerHTML.includes('2 scheduled tasks failed to load'), nav.innerHTML);
  assert.ok(nav.innerHTML.includes('openCronErrorView(\'a-broken\')'), nav.innerHTML);
  assert.ok(nav.innerHTML.includes('Session c1'), nav.innerHTML);
  assert.ok(nav.innerHTML.includes('Session c2'), nav.innerHTML);
});

test('a failed cron pull still paints the Workspace list, with no badge', async () => {
  const sessions = [makeSession('c1', {group: null}), makeSession('c2', {group: null})];
  const {context, nav, fetchCalls} = buildContext({
    fetchHandler: async (url) => {
      if (url === '/api/sessions/?compact=1&screen=1&active=session-live') {
        return {ok: true, headers: NO_STORED_COPY, json: async () => sessions};
      }
      if (url === '/api/cron/tasks') throw new Error('cron endpoint down');
      throw new Error('unexpected fetch ' + url);
    },
  });

  context.switchSidebarFilter('all');
  await settle();

  assert.deepEqual(fetchCalls, ['/api/sessions/?compact=1&screen=1&active=session-live', '/api/cron/tasks']);
  assert.equal(countRows(nav.innerHTML), 2);
  assert.ok(nav.innerHTML.includes('Session c1'), nav.innerHTML);
  assert.ok(nav.innerHTML.includes('Session c2'), nav.innerHTML);
  assert.ok(!nav.innerHTML.includes('scheduled tasks failed to load'), nav.innerHTML);
});

test('an in-place delete repaint carries the Workspace badges through unchanged', async () => {
  const sessions = Array.from({length: 6}, (_, i) => makeSession(`c${i + 1}`, {group: null}));
  const {context, nav, fetchCalls} = buildContext();
  await paintGroupedWithBadge(context, sessions,
      {workspaceBadges: '<div>\u26a0 1 scheduled tasks failed to load</div>'});

  assert.equal(countRows(nav.innerHTML), 6);
  assert.match(nav.innerHTML, /session-group-limit-extra hidden/);
  assert.match(nav.innerHTML, /Show all/);
  assert.ok(nav.innerHTML.includes('ml-auto">6</span>'));
  assert.ok(nav.innerHTML.includes('1 scheduled tasks failed to load'), nav.innerHTML);

  const baseline = fetchCalls.length;
  await context.archiveSession('c2');
  await settle();

  assert.equal(countRows(nav.innerHTML), 5);
  assert.doesNotMatch(nav.innerHTML, /session-group-limit-extra/);
  assert.doesNotMatch(nav.innerHTML, /session-group-limit-toggle/);
  assert.doesNotMatch(nav.innerHTML, /Show all/);
  assert.ok(nav.innerHTML.includes('ml-auto">5</span>'));
  // The in-place repaint carries the Workspace badges through unchanged.
  assert.ok(nav.innerHTML.includes('1 scheduled tasks failed to load'), nav.innerHTML);
  assert.deepEqual(fetchCalls.slice(baseline), ['/api/sessions/c2/archive']);
});

test('deleting from the search overlay removes only the row node', async () => {
  const grouped = Array.from({length: 6}, (_, i) => makeSession(`s${i + 1}`));
  const searchResults = [
    makeSession('search-1', {group: null, status: 'archived'}),
    makeSession('search-2', {group: null}),
    makeSession('search-3', {group: null}),
  ];
  const deletedRow = makeSidebarRow('search-1', 'Search one');
  const {context, nav, fetchCalls} = buildContext({rows: [deletedRow]});
  // Paint a grouped list first so lastGroupedRenderArgs exists: the overlay
  // delete must not repaint it even though the args are sitting there.
  await paintGrouped(context, grouped);
  context.renderSessionList(searchResults, 'search');
  const searchHtml = nav.innerHTML;
  assert.equal(countRows(searchHtml), 3);

  const baseline = fetchCalls.length;
  await context.archiveSession('search-1');
  await settle();

  // Node-only removal: the row stub left the DOM, and the remaining search rows
  // stay painted. #session-list was never repainted, and the stub stores the
  // painted HTML verbatim, so byte identity proves no render touched it.
  assert.equal(deletedRow.removed, true);
  assert.equal(nav.innerHTML, searchHtml);
  assert.ok(nav.innerHTML.includes('search-2'));
  assert.ok(nav.innerHTML.includes('search-3'));
  assert.deepEqual(fetchCalls.slice(baseline), ['/api/sessions/search-1/archive']);
});

test('deleting on the archived tab stays node-only with the forget bookkeeping', async () => {
  const grouped = Array.from({length: 6}, (_, i) => makeSession(`s${i + 1}`));
  const row = createElement({tagName: 'A', id: 'session-arch-a'});
  const {context, nav, fetchCalls} = buildContext({rows: [row]});
  await paintGrouped(context, grouped);
  const paintedHtml = nav.innerHTML;

  context.currentFilter = 'archived';
  const forgetCalls = [];
  const realForgetSession = context.archivedForgetSession;
  context.archivedForgetSession = (id) => {
    forgetCalls.push(id);
    return realForgetSession(id);
  };
  const baseline = fetchCalls.length;

  await context.Sidebar.deleteSessionPermanently('arch-a');
  await settle();

  assert.equal(row.removed, true);
  assert.equal(nav.innerHTML, paintedHtml); // no grouped repaint on the archived tab
  assert.deepEqual(forgetCalls, ['arch-a']);
  assert.deepEqual(fetchCalls.slice(baseline), ['/api/sessions/arch-a/permanent']);
});

test('deleting the viewed session switches to the first remaining row', async () => {
  const sessions = Array.from({length: 6}, (_, i) => makeSession(`s${i + 1}`));
  const {context, nav, switches, successorOpens} = buildContext({
    sessionId: 's1',
    rows: rowStubs(['s2', 's3', 's4', 's5', 's6']),
  });
  await paintGrouped(context, sessions);

  await context.archiveSession('s1');
  await settle();

  assert.equal(countRows(nav.innerHTML), 5);
  assert.deepEqual(switches, ['s2']);
  assert.deepEqual(successorOpens, [{sessionId: 's2', userStarted: false}]);
});

test('deleting the last remaining session renders the empty view', async () => {
  const {context, nav, switches, noActiveViews} = buildContext({sessionId: 's1'});
  await paintGrouped(context, [makeSession('s1')]);

  await context.archiveSession('s1');
  await settle();

  assert.match(nav.innerHTML, /No sessions yet/);
  assert.deepEqual(noActiveViews, [true]);
  assert.deepEqual(switches, []);
});

test('archiving a legacy parent takes its worker leaves and task descendants with it', async () => {
  const {context, nav, fetchCalls} = buildContext();
  await paintGrouped(context, taskFamilyRows());

  // Pre-state: P nests C (with G) and both leaves; R stands alone.
  assert.deepEqual(anchorIdsInOrder(nav.innerHTML), ['p1', 'c1', 'g1', 'leaf1', 'leaf2', 'r1']);

  const baseline = fetchCalls.length;
  await context.archiveSession('p1');
  await settle();

  // The whole subtree left the repaint: none of P, the leaves, C or G is
  // promoted to a top-level row; R stays.
  assert.deepEqual(anchorIdsInOrder(nav.innerHTML), ['r1']);
  assert.equal(countRows(nav.innerHTML), 1);
  assert.ok(nav.innerHTML.includes('Session r1'), nav.innerHTML);
  // No-refetch contract: the archive flow issued exactly one request.
  assert.deepEqual(fetchCalls.slice(baseline), ['/api/sessions/p1/archive']);
});

test('archiving a task-node child removes only that child\'s subtree', async () => {
  const {context, nav} = buildContext();
  await paintGrouped(context, taskFamilyRows());

  await context.archiveSession('c1');
  await settle();

  // C and G are gone; P keeps its leaves nested under it, R untouched.
  assert.deepEqual(anchorIdsInOrder(nav.innerHTML), ['p1', 'leaf1', 'leaf2', 'r1']);
  const subtreeAt = nav.innerHTML.indexOf('data-tree-children="p1"');
  assert.notEqual(subtreeAt, -1, nav.innerHTML);
  assert.ok(subtreeAt < nav.innerHTML.indexOf('id="session-leaf1"'), nav.innerHTML);
});

test('archiving the viewed legacy parent switches to a row outside its subtree', async () => {
  const {context, nav, switches} = buildContext({sessionId: 'p1'});
  await paintGrouped(context, taskFamilyRows());
  // The switch pick reads the DOM after the repaint, so the row stubs must
  // derive from the painted rows at call time. The harness default is the
  // static list passed at build.
  context.document.querySelectorAll = (selector) => (
    selector === 'a[id^="session-"]' ? rowStubs(anchorIdsInOrder(nav.innerHTML)) : []);

  await context.archiveSession('p1');
  await settle();

  // The first remaining rendered row is R — never one of P's children,
  // which a node-only repaint would have promoted ahead of it.
  assert.deepEqual(anchorIdsInOrder(nav.innerHTML), ['r1']);
  assert.deepEqual(switches, ['r1']);
});
