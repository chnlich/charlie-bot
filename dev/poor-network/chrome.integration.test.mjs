// The Chrome-needing suites stop at load when POOR_NETWORK_CHROME is unset: each run exits non-zero within a minute and
// its error names the variable. This is an integration test because each suite runs as a child process, which takes
// longer than the unit-test time gate allows.

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const BOUND_MS = 60_000;

for (const suite of ['open.test.mjs', 'scenarios.test.mjs']) {
  test(`${suite} stops at load without POOR_NETWORK_CHROME, exits non-zero within a minute and names it`, () => {
    // PATH is an empty directory, so no Chrome is found on it either.
    const empty = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-no-chrome-'));
    try {
      const env = { ...process.env, PATH: empty };
      delete env.POOR_NETWORK_CHROME;
      const started = Date.now();
      const run = spawnSync(process.execPath, [path.join(HERE, suite)], { env, encoding: 'utf8', timeout: BOUND_MS });
      const elapsed = Date.now() - started;
      assert.equal(run.signal, null, `${suite} was still running at the ${BOUND_MS} ms bound`);
      assert.notEqual(run.status, 0, `${suite} exited 0 with no Chrome`);
      assert.ok(elapsed < BOUND_MS, `${suite} took ${elapsed} ms to stop`);
      assert.match(run.stderr, /POOR_NETWORK_CHROME/);
    } finally {
      fs.rmSync(empty, { recursive: true, force: true });
    }
  });
}
