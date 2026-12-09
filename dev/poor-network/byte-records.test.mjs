// Tests of the byte-attribution records: the route template of each transfer, the arrival rule of the window, the click
// and window records, the tunnel side's keys, and the check that no key carries a URL value, a frame text, a body text
// or a credential value. The text fields the record keeps (frameTexts, statusPoll.unchangedBodyTexts) keep their
// credential check, which the last tests read.

import assert from 'node:assert/strict';
import { createHmac } from 'node:crypto';
import { test } from 'node:test';

import {
  arrivedBytes,
  assertNoCredentialTexts,
  clickRecord,
  frameTextRecords,
  routeBytes,
  routeKbPerMin,
  routeTemplate,
  tunnelKbPerMin,
  windowBytes,
  windowRecord,
} from './byte-records.mjs';

// The bench's access key, as CHARLIEBOT_SERVE_AUTH_HEADER carries it. The credential check reads the key from that
// variable on every call, so every test in this file runs with this synthetic header.
const SYNTHETIC_ACCESS_KEY = 'synthetic-access-key-7f3a';
process.env.CHARLIEBOT_SERVE_AUTH_HEADER = `Authorization: Bearer ${SYNTHETIC_ACCESS_KEY}`;

const ORIGIN = 'https://front.test';
const UUID = '5b1e0c3a-2d4f-4e8a-9b6c-7d8e9f0a1b2c';

// A tab-like source with the fields the builders read, as Tab keeps them. `requests` and `unmatched` are [id, value]
// pairs; `chunks`, `frames` and `sockets` are arrays of the records Tab keeps.
function sourceOf(name, { requests = [], chunks = [], frames = [], sockets = [], unmatched = [] } = {}) {
  return {
    name,
    requests: new Map(requests),
    dataChunks: chunks,
    frames,
    sockets,
    unmatchedResponses: new Map(unmatched),
  };
}

// The context the builders read: the sources, the bench origin and the harness's assets, keyed by URL.
function contextOf(sources, assets = new Map()) {
  return { sources, origin: ORIGIN, assets };
}

const request = (url, method = 'GET') => ({ url, method });

test('routeTemplate keeps the route words and writes any other path segment as {id}', () => {
  assert.equal(
    routeTemplate('GET', `${ORIGIN}/api/sessions/${UUID}/bootstrap`),
    'GET /api/sessions/{id}/bootstrap',
  );
  assert.equal(routeTemplate('GET', `${ORIGIN}/api/cosmos/status`), 'GET /api/{id}/status');
});

test('routeTemplate names only the query parameters it keeps, sorted, and never a value', () => {
  const url = `${ORIGIN}/api/sessions/?ids=synthetic-a&since=synthetic-b&unlisted=synthetic-c`;
  const key = routeTemplate('GET', url);
  assert.equal(key, 'GET /api/sessions/?ids&since&{param}');
  assert.ok(!key.includes('synthetic'), 'no query value is in the key');
  assert.equal(routeTemplate('GET', `${ORIGIN}/api/sessions/`), 'GET /api/sessions/', 'rows and the full list differ');
});

test('routeTemplate writes a method outside the closed set as unknown', () => {
  assert.equal(routeTemplate('PROPFIND', `${ORIGIN}/api/sessions/`), 'unknown /api/sessions/');
  assert.equal(routeTemplate(null, `${ORIGIN}/api/sessions/`), 'unknown /api/sessions/');
});

test('a WebSocket is keyed by its connection template, and its token and query are not in the key', () => {
  const socketUrl = `wss://front.test/ws/sessions/${UUID}?cursor=1&token=synthetic-token`;
  const sources = [sourceOf('visible', {
    sockets: [{ at: 1, url: socketUrl, requestId: 'socket-1' }],
    frames: [{ at: 5, bytes: 40, requestId: 'socket-1', type: 'stream', text: 'synthetic-frame-text' }],
  })];
  const bytes = routeBytes(contextOf(sources), 0, 10);
  assert.deepEqual(bytes, { 'WS /ws/sessions/{id}': 40 });
  assert.ok(!JSON.stringify(bytes).includes('synthetic-token'));
});

