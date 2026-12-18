'use strict';
// Pending triggers tray loader (templates/js/chat/triggers-tray.js): the document carries this loader in the
// module's place. The page opens the tray on every session, but only a pending trigger starts the download: one
// on the session's first screen, or a nonzero count in the status poll. A session with none never asks for the
// module. The open session,
// the poll's handoff and the bell's expand request are replayed when the module lands. A failed download is
// reported and the next count or click retries.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const assert = require('node:assert/strict');

const ROOT = path.join(__dirname, '..');
const readLoader = () => fs.readFileSync(path.join(ROOT, 'templates/js/chat/triggers-tray.js'), 'utf8');
const flush = () => new Promise((resolve) => setImmediate(resolve));

function loadPage({offline = false} = {}) {
  const downloadCalls = [];
  const styleCalls = [];
  const replayed = [];
  const rowHolds = [];
  const errors = [];
  let resolveLoad = null;
  let rejectLoad = null;
  // The page's tray slot: the loader reserves it, and the module ends the reservation.
  const slot = {
    classes: new Set(['hidden']),
    classList: {
      toggle(name, on) {
        if (on) slot.classes.add(name);
        else slot.classes.delete(name);
      },
    },
  };
  const context = {
    SESSION_ID: 'sess-1',
    document: {getElementById: (id) => (id === 'pending-triggers-tray' ? slot : null)},
    loadPageStyles(key, paths) {
      styleCalls.push({key, paths});
      return Promise.resolve();
    },
    loadPageScripts(key, paths) {
      downloadCalls.push({key, paths});
      return new Promise((resolve, reject) => {
        resolveLoad = resolve;
        rejectLoad = reject;
      });
    },
    console: {error: (message) => errors.push(message)},
    pageIsOffline: () => offline,
  };
  context.Chat = {
    wire(globals) {
      Object.assign(this, globals);
      Object.assign(context, globals);
    },
    // scroll.js's helper holds the list's rows while the slot changes height. This rig runs the change and counts
    // the holds, so a test can see that each reservation change went through the helper.
    keepRowsWhileTrayChanges(change) {
      rowHolds.push(true);
      change();
    },
  };
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(readLoader(), context, {filename: 'templates/js/chat/triggers-tray.js'});
  // The module's own definitions take these names when it lands; each replay call is recorded in order.
  const land = () => {
    context.renderPendingTriggersTray = (sessionId) => replayed.push({call: 'render', sessionId});
    context.setSessionPendingTriggerTrayStatus = (sid, status) => replayed.push({call: 'status', sid, status});
    context.expandPendingTriggersTray = (sid) => {
      replayed.push({call: 'expand', sid});
      return sid === context.SESSION_ID;
    };
    context.Chat.renderPendingTriggersTray = context.renderPendingTriggersTray;
    context.Chat.setSessionPendingTriggerTrayStatus = context.setSessionPendingTriggerTrayStatus;
    context.Chat.expandPendingTriggersTray = context.expandPendingTriggersTray;
  };
  return {
    context, downloadCalls, styleCalls, replayed, rowHolds, errors, land, slot,
    resolveLoad: () => resolveLoad(),
    rejectLoad: (error) => rejectLoad(error),
  };
}

const status = (count) => ({pending_trigger_count: count, next_trigger_at: null});

test('an open and a zero pending count ask for nothing', () => {
  const rig = loadPage();
  rig.context.renderPendingTriggersTray('sess-1');
  rig.context.setSessionPendingTriggerTrayStatus('sess-1', status(0));
  assert.deepEqual(Array.from(rig.downloadCalls), [], 'a session with no pending trigger loads no tray code');
});

test('another session\'s pending count asks for nothing until it opens', () => {
  const rig = loadPage();
  rig.context.renderPendingTriggersTray('sess-1');
  rig.context.setSessionPendingTriggerTrayStatus('sess-2', status(2));
  assert.deepEqual(Array.from(rig.downloadCalls), []);
});

test('the first nonzero count for the open session starts one download', async () => {
  const rig = loadPage();
  rig.context.renderPendingTriggersTray('sess-1');
  rig.context.setSessionPendingTriggerTrayStatus('sess-1', status(2));
  rig.context.setSessionPendingTriggerTrayStatus('sess-1', status(2));
  await flush();
  assert.equal(rig.styleCalls.length, 1, 'the tray stylesheet comes with the module');
  assert.equal(rig.styleCalls[0].key, 'chat-triggers-tray');
  assert.deepEqual(Array.from(rig.styleCalls[0].paths), ['/static/css/triggers-tray.css']);
  assert.equal(rig.downloadCalls.length, 1);
  assert.equal(rig.downloadCalls[0].key, 'chat-triggers-tray');
  assert.deepEqual(Array.from(rig.downloadCalls[0].paths), ['/static/js/chat/triggers-tray.js']);
});

