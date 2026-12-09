// The status poll counting reads both servers' answers: the baseline's whole row map and the change's
// `{token, rows, gone}`. A mistake here dresses a wrong number as a measurement, so the counting is checked against
// synthetic poll records.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { chromeBinary } from './chrome.mjs';
import { heldBlackoutBody, heldNetLogPath, statusPollCounts, traceInWindow, withLink } from './scenarios.mjs';
import { Tab } from './tabs.mjs';

// The status poll counts check each unchanged body against the bench's access key, which the check reads from
// CHARLIEBOT_SERVE_AUTH_HEADER. The suite runs with a synthetic header.
process.env.CHARLIEBOT_SERVE_AUTH_HEADER = 'Authorization: Bearer synthetic-scenarios-access-key';

// The suite drives the Chrome that chrome-binary.mjs resolves. The check runs at load, so a missing Chrome exits here,
// before any test starts a server.
chromeBinary();

// A tab whose status polls are the given records, oldest first: `{url, status (200 or 304 as the page sees it),
// wireStatus, body}`.
function tabOf(records) {
  const requests = new Map();
  records.forEach((record, index) => {
    requests.set(String(index), {
      url: record.url,
      startAt: index,
      finishAt: index,
      bytes: record.bytes ?? 500,
      status: record.status,
      wireStatus: record.wireStatus,
      failed: null,
      body: record.body,
    });
  });
  return { requests };
}

const STATUS_URL = '/api/sessions/status?filter=all&ids=session-a';

test('a poll that finished after the window is not counted, and its unread body does not fail the window', () => {
  const body = JSON.stringify({'session-a': {has_running_tasks: false}});
  const tab = tabOf([
    {url: STATUS_URL, status: 200, wireStatus: 200, body},
    {url: STATUS_URL, status: 200, wireStatus: 200, body: null},
  ]);
  const counts = statusPollCounts(tab, 0, 0, 1);
  assert.equal(counts.answered200, 1, 'the poll that finished at 1 is outside the window ending at 0');
});

test('a poll that finished in the window with no body read fails the window', () => {
  const tab = tabOf([{url: STATUS_URL, status: 200, wireStatus: 200, body: null}]);
  assert.throws(() => statusPollCounts(tab, 0, 10, 1), /no body read for status poll/);
});

test('a whole-map answer that repeats the state it held counts as an unchanged 200', () => {
  const body = JSON.stringify({'session-a': {has_running_tasks: false}});
  const tab = tabOf([
    {url: STATUS_URL, status: 200, wireStatus: 200, body},
    {url: STATUS_URL, status: 200, wireStatus: 200, body},
    {url: STATUS_URL, status: 304, wireStatus: 304},
  ]);
  const counts = statusPollCounts(tab, 0, 10, 1);
  assert.equal(counts.answered200, 2);
  assert.equal(counts.answered304, 1);
  assert.equal(counts.firstBodies, 1, 'the first answer names a row set the tab held no state for');
  assert.equal(counts.unchangedBodies, 1, 'the second resent the state with no row changed');
  assert.deepEqual(counts.unchangedBodyTexts, [body], 'the unchanged answer keeps its body text');
  assert.equal(counts.changedBodies, 0);
});

test('a delta answer is applied to the state the tab held for its row set', () => {
  const tab = tabOf([
    {
      url: STATUS_URL,
      status: 200,
      wireStatus: 200,
      body: JSON.stringify({token: '1-7', rows: {'session-a': {has_running_tasks: false}}, gone: []}),
    },
    {
      url: `${STATUS_URL}&since=1-7`,
      status: 200,
      wireStatus: 200,
      body: JSON.stringify({token: '1-9', rows: {'session-a': {has_running_tasks: true}}, gone: []}),
    },
    {
      url: `${STATUS_URL}&since=1-9`,
      status: 200,
      wireStatus: 200,
      bytes: 320,
      body: JSON.stringify({token: '1-10', rows: {}, gone: []}),
    },
  ]);
  const counts = statusPollCounts(tab, 0, 10, 1);
  assert.equal(counts.firstBodies, 1);
  assert.equal(counts.changedBodies, 1, 'the second answer moved a row');
  assert.deepEqual(Object.keys(counts.changedFields), ['has_running_tasks']);
  assert.equal(counts.unchangedBodies, 1, 'an empty delta repeats the state, and the token alone is not a row change');
  assert.equal(counts.bytes200, 500, 'the median of the three answers, the token-carrying one included');
});

