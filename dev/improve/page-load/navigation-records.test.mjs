// Tests of the navigation records (navigation-records.mjs): each navigation's attempt record and its outcome, the kind
// and path of each pending entry, and the pending record a settle timeout leaves. A timeout runs on mocked timers.
//   node --test dev/improve/page-load/navigation-records.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { NavigationWatch, openTab } from './browser-load.mjs';
import { STATUS_PATH } from './devtools-netlog-correlation.mjs';
import {
  ATTEMPTS_FILE, MODE, PENDING_FILE, appendRecord, applyCheckOutcomes, attemptRecordOf, kindOfEntry, outcomeOfError,
  pathOf, pendingRecordOf,
} from './navigation-records.mjs';

const ORIGIN = 'http://serve.test:8080';
// The settle timeout of browser-load.mjs (NAVIGATION_TIMEOUT_MS).
const SETTLE_TIMEOUT_MS = 120000;

function tempDir(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'navigation-records-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
}

const NETLOG = 'netlog-chat-warm-chat-warm-0.json';

const attemptOf = (navigation, outcome = 'ok') => attemptRecordOf({
  run: 0, netlog: NETLOG, navigation, mode: MODE.warm, startedAt: '2026-12-18T00:00:00.000Z', outcome, loadFired: true,
});

test('an attempt record holds its identity, mode, start and outcome, and each outcome label', () => {
  assert.deepEqual(attemptRecordOf({
    run: 2, netlog: 'netlog-chat-warm-chat-repeat-2.json', navigation: 1,
    mode: MODE.repeat, startedAt: '2026-12-18T00:00:00.000Z', outcome: 'ok', loadFired: true,
  }), {
    run: 2, netlog: 'netlog-chat-warm-chat-repeat-2.json', navigation: 1,
    mode: 'repeat', started_at: '2026-12-18T00:00:00.000Z', outcome: 'ok', load_fired: true,
  });
  assert.equal(outcomeOfError(Object.assign(new Error('timed out'), { settleTimeout: true })), 'settle-timeout');
  assert.equal(outcomeOfError(new Error('the navigation failed')), 'other-error');
});

test('a clock refusal marks the navigations it names, a count refusal marks each navigation that had succeeded', () => {
  const clock = [0, 1, 2].map((navigation) => attemptOf(navigation));
  applyCheckOutcomes(clock, Object.assign(new Error('clock'), {
    gate: { kind: 'clock', refusals: [{ navigation: 1, offset_ms: 9.5 }] },
  }));
  assert.deepEqual(clock.map((attempt) => attempt.outcome), ['ok', 'clock-gate-failure', 'ok']);

  const count = [0, 1].map((navigation) => attemptOf(navigation));
  applyCheckOutcomes(count, Object.assign(new Error('count'), { gate: { kind: 'count' } }));
  assert.deepEqual(count.map((attempt) => attempt.outcome), ['other-error', 'other-error']);

  const passed = [0, 1].map((navigation) => attemptOf(navigation));
  applyCheckOutcomes(passed, null);
  assert.deepEqual(passed.map((attempt) => attempt.outcome), ['ok', 'ok']);
});

test('an expected entry is classified by its URL path: static module, status poll, voice module or other', () => {
  assert.equal(kindOfEntry(`${ORIGIN}/static/js/app.js`), 'static-module');
  assert.equal(kindOfEntry(`${ORIGIN}/static/font.woff2`), 'static-module');
  assert.equal(kindOfEntry(STATUS_PATH), 'status');
  assert.equal(kindOfEntry(`${ORIGIN}${STATUS_PATH}?session=abc`), 'status');
  assert.equal(kindOfEntry(`${ORIGIN}/static/features/voice/voice-input.js`), 'voice');
  assert.equal(kindOfEntry(`${ORIGIN}/static/features/voice/voice-transport.js`), 'voice');
  assert.equal(kindOfEntry(`${ORIGIN}/static/features/voice/voice-overlay.js`), 'voice');
  assert.equal(kindOfEntry(`${ORIGIN}/api/sessions`), 'other');
  assert.equal(kindOfEntry(`${ORIGIN}/api/sessions/statusx`), 'other');
  assert.equal(kindOfEntry(`${ORIGIN}/`), 'other');
});

test('a pending record keeps each path and drops its query: no query value reaches the file', (t) => {
  assert.equal(pathOf(`${ORIGIN}/api/sessions/status?session=secret-abc`), '/api/sessions/status');
  const dir = tempDir(t);
  appendRecord(dir, PENDING_FILE, pendingRecordOf({
    run: 0, netlog: 'netlog-chat-warm-chat-repeat-0.json', navigation: 1,
    entries: [{ href: `${ORIGIN}/static/app.js?v=secret-token`, state: 'not-requested' }],
  }));
  const text = fs.readFileSync(path.join(dir, PENDING_FILE), 'utf8');
  assert.equal(text.includes('secret-token'), false);
  assert.equal(text.includes('?'), false);
  assert.deepEqual(JSON.parse(text).pending, [
    { kind: 'static-module', path: '/static/app.js', state: 'not-requested' },
  ]);
});

