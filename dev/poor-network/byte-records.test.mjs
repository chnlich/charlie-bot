// Tests of the byte-attribution records: the route template of each transfer, the arrival rule of the window, the click
// and window records, the tunnel side's keys, and the check that no key carries a URL value, a frame text, a body text
// or a credential value. The text fields the record keeps (frameTexts, statusPoll.unchangedBodyTexts) keep their
// credential check, which the last tests read.

import assert from 'node:assert/strict';
import { createHash, createHmac } from 'node:crypto';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

import { BACKGROUND_ROWS_DEFINITION } from './background-definition.mjs';
import { backgroundRows } from './background-rows.mjs';
import {
  SERVICE_WORKER_RECORD,
  arrivals,
  arrivedBytes,
  assertNoCredentialTexts,
  clickRecord,
  exactUrlKey,
  frameRouteSummaryOf,
  frameTextRecords,
  routeBytes,
  routeKbPerMin,
  routeTemplate,
  tunnelKbPerMin,
  windowBytes,
  windowRecord,
} from './byte-records.mjs';
import { openDocumentPath } from './foryou.mjs';
import { redactTokenText } from './netlog-redact.mjs';
import { hostInterference } from './open.mjs';
import { accessKeyFiles, assertNoAccessKeyFiles } from './secret-scan.mjs';
import { TASK_TREE_LOAD } from './profile.mjs';
import { longStreamRep, measureWindow, traceInWindow, withBackground, withLink } from './scenarios.mjs';
import { NETWORK_CHANGED_ERROR, PAGE_REPORT_BINDING, Tab, Tabs } from './tabs.mjs';
import {
  INSTALL_INITIATOR,
  LIFECYCLE_EVENTS,
  OFFLINE_SHELL_WARM_EVENT,
  WORKER_PATH_FUNCTIONS,
  WORKER_PATH_TAGS,
  initiatorFunctionOf,
  lifecycleOf,
  workerPathOf,
  workerRecordFields,
  workerWarmInit,
} from './worker-records.mjs';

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

test('exactUrlKey keys one method and exact URL alike, and a changed query value or method apart', () => {
  const url = `${ORIGIN}/api/sessions/?ids=synthetic-a&since=synthetic-b`;
  const changedQuery = `${ORIGIN}/api/sessions/?ids=synthetic-c&since=synthetic-b`;
  assert.equal(exactUrlKey('GET', url), exactUrlKey('GET', url));
  assert.notEqual(exactUrlKey('GET', url), exactUrlKey('GET', changedQuery));
  assert.notEqual(exactUrlKey('GET', url), exactUrlKey('POST', url));
});

test('exactUrlKey is 64 lowercase hex digits and names no part of its URL', () => {
  const key = exactUrlKey('GET', `${ORIGIN}/api/sessions/${UUID}?token=synthetic-token`);
  assert.match(key, /^[0-9a-f]{64}$/);
  for (const part of [ORIGIN, UUID, 'synthetic', 'token', 'sessions']) {
    assert.equal(key.includes(part), false, `the key holds ${part}`);
  }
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
      tunnelReceivedByTarget: { 'front.test:443': 1200 / 1000 / (30 / 60000) },
      tunnels: tunnelsAfter,
    },
  );
});

// The background rows' fixture. The window is [ROWS_START, ROWS_END], three minutes; the page load starts at
// LOAD_START.
// The visible tab's chunks: one before the window, one before E, one exactly at E, one inside the steady span, one
// exactly at the window's end, and one after the window. The service worker's one install transfer ends at E and
// carries three chunks: two in the window, and one exactly at E.
const ROWS_START = 1000;
const ROWS_END = 181000;
const LOAD_START = 500;
const ROWS_SENT_BYTES = 9000;
const PAGE_CHUNKS = [
  { at: 500, requestId: 'doc', bytes: 999 },
  { at: 30000, requestId: 'doc', bytes: 6000 },
  { at: 61000, requestId: 'doc', bytes: 2000 },
  { at: 100000, requestId: 'doc', bytes: 4000 },
  { at: 181000, requestId: 'doc', bytes: 1000 },
  { at: 200000, requestId: 'doc', bytes: 7777 },
];
const INSTALL_CHUNKS = [
  { at: 20000, requestId: 'install', bytes: 1000 },
  { at: 50000, requestId: 'install', bytes: 2000 },
  { at: 61000, requestId: 'install', bytes: 500 },
];

// A request as Tab keeps it, with the fields the background rows read.
const transferOf = (fields) => ({
  method: 'GET', url: PAGE_URL, status: 200, failed: null, failedAt: null, finishAt: null, bytes: 0,
  initiatorFunction: null, tab: 'visible', ...fields,
});

// The context of the rows' fixture. `installEnd` is the install transfer's end, or it stays open when `installOpen`;
// `withInstall` false leaves the rep with no install transfer. `extraWorker` and `extraChunks` add worker transfers.
function rowsContext({
  installEnd = 61000, installOpen = false, withInstall = true, extraWorker = [], extraChunks = [],
} = {}) {
  const visible = sourceOf('visible', {
    requests: [['doc', transferOf({ startAt: 500, finishAt: 1000, bytes: 999 })]],
    chunks: PAGE_CHUNKS,
  });
  const install = [['install', transferOf({
    url: `${ORIGIN}/?session=`, tab: SERVICE_WORKER_RECORD, initiatorFunction: INSTALL_INITIATOR,
    startAt: 10000, finishAt: installOpen ? null : installEnd, bytes: 3500,
  })]];
  const worker = {
    ...sourceOf(SERVICE_WORKER_RECORD, {
      requests: [...(withInstall ? install : []), ...extraWorker],
      chunks: [...INSTALL_CHUNKS, ...extraChunks],
    }),
    chunkBytes: new Map([['install', 3500]]),
  };
  return contextOf([visible, worker]);
}

// The rows of the fixture's window: the proxy's sent bytes read as ROWS_SENT_BYTES, and the spans it was asked for.
function rowsOfFixture(context) {
  const sentSpans = [];
  const rows = backgroundRows({
    context,
    sentBetween: (fromMs, toMs) => {
      sentSpans.push([fromMs, toMs]);
      return ROWS_SENT_BYTES;
    },
    loadStartAt: LOAD_START,
    startAt: ROWS_START,
    endAt: ROWS_END,
  });
  return { rows, sentSpans };
}

test('the rows split the window at E: steady takes [E, end], preInstall takes [start, E)', () => {
  const { rows, sentSpans } = rowsOfFixture(rowsContext());
  assert.equal(rows.definition, BACKGROUND_ROWS_DEFINITION);
  assert.deepEqual(rows.install, {
    kbByTab: { [SERVICE_WORKER_RECORD]: 3.5 }, totalKb: 3.5, transfers: 1, spanMs: { fromMs: 9500, toMs: 60500 },
  });
  // The chunk at exactly E (2000 bytes) is steady; the install's own chunk at E is in neither non-install span.
  assert.deepEqual(rows.steady, { startMs: 60000, minutes: 2, receivedKbPerMin: 3.5, sentKbPerMin: 4.5 });
  assert.deepEqual(rows.preInstall, { endMs: 60000, minutes: 1, receivedKbPerMin: 6 });
  assert.deepEqual(sentSpans, [[61000, 181000]], 'the sent bytes are read over [E, window end]');
});

