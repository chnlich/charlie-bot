// Tests of the improve-ux request guard, both layers. The WebSocket layer's source runs in a fresh VM context whose
// WebSocket is a subclass of a fake socket, so each case patches its own prototype and sees only its own frames. The
// HTTP layer runs against a recording CDP session: each case feeds the params of Fetch.requestPaused events to the
// guard and checks the Fetch calls it makes. The document script runs in a VM context with a fake Navigator. A test
// file's name ends in .test.mjs, so the bench-lock naming check in dev/poor-network/lock.integration.test.mjs reads it
// as a test.

import assert from 'node:assert/strict';
import vm from 'node:vm';
import { test } from 'node:test';

import {
  installAccessKey,
  installCaptureGuard,
  installLiveReadGuard,
  installWriteGuard,
  writeGuard,
} from './live-read-guard.mjs';

const ORIGIN = 'http://127.0.0.1:18650';
const KEY = 'test-access-key';
const SESSION = '2a49cdcf';

// A socket that records each frame the page sends to the server, and runs the page's handlers for the server's frames.
class FakeSocket {
  constructor(url) {
    this.url = url;
    this.wire = [];
    this.onmessage = null;
  }

  send(data) {
    this.wire.push(data);
  }

  // The server's frame, delivered as the browser delivers it: to onmessage.
  deliver(data) {
    this.onmessage?.({ data });
  }
}

// The guard's records are arrays and objects of the page's realm, so a case compares their plain copies.
function plain(value) {
  return JSON.parse(JSON.stringify(value));
}

// A page with the guard installed, as the driver installs it before the first navigation. The page's WebSocket is a
// subclass, so the guard's send replaces the subclass's method and no other case's.
function openPage() {
  const WebSocket = class extends FakeSocket {};
  const context = vm.createContext({ WebSocket });
  vm.runInContext(`(${writeGuard})();`, context);
  return { context, WebSocket };
}

test('the guard drops terminal input and resize frames and records them', () => {
  const { context, WebSocket } = openPage();
  const socket = new WebSocket('ws://127.0.0.1:18650/ws/terminal?cols=120&rows=40');
  socket.send(JSON.stringify({ type: 'pty_input', data: 'bHMK' }));
  socket.send(JSON.stringify({ type: 'pty_resize', cols: 100, rows: 30 }));
  assert.deepEqual(socket.wire, [], 'no terminal frame reaches the server');
  assert.deepEqual(plain(context.__uxWriteGuard.dropped), [
    { path: '/ws/terminal', type: 'pty_input' },
    { path: '/ws/terminal', type: 'pty_resize' },
  ]);
});

test('the guard drops chat input on a session socket and passes the subscribe frame', () => {
  const { context, WebSocket } = openPage();
  const socket = new WebSocket('wss://host.example/ws/sessions/2a49cdcf?cursor=0&asset_version=1');
  socket.send('{"type":"subscribe","session_id":"2a49cdcf","cursor":0,"subscription":"chat"}');
  socket.send('{"type":"message","content":"a chat line"}');
  assert.deepEqual(socket.wire, ['{"type":"subscribe","session_id":"2a49cdcf","cursor":0,"subscription":"chat"}']);
  assert.deepEqual(plain(context.__uxWriteGuard.dropped), [{ path: '/ws/sessions/2a49cdcf', type: 'message' }]);
});

test('the guard counts each frame it lets through by path and type, and a dropped frame counts nowhere', () => {
  const { context, WebSocket } = openPage();
  const session = new WebSocket('wss://host.example/ws/sessions/2a49cdcf?cursor=0');
  const terminal = new WebSocket('ws://127.0.0.1:18650/ws/terminal');
  session.send('{"type":"subscribe","session_id":"2a49cdcf","cursor":0,"subscription":"chat"}');
  session.send('{"type":"subscribe","session_id":"2a49cdcf","cursor":40,"subscription":"chat"}');
  assert.deepEqual(plain(context.__uxWriteGuard.passed), { '/ws/sessions/2a49cdcf': { subscribe: 2 } });
  session.send('{"type":"message","content":"a chat line"}');
  terminal.send(JSON.stringify({ type: 'pty_input', data: 'bHMK' }));
  assert.deepEqual(
    plain(context.__uxWriteGuard.passed),
    { '/ws/sessions/2a49cdcf': { subscribe: 2 } },
    'a dropped frame leaves the passed counts unchanged',
  );
  assert.deepEqual(plain(context.__uxWriteGuard.dropped), [
    { path: '/ws/sessions/2a49cdcf', type: 'message' },
    { path: '/ws/terminal', type: 'pty_input' },
  ]);
});

