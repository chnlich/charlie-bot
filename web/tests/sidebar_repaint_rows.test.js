// The sidebar's repaint for a module the page fetched after its document. The module registers a row decoration when
// it lands, after the list painted, and asks for the paint to run again. The repaint paints the last paint's own
// arguments, so an empty or search paint is redrawn as itself rather than replaced by the rows an earlier paint left
// behind. The groups.js vm harness is shared: web/tests/sidebar_groups_context_stub.js.
const assert = require('node:assert/strict');
const test = require('node:test');

const {loadGroups} = require('./sidebar_groups_context_stub');

// The list element the sidebar paints into. A search note clears it with replaceChildren and appends with
// insertAdjacentHTML('beforeend'), as the browser does.
function listElement() {
  return {
    innerHTML: '',
    replaceChildren() {
      this.innerHTML = '';
    },
    insertAdjacentHTML(position, html) {
      if (position !== 'beforeend') throw new Error(`insertAdjacentHTML('${position}') is not modelled`);
      this.innerHTML += html;
    },
  };
}

function listContext() {
  const context = loadGroups();
  const nav = listElement();
  context.document.getElementById = (id) => (id === 'session-list' ? nav : null);
  // The grouped paint finishes by refreshing the rows' relative times.
  context.updateRelativeTimes = () => {};
  return {context, nav};
}

const SESSION = {id: 's1', name: 'demo session', updated_at: '2026-07-29T17:12:00Z', profile: 'manager'};

test('the repaint draws the last paint again, rows and all', () => {
  const {context, nav} = listContext();
  context.Sidebar.renderSessionList([SESSION], 'all');
  const painted = nav.innerHTML;
  assert.match(painted, /demo session/);
  context.Sidebar.repaintRenderedRows();
  assert.equal(nav.innerHTML, painted);
});

test('the repaint redraws an empty view as its own note, not the rows an earlier paint left behind', () => {
  const {context, nav} = listContext();
  context.Sidebar.renderSessionList([SESSION], 'all');
  context.Sidebar.renderSessionList([], 'archived');
  const empty = nav.innerHTML;
  assert.match(empty, /No archived sessions/);
  context.Sidebar.repaintRenderedRows();
  assert.equal(nav.innerHTML, empty);
});

test('a repaint before any paint draws nothing', () => {
  const {context, nav} = listContext();
  context.Sidebar.repaintRenderedRows();
  assert.equal(nav.innerHTML, '');
});

// The search box the list reads: its text tells a search paint from a Workspace paint.
function listWithSearchBox() {
  const context = loadGroups();
  const nav = listElement();
  const box = {value: ''};
  context.document.getElementById = (id) => {
    if (id === 'session-list') return nav;
    if (id === 'sidebar-search') return box;
    return null;
  };
  context.updateRelativeTimes = () => {};
  return {context, nav, box};
}

const OTHER = {id: 's2', name: 'other search row', updated_at: '2026-07-29T17:10:00Z', profile: 'manager'};

test('after a restore, the repaint with an empty box draws the Workspace rows, not the search rows', () => {
  const {context, nav, box} = listWithSearchBox();
  context.Sidebar.renderSessionList([SESSION], 'all');
  box.value = 'needle';
  context.Sidebar.renderSearchNote('Searching…');
  context.Sidebar.renderSessionList([OTHER], 'search');

  box.value = '';
  assert.equal(context.Sidebar.restoreWorkspaceFromMemory(), true);
  const restored = nav.innerHTML;
  assert.match(restored, /demo session/);
  assert.doesNotMatch(restored, /other search row/);

  context.Sidebar.repaintRenderedRows();
  assert.equal(nav.innerHTML, restored, 'the resize repaint draws the restored Workspace again');
});

test('a repaint during the search note draws nothing, so the note keeps the list', () => {
  const {context, nav, box} = listWithSearchBox();
  context.Sidebar.renderSessionList([SESSION], 'all');
  box.value = 'needle';
  context.Sidebar.renderSearchNote('Searching…');
  const note = nav.innerHTML;

  context.Sidebar.repaintRenderedRows();
  assert.equal(nav.innerHTML, note);
});

test('a repaint after a row merge keeps the merged rows, not the last full list', () => {
  const {context, nav} = listWithSearchBox();
  context.Sidebar.renderSessionList([SESSION], 'all');

  context.Sidebar.mergeRowsIntoRenderedList([{...SESSION, name: 'renamed session'}], []);
  assert.match(nav.innerHTML, /renamed session/);
  context.Sidebar.repaintRenderedRows();
  assert.match(nav.innerHTML, /renamed session/);
});

test('an empty row merge leaves empty Workspace memory for the next clear', () => {
  const {context, nav, box} = listWithSearchBox();
  context.Sidebar.renderSessionList([SESSION], 'all');

  context.Sidebar.mergeRowsIntoRenderedList([], ['s1']);
  assert.match(nav.innerHTML, /No sessions yet/);

  box.value = 'needle';
  context.Sidebar.renderSessionList([OTHER], 'search');
  box.value = '';
  context.Sidebar.restoreWorkspaceFromMemory();

  assert.match(nav.innerHTML, /No sessions yet/);
  assert.doesNotMatch(nav.innerHTML, /demo session/);
});

