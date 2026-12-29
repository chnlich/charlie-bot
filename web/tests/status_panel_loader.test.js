'use strict';
// Session status panel loader (templates/js/chat/status-panel.js): the document carries this loader in the
// module's place. A web session's open starts the download only when the view toggle has something to count (a
// stored waiting item, or the session's waiting flag, which also covers a login ask), and the Status view's selection is the other first need. The shared click-message helper
// downloads first in the same group, because the module's Done action writes its message with it. The open is
// replayed when the module lands, with the web_status messages and the descendant refresh that arrived in the
// meantime. A session that shows no panel never asks for the module. A failed download is reported and the next
// need retries.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const assert = require('node:assert/strict');
const {indexScriptPaths, readStatic} = require('./lib/static_sources');

const ROOT = path.join(__dirname, '..');
const readLoader = () => fs.readFileSync(path.join(ROOT, 'templates/js/chat/status-panel.js'), 'utf8');
const flush = () => new Promise((resolve) => setImmediate(resolve));

function loadPage({statusViewShown = false} = {}) {
  const downloadCalls = [];
  const replayed = [];
  const errors = [];
  let resolveLoad = null;
  let rejectLoad = null;
  const panelClasses = new Set(statusViewShown ? [] : ['hidden']);
  const panel = {classList: {contains: (name) => panelClasses.has(name)}};
  const context = {
    document: {getElementById: (id) => (id === 'status-panel' ? panel : null)},
    loadPageScripts(key, paths) {
      downloadCalls.push({key, paths});
      return new Promise((resolve, reject) => {
        resolveLoad = resolve;
        rejectLoad = reject;
      });
    },
    console: {error: (message) => errors.push(message)},
  };
  // The sidebar's waiting fact, which has_waiting_items feeds (sidebar/status.js).
  const waiting = new Set();
  context.Sidebar = {ownWaiting: (sessionId) => waiting.has(sessionId)};
  context.Chat = {
    ForYou: {isManagerSession: (session) => session.profile === 'manager'},
    wire(globals, chatOnly) {
      Object.assign(this, globals, chatOnly || {});
      Object.assign(context, globals);
    },
  };
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(readLoader(), context, {filename: 'templates/js/chat/status-panel.js'});
  // The module's own definitions take these names when it lands; each replay call is recorded in order.
  const land = () => {
    context.openSessionStatusPanel = (session, messages) => {
      replayed.push({call: 'open', sessionId: session.id, messages});
    };
    context.observeWebStatusMessages = (messages) => replayed.push({call: 'observe', messages});
    context.refreshSessionStatusPanel = () => replayed.push({call: 'refresh'});
    context.Chat.openSessionStatusPanel = context.openSessionStatusPanel;
  };
  return {
    context, downloadCalls, replayed, errors, land, panel, waiting,
    resolveLoad: () => resolveLoad(),
    rejectLoad: (error) => rejectLoad(error),
  };
}

const manager = {id: 'sess-1', profile: 'manager'};
const worker = {id: 'sess-2', profile: 'worker'};
const waitingStatus = {updated_at: '2026-01-01T00:00:00Z', waiting: [{tier: 'wait', title: 'Review'}]};
const noWaitingStatus = {updated_at: '2026-01-01T00:00:00Z', waiting: []};

test('a web session whose status has a waiting item starts the module download', () => {
  const rig = loadPage();
  assert.deepEqual(Array.from(rig.downloadCalls), [], 'the document loads no panel code');
  rig.context.openSessionStatusPanel({...manager, web_status: waitingStatus}, []);
  assert.equal(rig.downloadCalls.length, 1);
  assert.equal(rig.downloadCalls[0].key, 'chat-status-panel');
  assert.deepEqual(Array.from(rig.downloadCalls[0].paths),
    ['/static/js/comment_post.js', '/static/js/reply_shortcuts.js', '/static/js/chat/status-shortcuts.js',
      '/static/js/chat/status-panel.js'],
    'the Done action\'s click-message helper lands before the module that calls it');
  assert.ok(!indexScriptPaths().includes('comment_post.js'), 'the chat page loads the helper only through the panel');
});

test('the chat page carries the pending-send store, so the panel download does not load it a second time', () => {
  const rig = loadPage();
  rig.context.openSessionStatusPanel({...manager, web_status: waitingStatus}, []);
  assert.ok(indexScriptPaths().includes('chat/pending-send.js'), 'the page loads the store with its scripts');
  // A second evaluation redeclares the store's const and throws, so the download must not name the store again.
  assert.ok(!rig.downloadCalls[0].paths.includes('/static/js/chat/pending-send.js'),
    'the panel download names only what the page does not carry');
});

test('the helper the group runs first defines the names a Status click calls', () => {
  const rig = loadPage();
  rig.context.openSessionStatusPanel({...manager, web_status: waitingStatus}, []);
  const [helperPath] = rig.downloadCalls[0].paths;
  // The page runs the group's first file before the module lands; the Done action resolves these names as globals.
  vm.runInContext(readStatic(helperPath.slice('/static/js/'.length)), rig.context, {filename: helperPath});
  assert.equal(typeof rig.context.buildClickMessage, 'function');
});