test('the guard drops voice frames, text and binary alike', () => {
  const { context, WebSocket } = openPage();
  const socket = new WebSocket('ws://127.0.0.1:18650/ws/voice/transcribe');
  socket.send(new Uint8Array([1, 2, 3]));
  socket.send(JSON.stringify({ type: 'end', devices: [] }));
  assert.deepEqual(socket.wire, []);
  assert.deepEqual(plain(context.__uxWriteGuard.dropped), [
    { path: '/ws/voice/transcribe', type: 'binary' },
    { path: '/ws/voice/transcribe', type: 'end' },
  ]);
});

test('the guard drops a frame on a socket it does not name, a subscribe-looking frame included', () => {
  const { context, WebSocket } = openPage();
  const socket = new WebSocket('ws://127.0.0.1:18650/ws/other');
  socket.send('{"type":"subscribe"}');
  assert.deepEqual(socket.wire, []);
  assert.equal(context.__uxWriteGuard.dropped.length, 1);
});

test('reads keep flowing on a socket whose writes are dropped', () => {
  const { WebSocket } = openPage();
  const terminal = new WebSocket('ws://127.0.0.1:18650/ws/terminal');
  const received = [];
  terminal.onmessage = (event) => received.push(event.data);
  terminal.send(JSON.stringify({ type: 'pty_input', data: 'bHMK' }));
  terminal.deliver('{"type":"pty_output","data":"b3V0cHV0"}');
  terminal.deliver('{"type":"pty_exit"}');
  assert.deepEqual(received, ['{"type":"pty_output","data":"b3V0cHV0"}', '{"type":"pty_exit"}']);
});

test('the guard keeps the socket class and its read handler, and only replaces send', () => {
  const { WebSocket } = openPage();
  const session = new WebSocket('ws://127.0.0.1:18650/ws/sessions/s1');
  assert.ok(session instanceof WebSocket, 'the socket keeps its class');
  assert.equal(session.onmessage, null, 'the guard installs no read handler');
  assert.equal(Object.keys(WebSocket.prototype).join(), 'send', 'the guard defines one method on the class');
});

test('the driver installs the guard as a page script before the first navigation', async () => {
  const calls = [];
  await installWriteGuard(async (method, params) => {
    calls.push({ method, params });
  });
  assert.equal(calls.length, 1);
  assert.equal(calls[0].method, 'Page.addScriptToEvaluateOnNewDocument');
  assert.match(calls[0].params.source, /WebSocket\.prototype\.send/);
});

// A CDP session that records each method call and answers each call with an empty result.
function recordingSend() {
  const calls = [];
  const send = async (method, params) => {
    calls.push({ method, params });
    return {};
  };
  return { calls, send };
}

// The params of one Fetch.requestPaused event: a request of METHOD to URL that carries the page's HEADERS.
function paused(method, url, headers = {}) {
  return { requestId: `${method} ${url}`, request: { method, url, headers } };
}

// Installs the guard on a recording session, answers each request in turn, and returns the Fetch calls it made.
async function answerAll(requests, install = installLiveReadGuard) {
  const { calls, send } = recordingSend();
  const guard = await install(send, ORIGIN, KEY);
  const installed = calls.length;
  for (const request of requests) await guard.answer(request);
  return { guard, answered: calls.slice(installed) };
}