test('the window counts a chunk at its arrival: the chunks inside it, whatever request they belong to', () => {
  // The request started before the window, its first chunk arrived before it, its second inside it, and its header
  // residual arrived after the window's end.
  const sources = [sourceOf('visible', {
    requests: [['r', request(`${ORIGIN}/api/sessions/status?filter=all`)]],
    chunks: [
      { at: 5, requestId: 'r', bytes: 300 },
      { at: 12, requestId: 'r', bytes: 700 },
      { at: 40, requestId: 'r', bytes: 100 },
    ],
  })];
  assert.deepEqual(routeKbPerMin(contextOf(sources), 10, 30, 1), { 'GET /api/sessions/status?filter': 0.7 });
});

test('the bytes of a request that failed count the chunks that arrived before the failure', () => {
  const sources = [sourceOf('visible', {
    requests: [['r', { ...request(`${ORIGIN}/api/sessions/?ids=a`), failed: 'net::ERR_CONNECTION_RESET' }]],
    chunks: [{ at: 15, requestId: 'r', bytes: 100 }],
  })];
  assert.deepEqual(routeBytes(contextOf(sources), 10, 30), { 'GET /api/sessions/?ids': 100 });
});

test('a response with no request entry is keyed by its URL when one arrived, and as no-url when none did', () => {
  const sources = [sourceOf('visible', {
    chunks: [
      { at: 12, requestId: 'named', bytes: 50 },
      { at: 13, requestId: 'orphan', bytes: 7 },
    ],
    unmatched: [['named', { type: 'Fetch', url: `${ORIGIN}/api/sessions/status?filter=all` }]],
  })];
  assert.deepEqual(routeBytes(contextOf(sources), 10, 30), {
    'unknown /api/sessions/status?filter': 50,
    'no-url visible unknown': 7,
  });
});

test('a frame with no socket is keyed as no-url WebSocket, and a frame with a socket by its template', () => {
  const sources = [sourceOf('visible', {
    sockets: [{ at: 1, url: `wss://front.test/ws/sessions/${UUID}?token=synthetic-token`, requestId: 'socket-1' }],
    frames: [
      { at: 5, bytes: 40, requestId: 'socket-1' },
      { at: 6, bytes: 9, requestId: 'socket-unknown' },
    ],
  })];
  assert.deepEqual(routeBytes(contextOf(sources), 0, 10), {
    'WS /ws/sessions/{id}': 40,
    'no-url visible WebSocket': 9,
  });
});

test('a transfer of the service worker or of another session takes that record as its prefix', () => {
  const sources = [
    sourceOf('service worker', {
      requests: [['w', request(`${ORIGIN}/api/sessions/status`)]],
      chunks: [{ at: 1, requestId: 'w', bytes: 20 }],
    }),
    sourceOf('other session', {
      requests: [['o', request(`${ORIGIN}/api/concurrency/now`)]],
      chunks: [{ at: 2, requestId: 'o', bytes: 30 }],
    }),
  ];
  assert.deepEqual(routeBytes(contextOf(sources), 0, 10), {
    'service worker GET /api/sessions/status': 20,
    'other session GET /api/concurrency/now': 30,
  });
});

test('a transfer whose scheme is not http, https, ws or wss is keyed by its scheme, never its payload', () => {
  const sources = [sourceOf('visible', {
    requests: [['d', request('data:text/plain,synthetic-payload')]],
    chunks: [{ at: 1, requestId: 'd', bytes: 12 }],
  })];
  const bytes = routeBytes(contextOf(sources), 0, 10);
  assert.deepEqual(bytes, { 'data visible': 12 });
  assert.ok(!JSON.stringify(bytes).includes('synthetic-payload'));
});

