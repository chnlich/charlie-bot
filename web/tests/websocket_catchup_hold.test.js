// A reconnect's compressed catch-up batch: what waits for it, what a batch that outlives its view may dispatch, and
// the recovery from a batch that does not inflate.
const assert = require('node:assert/strict');
const test = require('node:test');
const zlib = require('node:zlib');

const {loadWebsocketContext, CONNECT_DEADLINE_MS} = require('./websocket_context_stub');

function buildHarness() {
  const timers = [];
  const fetched = [];
  const messages = [];
  const {context, FakeWebSocket} = loadWebsocketContext({
    SESSION_ID: 'session-a',
    setTimeout: (fn, ms) => {
      if (ms === CONNECT_DEADLINE_MS) return 0;
      timers.push({fn, ms, live: true});
      return timers.length;
    },
    clearTimeout: (id) => { if (timers[id - 1]) timers[id - 1].live = false; },
    fetch: async (url, init) => {
      fetched.push(`${(init && init.method) || 'GET'} ${url}`);
      return {ok: true};
    },
    appendMessageObject: (msg) => messages.push(msg.content),
  });
  const inflations = [];
  const inflate = context.inflateCatchupBatch;
  context.inflateCatchupBatch = (buffer) => {
    const inflation = inflate(buffer);
    inflations.push(inflation);
    return inflation;
  };
  const socket = () => FakeWebSocket.instances[FakeWebSocket.instances.length - 1];
  const polls = [];
  const poll = () => context.deferDuringCatchup('poll', () => polls.push('poll'));
  // The page's first socket opens, a server restart closes it, and the next one opens.
  const reconnect = () => {
    context.connectWS();
    socket().emitOpen();
    socket().emitClose({code: 1000});
    context.connectWS();
    socket().emitOpen();
  };
  const fire = (ms) => timers.filter((timer) => timer.live && timer.ms === ms).forEach((timer) => {
    timer.live = false;
    timer.fn();
  });
  return {context, FakeWebSocket, socket, polls, poll, reconnect, fire, fetched, messages, inflations};
}

function batch(subscription, contents) {
  const frames = contents.map((content, index) => (
    {type: 'message', message: {role: 'user', content, event_index: index}}));
  frames.push({type: 'catchup_complete', session_id: 'session-a', subscription, event_total: contents.length,
    asset_version: 'stub-asset-version'});
  return new Uint8Array(zlib.gzipSync(JSON.stringify(frames))).buffer;
}

// Inflation runs on the platform's streams, so a delivery ends after its frame arrives. This waits for every inflation
// the page has started and for the dispatch that follows it.
async function settle({inflations}) {
  await Promise.all(inflations);
  await new Promise((resolve) => setImmediate(resolve));
}

test('a reconnect defers the polls, never a fetch, until the batch arrives', async () => {
  const h = buildHarness();
  h.reconnect();

  h.poll();
  h.context.fetch('/api/chat/session-a/message', {method: 'POST'});
  h.context.fetch('/api/sessions/session-a/bootstrap');

  assert.deepEqual(h.polls, []);
  assert.deepEqual(h.fetched, ['POST /api/chat/session-a/message', 'GET /api/sessions/session-a/bootstrap']);
  h.socket().emitBinary(batch(0, ['one']));
  assert.deepEqual(h.polls, ['poll']);
});

test('the limit ends the hold with no further request', () => {
  const h = buildHarness();
  h.reconnect();
  h.poll();

  h.fire(3000);

  assert.deepEqual(h.polls, ['poll']);
});

test('a first open and a session switch hold nothing', () => {
  const h = buildHarness();
  h.context.connectWS();
  h.socket().emitOpen();
  h.poll();
  assert.deepEqual(h.polls, ['poll'], 'first open');

  h.context.holdSessionFrames('session-b');
  h.context.SESSION_ID = 'session-b';
  h.context.requestSessionSubscription('session-b', 0, {from_session: 'session-a', generation: 1});
  h.socket().emitMessage({type: 'subscribed', session_id: 'session-b', subscription: 1});
  h.poll();
  assert.deepEqual(h.polls, ['poll', 'poll'], 'switch on the open socket');

  h.context.closeSessionSocket();
  h.context.connectWS();
  h.socket().emitOpen();
  h.poll();
  assert.deepEqual(h.polls, ['poll', 'poll', 'poll'], 'an open after the page closed its own socket');
});

for (const [change, apply] of [
  ['the socket is replaced', (h) => h.context.connectWS()],
  ['the page switches session', (h) => {
    h.context.holdSessionFrames('session-b');
    h.context.SESSION_ID = 'session-b';
  }],
  ['the page leaves and re-requests the session', (h) => {
    h.context.requestSessionSubscription('session-a', 0, null);
  }],
]) {
  test(`a batch dispatches nothing when ${change} while it inflates`, async () => {
    const h = buildHarness();
    h.context.connectWS();
    h.socket().emitOpen();

    h.socket().emitBinary(batch(0, ['stale']));
    apply(h);
    await settle(h);

    assert.deepEqual(h.messages, []);
  });
}

test('a batch stops at the member whose handler leaves the session', async () => {
  const h = buildHarness();
  h.context.appendMessageObject = (msg) => {
    h.messages.push(msg.content);
    h.context.SESSION_ID = 'session-b';
  };
  h.context.connectWS();
  h.socket().emitOpen();

  h.socket().emitBinary(batch(0, ['one', 'two']));
  await settle(h);

  assert.deepEqual(h.messages, ['one']);
});

test('a batch that does not inflate replaces the socket, which replays from the unmoved cursor', async () => {
  const h = buildHarness();
  h.context.connectWS();
  const first = h.socket();
  first.emitOpen();

  first.emitBinary(new Uint8Array([1, 2, 3]).buffer);
  // A live frame queued behind the lost batch must not move the cursor past the gap.
  first.emitMessage({type: 'message', message: {role: 'user', content: 'later', event_index: 9}});
  await settle(h);
  h.fire(1000);

  assert.equal(first.closed, true);
  assert.deepEqual(h.messages, []);
  assert.equal(h.FakeWebSocket.instances.length, 2);
  assert.match(h.socket().url, /cursor=0&/);
  h.socket().emitOpen();
  h.socket().emitBinary(batch(0, ['one']));
  await settle(h);
  assert.deepEqual(h.messages, ['one']);
});