test('installLiveReadGuard installs the write guard, the document script and interception in order', async () => {
  const { calls, send } = recordingSend();
  await installLiveReadGuard(send, ORIGIN, KEY);
  assert.deepEqual(calls.map((call) => call.method), [
    'Page.addScriptToEvaluateOnNewDocument',
    'Page.addScriptToEvaluateOnNewDocument',
    'Fetch.enable',
  ]);
  assert.match(calls[0].params.source, /WebSocket\.prototype\.send/);
  assert.deepEqual(calls[2].params, { patterns: [{ urlPattern: '*' }] });
});

test('the document script sets the key on the base origin only and drops the Service Worker', async () => {
  const { calls, send } = recordingSend();
  await installLiveReadGuard(send, ORIGIN, KEY);
  const source = calls[1].params.source;
  const runOn = (origin, urlOrigin) => {
    const stored = new Map();
    class Navigator {}
    Object.defineProperty(Navigator.prototype, 'serviceWorker', { configurable: true, get: () => ({}) });
    const sandbox = {
      origin,
      location: { origin: urlOrigin },
      localStorage: { setItem: (name, value) => stored.set(name, value) },
      Navigator,
    };
    vm.runInContext(source, vm.createContext(sandbox));
    return { stored, hasWorker: 'serviceWorker' in Navigator.prototype };
  };
  const base = runOn(ORIGIN, ORIGIN);
  assert.equal(base.stored.get('charliebot_access_key'), KEY);
  assert.equal(base.hasWorker, false);
  const file = runOn('null', ORIGIN);
  assert.equal(file.stored.size, 0);
  const other = runOn('http://other.example:9', 'http://other.example:9');
  assert.equal(other.stored.has('charliebot_access_key'), false, 'no other origin gets the key');
  assert.equal(other.hasWorker, false);
});

test('a GET on the read allow table continues with the base origin key and no page Authorization', async () => {
  const { guard, answered } = await answerAll([
    paused('GET', `${ORIGIN}/api/sessions/${SESSION}/bootstrap`, {
      Authorization: 'Bearer page',
      Accept: 'application/json',
    }),
  ]);
  assert.deepEqual(answered, [{
    method: 'Fetch.continueRequest',
    params: {
      requestId: `GET ${ORIGIN}/api/sessions/${SESSION}/bootstrap`,
      headers: [{ name: 'Accept', value: 'application/json' }, { name: 'Authorization', value: `Bearer ${KEY}` }],
    },
  }]);
  assert.equal(guard.refused, 0);
});

test('a HEAD on the absolute-file mount continues with the key', async () => {
  const { guard, answered } = await answerAll([paused('HEAD', `${ORIGIN}/absolute_filepath/srv/captures/shot.png`)]);
  assert.equal(answered[0].method, 'Fetch.continueRequest');
  assert.deepEqual(answered[0].params.headers, [{ name: 'Authorization', value: `Bearer ${KEY}` }]);
  assert.equal(guard.refused, 0);
});

test('the events page document, its event feed and the badge poll continue', async () => {
  const { guard, answered } = await answerAll([
    paused('GET', `${ORIGIN}/sessions/${SESSION}/events`),
    paused('GET', `${ORIGIN}/api/sessions/${SESSION}/events.jsonl?tail=200`),
    paused('GET', `${ORIGIN}/api/concurrency/now`),
  ]);
  assert.deepEqual(answered.map((call) => call.method), Array(3).fill('Fetch.continueRequest'));
  assert.deepEqual(answered[0].params.headers, [{ name: 'Authorization', value: `Bearer ${KEY}` }]);
  assert.equal(guard.refused, 0);
});

test('a GET of another origin on the table continues with no key, and its page Authorization is dropped', async () => {
  const { answered } = await answerAll([
    paused('GET', 'http://other.example:9/static/app.js', { Authorization: 'Bearer page' }),
  ]);
  assert.deepEqual(answered[0].params.headers, []);
});