test('a transfer to another host is keyed external, and a scheme outside the routed set by its scheme alone', () => {
  const sources = [sourceOf('visible', {
    requests: [
      ['e', request('https://cdn.test/api/sessions/status?filter=all')],
      ['b', request('blob:https://front.test/5b1e0c3a-2d4f-4e8a-9b6c-7d8e9f0a1b2c')],
      ['f', request('ftp://files.test/synthetic-path')],
    ],
    chunks: [
      { at: 1, requestId: 'e', bytes: 11 },
      { at: 2, requestId: 'b', bytes: 22 },
      { at: 3, requestId: 'f', bytes: 33 },
    ],
  })];
  const bytes = routeBytes(contextOf(sources), 0, 10);
  assert.deepEqual(bytes, {
    'external GET /api/sessions/status?filter': 11,
    'blob visible': 22,
    'other visible': 33,
  });
  assert.ok(!JSON.stringify(bytes).includes('files.test'), 'a key names no host');
});

test('a negative header residual throws, and the message names the record and the request, never a URL', () => {
  const sources = [sourceOf('hidden-1', {
    requests: [['bad', request(`${ORIGIN}/api/sessions/status?filter=synthetic-filter`)]],
    chunks: [{ at: 1, requestId: 'bad', bytes: -5 }],
  })];
  assert.throws(() => routeBytes(contextOf(sources), 0, 10), (error) => {
    assert.ok(error.message.includes('hidden-1'), error.message);
    assert.ok(error.message.includes('bad'), error.message);
    assert.ok(!error.message.includes('synthetic-filter') && !error.message.includes('/api/'), error.message);
    return true;
  });
});

test('a harness-answered asset is keyed harness by its route template, and leaves no byte unattributed', () => {
  const assetUrl = `${ORIGIN}/static/app.js`;
  const assets = new Map([[assetUrl, { type: 'text/javascript', body: Buffer.from('') }]]);
  const sources = [sourceOf('visible', {
    requests: [['a', request(assetUrl)], ['p', request(`${ORIGIN}/api/sessions/status`)]],
    chunks: [{ at: 1, requestId: 'a', bytes: 40 }, { at: 2, requestId: 'p', bytes: 60 }],
  })];
  const context = contextOf(sources, assets);
  const keyed = routeBytes(context, 0, 10);
  assert.deepEqual(keyed, { 'harness GET /{id}/{id}': 40, 'GET /api/sessions/status': 60 });
  assert.equal(arrivedBytes(context, 0, 10), 100);
  const keyedTotal = Object.values(keyed).reduce((total, bytes) => total + bytes, 0);
  assert.equal(arrivedBytes(context, 0, 10) - keyedTotal, 0, 'the browser-side unattributed bytes exclude the harness');
});

test('a service worker transfer of an asset URL keeps its record, as the harness answers only the tabs', () => {
  const assetUrl = `${ORIGIN}/static/app.js`;
  const assets = new Map([[assetUrl, { type: 'text/javascript', body: Buffer.from('') }]]);
  const sources = [sourceOf('service worker', {
    requests: [['w', request(assetUrl)]],
    chunks: [{ at: 1, requestId: 'w', bytes: 25 }],
  })];
  assert.deepEqual(routeBytes(contextOf(sources, assets), 0, 10), { 'service worker GET /{id}/{id}': 25 });
});

test('a chunk of no bytes writes no key, so every key of the record has traffic', () => {
  const assetUrl = `${ORIGIN}/static/app.js`;
  const assets = new Map([[assetUrl, { type: 'text/javascript', body: Buffer.from('') }]]);
  const sources = [sourceOf('visible', {
    requests: [['a', request(assetUrl)], ['p', request(`${ORIGIN}/api/sessions/status`)]],
    chunks: [{ at: 1, requestId: 'a', bytes: 0 }, { at: 2, requestId: 'p', bytes: 0 }],
  })];
  assert.deepEqual(routeBytes(contextOf(sources, assets), 0, 10), {});
});

