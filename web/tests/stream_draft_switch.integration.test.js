// The running draft across a session change: the page's switch path, socket and draft accumulator run for real,
// and the streaming paint records what it was handed.
const assert = require('node:assert/strict');
const test = require('node:test');

const {createFakeWebSocketClass} = require('./lib/browser_apis');
const {loadScripts} = require('./lib/static_sources');
const {bootstrapPayload, buildSwitchFlowHarness, makeSidebarRow} = require('./session_context_stub');

const NO_STORED_COPY = {get: () => null};

function textOf(draft) {
  return {content: draft.content || '', thinking: draft.thinking || ''};
}

async function flush() {
  for (let i = 0; i < 20; i++) await new Promise(setImmediate);
}

// A page on session-a with a bound socket. `draftB` is session-b's pending draft in its first screen.
async function pageOnA({draftB, refuseB} = {}) {
  const painted = [];
  const h = buildSwitchFlowHarness({
    rows: [makeSidebarRow('session-a', 'Alpha'), makeSidebarRow('session-b', 'Beta')],
    scrollHeight: 1000,
    fields: {painted},
    contextTweaks: (context) => {
      context.showStreaming = (draft) => painted.push(draft);
      context.wsUrlWithToken = (path) => path;
    },
    fetch: (_, url) => {
      if (url.includes('/session-b/bootstrap')) {
        if (refuseB) return {ok: false, headers: NO_STORED_COPY, status: 404};
        const payload = {...bootstrapPayload('session-b', 0, false), pending_draft: draftB || null};
        return {ok: true, headers: NO_STORED_COPY, status: 200, json: async () => payload};
      }
      return {ok: true, headers: NO_STORED_COPY, status: 200, json: async () => ({})};
    },
  });
  const {context} = h;
  context.TextEncoder = TextEncoder;
  context.WebSocket = createFakeWebSocketClass();
  loadScripts(context, ['stream-draft.js', 'websocket.js', 'websocket-handlers.js']);
  // The harness document delivers no page events, so the open's frame hold would never release.
  context.beginFrameHold = () => {};
  context.connectWS();
  h.socket = () => context.WebSocket.instances.at(-1);
  h.socket().emitOpen();
  h.socket().emitMessage({type: 'stream', append: 'answer of A', length: 11});
  return h;
}

// Switches to session-b and binds its subscription, as the server's `subscribed` and `catchup_complete` do.
async function switchToB(h) {
  await h.context.switchSession('session-b');
  await flush();
  const {subscription} = JSON.parse(h.socket().sent.at(-1));
  h.socket().emitMessage({type: 'subscribed', session_id: 'session-b', subscription});
  h.socket().emitMessage({type: 'catchup_complete', session_id: 'session-b', subscription, event_total: 0,
    asset_version: h.context.STATIC_ASSET_VERSION});
}

test('a switch leaves the left session’s text out of the target’s stream paints', async () => {
  const h = await pageOnA();
  await switchToB(h);
  h.socket().emitMessage({type: 'stream', thinking_append: 'B thinks', thinking_length: 8});
  assert.deepEqual(textOf(h.painted.at(-1)), {content: '', thinking: 'B thinks'});

  h.socket().emitMessage({type: 'stream', append: 'answer of B', length: 11});
  assert.deepEqual(textOf(h.painted.at(-1)), {content: 'answer of B', thinking: 'B thinks'});
});

for (const draftB of [{thinking: 'B thinks'}, {thinking: 'B thinks', content: 'answer'}]) {
  test('a switch seeds the target’s pending draft alone: ' + Object.keys(draftB).join(' and '), async () => {
    const h = await pageOnA({draftB});
    await switchToB(h);
    const content = draftB.content || '';
    assert.deepEqual(textOf(h.painted.at(-1)), {content, thinking: 'B thinks'});

    h.socket().emitMessage({type: 'stream', thinking_append: ' more', thinking_length: 13});
    assert.deepEqual(textOf(h.painted.at(-1)), {content, thinking: 'B thinks more'});

    h.socket().emitMessage({type: 'stream', append: ' of B', length: content.length + 5});
    assert.deepEqual(textOf(h.painted.at(-1)), {content: content + ' of B', thinking: 'B thinks more'});
  });
}

test('a reconnect in the same session keeps the running text', async () => {
  const h = await pageOnA();
  h.socket().emitClose({code: 1006});
  h.context.connectWS();
  h.socket().emitOpen();
  h.socket().emitMessage({type: 'stream', append: ' goes on', length: 19});
  assert.deepEqual(textOf(h.painted.at(-1)), {content: 'answer of A goes on', thinking: ''});
});

test('a failed switch keeps the running text of the session the page stays on', async () => {
  const h = await pageOnA({refuseB: true});
  await h.context.switchSession('session-b');
  await flush();
  h.socket().emitMessage({type: 'stream', append: ' goes on', length: 19});
  assert.deepEqual(textOf(h.painted.at(-1)), {content: 'answer of A goes on', thinking: ''});
});

test('a committed answer after a switch carries none of the left session’s tool rows', async () => {
  const h = await pageOnA();
  const tools = [{name: 'Bash', input: {command: 'pwd'}}, {name: 'Read', input: {file_path: '/tmp/a'}}];
  h.socket().emitMessage({type: 'stream', tools, tools_from: 0});
  const committed = [];
  h.context.appendMessageObject = (msg) => committed.push(msg);
  await switchToB(h);
  h.socket().emitMessage({type: 'stream', append: 'answer of B', length: 11});
  assert.equal(h.painted.at(-1).tools, null);

  h.socket().emitMessage({type: 'message', message: {id: 'b-1', role: 'assistant', content_streamed: true}});
  assert.equal(committed.at(-1).content, 'answer of B');
  assert.equal(committed.at(-1).tools, undefined);
});
