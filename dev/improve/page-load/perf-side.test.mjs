// Tests of perf-side.sh's mock home: the side takes it from IMPROVE_MOCK_HOME, which the round sets, and it stops
// before its first read of the home when the home lacks a session directory that the side uses. Each case runs the
// script itself, with mock-home, curl and node stubbed on PATH by shell scripts that log their calls, so no browser
// starts and no server runs. The --only-row cases run the same way. The session ids and row names
// come from the script's own assignments, so this file names none.
//   node --test dev/improve/page-load/perf-side.test.mjs

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const KIT_DIR = path.resolve(HERE, '../../..');
const SCRIPT = path.join(HERE, 'perf-side.sh');
const SERVE_URL = 'http://127.0.0.1:9';

const script = fs.readFileSync(SCRIPT, 'utf8');
const SESSION = /^SESSION=(\S+)$/m.exec(script)[1];
const PREWARM_SESSIONS = /^PREWARM_SESSIONS=\(([^)]*)\)$/m.exec(script)[1].trim().split(/\s+/);
const ROW_NAMES = /^ROW_NAMES=\(([^)]*)\)$/m.exec(script)[1].trim().split(/\s+/);

// Each stub appends its name and arguments to the call log, then exits with its status. mock-home and curl succeed, and
// node fails, so a case that passes the mock-home check stops at the request capture.
const STUB_STATUS = { 'mock-home': 0, curl: 0, node: 1 };