test('the browser total counts every chunk and frame in the window, of every source', () => {
  const sources = [
    sourceOf('visible', {
      requests: [['r', request(`${ORIGIN}/api/sessions/status`)]],
      chunks: [{ at: 1, requestId: 'r', bytes: 10 }, { at: 50, requestId: 'r', bytes: 1000 }],
    }),
    sourceOf('service worker', { chunks: [{ at: 3, requestId: 'x', bytes: 5 }] }),
  ];
  assert.equal(arrivedBytes(contextOf(sources), 0, 10), 15);
});

test('windowRecord gives the window\'s bounds and its length in ms', () => {
  assert.deepEqual(windowRecord(1000, 76000), { startAt: 1000, endAt: 76000, lengthMs: 75000 });
});

test('a Show all click\'s byte window runs from its click to its paint, keyed by route', () => {
  const sources = [sourceOf('visible', {
    requests: [
      ['a', request(`${ORIGIN}/api/sessions/status`)],
      ['b', request(`${ORIGIN}/api/sessions/?ids=c`)],
    ],
    chunks: [
      { at: 9, requestId: 'a', bytes: 1000 },
      { at: 10, requestId: 'b', bytes: 10 },
      { at: 20, requestId: 'a', bytes: 100 },
      { at: 31, requestId: 'b', bytes: 1000 },
    ],
  })];
  const click = { at: 10, sessionId: 'synthetic-session', paintedAt: 30 };
  assert.deepEqual(clickRecord(click, contextOf(sources)), {
    at: 10,
    sessionId: 'synthetic-session',
    paintedAt: 30,
    bytesByRoute: { 'GET /api/sessions/status': 100, 'GET /api/sessions/?ids': 10 },
  });
  assert.throws(
    () => clickRecord({ at: 10, sessionId: 'synthetic-session', paintedAt: null }, contextOf(sources)),
    /no paint time/,
  );
});

test('the records hold no frame text, body text, URL value or token, and only route keys', () => {
  const socketUrl = `wss://front.test/ws/sessions/${UUID}?token=synthetic-token`;
  const requestWithBody = { ...request(`${ORIGIN}/api/sessions/status?filter=synthetic-query-value`) };
  requestWithBody.body = 'synthetic-body-text';
  const sources = [sourceOf('visible', {
    requests: [['r', requestWithBody]],
    chunks: [{ at: 12, requestId: 'r', bytes: 300 }],
    sockets: [{ at: 1, url: socketUrl, requestId: 'socket-1' }],
    frames: [{ at: 13, bytes: 40, requestId: 'socket-1', type: 'message', text: 'synthetic-frame-text' }],
  })];
  const context = contextOf(sources);
  const tunnels = [
    { target: 'front.test:443', startAt: 1, endAt: 2, upstreamBytes: 10, downstreamBytes: 340 },
  ];
  const before = [{ ...tunnels[0], downstreamBytes: 0 }];
  const output = JSON.stringify([
    routeKbPerMin(context, 10, 30, 1),
    clickRecord({ at: 10, sessionId: 'synthetic-session', paintedAt: 30 }, context),
    windowBytes({ context, tunnelsBefore: before, tunnelsAfter: tunnels, startAt: 10, endAt: 70010 }),
  ]);
  for (const planted of ['synthetic-frame-text', 'synthetic-body-text', 'synthetic-query-value', 'synthetic-token']) {
    assert.ok(!output.includes(planted), `the records hold ${planted}`);
  }
  assert.ok(!output.includes('://'), 'no key holds a full URL');
  assert.ok(!output.includes('?filter='), 'no key holds a query value');
});

test('a credential-shaped tunnel target fails the rep, and the check names the class and never the text', () => {
  const token = 'ghp_' + 'Q'.repeat(36);
  const tunnels = [{ target: `${token}:443`, startAt: 1, endAt: 2, upstreamBytes: 0, downstreamBytes: 5 }];
  assert.throws(
    () => tunnelKbPerMin([], tunnels, 1),
    (error) => {
      assert.ok(error.message.includes('tunnel target[0]'), error.message);
      assert.ok(error.message.includes('github-token'), error.message);
      assert.ok(!error.message.includes(token), 'the error names the class, not the matched text');
      return true;
    },
  );
});