test('a web session with nothing to count and a hidden panel asks for nothing', () => {
  const rig = loadPage();
  rig.context.openSessionStatusPanel({...manager, web_status: noWaitingStatus}, []);
  rig.context.observeWebStatusMessages([{role: 'web_status', web_status: noWaitingStatus}]);
  assert.deepEqual(Array.from(rig.downloadCalls), [], 'no badge and no open panel need no panel code');
});

test('a status whose only waiting items carry the old user-act tier starts the download', () => {
  const userActOnly = {updated_at: '2026-01-01T00:00:00Z', waiting: [{tier: 'user-act', title: 'Approve'}]};
  const opened = loadPage();
  opened.context.openSessionStatusPanel({...manager, web_status: userActOnly}, []);
  assert.equal(opened.downloadCalls.length, 1);
  const live = loadPage();
  live.context.openSessionStatusPanel({...manager, web_status: noWaitingStatus}, []);
  live.context.observeWebStatusMessages([{role: 'web_status', web_status: userActOnly}]);
  assert.equal(live.downloadCalls.length, 1);
});

test('a session whose waiting flag is set starts the download, though its status stores no item', () => {
  const rig = loadPage();
  rig.waiting.add(manager.id);
  rig.context.openSessionStatusPanel(manager, []);
  assert.equal(rig.downloadCalls.length, 1);
});

test('a live status that adds a waiting item starts the download', () => {
  const rig = loadPage();
  rig.context.openSessionStatusPanel({...manager, web_status: noWaitingStatus}, []);
  rig.context.observeWebStatusMessages([{role: 'web_status', web_status: waitingStatus}]);
  assert.equal(rig.downloadCalls.length, 1);
});

test('a committed message that is not a web_status is not kept', async () => {
  const rig = loadPage();
  rig.context.openSessionStatusPanel({...manager, web_status: waitingStatus}, []);
  rig.context.observeWebStatusMessages([{role: 'assistant', content: 'done'}]);
  rig.land();
  rig.resolveLoad();
  await flush();
  assert.deepEqual(Array.from(rig.replayed).map((call) => call.call), ['open'],
    'the panel replays no chat history');
});

test('the remembered Status view starts the download on open', () => {
  const rig = loadPage({statusViewShown: true});
  rig.context.openSessionStatusPanel({...manager, web_status: noWaitingStatus}, []);
  assert.equal(rig.downloadCalls.length, 1);
});

test('selecting the Status view starts the download', () => {
  const rig = loadPage();
  rig.context.openSessionStatusPanel({...manager, web_status: noWaitingStatus}, []);
  assert.deepEqual(Array.from(rig.downloadCalls), []);
  rig.context.Chat.loadStatusPanel();
  assert.equal(rig.downloadCalls.length, 1);
});

test('a session that shows no panel never asks for the module', () => {
  const rig = loadPage();
  rig.context.openSessionStatusPanel({...worker, web_status: waitingStatus}, []);
  rig.context.observeWebStatusMessages([{role: 'web_status', web_status: waitingStatus}]);
  rig.context.refreshSessionStatusPanel();
  rig.context.Chat.loadStatusPanel();
  assert.deepEqual(Array.from(rig.downloadCalls), []);
});

test('the open and the facts that arrived after it are replayed when the module lands', async () => {
  const rig = loadPage();
  const messages = [{role: 'user', content: 'hello'}];
  const live = [{role: 'web_status', web_status: waitingStatus}];
  rig.context.openSessionStatusPanel({...manager, web_status: waitingStatus}, messages);
  rig.context.observeWebStatusMessages(live);
  rig.context.refreshSessionStatusPanel();
  rig.land();
  rig.resolveLoad();
  await flush();
  assert.equal(rig.replayed.length, 3);
  assert.equal(rig.replayed[0].call, 'open');
  assert.equal(rig.replayed[0].sessionId, 'sess-1');
  assert.equal(rig.replayed[0].messages, messages);
  assert.equal(rig.replayed[1].call, 'observe');
  assert.equal(rig.replayed[1].messages.length, 1, 'the live message is kept until the module lands');
  assert.equal(rig.replayed[1].messages[0].role, 'web_status');
  assert.equal(rig.replayed[2].call, 'refresh');
});

test('a cleared panel replays nothing when the module lands', async () => {
  const rig = loadPage();
  rig.context.openSessionStatusPanel({...manager, web_status: waitingStatus}, []);
  rig.context.observeWebStatusMessages([{role: 'web_status', web_status: waitingStatus}]);
  rig.context.clearSessionStatusPanel();
  rig.land();
  rig.resolveLoad();
  await flush();
  assert.deepEqual(Array.from(rig.replayed), []);
});

test('a failed download is reported and the next need retries', async () => {
  const rig = loadPage();
  rig.context.openSessionStatusPanel({...manager, web_status: waitingStatus}, []);
  rig.rejectLoad(new Error('offline'));
  await flush();
  assert.match(rig.errors[0], /did not load/);
  rig.context.Chat.loadStatusPanel();
  assert.equal(rig.downloadCalls.length, 2, 'the next need retries the download');
});
