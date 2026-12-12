// Tests of the chain launch preflight (dev/improve/chain-preflight.sh). Each case runs a chain whose first side only
// touches a marker file, so the marker shows whether the side started. The preflight must stop the chain before that
// side, and it must name the first variable that is unset or empty.
//   node --test dev/improve/chain-preflight.test.mjs

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const IMPROVE_DIR = path.dirname(fileURLToPath(import.meta.url));
const PREFLIGHT = path.join(IMPROVE_DIR, 'chain-preflight.sh');

// Runs the chain: the preflight names the variables, then the first side runs and touches the marker. The variables
// come from `env` only, so the host's environment cannot supply them.
function runChain(names, env) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'chain-preflight-'));
  try {
    const marker = path.join(dir, 'first-side-started');
    const result = spawnSync(
      'bash',
      ['-c', '"$0" "${@:2}" || exit $?; touch "$1"', PREFLIGHT, marker, ...names],
      { env: { PATH: process.env.PATH, ...env }, encoding: 'utf8', timeout: 30000 },
    );
    return { ...result, started: fs.existsSync(marker) };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

test('a chain whose variable is unset stops before its first side and names the variable', () => {
  const result = runChain(['IMPROVE_EVIDENCE_DIR', 'IMPROVE_MOCK_HOME'], { IMPROVE_EVIDENCE_DIR: '/tmp/evidence' });
  assert.equal(result.status, 2, result.stderr);
  assert.match(result.stderr, /IMPROVE_MOCK_HOME/);
  assert.doesNotMatch(result.stderr, /IMPROVE_EVIDENCE_DIR/);
  assert.equal(result.started, false, 'the first side started with a variable missing');
});

test('an empty variable counts as missing', () => {
  const result = runChain(['IMPROVE_MOCK_HOME'], { IMPROVE_MOCK_HOME: '' });
  assert.equal(result.status, 2, result.stderr);
  assert.match(result.stderr, /IMPROVE_MOCK_HOME/);
  assert.equal(result.started, false, 'the first side started with an empty variable');
});

test('a chain whose named variables are all set runs its first side', () => {
  const result = runChain(['IMPROVE_EVIDENCE_DIR', 'IMPROVE_MOCK_HOME'], {
    IMPROVE_EVIDENCE_DIR: '/tmp/evidence',
    IMPROVE_MOCK_HOME: '/home/synthetic/improve/mock-home/17',
  });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.started, true, 'the first side did not start');
});