test('E outside the window refuses with that reason: before its start, at its start, after its end, or open', () => {
  const refusal = (context) => () => rowsOfFixture(context);
  const notInside = /is not inside the window \[1000, 181000\]/;
  assert.throws(refusal(rowsContext({ installEnd: 500 })), notInside);
  assert.throws(refusal(rowsContext({ installEnd: 1000 })), notInside, 'E at the window start is not inside it');
  assert.throws(refusal(rowsContext({ installEnd: 181000 })), notInside, 'E at the window end is not inside it');
  assert.throws(refusal(rowsContext({ installEnd: 250000 })), notInside, 'E after the window end is not inside it');
  const open = refusal(rowsContext({ installOpen: true }));
  assert.throws(open, /still open at the window's end.*E is not inside the window/);
  assert.throws(refusal(rowsContext({ withInstall: false })), /no install transfer, so E/);
});

test('an install transfer is one whose initiatorFunction is installFetch, whatever its path tag', () => {
  // warmShell's own only-if-cached read has the warm path but no install initiator: it is a non-install transfer.
  const cacheRead = [['cache-read', transferOf({
    url: PAGE_URL, tab: SERVICE_WORKER_RECORD, initiatorFunction: 'warmShell', path: 'warm',
    startAt: 70000, finishAt: 71000, bytes: 500,
  })]];
  const extraChunks = [{ at: 70500, requestId: 'cache-read', bytes: 500 }];
  const { rows } = rowsOfFixture(rowsContext({ extraWorker: cacheRead, extraChunks }));
  assert.equal(rows.install.transfers, 1);
  assert.equal(rows.install.totalKb, 3.5);
  assert.equal(rows.steady.receivedKbPerMin, 3.75, 'the cache read\'s 500 bytes are steady bytes');
});

test('an arrival carries the initiatorFunction of its request, and a chunk with no request carries null', () => {
  const found = arrivals(rowsContext(), 0, 200000);
  assert.deepEqual(
    found.filter(({ initiatorFunction }) => initiatorFunction === INSTALL_INITIATOR).map(({ bytes }) => bytes),
    [1000, 2000, 500],
  );
  const orphanSource = sourceOf('visible', { chunks: [{ at: 5, requestId: 'gone', bytes: 9 }] });
  const orphan = arrivals(contextOf([orphanSource]), 0, 10);
  assert.deepEqual(orphan.map(({ initiatorFunction }) => initiatorFunction), [null]);
});

test('the sum check: the window\'s chunk bytes are the steady, preInstall and in-window install bytes', () => {
  const context = rowsContext();
  const { rows } = rowsOfFixture(context);
  const whole = arrivedBytes(context, ROWS_START, ROWS_END);
  const isInstallArrival = (arrival) => arrival.initiatorFunction === INSTALL_INITIATOR;
  const installBytes = arrivedBytes(context, ROWS_START, ROWS_END, isInstallArrival);
  const steadyBytes = rows.steady.receivedKbPerMin * rows.steady.minutes * 1000;
  const preBytes = rows.preInstall.receivedKbPerMin * rows.preInstall.minutes * 1000;
  assert.deepEqual([whole, steadyBytes, preBytes, installBytes], [16500, 7000, 6000, 3500]);
  assert.equal(whole, steadyBytes + preBytes + installBytes);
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

// The sockets of a stream tab: one on the session route and one on the bench's route, each with the token that the
// route key drops, as Tab keeps the url with its token redacted.
const STREAM_SOCKETS = [
  { at: 0, url: `wss://front.test/ws/sessions/${UUID}?cursor=1&token=REDACTED`, requestId: 'session-socket' },
  { at: 0, url: 'wss://front.test/ws?token=REDACTED', requestId: 'bench-socket' },
];
const sumBytes = (entries) => entries.reduce((total, { bytes }) => total + bytes, 0);

test('the stream frame summary lists each frame by its socket route and bytes, largest first', () => {
  const frames = [
    { at: 1, bytes: 50, type: 'message', text: 'synthetic small', requestId: 'session-socket' },
    { at: 2, bytes: 300, type: 'task_tree_changed', text: 'synthetic large', requestId: 'bench-socket' },
    { at: 3, bytes: 120, type: 'stream', text: 'synthetic middle', requestId: 'session-socket' },
  ];
  const tab = sourceOf('visible', { frames, sockets: STREAM_SOCKETS });
  const context = contextOf([tab]);
  assert.deepEqual(frameRouteSummaryOf(tab, frames, context), [
    { route: 'WS /ws', bytes: 300 },
    { route: 'WS /ws/sessions/{id}', bytes: 120 },
    { route: 'WS /ws/sessions/{id}', bytes: 50 },
  ]);
  assert.equal(sumBytes(frameRouteSummaryOf(tab, frames, context)), sumBytes(frameTextRecords(frames)));
  // The summary's routes are the keys the byte records give the same frames.
  assert.deepEqual(routeBytes(context, 0, Infinity), { 'WS /ws': 300, 'WS /ws/sessions/{id}': 170 });
});

test('a stream frame that matches no socket keeps the no-url key, and the summary total equals the frame total', () => {
  const frames = [
    { at: 1, bytes: 40, type: 'message', text: 'synthetic matched', requestId: 'bench-socket' },
    { at: 2, bytes: 80, type: 'message', text: 'synthetic unmatched', requestId: 'closed-socket' },
  ];
  const tab = sourceOf('visible', { frames, sockets: STREAM_SOCKETS });
  const summary = frameRouteSummaryOf(tab, frames, contextOf([tab]));
  assert.deepEqual(summary, [
    { route: 'no-url visible WebSocket', bytes: 80 },
    { route: 'WS /ws', bytes: 40 },
  ]);
  assert.equal(sumBytes(summary), sumBytes(frameTextRecords(frames)));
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

// A cache entry keeps its request headers as raw bytes beside binary framing, so the check reads the bytes of every file
// at any depth, and names only the files that hold the key.
test('accessKeyFiles names each file under a directory, at any depth and of any type, that holds the access key', () => {
  const dir = mkdtempSync(path.join(os.tmpdir(), 'pn-key-files-'));
  try {
    const cache = path.join(dir, 'Service Worker', 'CacheStorage', 'shell');
    mkdirSync(cache, { recursive: true });
    writeFileSync(path.join(cache, 'entry_0'), Buffer.concat([
      Buffer.from([0, 255, 3]), Buffer.from(`Authorization: Bearer ${SYNTHETIC_ACCESS_KEY}`), Buffer.from([0]),
    ]));
    writeFileSync(path.join(dir, 'LocalStorage'), `value ${SYNTHETIC_ACCESS_KEY}`);
    writeFileSync(path.join(dir, 'clean.bin'), Buffer.from([1, 2, 3]));
    assert.deepEqual(accessKeyFiles(dir), [
      'LocalStorage',
      path.join('Service Worker', 'CacheStorage', 'shell', 'entry_0'),
    ]);
    // The run's check throws with the file names, and the message holds no byte of the key.
    assert.throws(
      () => assertNoAccessKeyFiles(dir),
      (error) => error.message.includes('LocalStorage') && !error.message.includes(SYNTHETIC_ACCESS_KEY),
    );
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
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

// The worker records (worker-records.mjs). The fixtures are synthetic: no browser, no network, and fixed times, so each
// run gives the same output.

const PAGE_URL = `${ORIGIN}/?session=${UUID}`;
const PAGE_SHELL = fileURLToPath(new URL('../../web/static/js/offline-shell.js', import.meta.url));
const WORKER_SHELL = fileURLToPath(new URL('../../web/static/js/offline-shell-worker.js', import.meta.url));
const WINDOW_START = 1000;

// A stack frame and a stack, as CDP lists them: the innermost frame first.
const frameNamed = (functionName) => ({ functionName, url: '', lineNumber: 0, columnNumber: 0, scriptId: '1' });
const stackOf = (...names) => ({ callFrames: names.map(frameNamed) });

// A worker request as Tab keeps it, with the fields the record reads. Unlisted fields take the values of a request that
// has not answered.
const workerRequest = (fields) => ({
  method: 'GET', status: null, failed: null, failedAt: null, finishAt: null, bytes: 0, path: 'other',
  initiatorFunction: null, tab: SERVICE_WORKER_RECORD, ...fields,
});

test('a worker transfer takes the path tag of its outermost product function', () => {
  assert.equal(workerPathOf({ stack: stackOf('installFetch', 'warmShell') }), 'warm');
  assert.equal(workerPathOf({ stack: stackOf('installFetch', 'storeOnDemandFiles') }), 'install');
  assert.equal(workerPathOf({ stack: stackOf('fetchStaleNavigation', 'answerShell') }), 'navigationFallback');
  assert.equal(workerPathOf({ stack: stackOf('answerFile') }), 'answerFile');
  assert.equal(workerPathOf({ stack: stackOf('networkAnswer', 'answerCopy') }), 'refresh');
});

test('a transfer is classed by its innermost frame: the install initiator is the function both installs call', () => {
  assert.equal(initiatorFunctionOf({ stack: stackOf('installFetch', 'warmShell') }), 'installFetch');
  assert.equal(initiatorFunctionOf({ stack: stackOf('installFetch', 'storeOnDemandFiles') }), 'installFetch');
  assert.equal(
    initiatorFunctionOf({ stack: stackOf('warmShell') }),
    'warmShell',
    'the innermost frame, not the caller',
  );
  assert.equal(initiatorFunctionOf({ stack: { callFrames: [frameNamed('')], parent: stackOf('installFetch') } }), null);
  assert.equal(initiatorFunctionOf({ type: 'parser', url: 'x' }), null);
  assert.equal(initiatorFunctionOf(undefined), null);
});

test('the install initiator names the function both installs call', () => {
  const worker = readFileSync(WORKER_SHELL, 'utf8');
  assert.match(worker, new RegExp(`async function ${INSTALL_INITIATOR}\\(`));
  const callers = [...worker.matchAll(new RegExp(`${INSTALL_INITIATOR}\\(`, 'g'))].length - 1;
  assert.equal(callers, 2, `${INSTALL_INITIATOR} has ${callers} callers, not fetchShellAnswer and storeOnDemandFiles`);
});

test('a transfer with no stack is no-stack, and a stack that names no table function is other', () => {
  assert.equal(workerPathOf({}), 'no-stack');
  assert.equal(workerPathOf(undefined), 'no-stack');
  assert.equal(workerPathOf({ stack: stackOf('installFetch') }), 'other');
});

test('the async parents of a stack count as its outer frames', () => {
  const initiator = { stack: { callFrames: [frameNamed('installFetch')], parent: stackOf('warmShell') } };
  assert.equal(workerPathOf(initiator), 'warm');
});

test('the path table names functions the product worker defines, and the warm event the page dispatches', () => {
  const worker = readFileSync(WORKER_SHELL, 'utf8');
  for (const [name, tag] of WORKER_PATH_FUNCTIONS) {
    assert.match(worker, new RegExp(`function ${name}\\(`), `${name} is not a function of the product worker`);
    assert.ok(WORKER_PATH_TAGS.has(tag), `${tag} is not a closed path tag`);
  }
  assert.ok(
    readFileSync(PAGE_SHELL, 'utf8').includes(OFFLINE_SHELL_WARM_EVENT),
    'the page no longer dispatches the warm event',
  );
});

test('a worker version names its install and its activate at its first installing and activating status', () => {
  const versionUpdate = (versions) => ({ method: 'ServiceWorker.workerVersionUpdated', params: { versions } });
  assert.deepEqual(
    lifecycleOf(versionUpdate([{ versionId: '1', status: 'installing' }, { versionId: '2', status: 'new' }])),
    [{ versionId: '1', event: 'install' }],
  );
  assert.deepEqual(
    lifecycleOf(versionUpdate([{ versionId: '1', status: 'activating' }])),
    [{ versionId: '1', event: 'activate' }],
  );
  assert.deepEqual(lifecycleOf({ method: 'Target.targetCreated', params: {} }), []);
});

test('the warm init script reports the warm through the page report binding, with the page clock', () => {
  const reports = [];
  const listeners = new Map();
  const page = {
    document: { addEventListener: (type, listener) => listeners.set(type, listener) },
    [PAGE_REPORT_BINDING]: (json) => reports.push(json),
  };
  vm.runInNewContext(workerWarmInit(PAGE_REPORT_BINDING), { ...page, window: page });
  listeners.get(OFFLINE_SHELL_WARM_EVENT)({ detail: { stored: true } });
  assert.deepEqual(
    reports.map((json) => JSON.parse(json)).map(({ kind, stored }) => ({ kind, stored })),
    [{ kind: 'warm', stored: true }],
  );
});

test('the worker lists hold each transfer by its route template and path, and each lifecycle event by its time', () => {
  const requests = new Map([
    ['warm', workerRequest({
      url: PAGE_URL, startAt: 1100, finishAt: 1260, bytes: 160, status: 200, path: 'warm',
      initiatorFunction: INSTALL_INITIATOR,
    })],
    ['static', workerRequest({
      url: `${ORIGIN}/static/js/a/b.js?v=synthetic`, startAt: 900, status: 200, path: 'answerFile',
    })],
    ['install-abort', workerRequest({
      url: `${ORIGIN}/static/js/c.js?v=synthetic`, startAt: 1200, failed: 'net::ERR_ABORTED', failedAt: 1230,
      path: 'install', initiatorFunction: INSTALL_INITIATOR,
    })],
    ['install-reset', workerRequest({
      url: `${ORIGIN}/static/js/d.js?v=synthetic`, startAt: 1210, failed: 'net::ERR_CONNECTION_RESET', failedAt: 1215,
      path: 'install', initiatorFunction: INSTALL_INITIATOR,
    })],
    ['refresh-abort', workerRequest({
      url: `${ORIGIN}/static/js/e.js?v=synthetic`, startAt: 1220, failed: 'net::ERR_ABORTED', failedAt: 1225,
      path: 'refresh',
    })],
  ]);
  const worker = { name: SERVICE_WORKER_RECORD, requests, chunkBytes: new Map([['static', 100]]), reports: [] };
  const page = { name: 'visible', requests: new Map(), reports: [{ kind: 'warm', at: 1500, stored: true }] };
  const context = {
    ...contextOf([page, worker]),
    lifecycle: [
      { at: 1050, event: 'install' },
      { at: 1080, event: 'activate' },
      { at: 1300, event: 'worker-restart' },
    ],
  };
  const tab = SERVICE_WORKER_RECORD;
  assert.deepEqual(workerRecordFields(context, WINDOW_START), {
    workerTransfers: [
      {
        startMs: 100,
        endMs: 260,
        bytes: 160,
        status: 200,
        route: 'GET /?{param}',
        urlKey: exactUrlKey('GET', PAGE_URL),
        path: 'warm',
        initiatorFunction: INSTALL_INITIATOR,
        tab,
      },
      {
        startMs: -100,
        endMs: null,
        bytes: 100,
        status: 200,
        route: 'GET /{id}/{id}/{id}/{id}?{param}',
        urlKey: exactUrlKey('GET', `${ORIGIN}/static/js/a/b.js?v=synthetic`),
        path: 'answerFile',
        initiatorFunction: null,
        tab,
      },
      {
        startMs: 200,
        endMs: 230,
        bytes: 0,
        status: null,
        route: 'GET /{id}/{id}/{id}?{param}',
        urlKey: exactUrlKey('GET', `${ORIGIN}/static/js/c.js?v=synthetic`),
        path: 'install',
        initiatorFunction: INSTALL_INITIATOR,
        tab,
      },
      {
        startMs: 210,
        endMs: 215,
        bytes: 0,
        status: null,
        route: 'GET /{id}/{id}/{id}?{param}',
        urlKey: exactUrlKey('GET', `${ORIGIN}/static/js/d.js?v=synthetic`),
        path: 'install',
        initiatorFunction: INSTALL_INITIATOR,
        tab,
      },
      {
        startMs: 220,
        endMs: 225,
        bytes: 0,
        status: null,
        route: 'GET /{id}/{id}/{id}?{param}',
        urlKey: exactUrlKey('GET', `${ORIGIN}/static/js/e.js?v=synthetic`),
        path: 'refresh',
        initiatorFunction: null,
        tab,
      },
    ],
    workerRequestSummary: [
      { route: 'GET /?{param}', bytes: 160 },
      { route: 'GET /{id}/{id}/{id}/{id}?{param}', bytes: 100 },
      { route: 'GET /{id}/{id}/{id}?{param}', bytes: 0 },
      { route: 'GET /{id}/{id}/{id}?{param}', bytes: 0 },
      { route: 'GET /{id}/{id}/{id}?{param}', bytes: 0 },
    ],
    workerLifecycle: [
      { atMs: 50, event: 'install' },
      { atMs: 80, event: 'activate' },
      { atMs: 230, event: 'abort' },
      { atMs: 300, event: 'worker-restart' },
      { atMs: 500, event: 'warm' },
    ],
  });
});

test('the serialized worker lists hold no token, session id, URL value, body, credential or stack', () => {
  const worker = {
    name: SERVICE_WORKER_RECORD,
    requests: new Map([['warm', workerRequest({
      url: PAGE_URL, startAt: 1100, finishAt: 1160, bytes: 160, status: 200, path: 'warm',
    })]]),
    chunkBytes: new Map(),
    reports: [],
  };
  const context = { ...contextOf([worker]), lifecycle: [{ at: 1050, event: 'install' }] };
  const record = workerRecordFields(context, WINDOW_START);
  const text = JSON.stringify(record);
  for (const forbidden of [
    'token=', UUID, SYNTHETIC_ACCESS_KEY, 'Bearer', 'eyJ', 'http', 'postData', 'body', 'callFrames', '"url"',
  ]) {
    assert.equal(text.includes(forbidden), false, `the serialized record holds ${forbidden}`);
  }
  for (const row of record.workerTransfers) {
    assert.deepEqual(Object.keys(row), [
      'startMs', 'endMs', 'bytes', 'status', 'route', 'urlKey', 'path', 'initiatorFunction', 'tab',
    ]);
    assert.match(row.route, /^(GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS|unknown|WS) \//);
    assert.match(row.urlKey, /^[0-9a-f]{64}$/);
    assert.ok(WORKER_PATH_TAGS.has(row.path), `${row.path} is not a closed path tag`);
  }
  for (const row of record.workerLifecycle) {
    assert.deepEqual(Object.keys(row), ['atMs', 'event']);
    assert.ok(LIFECYCLE_EVENTS.has(row.event), `${row.event} is not a closed event`);
  }
});

test('the request summary lists each transfer by its route and bytes, largest first', () => {
  const requests = new Map([
    ['small', workerRequest({
      url: `${ORIGIN}/static/js/a.js?v=synthetic`, startAt: 1100, finishAt: 1150, bytes: 40, status: 200,
      path: 'answerFile',
    })],
    ['large', workerRequest({
      url: `${ORIGIN}/static/js/b/c.js?v=synthetic`, startAt: 1120, finishAt: 1200, bytes: 300, status: 200,
      path: 'answerFile',
    })],
  ]);
  const worker = { name: SERVICE_WORKER_RECORD, requests, chunkBytes: new Map(), reports: [] };
  const record = workerRecordFields({ ...contextOf([worker]), lifecycle: [] }, WINDOW_START);
  assert.deepEqual(record.workerRequestSummary, [
    { route: 'GET /{id}/{id}/{id}/{id}?{param}', bytes: 300 },
    { route: 'GET /{id}/{id}/{id}?{param}', bytes: 40 },
  ]);
  const summed = (entries) => entries.reduce((total, { bytes }) => total + bytes, 0);
  assert.equal(summed(record.workerRequestSummary), summed(record.workerTransfers));
  assert.equal(JSON.stringify(record.workerRequestSummary).includes('synthetic'), false);
});

test('a worker request with no URL or no byte count stops the record, and the error names the request', () => {
  const cases = [
    [new Map([['no-url-request', workerRequest({
      url: undefined, startAt: 1100, finishAt: 1150, bytes: 40, status: 200, path: 'answerFile',
    })]]), 'no-url-request', 'no URL'],
    [new Map([['no-bytes-request', workerRequest({
      url: `${ORIGIN}/static/js/a.js?v=synthetic`, startAt: 1100, finishAt: 1150, bytes: undefined, status: 200,
      path: 'answerFile',
    })]]), 'no-bytes-request', 'no byte count'],
  ];
  for (const [requests, requestId, reason] of cases) {
    const worker = { name: SERVICE_WORKER_RECORD, requests, chunkBytes: new Map(), reports: [] };
    assert.throws(() => workerRecordFields({ ...contextOf([worker]), lifecycle: [] }, WINDOW_START), (error) => {
      assert.ok(error.message.includes(requestId), error.message);
      assert.ok(error.message.includes(reason), error.message);
      return true;
    });
  }
});

test('redactTokenText writes the value of each token parameter as REDACTED and keeps the rest of the URL', () => {
  assert.equal(
    redactTokenText(`wss://front.test/ws/sessions/${UUID}?token=${SYNTHETIC_ACCESS_KEY}`),
    `wss://front.test/ws/sessions/${UUID}?token=REDACTED`,
  );
  assert.equal(redactTokenText(`${PAGE_URL}&token=abc&v=2`), `${PAGE_URL}&token=REDACTED&v=2`);
  assert.equal(redactTokenText(PAGE_URL), PAGE_URL);
});

test('a stored trace request keeps the keys it had, so the worker tag and the failure time stay out of it', () => {
  const tab = new Tab('visible', null, () => contextOf([]));
  tab.requests.set('doc', workerRequest({
    url: PAGE_URL, startAt: 10, finishAt: 20, bytes: 5, status: 200, path: 'warm',
  }));
  const [request] = tab.traceFrom(0).requests;
  assert.deepEqual(Object.keys(request), [
    'id', 'url', 'type', 'initiator', 'initiatorUrl', 'connectionId', 'fromServiceWorker', 'fromDiskCache',
    'status', 'wireStatus', 'failed', 'startMs', 'finishMs', 'bytes',
  ]);
});

test('a failed worker request keeps the time it failed, and the path of its initiator', () => {
  const worker = new Tab(SERVICE_WORKER_RECORD, null, () => contextOf([]));
  const initiator = { stack: stackOf('warmShell') };
  worker.handle({
    method: 'Network.requestWillBeSent',
    params: { requestId: 'r', request: { url: PAGE_URL, method: 'GET' }, type: 'Fetch', initiator },
  }, new Map());
  const before = Date.now();
  const failure = { requestId: 'r', errorText: 'net::ERR_ABORTED' };
  worker.handle({ method: 'Network.loadingFailed', params: failure }, new Map());
  const after = Date.now();
  const request = worker.requests.get('r');
  assert.equal(request.path, 'warm');
  assert.ok(request.failedAt >= before && request.failedAt <= after, 'failedAt is the time the failure arrived');
});

const WORKER_SESSION = 'worker-session';

// A browser that records each command it is sent as {target, method, params}, where `target` is `browser` or the
// session the command went to. It answers the worker's attach with a session, delivers each message to the listener
// the tabs register, and gives each page it opens a session of its own (`page-1`, `page-2`, ...).
function recordingBrowser() {
  const sent = [];
  let listener = null;
  let pages = 0;
  const browser = {
    send: async (method, params) => {
      sent.push({ target: 'browser', method, params });
      return method === 'Target.attachToTarget' ? { sessionId: WORKER_SESSION } : {};
    },
    sendTo: async (sessionId, method, params) => {
      sent.push({ target: sessionId, method, params });
      return {};
    },
    onMessage: (registered) => {
      listener = registered;
    },
    newPage: async () => {
      pages += 1;
      const sessionId = `page-${pages}`;
      return {
        targetId: sessionId,
        sessionId,
        send: async (method, params) => {
          sent.push({ target: sessionId, method, params });
          return {};
        },
        evaluate: async (expression) => pageAnswer(expression),
      };
    },
  };
  return { sent, browser, deliver: (message) => listener(message) };
}

const workerVersionUpdated = (versions) => ({ method: 'ServiceWorker.workerVersionUpdated', params: { versions } });
const serviceWorkerTargetCreated = () => ({
  method: 'Target.targetCreated',
  params: { targetInfo: { type: 'service_worker', url: `${ORIGIN}/sw.js`, targetId: 'worker-target' } },
});

test('with the worker record off, the browser gets no ServiceWorker command and the tabs keep no lifecycle', () => {
  const { sent, browser, deliver } = recordingBrowser();
  const tabs = new Tabs({ browser, assets: new Map(), accessKey: 'k', origin: ORIGIN, cdn: 'link' });
  deliver(workerVersionUpdated([{ versionId: '1', status: 'installing' }]));
  deliver(serviceWorkerTargetCreated());
  deliver(serviceWorkerTargetCreated());
  assert.equal(sent.some(({ method }) => method.startsWith('ServiceWorker.')), false);
  assert.deepEqual(tabs.recordContext().lifecycle, []);
});

test('with the worker record on, the first tab enables ServiceWorker and keeps each lifecycle event once', async () => {
  const { sent, browser, deliver } = recordingBrowser();
  const tabs = new Tabs({
    browser, assets: new Map(), accessKey: 'k', origin: ORIGIN, cdn: 'link', enableWorkerTransferRecord: true,
  });
  await tabs.open('visible');
  assert.ok(
    sent.some(({ target, method }) => target === 'page-1' && method === 'ServiceWorker.enable'),
    'ServiceWorker.enable is sent on the first tab\'s page session',
  );
  // The lifecycle events arrive on the page session that enabled the domain.
  const onFirstTab = (message) => ({ ...message, sessionId: 'page-1' });
  deliver(onFirstTab(workerVersionUpdated([{ versionId: '1', status: 'installing' }])));
  deliver(onFirstTab(workerVersionUpdated([
    { versionId: '1', status: 'installing' }, { versionId: '1', status: 'installed' },
  ])));
  deliver(onFirstTab(workerVersionUpdated([{ versionId: '1', status: 'activating' }])));
  deliver(serviceWorkerTargetCreated());
  deliver(serviceWorkerTargetCreated());
  assert.deepEqual(
    tabs.recordContext().lifecycle.map(({ event }) => event),
    ['install', 'activate', 'worker-restart'],
  );
});

const KEY_QUERY = `token=${SYNTHETIC_ACCESS_KEY}`;
const settle = () => new Promise((resolve) => setImmediate(resolve));

// One window's events as Chrome sends them through the browser: a page with its requests, a socket, a request that a
// network change failed and a response with no request entry; and the worker's warm, a POST, and an install transfer
// that is aborted. The synthetic fixture puts the access key in every URL field that a stored trace keeps, so the
// redaction is checked on each of them.
// The fake browser and the tabs of one window's fixture, once the worker's target has attached.
async function openWindowTabs(TabsClass, enableWorkerTransferRecord) {
  const fake = recordingBrowser();
  const tabs = new TabsClass({
    browser: fake.browser,
    assets: new Map(),
    accessKey: SYNTHETIC_ACCESS_KEY,
    origin: ORIGIN,
    cdn: 'link',
    enableWorkerTransferRecord,
  });
  const tab = await tabs.open('visible');
  fake.deliver(serviceWorkerTargetCreated());
  await settle();
  return { fake, tabs, tab };
}

// One window's events as Chrome sends them through the browser, in order. `tick` runs before each event.
async function deliverWindowEvents({ fake, tab }, tick = () => {}) {
  const onPage = (message) => {
    tick();
    fake.deliver({ ...message, sessionId: tab.page.sessionId });
  };
  const onWorker = (message) => {
    tick();
    fake.deliver({ ...message, sessionId: WORKER_SESSION });
  };
  tick();
  fake.deliver({
    ...workerVersionUpdated([{ versionId: '1', status: 'installing' }]),
    sessionId: tab.page.sessionId,
  });
  onPage({ method: 'Page.frameNavigated', params: { frame: { url: PAGE_URL, loaderId: 'L1' } } });
  onPage({
    method: 'Network.requestWillBeSent',
    params: {
      requestId: 'doc',
      loaderId: 'L1',
      type: 'Document',
      request: { url: PAGE_URL, method: 'GET' },
      initiator: { type: 'other' },
    },
  });
  onPage({
    method: 'Network.requestWillBeSent',
    params: {
      requestId: 'api',
      loaderId: 'L1',
      type: 'XHR',
      request: { url: `${ORIGIN}/api/sessions/${UUID}/bootstrap?${KEY_QUERY}`, method: 'GET' },
      initiator: { type: 'script', url: `${ORIGIN}/static/js/app.js?${KEY_QUERY}` },
    },
  });
  onPage({ method: 'Network.responseReceived', params: { requestId: 'api', type: 'XHR', response: { status: 200 } } });
  onPage({ method: 'Network.dataReceived', params: { requestId: 'api', encodedDataLength: 120 } });
  onPage({ method: 'Network.loadingFinished', params: { requestId: 'api', encodedDataLength: 300 } });
  onPage({
    method: 'Network.webSocketCreated',
    params: { requestId: 'ws', url: `wss://front.test/ws/sessions/${UUID}?${KEY_QUERY}` },
  });
  onPage({
    method: 'Network.requestWillBeSent',
    params: {
      requestId: 'net',
      loaderId: 'L1',
      type: 'XHR',
      request: { url: `${ORIGIN}/api/x?${KEY_QUERY}`, method: 'GET' },
      initiator: { type: 'other' },
    },
  });
  onPage({ method: 'Network.loadingFailed', params: { requestId: 'net', errorText: NETWORK_CHANGED_ERROR } });
  onPage({
    method: 'Network.responseReceived',
    params: {
      requestId: 'late',
      type: 'Fetch',
      response: { url: `${ORIGIN}/static/js/c.js?v=1&${KEY_QUERY}`, status: 200 },
    },
  });
  onWorker({
    method: 'Network.requestWillBeSent',
    params: {
      requestId: 'warm',
      request: { url: PAGE_URL, method: 'GET' },
      type: 'Fetch',
      initiator: { type: 'script', stack: stackOf('installFetch', 'warmShell') },
    },
  });
  onWorker({ method: 'Network.responseReceived', params: { requestId: 'warm', response: { status: 200 } } });
  onWorker({ method: 'Network.dataReceived', params: { requestId: 'warm', encodedDataLength: 100 } });
  onWorker({ method: 'Network.loadingFinished', params: { requestId: 'warm', encodedDataLength: 160 } });
  onWorker({
    method: 'Network.requestWillBeSent',
    params: {
      requestId: 'post',
      request: { url: `${ORIGIN}/api/client-events`, method: 'POST' },
      type: 'Fetch',
      initiator: { type: 'other' },
    },
  });
  onWorker({
    method: 'Network.requestWillBeSent',
    params: {
      requestId: 'install-abort',
      request: { url: `${ORIGIN}/static/js/d.js?v=1`, method: 'GET' },
      type: 'Fetch',
      initiator: { type: 'script', stack: stackOf('installFetch', 'storeOnDemandFiles') },
    },
  });
  onWorker({ method: 'Network.loadingFailed', params: { requestId: 'install-abort', errorText: 'net::ERR_ABORTED' } });
}

async function captureWindow(enableWorkerTransferRecord) {
  const fixture = await openWindowTabs(Tabs, enableWorkerTransferRecord);
  await deliverWindowEvents(fixture);
  return { tabs: fixture.tabs, tab: fixture.tab };
}

test('a stored trace keeps each URL and writes only its token value as REDACTED, from the browser events', async () => {
  const { tabs, tab } = await captureWindow(false);
  const trace = tab.traceFrom(0);
  const api = trace.requests.find((request) => request.id === 'api');
  assert.equal(api.url, `${ORIGIN}/api/sessions/${UUID}/bootstrap?token=REDACTED`);
  assert.equal(api.initiatorUrl, `${ORIGIN}/static/js/app.js?token=REDACTED`);
  assert.deepEqual(trace.sockets.map(({ url }) => url), [`wss://front.test/ws/sessions/${UUID}?token=REDACTED`]);
  assert.equal(tab.unmatchedResponses.get('late').url, `${ORIGIN}/static/js/c.js?v=1&token=REDACTED`);
  assert.deepEqual(tab.networkChanged.map(({ url }) => url), [`${ORIGIN}/api/x?token=REDACTED`]);
  assert.deepEqual(
    tabs.failures().filter(({ source }) => source === 'visible').map(({ url }) => url),
    [`${ORIGIN}/api/x?token=REDACTED`],
  );
});

test('with the worker record on, a window holds its transfers and lifecycle, from the capture path', async () => {
  const { tabs } = await captureWindow(true);
  const record = workerRecordFields(tabs.recordContext(), 0);
  assert.deepEqual(Object.keys(record), ['workerTransfers', 'workerRequestSummary', 'workerLifecycle']);
  // The POST takes its method from the browser's request, and the install transfer its path from its stack.
  assert.deepEqual(record.workerTransfers.map(({ route, path, status, bytes }) => [route, path, status, bytes]), [
    ['GET /?{param}', 'warm', 200, 160],
    ['POST /api/client-events', 'no-stack', null, 0],
    ['GET /{id}/{id}/{id}?{param}', 'install', null, 0],
  ]);
  for (const row of record.workerTransfers) {
    assert.deepEqual(Object.keys(row), [
      'startMs', 'endMs', 'bytes', 'status', 'route', 'urlKey', 'path', 'initiatorFunction', 'tab',
    ]);
    assert.ok(WORKER_PATH_TAGS.has(row.path), `${row.path} is not a closed path tag`);
  }
  assert.deepEqual(record.workerLifecycle.map(({ event }) => event), ['install', 'abort']);
  for (const row of record.workerLifecycle) {
    assert.deepEqual(Object.keys(row), ['atMs', 'event']);
  }
});

test('the serialized capture holds no access key, no session id in the worker record, and no body', async () => {
  const { tabs, tab } = await captureWindow(true);
  const recordText = JSON.stringify(workerRecordFields(tabs.recordContext(), 0));
  for (const forbidden of [UUID, SYNTHETIC_ACCESS_KEY, 'token=', 'Bearer', 'postData', 'body', 'callFrames', 'http']) {
    assert.equal(recordText.includes(forbidden), false, `the worker record holds ${forbidden}`);
  }
  const traceText = JSON.stringify({
    trace: tab.traceFrom(0),
    workers: tabs.workerTrace(0),
    failures: tabs.failures(),
    networkChanged: tab.networkChanged,
    navigations: tab.navigations,
    unmatched: [...tab.unmatchedResponses.values()],
  });
  assert.equal(traceText.includes(SYNTHETIC_ACCESS_KEY), false, 'a stored trace holds the access key');
  assert.equal(/token=(?!REDACTED)/.test(traceText), false, 'a stored trace holds a token value other than the marker');
});

test('the readers of a stored trace read the URLs the new code writes', async () => {
  const { tabs, tab } = await captureWindow(false);
  // foryou.mjs: a worker document request is found by the session id that ends its URL.
  const documentPattern = new RegExp(`\\?session=${UUID}$`);
  const workerRequests = tabs.workerTrace(0);
  assert.equal(openDocumentPath({ documentBytes: 0, workerRequests, documentPattern, report: null }), 'network');
  // open.mjs: a request that a network change dropped is named by its path and query, without the token value.
  const cause = hostInterference({ openInHoldMs: null, networkChanged: tab.networkChanged, navigationError: null });
  assert.match(cause, /\/api\/x\?token=REDACTED/);
  // scenarios.mjs (lines 715 to 905) and restart.mjs match a socket by its session id, and scenarios.mjs:916 parses the
  // session id from its path: the redaction keeps both.
  assert.deepEqual(tab.sockets.map(({ url }) => decodeURIComponent(/\/ws\/sessions\/([^/?]+)/.exec(url)[1])), [UUID]);
  // tabs.mjs requestPathCounts (read by foryou.mjs:71 and scenarios.mjs:480) parses each request URL.
  assert.deepEqual(tab.requestPathCounts(new RegExp(`/api/sessions/${UUID}/bootstrap`), 0, Infinity), {
    [`/api/sessions/${UUID}/bootstrap`]: 1,
  });
  // scenarios.mjs traceInWindow reads the page trace and the worker's requests by time.
  const pageWindow = traceInWindow(tab.traceFrom(0), tabs.workerTrace(0), Infinity);
  assert.ok(pageWindow.requests.some(({ id }) => id === 'api'), 'traceInWindow drops the bootstrap request');
  // foryou-shots.mjs:30 isBackgroundShotRequest, used by waitIdle at foryou-shots.mjs:85 and :107, matches a path and
  // the `?` that follows it. The redaction keeps both, so the filter reads each URL as it reads the raw one.
  const shotIdleFilter = shotIdleFilterOf();
  const urls = [`${ORIGIN}/api/sessions/status?${KEY_QUERY}`, `${ORIGIN}/favicon.ico?${KEY_QUERY}`,
    `${ORIGIN}/api/x?${KEY_QUERY}`];
  for (const url of urls) {
    assert.equal(
      shotIdleFilter.test(redactTokenText(url)),
      shotIdleFilter.test(url),
      `the filter reads ${url} differently once redacted`,
    );
  }
  assert.equal(shotIdleFilter.test(redactTokenText(`${ORIGIN}/api/sessions/status?${KEY_QUERY}`)), true);
});

// foryou-shots.mjs keeps its idle filter unexported, so the check reads that regex literal from the module source.
function shotIdleFilterOf() {
  const source = readFileSync(new URL('./foryou-shots.mjs', import.meta.url), 'utf8');
  const match = /^const SHOT_IDLE_IGNORE_RE = (\/.*\/);$/m.exec(source);
  assert.ok(match, 'foryou-shots.mjs holds no SHOT_IDLE_IGNORE_RE literal');
  return vm.runInNewContext(match[1]);
}

// The fake Chrome that withBackground's link runs on. It answers each command the link and the scenario's background
// steps send, and records each one as {target, method, params}, where `target` is `browser` or the session the command
// went to. Its pages are page-1, page-2 and so on, in the order they open.
// The value a page answers for one DOM expression the bench evaluates: the chat is loaded, the other tabs are
// hidden, and the sidebar probe has counted some repaints.
function pageAnswer(expression) {
  if (expression.includes('readyState')) {
    return true;
  }
  if (expression.includes('visibilityState')) {
    return 'hidden';
  }
  if (expression.includes('__pnSidebarProbe')) {
    return { repaints: 4, restarts: 1 };
  }
  return undefined;
}

function fakeChrome() {
  const sent = [];
  let pages = 0;
  const browser = {
    version: 'fake',
    send: async (method, params) => {
      sent.push({ target: 'browser', method, params });
      return method === 'Target.attachToTarget' ? { sessionId: WORKER_SESSION } : {};
    },
    sendTo: async (sessionId, method, params) => {
      sent.push({ target: sessionId, method, params });
      return {};
    },
    onMessage: () => {},
    newPage: async () => {
      pages += 1;
      const sessionId = `page-${pages}`;
      return {
        targetId: sessionId,
        sessionId,
        send: async (method, params) => {
          sent.push({ target: sessionId, method, params });
          return {};
        },
        evaluate: async (expression) => pageAnswer(expression),
      };
    },
    activate: async (page) => {
      sent.push({ target: 'browser', method: 'Target.activateTarget', params: { targetId: page.targetId } });
    },
    close: async () => {},
    shutdown: async () => {},
  };
  return { sent, launch: async () => browser };
}

// The bench API the background steps call. Their churn loops only need each call to answer.
function fakeApi() {
  let triggers = 0;
  return {
    accessKey: SYNTHETIC_ACCESS_KEY,
    json: async () => ({}),
    sendMessage: async () => 1,
    cancelRuns: async () => {},
    scheduleTrigger: async () => {
      triggers += 1;
      return `trigger-${triggers}`;
    },
    cancelTrigger: async () => {},
  };
}

// The scenario context withBackground reads: the bench API, the sessions it names, and the switch that Tabs reads.
function linkContext(runDir, enableWorkerTransferRecord) {
  return {
    api: fakeApi(),
    runDir,
    frontPort: 1,
    trustedSpki: null,
    origin: ORIGIN,
    assets: new Map(),
    enableWorkerTransferRecord,
    sessions: {
      open: { id: 'open-session' },
      background: { id: 'background-session' },
      churn: { id: 'churn-session' },
    },
  };
}

const isWarmScript = ({ method, params }) =>
  method === 'Page.addScriptToEvaluateOnNewDocument' && params.source.includes(OFFLINE_SHELL_WARM_EVENT);

// The commands that scenario 1's background link sends, through withBackground and withLink. The body does nothing:
// the commands are the subject, and they are all sent before the body runs. `enableWorkerTransferRecord` is the bench
// flag that scenario 1's rep passes (backgroundRep). The link sleeps through its warm-up on the mocked clock, which
// the loop advances in steps, so the test takes no real time.
async function backgroundCommandsWith(t, enableWorkerTransferRecord) {
  const runDir = mkdtempSync(path.join(os.tmpdir(), 'worker-record-link-'));
  t.after(() => rmSync(runDir, { recursive: true, force: true }));
  const chrome = fakeChrome();
  t.mock.timers.enable({ apis: ['setTimeout'] });
  let ended = false;
  const link = withBackground(linkContext(runDir, enableWorkerTransferRecord), {
    label: 'background',
    filter: null,
    renamed: null,
    workerRecord: enableWorkerTransferRecord,
    launch: chrome.launch,
  }, async () => {}).finally(() => {
    ended = true;
  });
  for (let step = 0; !ended; step += 1) {
    assert.ok(step < 1000, 'the background link does not end under the mocked clock');
    await settle();
    t.mock.timers.tick(1000);
  }
  await link;
  return chrome.sent;
}

test('A3: with the worker record off, withBackground sends no ServiceWorker, binding or warm script', async (t) => {
  const sent = await backgroundCommandsWith(t, false);
  assert.equal(sent.some(({ method }) => method === 'ServiceWorker.enable'), false);
  assert.equal(sent.some(({ method }) => method === 'Runtime.addBinding'), false);
  assert.equal(sent.some(isWarmScript), false);
});

test('A3: with the worker record on, each command goes once, the warm script only to the visible tab', async (t) => {
  const sent = await backgroundCommandsWith(t, true);
  const targetsOf = (predicate) => sent.filter(predicate).map(({ target }) => target);
  assert.deepEqual(targetsOf(({ method }) => method === 'ServiceWorker.enable'), ['page-1']);
  assert.deepEqual(targetsOf(({ method }) => method === 'Runtime.addBinding'), ['page-1']);
  assert.deepEqual(targetsOf(isWarmScript), ['page-1']);
});

test('A3: a link that keeps no worker lists sends no ServiceWorker command, even with the switch on', async (t) => {
  const runDir = mkdtempSync(path.join(os.tmpdir(), 'worker-record-plain-'));
  t.after(() => rmSync(runDir, { recursive: true, force: true }));
  const chrome = fakeChrome();
  await withLink(linkContext(runDir, true), 'plain', ['visible'], async () => {}, null, { launch: chrome.launch });
  assert.equal(chrome.sent.some(({ method }) => method === 'ServiceWorker.enable'), false);
});

const CLOCK_START = 1000000;
const TICK_MS = 7;
const SENT_BYTES = 3000;

// A proxy whose sent bytes the test adds when it chooses; its span reads them as the proxy's bytesBetween does.
function countingProxy() {
  const sent = [];
  return {
    tunnels: () => [],
    bytesBetween: (dirName, fromMs, toMs) => {
      assert.equal(dirName, 'sent');
      return sent.filter(({ at }) => at >= fromMs && at <= toMs).reduce((total, { bytes }) => total + bytes, 0);
    },
    addSent: (bytes) => sent.push({ at: Date.now(), bytes }),
  };
}

// One measured window of `mod`, on a mocked clock. measureWindow's sleep is the window: the fixture's events arrive
// while it runs, TICK_MS apart, and the clock then moves to the window's length, so the rates and every timed number
// are exact.
async function measureFixtureWindow(t, mod, enableWorkerTransferRecord, workerRecord) {
  t.mock.timers.enable({ apis: ['Date', 'setTimeout'], now: CLOCK_START });
  try {
    const fixture = await openWindowTabs(mod.Tabs, enableWorkerTransferRecord);
    const proxy = countingProxy();
    const start = Date.now();
    const measuring = mod.measureWindow(proxy, fixture.tab, new Map([[UUID, 'open']]), workerRecord, CLOCK_START);
    await settle();
    await deliverWindowEvents(fixture, () => t.mock.timers.tick(TICK_MS));
    proxy.addSent(SENT_BYTES);
    t.mock.timers.tick(TASK_TREE_LOAD.windowMs - (Date.now() - start));
    return { fixture, measured: await measuring };
  } finally {
    t.mock.timers.reset();
  }
}

// The rep one window leaves: the measurement, and the stored traces, failure lists and unmatched responses.
function repOf({ fixture: { tabs, tab }, measured }) {
  return {
    measured,
    trace: tab.traceFrom(0),
    workers: tabs.workerTrace(0),
    failures: tabs.failures(),
    networkChanged: tab.networkChanged,
    navigations: tab.navigations,
    unmatched: [...tab.unmatchedResponses.values()],
  };
}

// The rep as text, so that equal reps give equal text: object keys sorted, array order kept, a string as JSON and every
// other leaf by String, which keeps NaN, undefined and null apart.
function canonicalJson(value) {
  if (Array.isArray(value)) {
    return `[${value.map(canonicalJson).join(',')}]`;
  }
  if (typeof value === 'object' && value !== null) {
    const members = Object.keys(value).sort().map((key) => `${JSON.stringify(key)}:${canonicalJson(value[key])}`);
    return `{${members.join(',')}}`;
  }
  return typeof value === 'string' ? JSON.stringify(value) : String(value);
}

// The SHA-256 of a rep's canonical text, in hex.
function repDigest(rep) {
  return createHash('sha256').update(canonicalJson(rep)).digest('hex');
}

// How many times `needle` occurs in the string leaves of `value`.
function occurrencesIn(value, needle) {
  if (typeof value === 'string') {
    return value.split(needle).length - 1;
  }
  if (typeof value !== 'object' || value === null) {
    return 0;
  }
  return Object.values(value).reduce((sum, child) => sum + occurrencesIn(child, needle), 0);
}

// The A1 constants: the digest of the flag-0 rep that this file's A1 fixture (measureFixtureWindow and repOf) gives,
// by repDigest, and the number of token values in it. The rep holds the background rows of the install-split-r1
// definition, so these constants pin that definition's rep; a change to the rep moves them.
const A1_DIGEST = '4d990d5b3dfaa6f1d50e7df0849ce8d9820fa091def2785237facd48ad433839';
const A1_TOKEN_COUNT = 7;

test('A1: at flag 0 the rep digests to the pinned rep, with each token value REDACTED', async (t) => {
  const rep = repOf(await measureFixtureWindow(t, { Tabs, measureWindow }, false, false));
  const digest = repDigest(rep);
  const tokenCount = occurrencesIn(rep, 'token=REDACTED');
  t.diagnostic(`flag-0 rep digest ${digest}, ${tokenCount} token values`);
  assert.equal(digest, A1_DIGEST, `A1 digest: flag-0 rep ${digest}, pinned ${A1_DIGEST}`);
  assert.equal(tokenCount, A1_TOKEN_COUNT, `A1 token count: flag-0 rep ${tokenCount}, pinned ${A1_TOKEN_COUNT}`);
});

test('A2: at flag 1 the window holds the three worker lists: nine transfer fields, two event fields', async (t) => {
  const { measured } = await measureFixtureWindow(t, { Tabs, measureWindow }, true, true);
  assert.deepEqual(
    Object.keys(measured).filter((key) => key.startsWith('worker')),
    ['workerTransfers', 'workerRequestSummary', 'workerLifecycle'],
  );
  assert.deepEqual(measured.workerTransfers.map(({ route, path, status, bytes }) => [route, path, status, bytes]), [
    ['GET /?{param}', 'warm', 200, 160],
    ['POST /api/client-events', 'no-stack', null, 0],
    ['GET /{id}/{id}/{id}?{param}', 'install', null, 0],
  ]);
  for (const row of measured.workerTransfers) {
    assert.deepEqual(Object.keys(row), [
      'startMs', 'endMs', 'bytes', 'status', 'route', 'urlKey', 'path', 'initiatorFunction', 'tab',
    ]);
    assert.ok(WORKER_PATH_TAGS.has(row.path), `${row.path} is not a closed path tag`);
  }
  assert.deepEqual(measured.workerLifecycle.map(({ event }) => event), ['install', 'abort']);
  for (const row of measured.workerLifecycle) {
    assert.deepEqual(Object.keys(row), ['atMs', 'event']);
    assert.ok(LIFECYCLE_EVENTS.has(row.event), `${row.event} is not a lifecycle event`);
  }
  // A4 on the record: no session id, access key, token, body or stack reaches the serialized worker lists.
  const recordText = JSON.stringify({ transfers: measured.workerTransfers, lifecycle: measured.workerLifecycle });
  for (const forbidden of [UUID, SYNTHETIC_ACCESS_KEY, 'token=', 'Bearer', 'postData', 'body', 'callFrames', 'http']) {
    assert.equal(recordText.includes(forbidden), false, `the worker lists hold ${forbidden}`);
  }
});

// The stream rep's five keys, which it returns with the worker record off.
const STREAM_KEYS = ['socketBytes', 'replyTextBytes', 'frameBreakdown', 'frameTexts', 'frameRouteSummary'];
const STREAM_REPLY_BYTES = 40;
// The worker's fetches of one load: two fetches of one exact URL, from the install and from the warm.
const STREAM_WORKER_REQUESTS = [
  {
    requestId: 'shell-install',
    url: `${ORIGIN}/static/js/app.js?v=1`,
    bytes: 300,
    stack: ['installFetch', 'storeOnDemandFiles'],
  },
  { requestId: 'shell-warm', url: `${ORIGIN}/static/js/app.js?v=1`, bytes: 300, stack: ['installFetch', 'warmShell'] },
];

// The fake Chrome that longStreamRep's link runs on, with the stream load's events. The page's socket opens with its
// navigation and finishes its catch-up then, and the worker's fetches are sent in the navigation too. The send's click
// delivers the reply's draft and its master_done. `workerRequests` are {requestId, url, bytes, stack}, where `stack`
// names the frames of the fetch, innermost first.
function streamChrome(workerRequests) {
  const sent = [];
  let listener = null;
  let pages = 0;
  const browser = {
    version: 'fake',
    send: async (method, params) => {
      sent.push({ target: 'browser', method, params });
      return method === 'Target.attachToTarget' ? { sessionId: WORKER_SESSION } : {};
    },
    sendTo: async (sessionId, method, params) => {
      sent.push({ target: sessionId, method, params });
      return {};
    },
    onMessage: (registered) => {
      listener = registered;
    },
    newPage: async () => {
      pages += 1;
      const sessionId = `page-${pages}`;
      // The worker attaches before the page's first command, so the fetches of the load reach the worker record.
      listener(serviceWorkerTargetCreated());
      await settle();
      const onPage = (message) => listener({ ...message, sessionId });
      const onWorker = (message) => listener({ ...message, sessionId: WORKER_SESSION });
      const socketFrame = (text) => ({
        method: 'Network.webSocketFrameReceived',
        params: { requestId: 'ws', response: { payloadData: text } },
      });
      return {
        targetId: sessionId,
        sessionId,
        send: async (method, params) => {
          sent.push({ target: sessionId, method, params });
          if (method === 'Page.navigate') {
            onPage({
              method: 'Network.webSocketCreated',
              params: { requestId: 'ws', url: `${ORIGIN}/ws/sessions/open-session` },
            });
            onPage(socketFrame('{"type":"catchup_complete"}'));
            for (const { requestId, url, bytes, stack } of workerRequests) {
              onWorker({
                method: 'Network.requestWillBeSent',
                params: {
                  requestId,
                  request: { url, method: 'GET' },
                  type: 'Fetch',
                  initiator: { type: 'script', stack: stackOf(...stack) },
                },
              });
              onWorker({ method: 'Network.responseReceived', params: { requestId, response: { status: 200 } } });
              onWorker({ method: 'Network.loadingFinished', params: { requestId, encodedDataLength: bytes } });
            }
          }
          return {};
        },
        evaluate: async (expression) => {
          if (!expression.includes('send-btn')) {
            return pageAnswer(expression);
          }
          // The send's click: the time it reports is the time of the reply's first frame. The turn-end notice comes
          // before master_done, as the page's count requires (turn-end-notice.mjs).
          const at = Date.now();
          onPage(socketFrame('{"type":"draft","text":"reply"}'));
          const notice = { type: 'message', message: { role: 'agent_message', content: 'Turn ended.' } };
          onPage(socketFrame(JSON.stringify(notice)));
          onPage(socketFrame('{"type":"master_done"}'));
          return at;
        },
      };
    },
    activate: async () => {},
    close: async () => {},
  };
  return { sent, launch: async () => browser };
}

// One stream rep on the fake Chrome, with the commands the browser received.
async function streamRepOn(t, enableWorkerTransferRecord, workerRequests = STREAM_WORKER_REQUESTS) {
  const runDir = mkdtempSync(path.join(os.tmpdir(), 'stream-rep-'));
  t.after(() => rmSync(runDir, { recursive: true, force: true }));
  const chrome = streamChrome(workerRequests);
  const context = { ...linkContext(runDir, enableWorkerTransferRecord), replyBytes: STREAM_REPLY_BYTES };
  const rep = await longStreamRep(context, 0, { launch: chrome.launch });
  return { rep, sent: chrome.sent };
}

test('the stream rep with the worker record off keeps its five keys and sends no worker command', async (t) => {
  const { rep, sent } = await streamRepOn(t, false);
  assert.deepEqual(Object.keys(rep), STREAM_KEYS);
  assert.equal(sent.some(({ method }) => method.startsWith('ServiceWorker.')), false);
  assert.equal(sent.some(({ method }) => method === 'Runtime.addBinding'), false);
  assert.equal(sent.some(isWarmScript), false);
});

test('the stream rep with the worker record on holds the worker lists, with urlKey and bytes per row', async (t) => {
  const { rep, sent } = await streamRepOn(t, true);
  assert.deepEqual(Object.keys(rep), [...STREAM_KEYS, 'workerTransfers', 'workerRequestSummary', 'workerLifecycle']);
  // The switch reaches the load as scenario 1's does: the worker enable, the report binding and the warm script, all on
  // the visible tab's page session.
  const targetsOf = (predicate) => sent.filter(predicate).map(({ target }) => target);
  assert.deepEqual(targetsOf(({ method }) => method === 'ServiceWorker.enable'), ['page-1']);
  assert.deepEqual(targetsOf(({ method }) => method === 'Runtime.addBinding'), ['page-1']);
  assert.deepEqual(targetsOf(isWarmScript), ['page-1']);
  assert.deepEqual(rep.workerTransfers.map(({ path }) => path), ['install', 'warm']);
  assert.deepEqual(rep.workerTransfers.map(({ bytes }) => bytes), [300, 300]);
  for (const row of rep.workerTransfers) {
    assert.deepEqual(Object.keys(row), [
      'startMs', 'endMs', 'bytes', 'status', 'route', 'urlKey', 'path', 'initiatorFunction', 'tab',
    ]);
    assert.match(row.urlKey, /^[0-9a-f]{64}$/);
  }
  // Both fetches are of one exact URL, so their rows repeat one key.
  assert.equal(rep.workerTransfers[0].urlKey, rep.workerTransfers[1].urlKey);
});

test('a stream load whose worker record holds no transfer row fails the rep', async (t) => {
  await assert.rejects(streamRepOn(t, true, []), /wrote no worker transfer rows/);
});