test('a settle timeout writes a pending record of the entries still held, with kind and state', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const dir = tempDir(t);
  const documentHref = `${ORIGIN}/chat`;
  const watch = new NavigationWatch('tab');
  watch.begin(documentHref, [
    `${ORIGIN}/static/app.js`,
    `${ORIGIN}${STATUS_PATH}?session=abc`,
    `${ORIGIN}/static/features/voice/voice-input.js`,
    `${ORIGIN}/static/features/voice/voice-overlay.js`,
  ]);
  const settled = watch.settled();
  const send = (method, params) => watch.onMessage({ sessionId: 'tab', method, params });
  send('Network.requestWillBeSent', {
    requestId: 'doc', loaderId: 'L1', type: 'Document', timestamp: 1, request: { url: documentHref },
  });
  send('Network.requestWillBeSent', {
    requestId: 'app', loaderId: 'L1', type: 'Script', timestamp: 1.1, request: { url: `${ORIGIN}/static/app.js` },
  });
  // The status poll of another loader finishes without answering the navigation's status entry.
  send('Network.requestWillBeSent', {
    requestId: 'statusOld', loaderId: 'L0', type: 'XHR', timestamp: 1.2,
    request: { url: `${ORIGIN}/api/sessions/status?session=abc` },
  });
  send('Network.loadingFinished', { requestId: 'statusOld', timestamp: 1.3 });
  send('Network.requestWillBeSent', {
    requestId: 'overlay', loaderId: 'L1', type: 'Script', timestamp: 1.4,
    request: { url: `${ORIGIN}/static/features/voice/voice-overlay.js` },
  });
  send('Page.loadEventFired', {});
  t.mock.timers.tick(SETTLE_TIMEOUT_MS);
  const error = await settled.then(() => null, (caught) => caught);
  assert.equal(error.settleTimeout, true);
  assert.match(error.message, new RegExp(`did not settle within ${SETTLE_TIMEOUT_MS} ms`));
  appendRecord(dir, PENDING_FILE, pendingRecordOf({
    run: 0, netlog: 'netlog-chat-warm-chat-repeat-0.json', navigation: 1, entries: watch.endState().entries,
  }));
  const [line] = fs.readFileSync(path.join(dir, PENDING_FILE), 'utf8').trim().split('\n');
  assert.deepEqual(JSON.parse(line).pending, [
    { kind: 'status', path: STATUS_PATH, state: 'finished-not-matched' },
    { kind: 'voice', path: '/static/features/voice/voice-input.js', state: 'not-requested' },
    { kind: 'static-module', path: '/static/app.js', state: 'requested-not-finished' },
    { kind: 'voice', path: '/static/features/voice/voice-overlay.js', state: 'requested-not-finished' },
  ]);
});

test('a navigation that times out leaves its end state on the error for the driver', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  let deliver = null;
  const tab = { sessionId: 'tab' };
  tab.send = async (method, params) => {
    if (method === 'Page.navigate') {
      setImmediate(() => {
        deliver({
          sessionId: 'tab', method: 'Network.requestWillBeSent',
          params: { requestId: 'doc', loaderId: 'doc', type: 'Document', timestamp: 1, request: { url: params.url } },
        });
        deliver({ sessionId: 'tab', method: 'Page.loadEventFired', params: {} });
      });
    }
    return {};
  };
  const browser = { newPage: async () => tab, onMessage: (handler) => { deliver = handler; } };
  const { navigate } = await openTab(browser, { accessKey: 'key', origin: ORIGIN, enableCodeBlockTransient: false });
  const voiceHref = `${ORIGIN}/static/features/voice/voice-input.js`;
  const navigation = navigate(`${ORIGIN}/chat`, [voiceHref]);
  // The fake's events arrive after this turn, when the settle wait is already set.
  await new Promise((resolve) => setImmediate(resolve));
  t.mock.timers.tick(SETTLE_TIMEOUT_MS);
  const error = await navigation.then(() => null, (caught) => caught);
  assert.equal(error.settleTimeout, true);
  assert.deepEqual(error.navigationEnd, { loadFired: true, entries: [{ href: voiceHref, state: 'not-requested' }] });
});

test('a record that cannot be written is logged and does not throw', (t) => {
  const logged = t.mock.method(console, 'error', () => {});
  const missingDir = path.join(tempDir(t), 'missing');
  assert.doesNotThrow(() => appendRecord(missingDir, ATTEMPTS_FILE, attemptOf(0)));
  assert.equal(logged.mock.callCount(), 1);
  assert.match(logged.mock.calls[0].arguments[0], /navigation-attempts\.jsonl/);
});