test('an id that leaves the set counts as a removed row', () => {
  const tab = tabOf([
    {
      url: STATUS_URL,
      status: 200,
      wireStatus: 200,
      body: JSON.stringify({
        token: '1-1',
        rows: {'session-a': {has_unread: false}, 'session-b': {has_unread: false}},
        gone: [],
      }),
    },
    {
      url: `${STATUS_URL}&since=1-1`,
      status: 200,
      wireStatus: 200,
      body: JSON.stringify({token: '1-3', rows: {}, gone: ['session-b']}),
    },
  ]);
  const counts = statusPollCounts(tab, 0, 10, 1);
  assert.equal(counts.changedBodies, 1);
  assert.deepEqual(Object.keys(counts.changedFields), ['row removed']);
});

test('a request in flight in the window is traced, and one that finished before the restore is not', () => {
  const page = {
    requests: [
      { url: 'a', startMs: -5000, finishMs: 200, bytes: 1000 },
      { url: 'b', startMs: -900, finishMs: -10, bytes: 50 },
      { url: 'c', startMs: 400, finishMs: 500, bytes: 70 },
      { url: 'd', startMs: -100, finishMs: null, bytes: null },
    ],
    frames: [
      { at: -1, bytes: 9, type: 'x' },
      { at: 120, bytes: 40, type: 'stream' },
      { at: 900, bytes: 5, type: 'y' },
    ],
  };
  const trace = traceInWindow(page, [{ url: 'w', startMs: 10, finishMs: 20, bytes: 300 }], 250);
  assert.deepEqual(trace.requests.map((request) => request.url), ['a', 'd']);
  assert.deepEqual(trace.workers.map((request) => request.url), ['w']);
  assert.deepEqual(trace.frames.map((frame) => frame.type), ['stream']);
  assert.deepEqual(trace.bytes, { requestsLanded: 1000, workersLanded: 300, frames: 40 });
});

// The sessions a held repetition clicks, and the proxy's blackout it starts.
const HELD_SESSIONS = {
  open: { id: 'open-session' },
  held: ['held-1', 'held-2', 'held-3', 'held-4', 'held-5'].map((id) => ({ id })),
};

// The link of one held repetition's body, on fakes. `recorders` are real tabs, so each failure the browser reports
// carries the flag its tab records. The body's wait to settle and each row it shows run `settle` and `showRow`, so a
// test can fail a request at either point. `blackouts` and `rowsShown` record what the body did to the link.
function heldLink({ recorders = [], settle = () => {}, showRow = () => {} } = {}) {
  const blackouts = [];
  const rowsShown = [];
  const frames = [];
  const tabs = {
    navigate: async () => {},
    show: async () => {},
    waitIdle: async () => settle(),
    failures: () =>
      recorders.flatMap((recorder) => recorder.failures.map((failure) => ({ ...failure, source: recorder.name }))),
    workerTrace: () => [],
  };
  const tab = {
    name: 'visible',
    frames,
    sockets: [],
    ready: async () => {},
    showRow: async (target) => {
      rowsShown.push(target.id);
      showRow(target);
    },
    watchSwitchPhase: async () => {},
    clickSession: async () => {},
    whenShown: async () => Date.now(),
    bytesOf: () => 1000,
    traceFrom: () => ({ requests: [], frames: [] }),
    clickRecords: () => [],
  };
  const proxy = { blackout: (options) => blackouts.push(options), counters: () => ({ sent: 1, received: 2 }) };
  return { link: { proxy, tabs, tab }, blackouts, rowsShown, frames };
}

const FAILED_URL = 'https://front.test/api/sessions/';

// A request that `recorder` sends and that then fails with `error`, as the browser reports it.
function failRequest(recorder, requestId, url, error) {
  recorder.handle({ method: 'Network.requestWillBeSent', params: { requestId, request: { url } } });
  recorder.handle({ method: 'Network.loadingFailed', params: { requestId, errorText: error } });
}

// The time a failure record carries is the time the tab recorded the failure: between `from` and now.
function assertRecordedAt(at, from) {
  const time = Date.parse(at);
  assert.ok(time >= from && time <= Date.now(), `${at} is not the time of the failure`);
}

