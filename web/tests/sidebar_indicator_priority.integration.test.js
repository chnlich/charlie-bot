// ---------------------------------------------------------------------------
// Indicator priority over the nested sidebar (status.js + groups.js): two
// independent families. Each picks at most one element per row in a fixed order
// that reads no expansion state. The activity family — the row's own icon
// (spinner, a legacy row's own gear, the clock), then a parent's gear for a
// running descendant or a paused worker. That paused worker is a worker row
// whose latest fact is idle with a pending wake-up trigger. The unread family — the
// row's own filled dot, else the subtree's hollow mark; no activity state
// gates either family. The clock never stands in for a subtree. Facts
// arrive through the list paint, the status poll (applySessionStatus) and
// the websocket broadcasts.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');

const { buildSidebarIndicatorContext, makeSessionMeta, paintListReply } = require('./session_context_stub');
const { createFakeWebSocketClass } = require('./lib/browser_apis');
const { loadWebsocketModules } = require('./websocket_context_stub');

const at = (hour) => `2026-04-02T${String(hour).padStart(2, '0')}:00:00Z`;

function row(id, parent, overrides = {}) {
  return makeSessionMeta(id, {group: 'Work', status: 'active', profile: parent ? 'worker' : 'manager',
    task_parent_id: parent, updated_at: at(10), ...overrides});
}

const IDLE_ICONS = {spinner: false, gear: false, clock: false, dot: false, subtreeMark: false};

// The status endpoint's answer: the rows it carries in its delta, and the token to send back with the next poll.
function statusAnswer(rows) {
  return {token: 'indicator-test', rows, gone: []};
}

test('a parent shows the gear for a running descendant; without unread facts no mark shows', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'c', 'g']);
  context.renderSessionList([
    row('p', null), row('c', 'p', {profile: 'manager'}), row('g', 'c', {has_running_tasks: true}),
  ], 'all');

  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'the root stands in for the running grandchild');
  assert.deepEqual(shown('c'), {...IDLE_ICONS, gear: true}, 'the middle node too');
  context.Sidebar.refreshSessionIndicator('p');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'a repaint from the recorded states draws the same gear');
});

test('an expanded parent keeps the gear: expansion never changes the icon', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'c']);
  context.renderSessionList([row('p', null), row('c', 'p', {has_running_tasks: true})], 'all');
  assert.equal(shown('p').gear, true);

  context.Sidebar.expandTreeNode('p');

  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true});
  context.Sidebar.refreshSessionIndicator('p');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'a repaint from the recorded states draws the same gear');
  context.Sidebar.toggleTreeNode('p');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'collapsing again changes nothing');
});

test('icons are identical before and after expand and collapse', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'c', 'g']);
  paintListReply(context, [
    row('p', null),
    row('c', 'p', {profile: 'manager', has_unread: true}),
    row('g', 'c', {has_running_tasks: true}),
  ], 'all');
  const before = shown('p');

  context.Sidebar.expandTreeNode('p');
  assert.deepEqual(shown('p'), before, 'expansion never changes the row’s icons');
  context.Sidebar.toggleTreeNode('p');
  assert.deepEqual(shown('p'), before, 'collapse never changes the row’s icons');
  assert.deepEqual(before, {...IDLE_ICONS, gear: true, subtreeMark: true},
      'first paint: the running descendant’s gear and the unread child’s subtree mark show together');

  // The repaint path (the activity seam) agrees with the first paint.
  context.setSessionIndicator('g', 'worker_only');
  assert.deepEqual(shown('p'), before, 'repaint keeps the gear beside the subtree mark');
  context.refreshSessionIndicator('p');
  assert.deepEqual(shown('p'), before, 'the unread-only repaint keeps both marks');
});

test('a parent’s own dot shows beside the stand-in gear and outranks the subtree mark', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'a', 'b']);
  paintListReply(context, [
    row('p', null, {has_unread: true}),
    row('a', 'p', {has_running_tasks: true}),
    row('b', 'p', {profile: 'manager', has_unread: true}),
  ], 'all');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true, dot: true},
      'first paint: the gear stands in for the running child beside the own dot');

  // The repaint path (the unread broadcast's seam) agrees: the own dot still
  // outranks the subtree mark while the gear shows.
  context.recordUnreadFact('p', true);
  context.refreshSessionIndicator('p');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true, dot: true},
      'repaint: the own dot outranks the subtree mark while the gear shows');
});

test('an unread child manager gives the parent the subtree mark, not the dot, collapsed and expanded', () => {
  const {context, nav, shown} = buildSidebarIndicatorContext(['p', 'c']);
  paintListReply(context, [row('p', null), row('c', 'p', {profile: 'manager', has_unread: true})], 'all');

  assert.deepEqual(shown('p'), {...IDLE_ICONS, subtreeMark: true});
  // The child's own dot renders at paint; only parent rows get a post-paint pass.
  const dotClass = renderedClass(nav, 'unread-c');
  assert.equal(/\bhidden\b/.test(dotClass), false, 'the child shows its own dot');
  assert.equal(context.Sidebar.ownUnread('p'), false);
  assert.equal(context.Sidebar.subtreeUnread('p'), true);

  context.Sidebar.expandTreeNode('p');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, subtreeMark: true}, 'expansion never changes the icon');
  context.Sidebar.toggleTreeNode('p');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, subtreeMark: true}, 'collapse never changes the icon');
});

test('a running child and an unread sibling light the gear and the subtree mark together', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'a', 'b']);
  paintListReply(context, [
    row('p', null),
    row('a', 'p', {has_running_tasks: true}),
    row('b', 'p', {profile: 'manager', has_unread: true}),
  ], 'all');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true, subtreeMark: true},
      'first paint: the gear stands in for the running child beside the sibling’s mark');

  context.setSessionIndicator('a', 'idle');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, subtreeMark: true}, 'the mark stays when the Run ends');
  context.setSessionIndicator('a', 'worker_only');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true, subtreeMark: true},
      'repaint: the gear returns beside the mark when the Run restarts');
});

test('the row’s own dot outranks the subtree mark', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'c']);
  paintListReply(context, [
    row('p', null, {has_unread: true}), row('c', 'p', {profile: 'manager', has_unread: true}),
  ], 'all');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, dot: true},
      'the row’s own unread paints the dot and hides the subtree mark');

  // The real read path (recordUnreadFact + refreshSessionIndicator) clears the
  // dot and reveals the subtree mark in the same paint.
  context.recordUnreadFact('p', false);
  context.refreshSessionIndicator('p');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, subtreeMark: true});
});

