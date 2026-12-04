// Tests of the page-load interval read from a browser netlog: the value of the recorded fixture, and synthetic netlogs
// for the overlap, window, byte and refusal rules. The netlogs use the event shapes that Chrome writes; no browser
// starts.
//   node --test dev/improve/page-load/netlog-page-load-interval.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import zlib from 'node:zlib';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { pageLoadFromNetlog } from './netlog-page-load-interval.mjs';

const ORIGIN = 'https://localhost:8443';
const FIXTURE = fileURLToPath(new URL('./fixtures/netlog/cold-load.netlog.json.gz', import.meta.url));

// The constants table that the netlog carries, with the names the module looks up and small numbers for them.
const CONSTANTS = {
  logEventTypes: {
    REQUEST_ALIVE: 1,
    HTTP_TRANSACTION_READ_RESPONSE_HEADERS: 2,
    URL_REQUEST_JOB_BYTES_READ: 3,
    URL_REQUEST_JOB_FILTERED_BYTES_READ: 4,
  },
  logSourceType: { URL_REQUEST: 5 },
  logEventPhase: { PHASE_NONE: 0, PHASE_BEGIN: 1, PHASE_END: 2 },
};

// A netlog of URL requests: each has a path, its span in ms, its status, and its coded and filtered body bytes.
function netlogOf(requests) {
  const events = [];
  requests.forEach((request, index) => {
    const source = { id: index + 1, type: 5 };
    const time = (value) => String(value);
    events.push({ source, type: 1, phase: 1, time: time(request.begin), params: { url: `${ORIGIN}${request.path}` } });
    events.push({
      source, type: 2, phase: 0, time: time(request.begin), params: { headers: [`HTTP/1.1 ${request.status ?? 200}`] },
    });
    if (request.coded !== undefined) {
      events.push({ source, type: 3, phase: 0, time: time(request.end), params: { byte_count: request.coded } });
    }
    if (request.filtered !== undefined) {
      events.push({ source, type: 4, phase: 0, time: time(request.end), params: { byte_count: request.filtered } });
    }
    events.push({ source, type: 1, phase: 2, time: time(request.end), params: {} });
  });
  return { constants: CONSTANTS, events, polledData: {} };
}

const COUNTED = ['/', '/static/app.js', '/api/status'];
// The origin the fixture's front listened on when it was recorded: the port is in every URL the netlog names.
const FIXTURE_ORIGIN = 'https://localhost:38137';

test('the recorded fixture gives the page-load interval, bytes and last path pinned when it was recorded', () => {
  const netlog = JSON.parse(zlib.gunzipSync(fs.readFileSync(FIXTURE)).toString('utf8'));
  const value = pageLoadFromNetlog(netlog, {
    origin: FIXTURE_ORIGIN,
    documentPath: '/',
    counted: ['/', '/static/a.css', '/static/app.js', '/api/sessions/status', '/api/events?tail=1'],
    background: ['/static/features/voice/voice-input.js'],
    load: 0,
  });
  assert.equal(value.interval_ms, 3485);
  assert.equal(value.bytes, 10469);
  assert.equal(value.document_ms, 1167);
  assert.equal(value.last_path, '/api/events?tail=1');
  assert.equal(value.voice_bytes, 5000);
  assert.equal(value.voice_ms, 1124);
});

test('a request that overlaps a longer one adds nothing: the interval runs to the longer request, not a sum', () => {
  // The script runs from 100 to 400 and the status request sits inside it, from 150 to 250. A sum of the spans
  // would be 100 + 300 + 100 = 500; the page-load interval ends with the script at 400.
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, coded: 300 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
    { path: '/api/status', begin: 150, end: 250, coded: 55 },
  ]);
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: COUNTED, background: [], load: 0,
  });
  assert.equal(value.interval_ms, 400);
  assert.equal(value.last_path, '/static/app.js');
});

test('a request that overlaps another and runs past its end extends the interval by the part after that end', () => {
  // The status request runs from 300 to 500, past the script's end at 400: the interval runs to 500, and the 100 ms
  // the two share are counted once. A sum of the spans would be 100 + 300 + 200 = 600.
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, coded: 300 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
    { path: '/api/status', begin: 300, end: 500, coded: 55 },
  ]);
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: COUNTED, background: [], load: 0,
  });
  assert.equal(value.interval_ms, 500);
  assert.equal(value.last_path, '/api/status');
});

test('body bytes are the coded bytes when the netlog logs them, and the filtered bytes otherwise', () => {
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 200, coded: 40, filtered: 9000 },
    { path: '/api/status', begin: 200, end: 300, coded: 55, filtered: 20000 },
  ]);
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: COUNTED, background: [], load: 0,
  });
  assert.equal(value.bytes, 359 + 40 + 55);
});

test('a load is the requests from its document request up to the next document request in the netlog', () => {
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
    { path: '/api/status', begin: 150, end: 250, coded: 55 },
    { path: '/', begin: 1000, end: 1100, filtered: 359 },
    { path: '/static/app.js', begin: 1100, end: 1150, filtered: 300 },
    { path: '/api/status', begin: 1120, end: 1200, coded: 55 },
  ]);
  const counting = { origin: ORIGIN, documentPath: '/', counted: COUNTED, background: [] };
  assert.equal(pageLoadFromNetlog(netlog, { ...counting, load: 0 }).interval_ms, 400);
  assert.equal(pageLoadFromNetlog(netlog, { ...counting, load: 1 }).interval_ms, 200);
  assert.throws(() => pageLoadFromNetlog(netlog, { ...counting, load: 2 }), /has 2 requests for \//);
});

test('a load with no request for a counted path, or with an error answer, is refused by name', () => {
  const counting = { origin: ORIGIN, documentPath: '/', counted: COUNTED, background: [] };
  const missing = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
  ]);
  assert.throws(() => pageLoadFromNetlog(missing, { ...counting, load: 0 }), /has no request for \/api\/status/);
  const failed = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
    { path: '/api/status', begin: 150, end: 250, status: 500, coded: 2 },
  ]);
  assert.throws(() => pageLoadFromNetlog(failed, { ...counting, load: 0 }), /\/api\/status answers 500/);
});

test('the voice prefetch is reported as background cost and stays out of the interval', () => {
  const netlog = netlogOf([
    { path: '/', begin: 0, end: 100, filtered: 359 },
    { path: '/static/app.js', begin: 100, end: 400, filtered: 300 },
    { path: '/static/features/voice/voice-input.js', begin: 400, end: 900, filtered: 5000 },
  ]);
  const value = pageLoadFromNetlog(netlog, {
    origin: ORIGIN, documentPath: '/', counted: ['/', '/static/app.js'],
    background: ['/static/features/voice/voice-input.js'], load: 0,
  });
  assert.equal(value.interval_ms, 400);
  assert.equal(value.voice_bytes, 5000);
  assert.equal(value.voice_ms, 500);
});