test('a KaTeX stylesheet, script and font on cdn.jsdelivr.net continue without the key', async () => {
  const dist = 'https://cdn.jsdelivr.net/npm/katex@0.16.21/dist';
  const { guard, answered } = await answerAll(
    [`${dist}/katex.min.css`, `${dist}/contrib/auto-render.min.js`, `${dist}/fonts/KaTeX_Main-Regular.woff2`]
      .map((url) => paused('GET', url, { Authorization: 'Bearer page' })),
  );
  assert.deepEqual(answered.map((call) => [call.method, call.params.headers]),
    Array(3).fill(['Fetch.continueRequest', []]));
  assert.equal(guard.refused, 0);
});

test('a request next to the KaTeX rule is refused', async () => {
  const file = '/npm/katex@0.16.21/dist/katex.min.js';
  const requests = [
    paused('GET', 'https://cdn.jsdelivr.net/npm/marked@15.0.0/dist/marked.min.js'),
    paused('GET', 'https://cdn.jsdelivr.net/npm/katex@0.16.21/src/katex.js'),
    paused('GET', `https://cdn.jsdelivr.net.example.com${file}`),
    paused('GET', `http://cdn.jsdelivr.net${file}`),
    paused('GET', `https://cdn.jsdelivr.net${file}?v=1`),
    paused('GET', `https://cdn.jsdelivr.net${file}?`),
    paused('POST', `https://cdn.jsdelivr.net${file}`),
  ];
  const { guard, answered } = await answerAll(requests);
  assert.deepEqual(answered.map((call) => call.method), Array(requests.length).fill('Fetch.failRequest'));
  assert.equal(guard.refused, requests.length);
});

test('a WebSocket upgrade on a session socket of the base server continues with the key', async () => {
  const { answered } = await answerAll([paused('GET', `ws://127.0.0.1:18650/ws/sessions/${SESSION}?cursor=0`)]);
  assert.equal(answered[0].method, 'Fetch.continueRequest');
  assert.deepEqual(answered[0].params.headers, [{ name: 'Authorization', value: `Bearer ${KEY}` }]);
});

test('a GET off the read allow table fails with BlockedByClient and is counted', async () => {
  const paths = [
    '/api/sessions/',
    '/api/sessions/status',
    '/api/sessions/tree',
    '/perfetto/merged',
    `/api/sessions/${SESSION}/task-inputs/pending`,
    `/sessions/${SESSION}/events/extra`,
    '/sessions/status/events',
    '/api/concurrency/history',
  ];
  const { guard, answered } = await answerAll(paths.map((path) => paused('GET', `${ORIGIN}${path}`)));
  assert.deepEqual(answered.map((call) => call.method), paths.map(() => 'Fetch.failRequest'));
  assert.ok(answered.every((call) => call.params.errorReason === 'BlockedByClient'));
  assert.equal(guard.refused, paths.length);
});

test('a write method is refused even on a path the table names', async () => {
  const url = `${ORIGIN}/api/sessions/${SESSION}/events`;
  const { guard, answered } = await answerAll(['POST', 'PUT', 'DELETE', 'PATCH'].map((method) => paused(method, url)));
  assert.deepEqual(answered.map((call) => call.method), Array(4).fill('Fetch.failRequest'));
  assert.equal(guard.refused, 4);
});

test('a write to the events page document is refused', async () => {
  const url = `${ORIGIN}/sessions/${SESSION}/events`;
  const { guard, answered } = await answerAll(['POST', 'PUT', 'DELETE', 'PATCH'].map((method) => paused(method, url)));
  assert.deepEqual(answered.map((call) => call.method), Array(4).fill('Fetch.failRequest'));
  assert.equal(guard.refused, 4);
});

test('the home page document is read with GET and HEAD, and each write method is refused', async () => {
  const url = `${ORIGIN}/home`;
  const methods = ['GET', 'HEAD', 'POST', 'PUT', 'DELETE', 'PATCH'];
  const { guard, answered } = await answerAll(methods.map((m) => paused(m, url)));
  assert.deepEqual(answered.map((call) => call.method), [
    ...Array(2).fill('Fetch.continueRequest'),
    ...Array(4).fill('Fetch.failRequest'),
  ]);
  assert.equal(guard.refused, 4);
});

