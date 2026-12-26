// ---------------------------------------------------------------------------
// The sidebar's quiet fold (quiet-fold.js): a manager row untouched for a day
// folds behind a "Show N quiet" line among its siblings, only when a listing
// load or refresh paints, and returns live when a fact that matters changes.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {createElement} = require('./lib/dom_vm');
const {
  baseSessionContext, buildSidebarFilterElements, createChatSidebarContext, inlinePageTimers, loadCronPackage,
  makeSessionMeta,
} = require('./session_context_stub');

const HOUR = 60 * 60 * 1000;
const ago = (hours) => new Date(Date.now() - hours * HOUR).toISOString();
const tick = () => new Promise((resolve) => setImmediate(resolve));

function harness({sessionId = 'none'} = {}) {
  const nav = createElement();
  const elements = new Map([['session-list', nav], ...buildSidebarFilterElements()]);
  const {context} = baseSessionContext({elements});
  const listeners = {};
  context.document.addEventListener = (type, fn) => { (listeners[type] ||= []).push(fn); };
  context.SESSION_ID = sessionId;
  context.INITIAL_SESSIONS = {};
  context.INITIAL_LOAD_ERRORS = [];
  inlinePageTimers(context);
  context.document.getElementById = (id) => elements.get(id) || null;
  context.document.querySelectorAll = () => [];
  context.document.querySelector = () => null;
  const posts = [];
  context.fetch = async (url, opts = {}) => {
    if (opts.method === 'POST') posts.push(url);
    return {ok: true, headers: {get: () => null}, json: async () => ({})};
  };
  createChatSidebarContext(context);
  loadCronPackage(context);
  context.window.removeEventListener = () => {};
  context.document.removeEventListener = () => {};
  context.__skew = 0;
  vm.runInContext('const __now = Date.now; Date.now = () => __now() + globalThis.__skew;', context);
  // A listing load: its facts, the fold's clock sample, then the paint.
  const load = (rows) => {
    context.applyListingFacts(rows, context.factSeqAtRequest());
    context.Sidebar.noteQuietListingRefresh();
    context.renderSessionList(rows, 'all');
  };
  const open = (id) => {
    context.SESSION_ID = id;
    for (const fn of listeners['charliebot:active-session-changed']) fn();
  };
  return {context, nav, load, open, posts, listeners};
}

const manager = (id, parent = null, overrides = {}) => makeSessionMeta(id, {
  group: 'Work', profile: 'manager', task_parent_id: parent, updated_at: ago(48), created_at: ago(72), ...overrides,
});
const worker = (id, parent, overrides = {}) => manager(id, parent, {profile: 'worker', ...overrides});

function anchor(html, id) {
  const match = html.match(new RegExp(`<a\\b[^>]*id="session-${id}"[^>]*>`));
  assert.ok(match, `row ${id} is painted`);
  return match[0];
}
const folded = (html, id) => anchor(html, id).includes('session-quiet-extra hidden');
const lines = (html) => [...html.matchAll(/>((?:Show|Hide) \d+ quiet)</g)].map((m) => m[1]);
const failedSchedule = {schedule_task: 'job', task_schedule_slots: {job: {last_run_status: 'failed'}}};

const KEEPS_VISIBLE = {
  unread: {has_unread: true},
  waiting: {has_waiting_items: true},
  starred: {starred: true},
  'a failed last run': failedSchedule,
  'a recent view': {last_viewed_at: ago(1)},
  'a recent user message': {updated_at: ago(1)},
  'a recent creation': {created_at: ago(1)},
};

test('each condition alone keeps a row visible; a row with none of them folds', () => {
  for (const [name, fields] of Object.entries(KEEPS_VISIBLE)) {
    const {load, nav} = harness();
    load([manager('kept', null, fields), manager('quiet')]);
    assert.equal(folded(nav.innerHTML, 'kept'), false, name);
    assert.equal(folded(nav.innerHTML, 'quiet'), true, name);
    assert.deepEqual(lines(nav.innerHTML), ['Show 1 quiet'], name);
  }
  // A running session, or one with a pending trigger, can be quiet.
  const {load, nav} = harness();
  load([manager('busy', null, {has_running_tasks: true, has_pending_trigger: true, pending_trigger_count: 1})]);
  assert.equal(folded(nav.innerHTML, 'busy'), true);
});

test('the open session and its ancestors never fold', () => {
  const {load, nav} = harness({sessionId: 'leaf'});
  load([manager('root'), manager('leaf', 'root'), manager('other')]);
  assert.equal(folded(nav.innerHTML, 'root'), false);
  assert.equal(folded(nav.innerHTML, 'leaf'), false);
  assert.equal(folded(nav.innerHTML, 'other'), true);
});

test('a manager stays visible for a non-quiet manager below it or a worker below it that needs the user', () => {
  const {load, nav} = harness();
  load([
    manager('a'), manager('a-child', 'a', {starred: true}),
    manager('b'), worker('b-worker', 'b', {has_unread: true}),
    manager('c'), worker('c-worker', 'c', {has_waiting_items: true}),
    manager('d'), worker('d-worker', 'd', {updated_at: ago(0), created_at: ago(0)}),
  ]);
  const html = nav.innerHTML;
  for (const id of ['a', 'b', 'c']) assert.equal(folded(html, id), false, id);
  // A worker's age or activity does not keep its parent visible, and a worker row never folds by itself.
  assert.equal(folded(html, 'd'), true);
  assert.equal(folded(html, 'd-worker'), false);
});