test('the open session is rendered when the module lands', async () => {
  const rig = loadPage();
  rig.context.renderPendingTriggersTray('sess-1');
  rig.context.setSessionPendingTriggerTrayStatus('sess-1', status(2));
  await flush();
  rig.land();
  rig.resolveLoad();
  await flush();
  assert.deepEqual(Array.from(rig.replayed), [{call: 'render', sessionId: 'sess-1'}]);
});

test('a bell for the open session expands in place after the render', async () => {
  const rig = loadPage();
  rig.context.renderPendingTriggersTray('sess-1');
  assert.equal(rig.context.expandPendingTriggersTray('sess-1'), true, 'the open session answers in place');
  await flush();
  rig.land();
  rig.resolveLoad();
  await flush();
  assert.deepEqual(Array.from(rig.replayed), [
    {call: 'render', sessionId: 'sess-1'},
    {call: 'expand', sid: 'sess-1'},
  ]);
});

test('a bell for another session switches there and expands on that open', async () => {
  const rig = loadPage();
  rig.context.renderPendingTriggersTray('sess-1');
  assert.equal(rig.context.expandPendingTriggersTray('sess-2'), false, 'the caller switches session first');
  rig.context.renderPendingTriggersTray('sess-2');
  await flush();
  rig.land();
  rig.resolveLoad();
  await flush();
  assert.deepEqual(Array.from(rig.replayed), [
    {call: 'render', sessionId: 'sess-2'},
    {call: 'expand', sid: 'sess-2'},
  ]);
});

test('a failed download is reported and the next count retries', async () => {
  const rig = loadPage();
  rig.context.renderPendingTriggersTray('sess-1');
  rig.context.setSessionPendingTriggerTrayStatus('sess-1', status(1));
  await flush();
  rig.rejectLoad(new Error('offline'));
  await flush();
  assert.match(rig.errors[0], /did not load/);
  rig.context.setSessionPendingTriggerTrayStatus('sess-1', status(2));
  await flush();
  assert.equal(rig.downloadCalls.length, 2, 'the next nonzero count retries the download');
});

test('a first screen with triggers holds the slot until a zero count or a failed download ends the hold', async () => {
  const rig = loadPage();
  rig.context.renderPendingTriggersTray('sess-1');
  assert.ok(rig.slot.classes.has('hidden') && !rig.slot.classes.has('tray-reserved'));
  rig.context.renderPendingTriggersTray('sess-1', [{id: 't1'}]);
  assert.ok(!rig.slot.classes.has('hidden') && rig.slot.classes.has('tray-reserved'));
  rig.context.setSessionPendingTriggerTrayStatus('sess-1', status(0));
  assert.ok(rig.slot.classes.has('hidden') && !rig.slot.classes.has('tray-reserved'));
  rig.context.renderPendingTriggersTray('sess-1', [{id: 't1'}]);
  rig.context.setSessionPendingTriggerTrayStatus('sess-1', status(1));
  await flush();
  rig.rejectLoad(new Error('network down'));
  await flush();
  assert.ok(rig.slot.classes.has('hidden') && !rig.slot.classes.has('tray-reserved'));
  assert.match(rig.errors[0], /did not load/);
  // Five reservation changes above (open without triggers, open with, zero count, open with, failed download);
  // each one holds the list's rows.
  assert.equal(rig.rowHolds.length, 5, 'every reservation change goes through the rows hold');
});

test('a switched-to session with triggers starts its download without a status handoff', async () => {
  const rig = loadPage();
  rig.context.renderPendingTriggersTray('sess-1', [{id: 't1'}]);
  await flush();
  assert.equal(rig.downloadCalls.length, 1, 'the reserved slot is filled without a status handoff');
  rig.land();
  rig.resolveLoad();
  await flush();
  assert.deepEqual(Array.from(rig.replayed), [{call: 'render', sessionId: 'sess-1'}]);
});

test('an offline first screen with triggers reserves no slot, since no status poll can end the hold', () => {
  const rig = loadPage({offline: true});
  rig.context.renderPendingTriggersTray('sess-1', [{id: 't1'}]);
  assert.ok(rig.slot.classes.has('hidden') && !rig.slot.classes.has('tray-reserved'));
  assert.equal(rig.downloadCalls.length, 0);
});