// A sandbox with a stub directory, an output directory, a call log, and an empty home for the case to fill. A case
// may give the node stub its own status and a body that runs before the status line.
function withSandbox(run, nodeStub = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'perf-side-test-'));
  try {
    const sandbox = {
      root,
      bin: path.join(root, 'bin'),
      out: path.join(root, 'out'),
      log: path.join(root, 'calls.log'),
      home: path.join(root, 'home'),
    };
    fs.mkdirSync(sandbox.bin);
    fs.mkdirSync(sandbox.out);
    fs.mkdirSync(sandbox.home);
    for (const [name, status] of Object.entries(STUB_STATUS)) {
      const stub = path.join(sandbox.bin, name);
      const { status: exit = status, body = '' } = name === 'node' ? nodeStub : {};
      fs.writeFileSync(stub,
        `#!/usr/bin/env bash\nprintf '${name} %s\\n' "$*" >>'${sandbox.log}'\n${body}\nexit ${exit}\n`);
      fs.chmodSync(stub, 0o755);
    }
    return run(sandbox);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

// Ends the side's process group. The host-contention sampler outlives the side by up to one five-second sleep, so the
// group is ended here. A group with no process left is already gone, and that is the one error this accepts.
function endGroup(pid) {
  try {
    process.kill(-pid, 'SIGTERM');
  } catch (error) {
    if (error.code !== 'ESRCH') {
      throw error;
    }
  }
}

// Runs the side with the round's variables. IMPROVE_MOCK_HOME is set only when a value is given, and the environment is
// built here, so a value from the caller's shell never reaches the script.
function runSide(sandbox, mockHome, { args = [] } = {}) {
  const env = {
    PATH: `${sandbox.bin}:${process.env.PATH}`,
    IMPROVE_SIDE_OUTPUT: sandbox.out,
    IMPROVE_KIT_REVISION: '0'.repeat(40),
    IMPROVE_KIT_DIR: KIT_DIR,
    CHARLIEBOT_SERVE_URL: SERVE_URL,
    CHARLIEBOT_SERVE_AUTH_HEADER: 'Authorization: Bearer test-key',
  };
  if (mockHome !== undefined) {
    env.IMPROVE_MOCK_HOME = mockHome;
  }
  const result = spawnSync('bash', [SCRIPT, 'test', ...args], { env, encoding: 'utf8', detached: true });
  endGroup(result.pid);
  if (result.error) {
    throw result.error;
  }
  return { status: result.status, output: result.stdout + result.stderr };
}

// The calls the stubs logged, one per line, in the order they ran.
function callsOf(sandbox) {
  return fs.existsSync(sandbox.log) ? fs.readFileSync(sandbox.log, 'utf8').split('\n').filter(Boolean) : [];
}

// The node stub of a row run: the relay prints the startup line that the side waits for, and a capture's request count
// is one. Every other node call succeeds, so the side reaches its last step.
const ROW_NODE = {
  status: 0,
  body: `case "$*" in
*relay.mjs*) echo 'http://127.0.0.1:1' ;;
*--request-count*) echo 1 ;;
esac`,
};

test('the side stops with a message that names IMPROVE_MOCK_HOME when the variable is unset or empty', () => {
  withSandbox((sandbox) => {
    for (const value of [undefined, '']) {
      const { status, output } = runSide(sandbox, value);
      assert.equal(status, 1, `IMPROVE_MOCK_HOME=${value}: ${output}`);
      assert.ok(output.includes('IMPROVE_MOCK_HOME'), output);
    }
    assert.equal(fs.existsSync(sandbox.log), false, 'no stub ran before the variable check failed');
  });
});

test('an empty mock home stops the side at the first session directory it lacks, named by its full path', () => {
  withSandbox((sandbox) => {
    const { status, output } = runSide(sandbox, sandbox.home);
    assert.equal(status, 1, output);
    assert.ok(output.includes(path.join(sandbox.home, SESSION)), output);
    assert.ok(!output.includes(path.join(sandbox.home, PREWARM_SESSIONS[0])), output);
    assert.equal(fs.existsSync(sandbox.log), false, 'no stub ran before the path check failed');
  });
});

test('a home that lacks a prewarm session directory names that prewarm path before any read of the home', () => {
  withSandbox((sandbox) => {
    fs.mkdirSync(path.join(sandbox.home, SESSION));
    fs.mkdirSync(path.join(sandbox.home, PREWARM_SESSIONS[0]));
    const { status, output } = runSide(sandbox, sandbox.home);
    assert.equal(status, 1, output);
    assert.ok(output.includes(path.join(sandbox.home, PREWARM_SESSIONS[1])), output);
    assert.equal(fs.existsSync(sandbox.log), false, 'no stub ran before the path check failed');
  });
});

test('a complete home passes the path check, and the side reaches the prewarm and the capture', () => {
  withSandbox((sandbox) => {
    for (const session of [SESSION, ...PREWARM_SESSIONS]) {
      fs.mkdirSync(path.join(sandbox.home, session));
    }
    const { status, output } = runSide(sandbox, sandbox.home);
    const calls = fs.readFileSync(sandbox.log, 'utf8').split('\n');
    assert.equal(calls[0], `mock-home check ${sandbox.home} ${SERVE_URL}`, output);
    for (const session of PREWARM_SESSIONS) {
      assert.ok(calls.some((call) => call.startsWith('curl ') && call.includes(`/?session=${session}`)), output);
    }
    assert.ok(calls.some((call) => call.startsWith('node ')), output);
    assert.equal(status, 1, output);
  });
});

test('--only-row chat-repeat captures the chat page alone, runs that row, and skips the server-side measures', () => {
  withSandbox((sandbox) => {
    for (const session of [SESSION, ...PREWARM_SESSIONS]) {
      fs.mkdirSync(path.join(sandbox.home, session));
    }
    const { status, output } = runSide(sandbox, sandbox.home, { args: ['--only-row', 'chat-repeat'] });
    const calls = callsOf(sandbox);
    assert.equal(status, 0, output);
    const captures = calls.filter((call) => call.includes('capture-requests.mjs'));
    assert.equal(captures.length, 1, output);
    assert.ok(captures[0].includes(`/?session=${SESSION}`), output);
    const pageloads = `node ${KIT_DIR}/dev/improve/page-load/pageloads.mjs --only-row chat-repeat test ${sandbox.out}`;
    assert.ok(calls.includes(pageloads), output);
    assert.ok(!calls.some((call) => call.includes('measure-server.mjs')), output);
  }, ROW_NODE);
});

test('an unknown --only-row name exits 2 and lists the rows, and no stub runs', () => {
  withSandbox((sandbox) => {
    const { status, output } = runSide(sandbox, sandbox.home, { args: ['--only-row', 'chat-bogus'] });
    assert.equal(status, 2, output);
    for (const row of ROW_NAMES) {
      assert.ok(output.includes(row), output);
    }
    assert.equal(fs.existsSync(sandbox.log), false, 'no stub ran before the row check failed');
  });
});
