// Process-group cleanup of pre-land-legs.mjs, with real processes: a SIGTERM first reaches the group, a member that
// ignores it is killed inside the grace, and the script exits only after the group is gone.

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { pathToFileURL } from 'node:url';

import { PROCESS_GROUP_STOP_GRACE_MS } from './pre-land-legs.mjs';

const waitFor = async (read, timeoutMs = 5_000) => {
  const end = Date.now() + timeoutMs;
  for (;;) {
    const value = read();
    if (value !== undefined) return value;
    if (Date.now() >= end) throw new Error('the wait timed out');
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
};

test('the stop grace stays inside the Rust runner grace', () => {
  assert.ok(PROCESS_GROUP_STOP_GRACE_MS < 25_000);
});

test('SIGTERM ends a stubborn process group before the script exits', async () => {
  const root = mkdtempSync(path.join(tmpdir(), 'pre-land-stop-'));
  try {
    const stubborn = path.join(root, 'cargo');
    writeFileSync(stubborn, '#!/bin/sh\ntrap "" TERM\nwhile :; do sleep 1; done\n', { mode: 0o755 });
    const ready = path.join(root, 'ready');
    const driver = path.join(root, 'driver.mjs');
    const helper = pathToFileURL(path.resolve('dev/integration-selection/pre-land-legs.mjs')).href;
    writeFileSync(driver, `
      import { spawn } from 'node:child_process';
      import { writeFileSync } from 'node:fs';
      import { stopProcessGroupsOnSigterm } from ${JSON.stringify(helper)};
      const stop = stopProcessGroupsOnSigterm({ graceMs: 200 });
      const child = spawn(${JSON.stringify(stubborn)}, [], { detached: true, stdio: 'ignore' });
      stop.childStarted(child);
      writeFileSync(${JSON.stringify(ready)}, String(child.pid));
      setInterval(() => {}, 1000);
    `);
    const script = spawn(process.execPath, [driver], { stdio: 'ignore' });
    const group = Number(await waitFor(() => {
      try { return readFileSync(ready, 'utf8'); } catch { return undefined; }
    }));
    process.kill(script.pid, 'SIGTERM');
    const [code, signal] = await new Promise(
      (resolve) => script.once('exit', (code, signal) => resolve([code, signal])),
    );
    assert.equal(signal, null);
    assert.equal(code, 143, 'the script exits only after the group is gone');
    assert.throws(() => process.kill(-group, 0), /ESRCH/, 'the stubborn cargo process is gone first');
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