test('a row removed inline stays removed on a resize repaint', () => {
  const {context, nav} = listWithSearchBox();
  context.Sidebar.renderSessionList([SESSION, OTHER], 'all');

  context.Sidebar.removeSessionFromRenderedList('s1');
  context.Sidebar.repaintRenderedRows();
  assert.doesNotMatch(nav.innerHTML, /demo session/);
  assert.match(nav.innerHTML, /other search row/);
});

// ---------------------------------------------------------------------------
// The bell, the plan mark and the paused-worker loader across repaints from held rows: status.js runs for real.
// ---------------------------------------------------------------------------

// A list whose marks are read from the painted markup, with a later patch of a mark's class on top of it.
function markPage(rows) {
  const context = loadGroups({realStatus: true});
  const nav = listElement();
  const patched = new Map();
  let painted = '';
  Object.defineProperty(nav, 'innerHTML', {
    get: () => painted,
    set: (html) => {
      painted = html;
      patched.clear();
    },
  });
  const element = (id) => {
    if (patched.has(id)) return patched.get(id);
    const tag = painted.match(new RegExp(`<[^>]*\\sid="${id}"[^>]*>`));
    if (!tag) return null;
    const classes = new Set(tag[0].match(/\sclass="([^"]*)"/)[1].split(/\s+/));
    const classList = {
      contains: (name) => classes.has(name),
      toggle: (name, on) => (on ? classes.add(name) : classes.delete(name)),
    };
    patched.set(id, {classList, dataset: {}});
    return patched.get(id);
  };
  context.document.getElementById = (id) => (id === 'session-list' ? nav : element(id));
  context.document.querySelectorAll = () => [];
  context.updateRelativeTimes = () => {};
  context.setSessionPendingTriggerTrayStatus = () => {};
  context.currentFilter = 'all';
  const {Sidebar} = context;
  const apply = (listed, requestSeq = Sidebar.factSeqAtRequest(), options) =>
    Sidebar.applyListingFacts(listed, requestSeq, options);
  apply(rows);
  Sidebar.renderSessionList(rows, 'all');
  const shown = (kind, id) => !element(`${kind}-${id}`).classList.contains('hidden');
  return {
    Sidebar,
    apply,
    badgeRepaint: () => context.paintWorkspaceBadges('<span></span>'),
    merge: (listed) => context.mergeRowsIntoRenderedList(listed, []),
    status: (answer) => {
      context.fetch = async () => ({ok: true, json: async () => ({rows: answer})});
      return Sidebar.pollSessionStatus();
    },
    marks: (id) => ['pending-trigger', 'pending-plan-approval'].map((kind) => shown(kind, id)),
    loader: (id) => shown('worker-indicator', id),
  };
}

const held = (id, extra = {}) => ({...SESSION, id, name: id, ...extra});
const TRIGGER = {has_pending_trigger: true, pending_trigger_count: 1, next_trigger_at: '2026-07-30T00:00:00Z'};
const NO_MARKS = [false, false];
const BOTH_MARKS = [true, true];
const A_ENDS_B_STARTS = {a: {}, b: {...TRIGGER, has_pending_plan_approval: true}};

test('the badge repaint keeps the status answer marks, in either order of the two answers', async () => {
  for (const badgeFirst of [false, true]) {
    const page = markPage([held('a', TRIGGER), held('b')]);
    if (badgeFirst) page.badgeRepaint();
    await page.status(A_ENDS_B_STARTS);
    if (!badgeFirst) page.badgeRepaint();
    assert.deepEqual([page.marks('a'), page.marks('b')], [NO_MARKS, BOTH_MARKS], `badge first: ${badgeFirst}`);
  }
});

test('a row refresh that merges another row keeps a plan mark a status answer showed', async () => {
  const page = markPage([held('a'), held('b')]);
  await page.status({a: {has_pending_plan_approval: true}});
  page.apply([held('b', {name: 'renamed'})]);
  page.merge([held('b', {name: 'renamed'})]);
  assert.deepEqual(page.marks('a'), [false, true]);
});

test('a parent loader for a paused worker follows the status answer through a repaint', async () => {
  const worker = held('w', {profile: 'worker', task_parent_id: 'p'});
  const page = markPage([held('p'), worker]);
  for (const [answer, paused] of [[TRIGGER, true], [{}, false]]) {
    await page.status({w: answer});
    assert.equal(page.loader('p'), paused);
    page.badgeRepaint();
    assert.equal(page.loader('p'), paused, 'after the repaint');
  }
});

test('an older listing and a stored copy change neither mark a status answer set', async () => {
  const page = markPage([held('a'), held('b')]);
  const requestSeq = page.Sidebar.factSeqAtRequest();
  await page.status(A_ENDS_B_STARTS);
  const old = [held('a', TRIGGER), held('b')];
  page.apply(old, requestSeq - 1);
  // A stored copy requested after the answer still holds older rows.
  page.apply(old, page.Sidebar.factSeqAtRequest(), {stored: true});
  page.merge(old);
  assert.deepEqual([page.marks('a'), page.marks('b')], [NO_MARKS, BOTH_MARKS]);
});