test('opening an unread child clears every ancestor’s mark in the same paint', () => {
  const {context, shown} = buildSidebarIndicatorContext(['root', 'mid', 'leaf']);
  paintListReply(context, [
    row('root', null),
    row('mid', 'root', {profile: 'manager', has_unread: true}),
    row('leaf', 'mid'),
  ], 'all');
  assert.deepEqual(shown('root'), {...IDLE_ICONS, subtreeMark: true});
  assert.deepEqual(shown('mid'), {...IDLE_ICONS, dot: true});

  // The real read path (app.js's initial render, switchSession's winning
  // generation): recordUnreadFact(id, false), then refreshSessionIndicator(id).
  context.recordUnreadFact('mid', false);
  context.refreshSessionIndicator('mid');

  assert.deepEqual(shown('mid'), IDLE_ICONS, 'the opened row’s dot clears');
  assert.deepEqual(shown('root'), IDLE_ICONS, 'the ancestor’s subtree mark clears in the same paint');
});

test('a thinking descendant lights the parent’s gear', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'w']);
  context.renderSessionList([row('p', null), row('w', 'p', {profile: 'worker'})], 'all');
  assert.deepEqual(shown('p'), IDLE_ICONS);

  // A worker's live Run carries its header timer: its own row reads thinking.
  context.setSessionIndicator('w', 'thinking');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true});

  context.Sidebar.expandTreeNode('p');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'expansion never changes the icon');
  context.setSessionIndicator('w', 'idle');
  context.Sidebar.toggleTreeNode('p');
  assert.deepEqual(shown('p'), IDLE_ICONS, 'the gear clears when the Run ends');
});

test('a row’s own thinking spinner outranks its subtree', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'c']);
  context.renderSessionList([row('p', null), row('c', 'p', {has_running_tasks: true})], 'all');

  context.setSessionIndicator('p', 'thinking');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, spinner: true});

  context.setSessionIndicator('p', 'idle');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'back to the stand-in when its own work ends');
});

test('a status-poll reply for a leaf repaints its ancestors', async () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'c', 'g']);
  context.renderSessionList([row('p', null), row('c', 'p', {profile: 'manager'}), row('g', 'c')], 'all');
  assert.deepEqual(shown('p'), IDLE_ICONS);

  context.document.querySelectorAll = (selector) => (
    selector === 'a[id^="session-"]' ? [{id: 'session-p'}, {id: 'session-c'}, {id: 'session-g'}] : []
  );
  let reply = {g: {has_running_tasks: true, has_unread: false}};
  context.fetch = async () => ({ok: true, json: async () => statusAnswer(reply)});

  await context.Sidebar.pollSessionStatus();
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true});
  assert.deepEqual(shown('c'), {...IDLE_ICONS, gear: true});
  // The leaf itself runs the work: its own row shows the spinner.
  assert.deepEqual(shown('g'), {...IDLE_ICONS, spinner: true});

  reply = {g: {has_running_tasks: false, has_unread: true}};
  await context.Sidebar.pollSessionStatus();
  assert.deepEqual(shown('p'), {...IDLE_ICONS, subtreeMark: true},
      'the root lights its subtree mark for the leaf’s unread reply');
  assert.deepEqual(shown('c'), {...IDLE_ICONS, subtreeMark: true});
  assert.deepEqual(shown('g'), {...IDLE_ICONS, dot: true}, 'the leaf shows its own dot');
});

// ---------------------------------------------------------------------------
// The paused worker: a worker row whose Run ended with a wake-up trigger
// still pending. Its own state is idle, so its own row paints no activity
// icon. But the delegated-work gear keeps standing in for it on every ancestor
// row for the whole pause. The fact arrives with the list paint
// (profile and has_pending_trigger) and with each status-poll reply
// (has_pending_trigger alone; the poll path takes the worker identity from
// the list paint's renderedWorkerRows).
// ---------------------------------------------------------------------------

test('a paused worker grandchild lights the gear on the root and the middle row; its own row paints nothing', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'c', 'g']);
  context.renderSessionList([
    row('p', null),
    row('c', 'p', {profile: 'manager'}),
    row('g', 'c', {has_pending_trigger: true}),
  ], 'all');

  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'the root stands in for the paused worker');
  assert.deepEqual(shown('c'), {...IDLE_ICONS, gear: true}, 'the middle row too');
  assert.deepEqual(shown('g'), IDLE_ICONS,
      'the paused worker is idle: no spinner, gear or clock of its own');
});

test('a manager row’s pending trigger lights no ancestor gear', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'c']);
  context.renderSessionList([
    row('p', null), row('c', 'p', {profile: 'manager', has_pending_trigger: true}),
  ], 'all');

  assert.deepEqual(shown('p'), IDLE_ICONS, 'only a worker row’s trigger counts as delegated work');
  assert.deepEqual(shown('c'), IDLE_ICONS);
});

test('a status-poll reply turns the ancestors’ gear off and on with the worker’s trigger fact', async () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'c', 'g']);
  context.renderSessionList([
    row('p', null),
    row('c', 'p', {profile: 'manager'}),
    row('g', 'c', {has_pending_trigger: true}),
  ], 'all');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true});

  context.document.querySelectorAll = (selector) => (
    selector === 'a[id^="session-"]' ? [{id: 'session-p'}, {id: 'session-c'}, {id: 'session-g'}] : []
  );
  let reply = {g: {has_running_tasks: false, has_unread: false, has_pending_trigger: false}};
  context.fetch = async () => ({ok: true, json: async () => statusAnswer(reply)});

  await context.Sidebar.pollSessionStatus();
  assert.deepEqual(shown('p'), IDLE_ICONS, 'the trigger fired: the gear turns off');
  assert.deepEqual(shown('c'), IDLE_ICONS);

  reply = {g: {has_running_tasks: false, has_unread: false, has_pending_trigger: true}};
  await context.Sidebar.pollSessionStatus();
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'the worker paused: the gear turns on');
  assert.deepEqual(shown('c'), {...IDLE_ICONS, gear: true});
  assert.deepEqual(shown('g'), IDLE_ICONS, 'the worker row itself stays iconless');
});

