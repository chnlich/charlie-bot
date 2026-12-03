// Tests of the page-load driver: its statistics, its fetch list, its kit revision and the capture window that feeds
// the fetch list. The cases use fixed arrays and synthetic captures, with no socket, no browser and no subprocess. A
// test file's name ends in .test.mjs, so the bench-lock naming check reads it as a test.
//   node --test dev/improve/page-load/page-load.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { windowRequests } from './capture-requests.mjs';
import {
  fetchListFromCapture, kitRevisionOf, main, median, quartiles, resultsHeader, summarize,
} from './pageloads.mjs';

const ORIGIN = 'http://serve.test:8080';
const KIT_REVISION = '0123456789abcdef0123456789abcdef01234567';

// A DevTools request record, as capture-requests.mjs collects it.
const request = (requestPath, timestamp, type = 'XHR') => ({
  requestId: requestPath,
  url: `${ORIGIN}${requestPath}`,
  type,
  timestamp,
});

const pathOf = (entry) => {
  const url = new URL(entry.url);
  return url.pathname + url.search;
};

// The capture file's shape for one load's window, as capture-requests.mjs writes it.
function captureOf(entries, loadAt) {
  const kept = windowRequests(entries, loadAt);
  const first = kept[0].timestamp;
  return {
    view: '/chat',
    requests: kept.map((entry) => ({
      path: pathOf(entry),
      type: entry.type,
      t_ms: Math.round((entry.timestamp - first) * 1000),
    })),
  };
}

test('the median is the middle value of an odd count and the mean of the two middle values of an even count', () => {
  assert.equal(median([9, 1, 5]), 5);
  assert.equal(median([4, 1, 3, 2]), 2.5);
});

test('the quartiles use the inclusive method on fixed arrays, sorted before use', () => {
  assert.deepEqual(quartiles([1, 2, 3, 4, 5, 6, 7, 8, 9, 10]), [3.25, 5.5, 7.75]);
  assert.deepEqual(quartiles([10, 2, 7, 1, 9, 4, 5, 3, 8, 6]), [3.25, 5.5, 7.75]);
  assert.deepEqual(quartiles([2, 4, 4, 5, 7, 9, 10]), [4, 5, 8]);
  assert.deepEqual(quartiles([0, 1, 3, 4, 4, 8, 9, 12]), [2.5, 4, 8.25]);
});

test('the IQR is Q3 minus Q1 and the summary reports the median and extremes of the same series', () => {
  assert.deepEqual(summarize([1, 2, 3, 4, 5, 6, 7, 8, 9, 10]), {
    n: 10,
    median: 5.5,
    q1: 3.25,
    q3: 7.75,
    iqr: 4.5,
    min: 1,
    max: 10,
  });
  assert.equal(summarize([2, 4, 4, 5, 7, 9, 10]).iqr, 4);
});

test('the fetch list is the capture requests read in served order, each with its path and type', () => {
  const capture = JSON.parse(`{
    "view": "/chat",
    "url": "${ORIGIN}/chat",
    "load_event_after_first_request_ms": 812,
    "requests": [
      {"path": "/chat", "type": "Document", "t_ms": 0},
      {"path": "/api/sessions/status", "type": "XHR", "t_ms": 14},
      {"path": "/static/app.js?v=3", "type": "Script", "t_ms": 40}
    ]
  }`);
  assert.deepEqual(fetchListFromCapture(capture), [
    { path: '/chat', type: 'Document' },
    { path: '/api/sessions/status', type: 'XHR' },
    { path: '/static/app.js?v=3', type: 'Script' },
  ]);
});

test('a capture without requests is refused, whether the key is missing or the list is empty', () => {
  assert.throws(() => fetchListFromCapture({ view: '/chat' }), /no requests/);
  assert.throws(() => fetchListFromCapture({ view: '/chat', requests: [] }), /no requests/);
});

test('the capture window keeps requests up to load+4 s and drops the later ones', () => {
  const loadAt = 101;
  const entries = [
    request('/chat', 100, 'Document'),
    request('/api/at-window-end', loadAt + 4),
    request('/api/after-window-end', loadAt + 4.5),
  ];
  assert.deepEqual(windowRequests(entries, loadAt).map(pathOf), ['/chat', '/api/at-window-end']);
});

// A synthetic load: the document, a script requested twice, a favicon, the status poll repeated, a badge, and requests
// near the window's end.
const LOAD_AT = 101;
const SYNTHETIC_LOAD = [
  request('/chat', 100.0, 'Document'),
  request('/static/app.js', 100.1, 'Script'),
  request('/api/sessions/status', 100.2),
  request('/favicon.ico', 100.3, 'Other'),
  request('/static/app.js', 100.4, 'Script'),
  request('/api/badge', 100.5),
  request('/api/sessions/status', 101.5),
  request('/api/sessions/status', 103.0),
  request('/api/events', 105.0),
  request('/api/late', 105.5),
];

test('the synthetic capture keeps the status request and no URL twice', () => {
  const paths = fetchListFromCapture(captureOf(SYNTHETIC_LOAD, LOAD_AT)).map((item) => item.path);
  assert.ok(paths.some((itemPath) => itemPath.startsWith('/api/sessions/status')), `no status request in ${paths}`);
  assert.equal(new Set(paths).size, paths.length, `a URL repeats in ${paths}`);
  assert.deepEqual(paths, ['/chat', '/static/app.js', '/api/sessions/status', '/api/badge', '/api/events']);
});

test('the row header carries the kit revision from IMPROVE_KIT_REVISION and no other provenance field', () => {
  const header = resultsHeader('synthetic', { IMPROVE_KIT_REVISION: KIT_REVISION });
  assert.equal(header.label, 'synthetic');
  assert.equal(header.kit_revision, KIT_REVISION);
  assert.deepEqual(Object.keys(header).sort(), ['kit_revision', 'label', 'link', 'load_model']);
});

test('a kit revision that is missing or empty is refused, and the error names IMPROVE_KIT_REVISION', () => {
  assert.throws(() => kitRevisionOf({}), /IMPROVE_KIT_REVISION must be set/);
  assert.throws(() => kitRevisionOf({ IMPROVE_KIT_REVISION: '' }), /IMPROVE_KIT_REVISION must be set/);
});

test('a kit revision that is not 40 lowercase hex characters is refused, and the error names it', () => {
  const malformed = [
    'NOT-HEX',
    KIT_REVISION.toUpperCase(),
    KIT_REVISION.slice(1),
    `${KIT_REVISION}0`,
    `${KIT_REVISION}\n`,
  ];
  for (const value of malformed) {
    assert.throws(() => kitRevisionOf({ IMPROVE_KIT_REVISION: value }), /must be 40 lowercase hex/);
  }
});

test('main refuses a run with a missing, empty or malformed kit revision, and writes no row', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'page-load-test-'));
  const before = process.env.IMPROVE_KIT_REVISION;
  try {
    for (const value of [undefined, '', 'NOT-HEX']) {
      if (value === undefined) delete process.env.IMPROVE_KIT_REVISION;
      else process.env.IMPROVE_KIT_REVISION = value;
      await assert.rejects(main(['synthetic', dir]), /IMPROVE_KIT_REVISION/);
      assert.deepEqual(fs.readdirSync(dir), []);
    }
  } finally {
    if (before === undefined) delete process.env.IMPROVE_KIT_REVISION;
    else process.env.IMPROVE_KIT_REVISION = before;
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
