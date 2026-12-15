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

test('acceptance 1: a pair that differs only in the order of two chat fetches fails chat.fetch_list', () => {
  const result = runCompare(pageloads(), pageloads({ chatFetch: SWAPPED_FETCH_LIST }));

  assert.equal(result.stderr, '');
  assert.notEqual(result.status, 0);
  assert.deepEqual(failLines(result.stdout), ['FAIL chat.fetch_list first differs at position 0; lengths 3 and 3']);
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