test('a poll reply that ends the worker’s Run keeps the gear while the trigger stays pending', async () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'c', 'g']);
  // The worker registered its wake-up trigger while its Run was still live.
  context.renderSessionList([
    row('p', null),
    row('c', 'p', {profile: 'manager'}),
    row('g', 'c', {has_running_tasks: true, has_pending_trigger: true}),
  ], 'all');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true});

  context.document.querySelectorAll = (selector) => (
    selector === 'a[id^="session-"]' ? [{id: 'session-p'}, {id: 'session-c'}, {id: 'session-g'}] : []
  );
  const reply = {g: {has_running_tasks: false, has_unread: false, has_pending_trigger: true}};
  context.fetch = async () => ({ok: true, json: async () => statusAnswer(reply)});

  await context.Sidebar.pollSessionStatus();
  assert.deepEqual(shown('g'), IDLE_ICONS, 'the worker’s own spinner turns off');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'the gear survives the Run’s end');
  assert.deepEqual(shown('c'), {...IDLE_ICONS, gear: true});
});

test('a parent thinking over a paused worker shows its own spinner', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'g']);
  context.renderSessionList([row('p', null), row('g', 'p', {has_pending_trigger: true})], 'all');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true});

  context.setSessionIndicator('p', 'thinking');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, spinner: true}, 'the row’s own state outranks the stand-in');

  context.setSessionIndicator('p', 'idle');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'back to the stand-in when its own work ends');
});

test('the gear hover text names the waiting work too', () => {
  const {context, nav} = buildSidebarIndicatorContext(['w']);
  context.renderSessionList([row('w', null)], 'all');
  const title = renderedAttr(nav, 'worker-indicator-w', 'title');
  assert.equal(title, 'Delegated work running or waiting in subtasks');
});

// ---------------------------------------------------------------------------
// The websocket path: websocket-handlers.js loaded over the real status.js.
// A running_changed event that takes a worker row to idle usually precedes
// the trigger fact, because the worker registers its wake-up right before its
// Run ends. So that repaint is left to the status poll the handler starts, and
// every other event repaints at once.
// ---------------------------------------------------------------------------

// One composed harness: the sidebar indicator context plus the websocket
// load sequence, so a running_changed event runs the real handler into the
// real indicator facts. Returns the indicator harness with the socket class.
function buildRunningChangedContext(ids) {
  const harness = buildSidebarIndicatorContext(ids);
  const {context} = harness;
  context.eventCursor = 0;
  context.wsUrlWithToken = (path) => path;
  context.WebSocket = createFakeWebSocketClass();
  loadWebsocketModules(context);
  return {...harness, FakeWebSocket: context.WebSocket};
}

function openSidebarSocket(context, FakeWebSocket) {
  context.connectWS();
  const socket = FakeWebSocket.instances[0];
  socket.emitOpen();
  return socket;
}

test('a worker row’s run end defers to the poll the handler starts; a busy start repaints at once', async () => {
  const {context, shown, FakeWebSocket} = buildRunningChangedContext(['p', 'c', 'g']);
  // The worker grandchild; the last poll saw no pending trigger.
  context.renderSessionList([
    row('p', null), row('c', 'p', {profile: 'manager'}), row('g', 'c'),
  ], 'all');
  context.document.querySelectorAll = (selector) => (
    selector === 'a[id^="session-"]' ? [{id: 'session-p'}, {id: 'session-c'}, {id: 'session-g'}] : []
  );
  let reply = {g: {has_running_tasks: true, thinking_since: '2026-04-02T10:00:00Z',
    has_unread: false, has_pending_trigger: false}};
  context.fetch = async () => ({ok: true, json: async () => statusAnswer(reply)});
  const socket = openSidebarSocket(context, FakeWebSocket);

  // A busy start repaints at once.
  socket.emitMessage({type: 'running_changed', session_id: 'g',
    thinking_since: '2026-04-02T10:00:00Z', has_running_tasks: true});
  assert.deepEqual(shown('g'), {...IDLE_ICONS, spinner: true}, 'the busy start paints the spinner now');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'the ancestors’ gear lights now');
  await context.Sidebar.pollSessionStatus();  // drains the poll the handler started
  assert.deepEqual(shown('g'), {...IDLE_ICONS, spinner: true});

  // The Run ends. The event precedes the trigger fact, so the repaint waits
  // for the poll the handler starts: the spinner and the gear stay.
  reply = {g: {has_running_tasks: false, has_unread: false, has_pending_trigger: true}};
  socket.emitMessage({type: 'running_changed', session_id: 'g',
    thinking_since: null, has_running_tasks: false});
  assert.deepEqual(shown('g'), {...IDLE_ICONS, spinner: true}, 'no repaint yet: the spinner stays');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'the ancestors’ gear stays');
  assert.deepEqual(shown('c'), {...IDLE_ICONS, gear: true});

  // The poll applies the idle state and the trigger fact in one write.
  await context.Sidebar.pollSessionStatus();
  assert.deepEqual(shown('g'), IDLE_ICONS, 'the worker’s own spinner turns off');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'the gear stays for the paused worker');
  assert.deepEqual(shown('c'), {...IDLE_ICONS, gear: true});

  // The trigger fires: the next poll turns the gear off.
  reply = {g: {has_running_tasks: false, has_unread: false, has_pending_trigger: false}};
  await context.Sidebar.pollSessionStatus();
  assert.deepEqual(shown('g'), IDLE_ICONS);
  assert.deepEqual(shown('p'), IDLE_ICONS, 'the gear turns off when the trigger fact clears');
  assert.deepEqual(shown('c'), IDLE_ICONS);
});

test('a manager row’s not-running running_changed repaints at once', async () => {
  const {context, shown, FakeWebSocket} = buildRunningChangedContext(['p', 'c']);
  context.renderSessionList([row('p', null), row('c', 'p', {profile: 'manager'})], 'all');
  context.document.querySelectorAll = (selector) => (
    selector === 'a[id^="session-"]' ? [{id: 'session-p'}, {id: 'session-c'}] : []
  );
  let reply = {c: {has_running_tasks: true, thinking_since: '2026-04-02T10:00:00Z',
    has_unread: false, has_pending_trigger: false}};
  context.fetch = async () => ({ok: true, json: async () => statusAnswer(reply)});
  const socket = openSidebarSocket(context, FakeWebSocket);

  socket.emitMessage({type: 'running_changed', session_id: 'c',
    thinking_since: '2026-04-02T10:00:00Z', has_running_tasks: true});
  assert.deepEqual(shown('c'), {...IDLE_ICONS, spinner: true}, 'the manager’s busy start paints now');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true});
  await context.Sidebar.pollSessionStatus();  // drains the poll the handler started

  reply = {c: {has_running_tasks: false, has_unread: false, has_pending_trigger: false}};
  socket.emitMessage({type: 'running_changed', session_id: 'c',
    thinking_since: null, has_running_tasks: false});
  assert.deepEqual(shown('c'), IDLE_ICONS, 'a manager row repaints at once: no deferral');
  assert.deepEqual(shown('p'), IDLE_ICONS);
  await context.Sidebar.pollSessionStatus();  // drains the poll the handler started
});