test('the tunnel side counts each target\'s downstream bytes between the two snapshots, in KB per minute', () => {
  const before = [
    { target: 'front.test:443', startAt: 0, endAt: null, upstreamBytes: 5, downstreamBytes: 1000 },
    { target: 'cdn.test:443', startAt: 0, endAt: 1, upstreamBytes: 1, downstreamBytes: 300 },
  ];
  const after = [
    { target: 'front.test:443', startAt: 0, endAt: null, upstreamBytes: 9, downstreamBytes: 3500 },
    { target: 'cdn.test:443', startAt: 0, endAt: 1, upstreamBytes: 1, downstreamBytes: 300 },
    { target: 'other.test:443', startAt: 20, endAt: 40, upstreamBytes: 0, downstreamBytes: 400 },
  ];
  assert.deepEqual(tunnelKbPerMin(before, after, 0.5), {
    'front.test:443': 5,
    'cdn.test:443': 0,
    'other.test:443': 0.8,
  });
});

test('windowBytes gives each new record of a window with its exact value', () => {
  const sources = [sourceOf('visible', {
    requests: [['r', request(`${ORIGIN}/api/sessions/status?filter=all`)]],
    chunks: [{ at: 12, requestId: 'r', bytes: 300 }, { at: 41, requestId: 'r', bytes: 900 }],
  })];
  const tunnelsBefore = [{ target: 'front.test:443', startAt: 0, endAt: null, upstreamBytes: 0, downstreamBytes: 0 }];
  const tunnelsAfter = [{ target: 'front.test:443', startAt: 0, endAt: null, upstreamBytes: 4, downstreamBytes: 1200 }];
  assert.deepEqual(
    windowBytes({
      context: contextOf(sources), tunnelsBefore, tunnelsAfter, startAt: 10, endAt: 40,
    }),
    {
      window: { startAt: 10, endAt: 40, lengthMs: 30 },
      arrivedKbPerMin: 300 / 1000 / (30 / 60000),
      receivedByEndpoint: { 'GET /api/sessions/status?filter': 300 / 1000 / (30 / 60000) },
      tunnelReceivedByTarget: { 'front.test:443': 1200 / 1000 / (30 / 60000) },
      tunnels: tunnelsAfter,
    },
  );
});

// The frame a stream rep holds for `text`, as the tab keeps it.
const CLEAN_FRAME_TEXT = JSON.stringify({
  type: 'task_tree_changed',
  session_id: 'synthetic-session',
  note: 'basic setup',
});
const CLEAN_STATUS_TEXT = JSON.stringify({ 'synthetic-session': { has_running_tasks: false } });

function frameOf(text) {
  return [{ at: 1, bytes: Buffer.byteLength(text), type: 'message', text, requestId: 'socket' }];
}

// A frame text and a status body text that carry `value`, as a reply or a row would hold it.
const frameTextWith = (value) =>
  JSON.stringify({ type: 'message', message: { content: `synthetic reply ${value} end` } });
const statusTextWith = (value) => JSON.stringify({ 'synthetic-session': { note: value } });

// The error names the entry and the class, and never the matched value.
function recordFailure(error, entry, className, value) {
  assert.ok(error.message.includes(entry), `the error names ${entry}: ${error.message}`);
  assert.ok(error.message.includes(className), `the error names ${className}: ${error.message}`);
  assert.ok(!error.message.includes(value), 'the error names the class, not the matched value');
  return true;
}

// Plants `value` in a frame text and in a status body text. Each record field fails the rep and names itself and the
// class; clean text of both fields passes.
function assertPlantedValueFailsRecords(value, className) {
  assert.throws(
    () => frameTextRecords(frameOf(frameTextWith(value))),
    (error) => recordFailure(error, 'frameTexts[0]', className, value),
  );
  assert.throws(
    () => assertNoCredentialTexts('statusPoll.unchangedBodyTexts', [statusTextWith(value)]),
    (error) => recordFailure(error, 'statusPoll.unchangedBodyTexts[0]', className, value),
  );
  assert.equal(frameTextRecords(frameOf(CLEAN_FRAME_TEXT)).length, 1, 'clean frame text passes');
  assert.doesNotThrow(() => assertNoCredentialTexts('statusPoll.unchangedBodyTexts', [CLEAN_STATUS_TEXT]));
}

