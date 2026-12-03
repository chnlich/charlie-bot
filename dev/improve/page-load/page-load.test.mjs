// Tests of the page-load driver: its statistics, its fetch list and the capture window that feeds the fetch list. The
// cases use fixed arrays and synthetic captures, with no socket, no browser and no subprocess. A test file's name ends
// in .test.mjs, so the bench-lock naming check reads it as a test.
//   node --test dev/improve/page-load/page-load.test.mjs

import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { windowRequests } from './capture-requests.mjs';
import { fetchListFromCapture, main, median, provenanceOf, quartiles, summarize } from './pageloads.mjs';

const ORIGIN = 'http://serve.test:8080';
const RELAY_FILE = fileURLToPath(new URL('../../poor-network/relay.mjs', import.meta.url));
const PROVENANCE = {
  PAGE_LOAD_DRIVER_COMMIT: '0123456789abcdef0123456789abcdef01234567',
  PERF_SIDE_SHA256: 'ab'.repeat(32),
  PERF_MD_COMMIT: 'fedcba9876543210fedcba9876543210fedcba98',
};
const sha256Of = (file) => createHash('sha256').update(fs.readFileSync(file)).digest('hex');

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

test('the provenance carries the caller values and the sha256 of the relay beside the driver', () => {
  assert.deepEqual(provenanceOf(PROVENANCE, RELAY_FILE), {
    driver_commit: PROVENANCE.PAGE_LOAD_DRIVER_COMMIT,
    perf_side_sha256: PROVENANCE.PERF_SIDE_SHA256,
    relay_sha256: sha256Of(RELAY_FILE),
    perf_md_commit: PROVENANCE.PERF_MD_COMMIT,
  });
});

test('a provenance value that is missing, empty or malformed is refused, and the error names it', () => {
  for (const name of Object.keys(PROVENANCE)) {
    const missing = { ...PROVENANCE };
    delete missing[name];
    assert.throws(() => provenanceOf(missing, RELAY_FILE), new RegExp(`${name} must be set`));
    assert.throws(() => provenanceOf({ ...PROVENANCE, [name]: '' }, RELAY_FILE), new RegExp(`${name} must be set`));
    assert.throws(() => provenanceOf({ ...PROVENANCE, [name]: 'NOT-HEX' }, RELAY_FILE), new RegExp(`${name} must be`));
  }
});

test('main refuses a run with a provenance value missing: it writes no row and reads no capture', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'page-load-test-'));
  const before = Object.fromEntries(Object.keys(PROVENANCE).map((name) => [name, process.env[name]]));
  Object.assign(process.env, PROVENANCE);
  delete process.env.PERF_SIDE_SHA256;
  try {
    await assert.rejects(main(['synthetic', dir]), /PERF_SIDE_SHA256 must be set/);
    assert.deepEqual(fs.readdirSync(dir), []);
  } finally {
    for (const [name, value] of Object.entries(before)) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
