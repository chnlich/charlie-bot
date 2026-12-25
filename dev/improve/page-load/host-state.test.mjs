// Tests of host-state.mjs. The readHostState test runs on a process table larger than Node's default 1 MiB ps buffer: a
// fake ps on PATH prints about 2 MiB of process lines, then the run's own line and one serve trial line of another
// session, so the read finishes with no error only when it takes the whole output. The otherTrialServeRunning tests
// use a process table written as ps prints it. No host process is read.
//   node --test dev/improve/page-load/host-state.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { otherTrialServeRunning, processesOf, readHostState } from './host-state.mjs';

const OWN_SESSION = 5555;
const OTHER_SESSION = 9999999;
const PROCESS_LINE = '  4242     1  4242 /usr/libexec/charliebot/worker --session 0123456789abcdef0123456789abcdef\n';
const OWN_LINE = `  ${process.pid}     1  ${OWN_SESSION} node --test dev/improve/page-load/host-state.test.mjs\n`;
const SERVE_LINE = `  9999999     1  ${OTHER_SESSION} bash scripts/release/trial.sh --serve\n`;
const TWO_MIB = 2 * 1024 * 1024;

test('readHostState reads a ps output larger than the default 1 MiB buffer', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'host-state-test-'));
  const savedPath = process.env.PATH;
  try {
    const output = PROCESS_LINE.repeat(Math.ceil(TWO_MIB / PROCESS_LINE.length))
      + '170755      0     -1 [basename]\n' + OWN_LINE + SERVE_LINE;
    fs.writeFileSync(path.join(dir, 'ps-output.txt'), output);
    const stub = path.join(dir, 'ps');
    fs.writeFileSync(stub, '#!/bin/sh\ncat "${0%/*}/ps-output.txt"\n');
    fs.chmodSync(stub, 0o755);
    process.env.PATH = `${dir}${path.delimiter}${savedPath}`;

    const state = readHostState();

    assert.equal(state.other_trial_serve_running, true);
  } finally {
    process.env.PATH = savedPath;
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a serve trial in another session is another trial', () => {
  const table = processesOf([
    `  7010     1  ${OWN_SESSION} node pageloads.mjs`,
    `  8001     1  ${OTHER_SESSION} bash scripts/release/trial.sh --serve`,
  ].join('\n'));

  assert.equal(otherTrialServeRunning(table, 7010), true);
});

test('the serve processes of the run\'s own session are not another trial', () => {
  // The launcher and the trial of the run's side, plus a further serve process of that side that is no parent of the run.
  const table = processesOf([
    `  7001     1  ${OWN_SESSION} bash -c set -m improve-trial-side pidfile scripts/release/trial.sh --serve`,
    `  7002  7001  ${OWN_SESSION} bash scripts/release/trial.sh --serve`,
    `  7003     1  ${OWN_SESSION} bash scripts/release/trial.sh --serve`,
    `  7020  7002  ${OWN_SESSION} bash perf-side.sh`,
    `  7010  7020  ${OWN_SESSION} node pageloads.mjs`,
  ].join('\n'));

  assert.equal(otherTrialServeRunning(table, 7010), false);
});

test('the own session does not hide a serve trial of another session beside it', () => {
  const table = processesOf([
    `  7003     1  ${OWN_SESSION} bash scripts/release/trial.sh --serve`,
    `  7010  7003  ${OWN_SESSION} node pageloads.mjs`,
    `  8001     1  ${OTHER_SESSION} bash scripts/release/trial.sh --serve`,
  ].join('\n'));

  assert.equal(otherTrialServeRunning(table, 7010), true);
});

test('the run\'s own pid must be in the process table', () => {
  const table = processesOf(`  7001     1  ${OWN_SESSION} bash scripts/release/trial.sh --serve`);

  assert.throws(() => otherTrialServeRunning(table, 7010), /pid 7010/);
});
