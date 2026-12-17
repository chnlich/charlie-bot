// Tests of window-report.mjs's compare on synthetic pageloads pairs: acceptance tests 1 to 3. Each pair is written to a
// fresh temporary directory, and the directory is removed after the test. No host data is read.
//   node --test dev/improve/page-load/window-report.test.mjs

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const REPORT = fileURLToPath(new URL('./window-report.mjs', import.meta.url));
const CREDENTIAL = 'SYNTHETIC-CREDENTIAL';
const FETCH_LIST = [`/api/concurrency/now?access_token=${CREDENTIAL}`, '/api/cron/tasks', '/app.js'];
const SWAPPED_FETCH_LIST = [FETCH_LIST[1], FETCH_LIST[0], FETCH_LIST[2]];
// Acceptance 1's lists keep the page document, FETCH_LIST[0], first, except where a case moves it.
const ORDER_ONLY_FETCH_LIST = [FETCH_LIST[0], FETCH_LIST[2], FETCH_LIST[1]];
const DUPLICATED_FETCH_LIST = [FETCH_LIST[0], FETCH_LIST[1], FETCH_LIST[1]];
const MISSING_FETCH_LIST = [FETCH_LIST[0], FETCH_LIST[1]];

const rep = (interval_ms, bytes) => ({ interval_ms, bytes });

// A pageloads-shaped object: a chat page and a home page, each with a fetch list and warm reps.
function pageloads({ chatFetch = FETCH_LIST, homeBytes = 300 } = {}) {
  return {
    label: 'synthetic',
    kit_revision: 'synthetic',
    pages: {
      chat: { fetch_list: chatFetch, warm: { reps: [rep(900, 1000), rep(910, 1001)] } },
      home: { fetch_list: ['/', '/app.js'], warm: { reps: [rep(500, homeBytes)] } },
    },
  };
}

// Runs the compare on two synthetic objects and returns the exit status and the output streams.
function runCompare(origin, patched) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'window-report-test-'));
  try {
    const originFile = path.join(dir, 'origin.json');
    const patchedFile = path.join(dir, 'patched.json');
    fs.writeFileSync(originFile, JSON.stringify(origin));
    fs.writeFileSync(patchedFile, JSON.stringify(patched));
    const result = spawnSync(process.execPath, [REPORT, 'compare', originFile, patchedFile], { encoding: 'utf8' });
    return { status: result.status, stdout: result.stdout, stderr: result.stderr };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

const failLines = (stdout) => stdout.split('\n').filter((line) => line.startsWith('FAIL '));

test('acceptance 1a: an order-only swap of two chat fetches, with the document first, passes chat.fetch_list', () => {
  const result = runCompare(pageloads(), pageloads({ chatFetch: ORDER_ONLY_FETCH_LIST }));

  assert.equal(result.stderr, '');
  assert.equal(result.status, 0);
  assert.deepEqual(failLines(result.stdout), []);
});

test('acceptance 1b: one chat request duplicated and another missing, at equal length, fails chat.fetch_list', () => {
  const result = runCompare(pageloads(), pageloads({ chatFetch: DUPLICATED_FETCH_LIST }));

  assert.equal(result.stderr, '');
  assert.notEqual(result.status, 0);
  assert.deepEqual(failLines(result.stdout), ['FAIL chat.fetch_list requests differ as a multiset; lengths 3 and 3']);
  assert.doesNotMatch(result.stdout, /first differs at position/);
  assert.doesNotMatch(result.stdout, new RegExp(CREDENTIAL));
});

test('acceptance 1c: a chat request missing on one side fails chat.fetch_list', () => {
  const result = runCompare(pageloads(), pageloads({ chatFetch: MISSING_FETCH_LIST }));

  assert.equal(result.stderr, '');
  assert.notEqual(result.status, 0);
  assert.deepEqual(failLines(result.stdout), ['FAIL chat.fetch_list requests differ as a multiset; lengths 3 and 2']);
  assert.doesNotMatch(result.stdout, new RegExp(CREDENTIAL));
});

test('acceptance 1d: a swap that moves the document off the first position fails chat.fetch_list', () => {
  const result = runCompare(pageloads(), pageloads({ chatFetch: SWAPPED_FETCH_LIST }));

  assert.equal(result.stderr, '');
  assert.notEqual(result.status, 0);
  assert.deepEqual(failLines(result.stdout), ['FAIL chat.fetch_list document is not first; lengths 3 and 3']);
  assert.doesNotMatch(result.stdout, new RegExp(CREDENTIAL));
  assert.doesNotMatch(result.stdout, /\/api\//);
});

test('acceptance 2: an identical pair lists no failing check and exits 0', () => {
  const result = runCompare(pageloads(), pageloads());

  assert.equal(result.stderr, '');
  assert.equal(result.status, 0);
  assert.deepEqual(failLines(result.stdout), []);
});

test('acceptance 3: a pair that differs in two checks lists both by name and exits nonzero', () => {
  const result = runCompare(pageloads(), pageloads({ chatFetch: SWAPPED_FETCH_LIST, homeBytes: 301 }));

  assert.equal(result.stderr, '');
  assert.notEqual(result.status, 0);
  const lines = failLines(result.stdout);
  assert.equal(lines.length, 2);
  assert.match(lines[0], /^FAIL chat\.fetch_list /);
  assert.match(lines[1], /^FAIL home\.warm\.bytes /);
  assert.doesNotMatch(result.stdout, new RegExp(CREDENTIAL));
});

// A refused record, as pageloads.mjs writes it on a match refusal: it names the refused leg, rep and text, and it has
// no pages and no row value. Both modes refuse it by name, with its refusal text, and print no row.
test('a refused record is refused by summary and by compare, and prints no row', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'window-report-test-'));
  try {
    const refused = path.join(dir, 'preload-refused-synthetic-chat.json');
    const origin = path.join(dir, 'origin.json');
    fs.writeFileSync(refused, JSON.stringify({
      label: 'synthetic',
      page: 'chat',
      refused: true,
      refusal: { leg: 'off', rep: 2, message: 'synthetic refusal text' },
      reps: [],
    }));
    fs.writeFileSync(origin, JSON.stringify(pageloads()));
    for (const args of [['summary', refused], ['compare', origin, refused], ['compare', refused, origin]]) {
      const result = spawnSync(process.execPath, [REPORT, ...args], { encoding: 'utf8' });
      assert.notEqual(result.status, 0, JSON.stringify(args));
      assert.match(result.stderr, /is a refused record, which gives no row value: synthetic refusal text/);
      assert.equal(result.stdout, '', JSON.stringify(args));
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