test('frameTextRecords keeps each frame\'s type, bytes and text, and no other field', () => {
  const text = JSON.stringify({ type: 'message', message: { role: 'agent_message', content: 'synthetic reply' } });
  const frames = [{ at: 1, bytes: Buffer.byteLength(text), type: 'message', text, requestId: 'socket' }];
  assert.deepEqual(frameTextRecords(frames), [{ type: 'message', bytes: Buffer.byteLength(text), text }]);
});

// The synthetic values, one per class. Each is built at run time from pieces, so no literal in this file reads as a
// live credential. The run token is signed as rust/crates/infra/core/src/run_token.rs signs one: the payload is the
// compact, key-sorted JSON of the three claims, and the signature is HMAC-SHA256 over the payload's base64url text.
const SYNTHETIC_RUN_TOKEN = (() => {
  const payload = Buffer.from(
    JSON.stringify({ agent: 'synthetic-agent', run_id: 'synthetic-run', session_id: 'synthetic-session' }),
  ).toString('base64url');
  return `${payload}.${createHmac('sha256', 'synthetic-signing-key').update(payload).digest('base64url')}`;
})();

test('an Authorization header value in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords('Authorization: Bearer synthetic-bearer-token', 'authorization-header');
});

test('a CharlieBot run token in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords(SYNTHETIC_RUN_TOKEN, 'charliebot-run-token');
});

test('a GitHub token in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords('ghp_' + 'Q'.repeat(36), 'github-token');
});

test('a Slack token in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords('xoxb-' + 'synthetic-slack-token', 'slack-token');
});

test('an Anthropic key in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords('sk-ant-' + 'synthetic-anthropic-key', 'anthropic-key');
});

test('an AWS access key ID in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords('AKIA' + '0123456789ABCDEF', 'aws-access-key-id');
});

test('the bench access key in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords(SYNTHETIC_ACCESS_KEY, 'charliebot-access-key');
});

test('the credential check throws, and does not skip, when the access key cannot be read', () => {
  const header = process.env.CHARLIEBOT_SERVE_AUTH_HEADER;
  try {
    delete process.env.CHARLIEBOT_SERVE_AUTH_HEADER;
    assert.throws(() => assertNoCredentialTexts('frameTexts', [CLEAN_FRAME_TEXT]), /CHARLIEBOT_SERVE_AUTH_HEADER/);
    process.env.CHARLIEBOT_SERVE_AUTH_HEADER = '';
    assert.throws(() => assertNoCredentialTexts('frameTexts', [CLEAN_FRAME_TEXT]), /CHARLIEBOT_SERVE_AUTH_HEADER/);
    process.env.CHARLIEBOT_SERVE_AUTH_HEADER = 'Authorization:';
    assert.throws(() => assertNoCredentialTexts('frameTexts', [CLEAN_FRAME_TEXT]), /CHARLIEBOT_SERVE_AUTH_HEADER/);
  } finally {
    process.env.CHARLIEBOT_SERVE_AUTH_HEADER = `Authorization: Bearer ${SYNTHETIC_ACCESS_KEY}`;
  }
});

test('bare Basic text that is not an Authorization header passes the rep', () => {
  assert.doesNotThrow(() => frameTextRecords(frameOf(frameTextWith('Basic setup for the bench'))));
  assert.doesNotThrow(() =>
    assertNoCredentialTexts('statusPoll.unchangedBodyTexts', [statusTextWith('Basic setup for the bench')]),
  );
});

test('an Authorization Basic header value in a record text fails the rep and names its class', () => {
  const credentials = Buffer.from('synthetic-user:synthetic-password').toString('base64');
  assertPlantedValueFailsRecords(`Authorization: Basic ${credentials}`, 'authorization-header');
});
