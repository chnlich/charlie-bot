const assert = require('node:assert/strict');
const test = require('node:test');

const {loadWebsocketContext} = require('./websocket_context_stub');

// One websocket harness for the release decisions. The sessionStorage stub behaves like the tab store, the document
// records dispatched page events, and the release notice and reload are the page functions websocket.js calls; the
// reported asset version is websocket.js's own state, read back through lastServerAssetVersion.
function buildHarness({version = 'v1', initialStorage = [], opener = null} = {}) {
  const events = [];
  const notices = [];
  const reloaded = [];
  const store = new Map(initialStorage);
  const listeners = new Map();
  const document = {
    hidden: false,
    getElementById: () => null,
    addEventListener: (type, listener) => listeners.set(type, [...(listeners.get(type) || []), listener]),
    dispatchEvent: (event) => {
      events.push(event);
      for (const listener of listeners.get(event.type) || []) listener(event);
      return true;
    },
  };
  const {context, FakeWebSocket} = loadWebsocketContext({
    SESSION_ID: 'session-a',
    STATIC_ASSET_VERSION: version,
    WEB_PROTOCOL: 2,
    document,
    sessionStorage: {
      getItem: (key) => store.get(key) ?? null,
      setItem: (key, value) => store.set(key, String(value)),
      removeItem: (key) => store.delete(key),
    },
    opener,
    showReleaseNotice: (kind, detail) => notices.push({kind, detail}),
    reloadPastStoredShell: () => reloaded.push('reload'),
  });
  return {context, FakeWebSocket, events, notices, reloaded, store};
}

function catchupComplete(socket, assetVersion = 'v1') {
  socket.emitMessage({
    type: 'catchup_complete',
    session_id: 'session-a',
    subscription: 0,
    event_total: 0,
    asset_version: assetVersion,
    uptime_ms: 5000,
  });
}

function pageLoadCause(store) {
  const raw = store.get('charliebot-page-load-cause');
  return raw === undefined ? null : JSON.parse(raw);
}

function mismatches(events) {
  return events.filter((event) => event.type === 'charliebot:version-mismatch').map((event) => event.detail);
}

test('the handshake URL carries the web protocol, not the asset version', () => {
  const {context, FakeWebSocket} = buildHarness();

  context.connectWS();

  assert.match(FakeWebSocket.instances[0].url, /protocol=2$/);
  assert.doesNotMatch(FakeWebSocket.instances[0].url, /asset_version/);
});

test('the first 4409 reloads once with the protocol cause and marks the recovery', () => {
  const {context, FakeWebSocket, events, reloaded, store} = buildHarness();

  context.connectWS();
  FakeWebSocket.instances[0].emitClose({code: 4409});

  assert.deepEqual(reloaded, ['reload']);
  const cause = pageLoadCause(store);
  assert.equal(cause.cause, 'protocol_reload');
  assert.equal(cause.page_version, 'v1');
  assert.equal(cause.peer_version, null);
  assert.equal(cause.script_path, null);
  assert.equal(store.get('charliebot-protocol-recovery'), 'v1');
});

test('a second 4409 with the recovery mark stays in place and shows the protocol notice', () => {
  const {context, FakeWebSocket, notices, reloaded, store} = buildHarness();
  store.set('charliebot-protocol-recovery', 'v1');

  context.connectWS();
  FakeWebSocket.instances[0].emitClose({code: 4409});

  assert.deepEqual(reloaded, []);
  assert.deepEqual(notices.map((notice) => notice.kind), ['protocol']);
  assert.equal(FakeWebSocket.instances.length, 1, 'the refused protocol opens no reconnect loop');
});

test('another tab gets its own first protocol recovery', () => {
  const firstTab = buildHarness();
  firstTab.context.connectWS();
  firstTab.FakeWebSocket.instances[0].emitClose({code: 4409});

  const secondTab = buildHarness();
  secondTab.context.connectWS();
  secondTab.FakeWebSocket.instances[0].emitClose({code: 4409});

  assert.deepEqual(firstTab.reloaded, ['reload']);
  assert.deepEqual(secondTab.reloaded, ['reload']);
  assert.deepEqual(secondTab.notices, []);
  assert.equal(firstTab.store.get('charliebot-protocol-recovery'), 'v1');
  assert.equal(secondTab.store.get('charliebot-protocol-recovery'), 'v1');
});

test('a window opened by another tab clears the copied tab-local marks', () => {
  const opener = {};
  const page = buildHarness({
    initialStorage: [
      ['charliebot-tab-id', 'tab-opener'],
      ['charliebot-protocol-recovery', 'v1'],
      ['charliebot-page-load-cause', '{"cause":"protocol_reload"}'],
    ],
    opener,
  });

  assert.equal(page.context.opener, null);
  assert.equal(page.store.has('charliebot-tab-id'), false);
  assert.equal(page.store.has('charliebot-protocol-recovery'), false);
  assert.equal(page.store.has('charliebot-page-load-cause'), false);
  page.context.connectWS();
  page.FakeWebSocket.instances[0].emitClose({code: 4409});
  assert.deepEqual(page.reloaded, ['reload']);
});

test('a catch-up clears the protocol recovery mark', () => {
  const {context, FakeWebSocket, store} = buildHarness();
  store.set('charliebot-protocol-recovery', 'v1');

  context.connectWS();
  catchupComplete(FakeWebSocket.instances[0]);

  assert.equal(store.has('charliebot-protocol-recovery'), false);
});

test('a compatible release mismatch shows the update notice, reports the mismatch and notes the server version', () => {
  const {context, FakeWebSocket, events, notices, reloaded} = buildHarness();

  context.connectWS();
  const socket = FakeWebSocket.instances[0];
  catchupComplete(socket, 'v2');
  catchupComplete(socket, 'v2');

  assert.deepEqual(reloaded, []);
  assert.deepEqual(notices.map((notice) => notice.kind), ['update']);
  assert.equal(context.lastServerAssetVersion(), 'v2', 'the catch-up reports the server version once');
  const reports = mismatches(events);
  assert.equal(reports.length, 1);
  assert.equal(reports[0].cause, 'stale_asset');
  assert.equal(reports[0].page_version, 'v1');
  assert.equal(reports[0].peer_version, 'v2');
  assert.equal(reports[0].script_path, null);
});

test('a catch-up naming the page own release reloads nothing, shows no notice and still notes the version', () => {
  const {context, FakeWebSocket, events, notices, reloaded} = buildHarness();

  context.connectWS();
  catchupComplete(FakeWebSocket.instances[0], 'v1');

  assert.deepEqual(reloaded, []);
  assert.deepEqual(notices, []);
  assert.equal(context.lastServerAssetVersion(), 'v1');
  assert.deepEqual(mismatches(events), []);
});