// ---------------------------------------------------------------------------
// Reply currency. A status reply captured before a newer applied fact — a
// running_changed frame, a list paint — may not overwrite that fact: the
// indicator domain refuses the reply, so a late poll reply over a stalled
// link cannot hide a spinner the page already painted.
// ---------------------------------------------------------------------------

test('a status reply that a newer running_changed frame precedes leaves the indicator unchanged', async () => {
  const {context, shown, FakeWebSocket} = buildRunningChangedContext(['g']);
  context.renderSessionList([row('g', null)], 'all');
  context.document.querySelectorAll = (selector) => (
    selector === 'a[id^="session-"]' ? [{id: 'session-g'}] : []
  );
  // A poll whose reply the link holds back until after the frame below.
  const pending = [];
  context.fetch = (url) => new Promise((resolve) => pending.push(resolve));
  const socket = openSidebarSocket(context, FakeWebSocket);

  const poll = context.Sidebar.pollSessionStatus();
  socket.emitMessage({type: 'running_changed', session_id: 'g',
    thinking_since: '2026-04-02T10:00:00Z', has_running_tasks: true});
  assert.deepEqual(shown('g'), {...IDLE_ICONS, spinner: true}, 'the frame paints the spinner');

  pending.shift()({ok: true, json: async () => statusAnswer(
      {g: {has_running_tasks: false, thinking_since: null, has_unread: false}})});
  await poll;
  assert.deepEqual(shown('g'), {...IDLE_ICONS, spinner: true},
      'the reply older than the frame leaves the spinner up');
});

test('a status reply that a row merge precedes leaves the merged indicator unchanged', async () => {
  const {context, shown} = buildSidebarIndicatorContext(['r']);
  context.renderSessionList([row('r', null, {thinking_since: at(10)})], 'all');
  context.refreshSessionIndicator('r');
  assert.deepEqual(shown('r'), {...IDLE_ICONS, spinner: true});
  const pending = [];
  context.fetch = (url) => new Promise((resolve) => pending.push(resolve));

  const poll = context.Sidebar.pollSessionStatus();
  // The row refresh applies its fetched row as facts, then merges it into the list while the poll is on the link.
  const refreshed = [row('r', null, {thinking_since: at(10), updated_at: at(11)})];
  context.Sidebar.applyListingFacts(refreshed, context.factSeqAtRequest());
  context.mergeRowsIntoRenderedList(refreshed, []);
  context.refreshSessionIndicator('r');
  assert.deepEqual(shown('r'), {...IDLE_ICONS, spinner: true});

  pending.shift()({ok: true, json: async () => statusAnswer(
      {r: {has_running_tasks: false, thinking_since: null, has_unread: false}})});
  await poll;
  assert.deepEqual(shown('r'), {...IDLE_ICONS, spinner: true},
      'the reply older than the merge leaves the spinner up');
});

// ---------------------------------------------------------------------------
// The spin phase. Every paint bakes the wall clock's phase into the spinner's
// negative animation-delay, so a spinner a repaint recreates continues the
// rotation it replaces instead of restarting at 0°.
// ---------------------------------------------------------------------------

function dateFixedAt(nowMs) {
  class FixedDate extends Date {}
  FixedDate.now = () => nowMs;
  return FixedDate;
}

test('a repaint keeps a running row’s spinner phase', () => {
  const {context, nav, shown} = buildSidebarIndicatorContext(['r']);
  let now = 0;
  context.Date = dateFixedAt(now);
  context.renderSessionList([row('r', null, {thinking_since: at(10)})], 'all');
  context.refreshSessionIndicator('r');
  assert.deepEqual(shown('r'), {...IDLE_ICONS, spinner: true});
  const phaseOf = () => (nav.innerHTML.match(/id="spinner-r"[^>]*animation-delay:-([0-9.]+)s/) || [])[1] ?? null;

  now = 530;
  context.Date = dateFixedAt(now);
  // The merge repaints the row; its running state did not change.
  context.mergeRowsIntoRenderedList([row('r', null, {thinking_since: at(10), updated_at: at(11)})], []);
  context.refreshSessionIndicator('r');
  assert.deepEqual(shown('r'), {...IDLE_ICONS, spinner: true}, 'the merge keeps the spinner');
  assert.equal(phaseOf(), '0.530', 'the recreated spinner continues the spin phase');

  now = 710;
  context.Date = dateFixedAt(now);
  context.renderSessionList([row('r', null, {thinking_since: at(10)})], 'all');
  context.refreshSessionIndicator('r');
  assert.equal(phaseOf(), '0.710', 'a full list paint continues the phase too');
});

test('a childless legacy row keeps main’s behavior: its own state and unread flag only', () => {
  const {context, nav, shown} = buildSidebarIndicatorContext(['solo']);
  // profile null: a legacy session. Its own running state (running worker
  // threads) stays the legacy delegated-work gear, byte for byte.
  paintListReply(context, [row('solo', null, {profile: null, has_unread: true})], 'all');
  // The paint itself renders the dot visible; no post-paint pass touches a childless row.
  const dotClass = renderedClass(nav, 'unread-solo');
  assert.equal(/\bhidden\b/.test(dotClass), false);
  assert.equal(context.Sidebar.ownUnread('solo'), true);
  assert.equal(context.Sidebar.subtreeUnread('solo'), false);
  context.Sidebar.refreshSessionIndicator('solo');
  assert.deepEqual(shown('solo'), {...IDLE_ICONS, dot: true}, 'a repaint from the recorded states draws no activity icon');
  context.setSessionIndicator('solo', 'worker_only');
  assert.deepEqual(shown('solo'), {...IDLE_ICONS, gear: true, dot: true},
      'repaint: the legacy gear and the own dot show together');
  context.setSessionIndicator('solo', 'idle');
  assert.deepEqual(shown('solo'), {...IDLE_ICONS, dot: true});
});

