// Tests of host-state.mjs's readHostState on a process table larger than Node's default 1 MiB ps buffer. A fake ps on
// PATH prints about 2 MiB of process lines and then one serve trial line, so the read finishes with no error only when
// it takes the whole output, and the serve trial at the end of it is seen. No host process is read.
//   node --test dev/improve/page-load/host-state.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { readHostState } from './host-state.mjs';

const PROCESS_LINE = '  4242     1 /usr/libexec/charliebot/worker --session 0123456789abcdef0123456789abcdef\n';
const SERVE_LINE = '  9999999     1 bash scripts/release/trial.sh --serve\n';
const TWO_MIB = 2 * 1024 * 1024;

test('readHostState reads a ps output larger than the default 1 MiB buffer', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'host-state-test-'));
  const savedPath = process.env.PATH;
  try {
    const output = PROCESS_LINE.repeat(Math.ceil(TWO_MIB / PROCESS_LINE.length)) + SERVE_LINE;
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
