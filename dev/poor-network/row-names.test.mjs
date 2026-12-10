// Tests of `--only-row`: a row name selects its scenario, and an open cell selects the open scenario with its
// condition. An unknown name is no row, and the command line refuses it with the row names.

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { OPEN_CONDITIONS } from './open.mjs';
import { resolveRow, ROW_NAMES } from './row-names.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));

test('a scenario row selects that scenario alone, with the open conditions left to the run', () => {
  assert.deepEqual(resolveRow('background'), { scenarios: 'background' });
  assert.deepEqual(resolveRow('restart-1006'), { scenarios: 'restart-1006' });
  assert.deepEqual(resolveRow('open'), { scenarios: 'open' });
});

test('an open cell selects the open scenario with its one condition', () => {
  for (const condition of OPEN_CONDITIONS) {
    assert.deepEqual(resolveRow(`open:${condition}`), { scenarios: 'open', openConditions: condition });
  }
});

test('the open reference cell and any other name are no row', () => {
  for (const name of ['open:reference', 'open:nope', 'backgrond', '']) {
    assert.equal(resolveRow(name), null, name);
  }
  assert.ok(ROW_NAMES.includes('open:link'));
  assert.ok(!ROW_NAMES.includes('open:reference'));
});

test('an unknown name exits 2 and the message lists the row names', () => {
  const run = spawnSync(process.execPath, [path.join(HERE, 'row-names.mjs'), 'backgrond'], { encoding: 'utf8' });
  assert.equal(run.status, 2);
  assert.match(run.stderr, /unknown --only-row backgrond; the rows are: background, held/);
  assert.match(run.stderr, /open:link/);
});