test('a task-tree row’s own running Run paints the spinner, not the gear', () => {
  const {context, nav, shown} = buildSidebarIndicatorContext(['root']);
  // profile manager: a task-tree node. Its own live Run (has_running_tasks
  // from the task-tree derivation) is its own work: the spinner, whatever the
  // row's profile — the gear is a stand-in's icon, never an own one.
  paintListReply(context, [row('root', null, {has_running_tasks: true, has_unread: true})], 'all');
  const spinnerClass = renderedClass(nav, 'spinner-root');
  const gearClass = renderedClass(nav, 'worker-indicator-root');
  const dotClass = renderedClass(nav, 'unread-root');
  assert.equal(/\bhidden\b/.test(spinnerClass), false, 'own running paints the spinner at paint');
  assert.equal(/\bhidden\b/.test(gearClass), true);
  assert.equal(/\bhidden\b/.test(dotClass), false,
      'first paint: the spinner and the own dot show together');
  // The status poll reports the same fact through the shared seam.
  context.setSessionIndicator('root', 'worker_only');
  assert.deepEqual(shown('root'), {...IDLE_ICONS, spinner: true, dot: true},
      'repaint: the spinner keeps the own dot beside it');
  context.setSessionIndicator('root', 'idle');
  assert.deepEqual(shown('root'), {...IDLE_ICONS, dot: true});
});

test('a running worker leaf paints the spinner, not the delegated-work gear', () => {
  const {context, nav, shown} = buildSidebarIndicatorContext(['p', 'w']);
  context.renderSessionList([row('p', null), row('w', 'p', {has_running_tasks: true})], 'all');
  const spinnerClass = renderedClass(nav, 'spinner-w');
  const gearClass = renderedClass(nav, 'worker-indicator-w');
  assert.equal(/\bhidden\b/.test(spinnerClass), false, 'the leaf\u2019s own run shows as the spinner at paint');
  assert.equal(/\bhidden\b/.test(gearClass), true);

  // The status poll reports the same fact through the shared seam.
  context.setSessionIndicator('w', 'worker_only');
  assert.deepEqual(shown('w'), {...IDLE_ICONS, spinner: true});
  // The parent still stands in with its gear: it delegates.
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true});

  context.setSessionIndicator('w', 'idle');
  assert.deepEqual(shown('w'), IDLE_ICONS);
});

// ---------------------------------------------------------------------------
// The full priority table (one visual language; two independent families per
// row). The activity family: own state first, running spinner or waiting clock,
// then a parent row's stand-in gear for a running descendant or a paused
// worker. The unread family: the row's own dot, else the subtree's hollow mark.
// The clock never stands in for a subtree. A failed Run paints no activity icon
// anywhere: the alert-indicator element no longer exists for any state.
// ---------------------------------------------------------------------------

test('no state paints an alert-indicator element; a failed child reads idle', () => {
  const {context, nav, shown} = buildSidebarIndicatorContext(['w']);
  // A failed Run's work verdict is idle, since the derivation emits only
  // running and waiting. No render path emits the retired alert element in any
  // state: the paint, the poll seam, and the stand-in all agree.
  paintListReply(context, [row('w', null, {work_state: 'idle', has_unread: true})], 'all');
  assert.equal(/alert-indicator-/.test(nav.innerHTML), false,
      'no render path emits an alert-indicator element');
  const dotClass = renderedClass(nav, 'unread-w');
  assert.equal(/\bhidden\b/.test(dotClass), false,
      'a failed child’s idle row paints only its unread dot');
  // The status poll's seam agrees for the remaining states.
  context.setSessionIndicator('w', 'waiting');
  assert.equal(/alert-indicator-/.test(nav.innerHTML), false);
  assert.deepEqual(shown('w'), {...IDLE_ICONS, clock: true, dot: true},
      'repaint: the waiting clock keeps the own dot beside it');
  context.setSessionIndicator('w', 'thinking');
  assert.equal(/alert-indicator-/.test(nav.innerHTML), false,
      'the spinner is priority 1 and the alert element does not exist');
  assert.deepEqual(shown('w'), {...IDLE_ICONS, spinner: true, dot: true},
      'repaint: the spinner keeps the own dot beside it too');
  context.setSessionIndicator('w', 'idle');
  assert.deepEqual(shown('w'), {...IDLE_ICONS, dot: true},
      'the dot persists through every activity state');
});

test('a task-tree row’s own waiting (queued) paints the muted clock beside its unread dot', () => {
  const {context, nav, shown} = buildSidebarIndicatorContext(['w']);
  paintListReply(context, [row('w', null, {work_state: 'waiting', has_unread: true})], 'all');
  const clockClass = renderedClass(nav, 'waiting-indicator-w');
  assert.equal(/\bhidden\b/.test(clockClass), false, 'own waiting paints the clock at paint');
  const dotClass = renderedClass(nav, 'unread-w');
  assert.equal(/\bhidden\b/.test(dotClass), false,
      'first paint: the clock and the own dot show together');
  context.setSessionIndicator('w', 'waiting');
  assert.deepEqual(shown('w'), {...IDLE_ICONS, clock: true, dot: true},
      'repaint: the clock keeps the own dot beside it');
});

test('a parent over a failed (idle) child shows no activity icon', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'w']);
  context.renderSessionList([row('p', null), row('w', 'p', {work_state: 'idle'})], 'all');
  assert.deepEqual(shown('p'), IDLE_ICONS,
      'a failed child is no activity: the parent paints nothing');

  // Expanding the parent changes nothing.
  context.Sidebar.expandTreeNode('p');
  assert.deepEqual(shown('p'), IDLE_ICONS);
});

test('a waiting child gives the parent no clock; the queued row keeps its own', () => {
  const {context, nav, shown} = buildSidebarIndicatorContext(['p', 'w']);
  context.renderSessionList([row('p', null), row('w', 'p', {work_state: 'waiting'})], 'all');
  assert.deepEqual(shown('p'), IDLE_ICONS, 'the clock never stands in for a subtree');
  // The queued row's own clock renders at paint; only parent rows get a post-paint pass.
  const clockClass = renderedClass(nav, 'waiting-indicator-w');
  assert.equal(/\bhidden\b/.test(clockClass), false, 'the queued row shows its own clock');

  context.Sidebar.expandTreeNode('p');
  assert.deepEqual(shown('p'), IDLE_ICONS, 'expansion never changes the icon');
});