test('quiet children fold behind their own line, and N counts sibling rows without subtrees', () => {
  const {context, load, nav} = harness();
  load([
    manager('root', null, {starred: true}),
    manager('q1', 'root'), manager('q1-child', 'q1'), manager('q2', 'root'),
    manager('live', 'root', {has_unread: true}),
  ]);
  assert.deepEqual(lines(nav.innerHTML).sort(), ['Show 1 quiet', 'Show 2 quiet']);
  assert.ok(nav.innerHTML.indexOf('id="session-live"') < nav.innerHTML.indexOf('Show 2 quiet'));
  // The group count still counts every row.
  assert.match(nav.innerHTML, /ml-auto">5</);

  context.toggleQuietFold('n:root');
  context.renderSessionList([manager('root', null, {starred: true}), manager('q1', 'root')], 'all');
  assert.deepEqual(lines(nav.innerHTML), ['Hide 1 quiet']);
  assert.equal(folded(nav.innerHTML, 'q1'), false);
  context.toggleQuietFold('n:root');
  context.Sidebar.repaintRenderedRows();
  assert.equal(folded(nav.innerHTML, 'q1'), true);
});

test('a group that shows Show all takes its quiet roots behind that line', () => {
  const {load, nav} = harness();
  const busy = Array.from({length: 8}, (_, i) => manager(`busy${i}`, null, {last_viewed_at: ago(1)}));
  load([...busy, manager('quiet')]);
  assert.deepEqual(lines(nav.innerHTML), []);
  assert.match(nav.innerHTML, />Show all<\/button>/);
  assert.match(anchor(nav.innerHTML, 'quiet'), /session-group-limit-extra hidden/);
  // The quiet root took no preview rank: the five preview rows are all busy ones.
  assert.doesNotMatch(anchor(nav.innerHTML, 'busy4'), /hidden/);
});

test('Show all reveals the quiet roots when no row stands past the preview', () => {
  const {context, load, nav} = harness();
  const rows = [manager('live', null, {has_unread: true}), manager('quiet')];
  load(rows);
  context.toggleSessionGroupLimit('Work');
  load(rows);
  assert.equal(anchor(nav.innerHTML, 'quiet').includes('hidden'), false);
  assert.match(nav.innerHTML, />Show less<\/button>[\s\S]*id="session-quiet"/);
  assert.deepEqual(lines(nav.innerHTML), []);
});

test('a bound schedule root folds although the preview limit exempts it', () => {
  const {load, nav} = harness();
  load([manager('bound', null, {schedule_task: 'job', task_schedule_slots: {job: {last_run_status: 'ok'}}})]);
  assert.equal(folded(nav.innerHTML, 'bound'), true);
});

test('each live fact brings a folded row and its ancestors back without a listing load', async () => {
  const rows = () => [manager('root'), manager('child', 'root')];
  const facts = {
    unread: (h) => h.context.applyListingFacts(
        [manager('child', 'root', {has_unread: true})], h.context.factSeqAtRequest()),
    waiting: (h) => h.context.applyListingFacts(
        [manager('child', 'root', {has_waiting_items: true})], h.context.factSeqAtRequest()),
    'a failed schedule': (h) => h.context.mergeRowsIntoRenderedList([manager('child', 'root', failedSchedule)], []),
    'a user message': (h) => h.context.mergeRowsIntoRenderedList([manager('child', 'root', {updated_at: ago(0)})], []),
    'a star': (h) => h.context.noteSessionStarred('child', true),
    'an open': (h) => h.open('child'),
  };
  for (const [name, happen] of Object.entries(facts)) {
    const h = harness();
    h.load(rows());
    assert.equal(folded(h.nav.innerHTML, 'root'), true, name);
    happen(h);
    await tick();
    assert.equal(folded(h.nav.innerHTML, 'root'), false, name);
    assert.equal(folded(h.nav.innerHTML, 'child'), false, name);
  }
});

test('a passing clock folds nothing until the next listing refresh', async () => {
  const {context, load, nav} = harness();
  const rows = [manager('s', null, {updated_at: ago(23), created_at: ago(72)})];
  load(rows);
  assert.equal(folded(nav.innerHTML, 's'), false);
  context.__skew = 2 * HOUR;
  context.Sidebar.repaintRenderedRows();
  context.mergeRowsIntoRenderedList([manager('t', null, {has_unread: true})], []);
  await tick();
  assert.equal(folded(nav.innerHTML, 's'), false);
  load(rows);
  assert.equal(folded(nav.innerHTML, 's'), true);
});

test('a session opened a day ago and just left stays visible at the next refresh', () => {
  const {context, load, open, nav, posts} = harness({sessionId: 'old'});
  const rows = [manager('old'), manager('next')];
  load(rows);
  context.__skew = 30 * HOUR;
  open('next');
  assert.ok(posts.includes('/api/sessions/old/view'));
  load(rows);
  assert.equal(folded(nav.innerHTML, 'old'), false);
});

test('a page-load open records its view only after a user sign', () => {
  const {context, posts, listeners} = harness({sessionId: 'linked'});
  context.Sidebar.noteSessionOpened('linked', false);
  context.document.hidden = true;
  for (const listener of listeners.visibilitychange || []) listener();
  context.document.hidden = false;
  assert.deepEqual(posts, []);
  context.Sidebar.noteQuietUserSign();
  assert.deepEqual(posts, ['/api/sessions/linked/view']);
});