test("an artifact page's sent answers are read with GET, and other methods are refused", async () => {
  const url = `${ORIGIN}/api/artifacts/page-answers?page=%2Fsrv%2Fartifacts%2Fpage.html`;
  const methods = ['GET', 'POST', 'PUT', 'DELETE', 'PATCH'];
  const { guard, answered } = await answerAll(methods.map((m) => paused(m, url)));
  assert.deepEqual(answered.map((call) => call.method), [
    'Fetch.continueRequest',
    ...Array(4).fill('Fetch.failRequest'),
  ]);
  assert.equal(guard.refused, 4);
});

test("a draft card's read is a GET, and its send and withdraw routes and every POST are refused", async () => {
  const read = `${ORIGIN}/api/sessions/${SESSION}/drafts/0f8b2c4e-1a3d-4e5f-9a7b-6c5d4e3f2a1b`;
  const { guard, answered } = await answerAll([
    paused('GET', read),
    paused('GET', `${read}/send`),
    paused('GET', `${read}/withdraw`),
    paused('GET', `${ORIGIN}/api/sessions/${SESSION}/drafts/asked-by`),
    paused('POST', read),
    paused('POST', `${read}/send`),
    paused('POST', `${read}/withdraw`),
  ]);
  assert.deepEqual(answered.map((call) => call.method), [
    'Fetch.continueRequest',
    ...Array(6).fill('Fetch.failRequest'),
  ]);
  assert.equal(guard.refused, 6);
});

test('the query string does not change whether a path matches the table', async () => {
  const { guard, answered } = await answerAll([
    paused('GET', `${ORIGIN}/api/sessions/${SESSION}/events?before=3`),
    paused('GET', `${ORIGIN}/?session=${SESSION}`),
    paused('GET', `${ORIGIN}/api/sessions/status?x=1`),
  ]);
  assert.deepEqual(answered.map((call) => call.method), [
    'Fetch.continueRequest',
    'Fetch.continueRequest',
    'Fetch.failRequest',
  ]);
  assert.equal(guard.refused, 1);
});

test('installAccessKey continues every request, keys only the base origin, and keeps the Service Worker', async () => {
  const { calls, send } = recordingSend();
  const access = await installAccessKey(send, ORIGIN, KEY);
  assert.deepEqual(calls.map((call) => call.method), ['Page.addScriptToEvaluateOnNewDocument', 'Fetch.enable']);
  assert.doesNotMatch(calls[0].params.source, /serviceWorker|WebSocket/, 'no Service Worker removal, no write guard');
  const write = paused('POST', `${ORIGIN}/api/sessions/${SESSION}/events`, { Authorization: 'Bearer page' });
  const other = paused('GET', 'http://other.example:9/static/app.js', { Authorization: 'Bearer page' });
  const installed = calls.length;
  await access.answer(write);
  await access.answer(other);
  assert.deepEqual(calls.slice(installed), [
    {
      method: 'Fetch.continueRequest',
      params: { requestId: write.requestId, headers: [{ name: 'Authorization', value: `Bearer ${KEY}` }] },
    },
    { method: 'Fetch.continueRequest', params: { requestId: other.requestId, headers: [] } },
  ]);
});

test('installCaptureGuard installs the same layers as the table form, with the Service Worker removed', async () => {
  const table = recordingSend();
  await installLiveReadGuard(table.send, ORIGIN, KEY);
  const capture = recordingSend();
  await installCaptureGuard(capture.send, ORIGIN, KEY);
  assert.deepEqual(capture.calls, table.calls);
  assert.match(capture.calls[0].params.source, /WebSocket\.prototype\.send/);
  assert.match(capture.calls[1].params.source, /delete Navigator\.prototype\.serviceWorker/);
});