test('the subtree stand-in is the gear alone: waiting descendants contribute nothing', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'a', 'b']);
  context.renderSessionList([
    row('p', null),
    row('a', 'p', {work_state: 'waiting'}),
    row('b', 'p', {work_state: 'waiting'}),
  ], 'all');
  assert.deepEqual(shown('p'), IDLE_ICONS, 'queued descendants light no stand-in icon');
  context.setSessionIndicator('a', 'worker_only');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'a running descendant lights the gear');
  context.setSessionIndicator('a', 'idle');
  assert.deepEqual(shown('p'), IDLE_ICONS);
});

test('the waiting clock and the descendant’s own dot show together; the mark reads the subtree', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'w']);
  context.renderSessionList([row('p', null), row('w', 'p', {work_state: 'waiting'})], 'all');
  context.recordUnreadFact('w', true);
  context.refreshSessionIndicator('w');
  assert.deepEqual(shown('w'), {...IDLE_ICONS, clock: true, dot: true},
      'repaint: the waiting clock and the descendant’s own dot show together');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, subtreeMark: true},
      'the parent shows the subtree mark for the unread reply, no clock for the queued one');
});

// ---------------------------------------------------------------------------
// Waiting on you marks: a row's own mark reads its fact, and a folded row's
// subtree mark reads the facts below it. Both sit after the existing icons.
// ---------------------------------------------------------------------------

// A row whose session stores a Waiting on you item: the server's has_waiting_items flag on the listing row.
const stores = (id, parent, overrides = {}) => row(id, parent, {has_waiting_items: true, ...overrides});

// The opening tag of a rendered element in the row list's HTML. An icon's tag carries its class before its id, so
// the tag is found by its id whatever the attribute order.
function openingTag(html, elementId) {
  const match = html.match(new RegExp(`<[a-z]+\\s[^>]*\\bid="${elementId}"[^>]*>`));
  assert.ok(match, `no rendered element ${elementId}`);
  return match[0];
}

function renderedAttr(nav, elementId, name) {
  return openingTag(nav.innerHTML, elementId).match(new RegExp(`\\s${name}="([^"]*)"`))[1];
}

// The class a rendered element carries in the row list's HTML: the state the last paint gave it.
function renderedClass(nav, elementId) {
  return renderedAttr(nav, elementId, 'class');
}
const renderedHidden = (nav, elementId) => /\bhidden\b/.test(renderedClass(nav, elementId));

test('a listing row with a stored item paints its marker, and a row without one paints none', () => {
  const {context, nav} = buildSidebarIndicatorContext(['a', 'b']);
  paintListReply(context, [stores('a', null), row('b', null, {has_waiting_items: false})], 'all');
  assert.equal(renderedHidden(nav, 'waiting-marker-a'), false);
  assert.equal(renderedHidden(nav, 'waiting-marker-b'), true);
});

test('a status poll row writes the fact and repaints the row and each ancestor, both ways', async () => {
  const {context, waitingMarks} = buildSidebarIndicatorContext(['p', 'c', 'g']);
  context.renderSessionList([row('p', null), row('c', 'p', {profile: 'manager'}), row('g', 'c')], 'all');
  context.document.querySelectorAll = (selector) => (
    selector === 'a[id^="session-"]' ? [{id: 'session-p'}, {id: 'session-c'}, {id: 'session-g'}] : []
  );
  let reply = {g: {has_running_tasks: false, has_unread: false, has_waiting_items: true}};
  context.fetch = async () => ({ok: true, json: async () => statusAnswer(reply)});

  await context.Sidebar.pollSessionStatus();
  assert.deepEqual(waitingMarks('g'), {marker: true, subtree: false});
  assert.deepEqual(waitingMarks('c'), {marker: false, subtree: true});
  assert.deepEqual(waitingMarks('p'), {marker: false, subtree: true});

  reply = {g: {has_running_tasks: false, has_unread: false, has_waiting_items: false}};
  await context.Sidebar.pollSessionStatus();
  assert.deepEqual(waitingMarks('g'), {marker: false, subtree: false});
  assert.deepEqual(waitingMarks('c'), {marker: false, subtree: false}, 'the cleared row takes its ancestors’ marks');
  assert.deepEqual(waitingMarks('p'), {marker: false, subtree: false});
});

test('the Status view’s check state clears the row mark and the hollow marks above it at once', () => {
  const {context, waitingMarks} = buildSidebarIndicatorContext(['p', 'c', 'g']);
  paintListReply(context, [row('p', null), stores('c', 'p', {profile: 'manager'}), row('g', 'c')], 'all');
  assert.deepEqual(waitingMarks('c'), {marker: true, subtree: false});
  assert.equal(waitingMarks('p').subtree, true, 'the folded parent reports the item below it');

  context.Sidebar.reportWaitingCheckState('c', false);
  assert.deepEqual(waitingMarks('c'), {marker: false, subtree: false}, 'every item marked done clears the row');
  assert.deepEqual(waitingMarks('p'), {marker: false, subtree: false}, 'the hollow mark counts the same answer');

  context.Sidebar.reportWaitingCheckState('c', true);
  assert.equal(waitingMarks('c').marker, true, 'an item left unchecked brings the mark back');
  assert.equal(waitingMarks('p').subtree, true);
});

// Each activity state: ids[0] is the row that stores an item, and `indicator` is the existing icon that must keep its
// state beside the marker. A sub-task's gear is a stand-in the grouped paint lays on its parent, so that state reads
// through shown() rather than the rendered markup.
const ACTIVITY_STATES = [
  {name: 'running', ids: ['r'], indicator: 'spinner-r', standIn: false,
    rows: (withItem) => [(withItem ? stores : row)('r', null, {thinking_since: at(10)})]},
  {name: 'sub-task running', ids: ['p', 'c'], indicator: 'worker-indicator-p', standIn: true,
    rows: (withItem) => [(withItem ? stores : row)('p', null),
      row('c', 'p', {profile: 'manager', has_running_tasks: true})]},
  {name: 'queued', ids: ['q'], indicator: 'waiting-indicator-q', standIn: false,
    rows: (withItem) => [(withItem ? stores : row)('q', null, {work_state: 'waiting'})]},
  {name: 'pending trigger', ids: ['t'], indicator: 'pending-trigger-t', standIn: false,
    rows: (withItem) => [(withItem ? stores : row)('t', null, {has_pending_trigger: true, pending_trigger_count: 1})]},
];
const EXISTING_ICON_KINDS = ['spinner', 'worker-indicator', 'waiting-indicator', 'unread', 'subtree-unread',
  'pending-trigger', 'pending-plan-approval'];