test('a held repetition with a failed request before its blackout is invalid and starts no blackout', async () => {
  const visible = new Tab('visible', null);
  const before = Date.now();
  const { link, blackouts, rowsShown } = heldLink({
    recorders: [visible],
    settle: () => failRequest(visible, 'api', FAILED_URL, 'net::ERR_SSL_PROTOCOL_ERROR'),
  });
  const record = await heldBlackoutBody({ api: {}, sessions: HELD_SESSIONS }, link);
  assert.deepEqual(Object.keys(record), ['invalid', 'failedRequests', 'showAllClicks']);
  assert.equal(record.invalid, true);
  assert.deepEqual(
    record.failedRequests.map(({ source, url, error, invalidates }) => ({ source, url, error, invalidates })),
    [{ source: 'visible', url: FAILED_URL, error: 'net::ERR_SSL_PROTOCOL_ERROR', invalidates: true }],
  );
  assertRecordedAt(record.failedRequests[0].at, before);
  assert.deepEqual(blackouts, []);
  assert.deepEqual(rowsShown, [], 'no row is shown once a request has failed');
});

test('a request that fails while a row is shown stops the repetition before the next row', async () => {
  const visible = new Tab('visible', null);
  const { link, blackouts, rowsShown } = heldLink({
    recorders: [visible],
    showRow: () => failRequest(visible, 'api', FAILED_URL, 'net::ERR_SSL_PROTOCOL_ERROR'),
  });
  const record = await heldBlackoutBody({ api: {}, sessions: HELD_SESSIONS }, link);
  assert.equal(record.invalid, true);
  assert.equal(record.failedRequests.length, 1);
  assert.deepEqual(blackouts, []);
  assert.deepEqual(rowsShown, ['held-1']);
});

test('an ERR_SSL_PROTOCOL_ERROR request invalidates beside an aborted one', async () => {
  const visible = new Tab('visible', null);
  const { link, blackouts } = heldLink({
    recorders: [visible],
    settle: () => {
      failRequest(visible, 'cancelled', 'https://front.test/api/a', 'net::ERR_ABORTED');
      failRequest(visible, 'api', FAILED_URL, 'net::ERR_SSL_PROTOCOL_ERROR');
    },
  });
  const record = await heldBlackoutBody({ api: {}, sessions: HELD_SESSIONS }, link);
  assert.equal(record.invalid, true);
  assert.deepEqual(
    record.failedRequests.map(({ error, invalidates }) => [error, invalidates]),
    [
      ['net::ERR_ABORTED', false],
      ['net::ERR_SSL_PROTOCOL_ERROR', true],
    ],
  );
  assert.deepEqual(blackouts, []);
});

test('an aborted request before the blackout leaves the held repetition timed', async () => {
  const worker = new Tab('service worker', null);
  const { link, blackouts, frames } = heldLink({
    recorders: [worker],
    settle: () => failRequest(worker, 'fetch', FAILED_URL, 'net::ERR_ABORTED'),
  });
  // The last switch's catch-up frame names its session and lands after the restore, which the blackout sets 30 s out.
  frames.push({ type: 'catchup_complete', at: Date.now() + 40000, text: JSON.stringify({ session_id: 'held-5' }) });
  const ctx = { api: { bootstrapWireBytes: async () => ({ wireBytes: 500 }) }, sessions: HELD_SESSIONS };
  const record = await heldBlackoutBody(ctx, link);
  assert.equal(blackouts.length, 1, 'the blackout starts');
  assert.deepEqual(Object.keys(record), [
    'restoreToRenderedMs',
    'shownMs',
    'catchupMs',
    'socketMs',
    'lastFloorMs',
    'lastBootstrapBytes',
    'supersededServerBytes',
    'blackoutProxyBytes',
    'trace',
    'failedRequests',
    'showAllClicks',
  ]);
  assert.equal(record.supersededServerBytes, 4 * 500, 'each of the four superseded bootstraps counts its wire bytes');
  assert.deepEqual(
    record.failedRequests.map(({ source, url, error, invalidates }) => ({ source, url, error, invalidates })),
    [{ source: 'service worker', url: FAILED_URL, error: 'net::ERR_ABORTED', invalidates: false }],
  );
});

test('a held repetition writes its Chrome network log into the run\'s evidence directory', async () => {
  const runDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-held-netlog-'));
  try {
    const ctx = {
      runDir, side: 'after', trustedSpki: '', frontPort: 9, api: { accessKey: 'test-key' },
      origin: 'https://front.test', assets: new Map(),
    };
    const netLogPath = heldNetLogPath(ctx, 3);
    await withLink(ctx, 'held', ['visible'], async () => {}, null, { netLogPath });
    const netLog = JSON.parse(fs.readFileSync(netLogPath, 'utf8'));
    assert.ok(Array.isArray(netLog.events) && netLog.events.length > 0, 'the log holds Chrome\'s events');
  } finally {
    fs.rmSync(runDir, { recursive: true, force: true });
  }
});
