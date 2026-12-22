// Tests of the restart scenario's replacement launch: the environment it runs with and the readiness wait's early
// exits. The replacement must bind the trial's port itself, and a bind failure or a 5xx answer must end the row at
// once rather than at the readiness timeout.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { readyTimeSince, replacementEnv, waitForAnswer } from './restart.mjs';

function logFile(lines) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-restart-log-'));
  const log = path.join(dir, 'server.log');
  fs.writeFileSync(log, `${lines.join('\n')}\n`);
  return { dir, log };
}

test('the replacement environment drops the inherited-listener switch and keeps every other value', () => {
  const env = {
    USE_INHERITED_LISTENER: '1',
    CHARLIEBOT_HOME: '/trial/home',
    CHARLIEBOT_REPO_ROOT: '/trial/tree',
    PATH: '/usr/bin:/bin',
  };
  assert.deepEqual(replacementEnv(env), {
    CHARLIEBOT_HOME: '/trial/home',
    CHARLIEBOT_REPO_ROOT: '/trial/tree',
    PATH: '/usr/bin:/bin',
  });
  assert.equal(env.USE_INHERITED_LISTENER, '1', 'the serving launch\'s record is not mutated');
});

test('a bind_failed line in the log fails the ready wait at once', () => {
  const { dir, log } = logFile([
    '2026-12-22 01:02:03.000Z [info    ] server/main.rs:1         server_started',
    '2026-12-22 01:02:04.000Z [error   ] server/main.rs:447       bind_failed                    ' +
      'error="stdin is not a listening socket"',
    '',
  ]);
  try {
    assert.throws(() => readyTimeSince(log, 0), /bind_failed: .*stdin is not a listening socket/);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('the ready wait reads the server_ready time after its offset only', () => {
  const { dir, log } = logFile([
    '2026-12-22 01:02:03.000Z [info    ] server/main.rs:1         server_ready ready_in_ms=1',
  ]);
  try {
    const offset = fs.statSync(log).size;
    assert.equal(readyTimeSince(log, offset), null, 'a ready line before the offset does not count');
    fs.appendFileSync(log, '2026-12-22 01:02:04.500Z [info    ] server/main.rs:1 server_ready ready_in_ms=2\n');
    assert.equal(readyTimeSince(log, offset), Date.parse('2026-12-22T01:02:04.500Z'));
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a 5xx answer ends the replacement wait at once; a 200 answers ready', async () => {
  const answered = (status) => ({ request: async () => ({ status, body: '' }) });
  await assert.rejects(waitForAnswer(answered(500), 60000), /answered 500/);
  await waitForAnswer(answered(200), 60000);
});