for (const state of ACTIVITY_STATES) {
  test(`a row in the ${state.name} state shows its marker after the existing icons, which keep their state`, () => {
    const plain = buildSidebarIndicatorContext(state.ids);
    paintListReply(plain.context, state.rows(false), 'all');
    const marked = buildSidebarIndicatorContext(state.ids);
    paintListReply(marked.context, state.rows(true), 'all');
    const own = state.ids[0];

    for (const id of state.ids) {
      assert.deepEqual(marked.shown(id), plain.shown(id), `the icons of ${id} keep their state with the marker`);
      for (const kind of EXISTING_ICON_KINDS) {
        if (!plain.nav.innerHTML.includes(`id="${kind}-${id}"`)) continue;
        assert.equal(renderedClass(marked.nav, `${kind}-${id}`), renderedClass(plain.nav, `${kind}-${id}`),
            `${kind}-${id} keeps its class with the marker`);
      }
    }
    const stateShows = state.standIn ? marked.shown(own).gear : !renderedHidden(marked.nav, state.indicator);
    assert.equal(stateShows, true, 'the state’s own icon shows');
    assert.equal(renderedHidden(marked.nav, `waiting-marker-${own}`), false, 'the marker shows');
    const html = marked.nav.innerHTML;
    const marker = html.indexOf(`id="waiting-marker-${own}"`);
    for (const kind of EXISTING_ICON_KINDS) {
      const position = html.indexOf(`id="${kind}-${own}"`);
      if (position !== -1) assert.ok(position < marker, `${kind}-${own} renders before the marker`);
    }
  });
}

test('a folded row holding an item, with a listed row below that holds one, shows its own mark alone', () => {
  const {context, nav, waitingMarks} = buildSidebarIndicatorContext(['p', 'c']);
  paintListReply(context, [stores('p', null), stores('c', 'p', {profile: 'manager'})], 'all');
  assert.equal(renderedHidden(nav, 'waiting-marker-p'), false);
  assert.equal(renderedHidden(nav, 'waiting-marker-c'), false);
  assert.equal(waitingMarks('p').subtree, false, 'the subtree mark yields to the row’s own');
});

test('a folded ancestor shows the subtree mark at every level; expanding hides it and folding brings it back', () => {
  const {context, waitingMarks} = buildSidebarIndicatorContext(['p', 'c', 'g']);
  paintListReply(context, [row('p', null), row('c', 'p', {profile: 'manager'}), stores('g', 'c')], 'all');
  assert.deepEqual(waitingMarks('p'), {marker: false, subtree: true});
  assert.deepEqual(waitingMarks('c'), {marker: false, subtree: true});

  context.Sidebar.expandTreeNode('p');
  assert.equal(waitingMarks('p').subtree, false, 'expanded: the root hides its subtree mark');
  assert.equal(waitingMarks('c').subtree, true, 'the folded middle row keeps its own');

  context.Sidebar.toggleTreeNode('p');
  assert.equal(waitingMarks('p').subtree, true, 'folded again: the root shows the mark');

  context.Sidebar.expandTreeNode('c');
  assert.equal(waitingMarks('c').subtree, false, 'the middle row hides its mark when it expands');
});

test('an archived row shows no marker and gives its ancestors no subtree mark', () => {
  const {context, nav, waitingMarks} = buildSidebarIndicatorContext(['p', 'a']);
  paintListReply(context, [row('p', null),
    row('a', 'p', {status: 'archived', profile: 'manager', has_waiting_items: true})], 'starred');
  assert.equal(nav.innerHTML.includes('waiting-marker-a'), false, 'an archived row renders no indicators');
  assert.deepEqual(waitingMarks('p'), {marker: false, subtree: false});
});

test('an archived row stays clear when a status reply carries its stored item', async () => {
  const {context, waitingMarks} = buildSidebarIndicatorContext(['p', 'a']);
  context.SESSION_ID = 'a';
  paintListReply(context, [row('p', null),
    row('a', 'p', {status: 'archived', profile: 'manager', has_waiting_items: true})], 'starred');
  context.document.querySelectorAll = (selector) => (
    selector === 'a[id^="session-"]' ? [{id: 'session-p'}, {id: 'session-a'}] : []
  );
  context.fetch = async () => ({ok: true, json: async () => statusAnswer({
    a: {has_running_tasks: false, has_unread: false, has_waiting_items: true},
  })});

  await context.Sidebar.pollSessionStatus();

  assert.deepEqual(waitingMarks('p'), {marker: false, subtree: false});
});

test('a search result shows its marker and no subtree mark, since its rows are flat', () => {
  const {context, nav, waitingMarks} = buildSidebarIndicatorContext(['s', 'c']);
  paintListReply(context, [stores('s', null), stores('c', 's')], 'search');
  assert.equal(renderedHidden(nav, 'waiting-marker-s'), false);
  assert.equal(renderedHidden(nav, 'waiting-marker-c'), false);
  assert.equal(renderedHidden(nav, 'waiting-subtree-marker-s'), true);
  assert.equal(waitingMarks('s').subtree, false);
});

test('a Later row has no subtree mark for an unstarred child outside that listing', () => {
  const {context, waitingMarks} = buildSidebarIndicatorContext(['p']);
  paintListReply(context, [row('p', null, {starred: true})], 'starred');

  assert.deepEqual(waitingMarks('p'), {marker: false, subtree: false});
});

test('a repaint from a held row object shows the current fact, not the flag the row was listed with', () => {
  const {context, nav} = buildSidebarIndicatorContext(['a']);
  const held = [stores('a', null)];
  paintListReply(context, held, 'all');
  assert.equal(renderedHidden(nav, 'waiting-marker-a'), false);

  context.Sidebar.forgetSessionFacts('a');
  context.renderSessionList(held, 'all');
  assert.equal(renderedHidden(nav, 'waiting-marker-a'), true, 'the cleared fact hides the mark on the held object');

  context.Sidebar.applyListingFacts(held, context.factSeqAtRequest());
  context.renderSessionList(held, 'all');
  assert.equal(renderedHidden(nav, 'waiting-marker-a'), false, 'the fact a listing lands shows it again');
});