test('the capture form continues any GET, with the key on the base origin only', async () => {
  const { guard, answered } = await answerAll([
    paused('GET', `${ORIGIN}/diff`, { Authorization: 'Bearer page' }),
    paused('GET', `${ORIGIN}/token-usage`),
    paused('GET', `${ORIGIN}/perfetto/merged?trace=/srv/traces/run.json`),
    paused('GET', 'http://other.example:9/asset.js', { Authorization: 'Bearer page' }),
  ], installCaptureGuard);
  assert.deepEqual(answered.map((call) => call.method), Array(4).fill('Fetch.continueRequest'));
  assert.deepEqual(answered.map((call) => call.params.headers), [
    [{ name: 'Authorization', value: `Bearer ${KEY}` }],
    [{ name: 'Authorization', value: `Bearer ${KEY}` }],
    [{ name: 'Authorization', value: `Bearer ${KEY}` }],
    [],
  ]);
  assert.equal(guard.refused, 0);
});

// A page's on-load check is a POST the capture refuses. The capture holds it while the screenshot is taken, so the page
// shows no failed request, and the release then fails it. The server receives none of the held requests.
test('the capture form holds each refused write until release, then fails it, and the server takes none', async () => {
  const urls = [`${ORIGIN}/api/host-auth/rows/aws/check`, `${ORIGIN}/diff`];
  const requests = urls.flatMap((url) => ['POST', 'PUT', 'DELETE', 'PATCH'].map((method) => paused(method, url)));
  const { calls, send } = recordingSend();
  const guard = await installCaptureGuard(send, ORIGIN, KEY);
  const installed = calls.length;
  for (const request of requests) await guard.answer(request);
  assert.deepEqual(calls.slice(installed), [], 'no refused write is answered while the capture runs');
  assert.equal(guard.refused, requests.length);
  await guard.release();
  const released = calls.slice(installed);
  assert.deepEqual(released.map((call) => call.method), Array(requests.length).fill('Fetch.failRequest'));
  assert.deepEqual(released.map((call) => call.params.requestId), requests.map((request) => request.requestId));
  assert.ok(released.every((call) => call.params.errorReason === 'BlockedByClient'));
  await guard.release();
  assert.equal(calls.length, installed + requests.length, 'a second release fails nothing more');
});

test('the capture form continues a CORS preflight unchanged, and holds the write it asks about', async () => {
  const preflight = { 'Access-Control-Request-Method': 'GET', 'Access-Control-Request-Headers': 'authorization' };
  const writePreflight = { 'access-control-request-method': 'POST' };
  const { guard, answered } = await answerAll([
    paused('OPTIONS', 'http://other.example:9/asset.js', preflight),
    paused('OPTIONS', `${ORIGIN}/api/sessions/${SESSION}/read`, writePreflight),
    paused('POST', `${ORIGIN}/api/sessions/${SESSION}/read`, { Authorization: 'Bearer page' }),
    paused('OPTIONS', 'http://other.example:9/api'),
  ], installCaptureGuard);
  assert.deepEqual(answered.map((call) => call.method), ['Fetch.continueRequest', 'Fetch.continueRequest']);
  assert.deepEqual(answered[0].params, { requestId: 'OPTIONS http://other.example:9/asset.js' });
  assert.deepEqual(answered[1].params, { requestId: `OPTIONS ${ORIGIN}/api/sessions/${SESSION}/read` });
  assert.equal(guard.refused, 2);
});

test('the read table form refuses a CORS preflight, so its page makes no cross-origin request', async () => {
  const { guard, answered } = await answerAll([
    paused('OPTIONS', `${ORIGIN}/api/sessions/${SESSION}/events`, { 'Access-Control-Request-Method': 'GET' }),
  ]);
  assert.deepEqual(answered.map((call) => call.method), ['Fetch.failRequest']);
  assert.equal(guard.refused, 1);
});

test('the capture form refuses a named write that no request can match', async () => {
  const { send } = recordingSend();
  for (const write of [{ method: 'post', path: '/a' }, { method: 'POST', path: '/a?b=1' }, { method: 'POST' }]) {
    await assert.rejects(installCaptureGuard(send, ORIGIN, KEY, [write]), /a named write is/);
  }
});