test('a status reply that a newer listing fact precedes leaves the fact in place', async () => {
  const {context, nav} = buildSidebarIndicatorContext(['a']);
  paintListReply(context, [row('a', null)], 'all');
  context.document.querySelectorAll = (selector) => (
    selector === 'a[id^="session-"]' ? [{id: 'session-a'}] : []
  );
  const pending = [];
  context.fetch = (url) => new Promise((resolve) => pending.push(resolve));
  const poll = context.Sidebar.pollSessionStatus();

  const held = [stores('a', null)];
  context.Sidebar.applyListingFacts(held, context.factSeqAtRequest());
  pending.shift()({ok: true, json: async () => statusAnswer({a: {has_waiting_items: false}})});
  await poll;
  context.renderSessionList(held, 'all');
  assert.equal(renderedHidden(nav, 'waiting-marker-a'), false, 'the older reply is refused; the listing fact stands');
});

// ---------------------------------------------------------------------------
// A worker's queued and running states across the paints that read its row.
// The listing, the status poll and a row merge all write the row's activity
// fact. A paint built from an older payload must not repaint a state the page
// already applied, and a refused reply must not consume the delta it carried.
// ---------------------------------------------------------------------------

const QUEUED = {work_state: 'waiting', has_running_tasks: false, thinking_since: null};
const RUNNING = {work_state: 'running', has_running_tasks: true, thinking_since: at(10)};

function pollableIds(context, ids) {
  context.document.querySelectorAll = (selector) => (
    selector === 'a[id^="session-"]' ? ids.map((id) => ({id: 'session-' + id})) : []
  );
}

test('a row merge keeps a worker’s applied start; the hourglass returns only while the run is queued', async () => {
  const {context, shown, nav} = buildSidebarIndicatorContext(['p', 'w', 'x']);
  paintListReply(context, [row('p', null), row('w', 'p', QUEUED), row('x', null)], 'all');
  context.Sidebar.expandTreeNode('p');
  assert.equal(renderedHidden(nav, 'waiting-indicator-w'), false, 'queued: the hourglass');
  pollableIds(context, ['p', 'w', 'x']);
  context.fetch = async () => ({ok: true, json: async () => statusAnswer({w: RUNNING})});

  await context.Sidebar.pollSessionStatus();
  assert.deepEqual(shown('w'), {...IDLE_ICONS, spinner: true}, 'the poll applies the start');

  // The merge repaints the grouped list from the payloads it painted before the start.
  context.mergeRowsIntoRenderedList([row('x', null, {updated_at: at(11)})], []);
  assert.equal(renderedHidden(nav, 'waiting-indicator-w'), true, 'the merge does not bring the hourglass back');
  assert.equal(renderedHidden(nav, 'spinner-w'), false, 'the merged row keeps the applied start');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'the parent keeps the running descendant’s gear');
});

test('a listing fetched before a status reply does not repaint the row over that reply', async () => {
  const {context, shown, nav} = buildSidebarIndicatorContext(['w']);
  paintListReply(context, [row('w', null, QUEUED)], 'all');
  pollableIds(context, ['w']);
  const listingSeq = context.factSeqAtRequest();
  context.fetch = async () => ({ok: true, json: async () => statusAnswer({w: RUNNING})});

  await context.Sidebar.pollSessionStatus();
  assert.deepEqual(shown('w'), {...IDLE_ICONS, spinner: true});

  const stale = [row('w', null, QUEUED)];
  context.applyListingFacts(stale, listingSeq);
  context.renderSessionList(stale, 'all');
  assert.equal(renderedHidden(nav, 'waiting-indicator-w'), true, 'the older listing paints no hourglass');
  assert.equal(renderedHidden(nav, 'spinner-w'), false, 'the older listing leaves the applied start');
});

test('a status reply refused as older than a newer fact leaves its delta to the next poll', async () => {
  const {context, shown} = buildSidebarIndicatorContext(['w']);
  context.SESSION_ID = 'w';
  paintListReply(context, [row('w', null, QUEUED)], 'all');
  pollableIds(context, ['w']);
  const urls = [];
  const replies = [];
  context.fetch = (url) => {
    urls.push(url);
    return new Promise((resolve) => replies.push(resolve));
  };

  const first = context.Sidebar.pollSessionStatus();
  replies.shift()({ok: true, json: async () => ({token: 'T0', rows: {}, gone: []})});
  await first;

  const second = context.Sidebar.pollSessionStatus();
  context.applyRunningChanged({session_id: 'w', ...RUNNING});
  replies.shift()({ok: true, json: async () => ({token: 'T1', rows: {w: QUEUED}, gone: []})});
  await second;
  assert.deepEqual(shown('w'), {...IDLE_ICONS, spinner: true}, 'the reply older than the start is refused');

  const third = context.Sidebar.pollSessionStatus();
  replies.shift()({ok: true, json: async () => ({token: 'T2', rows: {}, gone: []})});
  await third;
  assert.match(urls[2], /[?&]since=T0(&|$)/, 'the next poll asks for the delta since the last token the page applied');
});

test('a parent shows the gear only while its worker runs; a queued worker stands in for nothing', () => {
  const {context, shown} = buildSidebarIndicatorContext(['p', 'w', 'x']);
  paintListReply(context, [row('p', null), row('w', 'p', QUEUED), row('x', null)], 'all');
  context.Sidebar.expandTreeNode('p');
  assert.deepEqual(shown('p'), IDLE_ICONS, 'a queued child shows the parent nothing');

  context.setSessionIndicator('w', 'thinking');
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'the running worker shows the parent its gear');
  assert.deepEqual(shown('w'), {...IDLE_ICONS, spinner: true});

  context.mergeRowsIntoRenderedList([row('x', null, {updated_at: at(11)})], []);
  assert.deepEqual(shown('p'), {...IDLE_ICONS, gear: true}, 'a stale row merge keeps the worker’s applied start');
  assert.deepEqual(shown('w'), {...IDLE_ICONS, spinner: true});

  context.setSessionIndicator('w', 'idle');
  assert.deepEqual(shown('p'), IDLE_ICONS, 'the gear leaves the parent when the worker ends');
});
