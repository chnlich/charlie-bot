// Tests of the view a seed home declares: the row count follows the home's manifest, so a bench on another mock home
// needs no edit to the bench's own constants.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { BENCH_SESSIONS } from './profile.mjs';
import { checkViewRows, declaredViewRows, DEFAULT_MANAGER_ID } from './view-home.mjs';

// The listed rows of a view: `count` sessions, then the named ones.
function listed(count, ...ids) {
  return [...Array.from({ length: count }, (_, index) => ({ id: `s${index}` })), ...ids.map((id) => ({ id }))];
}

// A seed home holding only the manifest the view reads: its declared session count and its session list.
function seedHome(manifest) {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-view-home-'));
  fs.writeFileSync(path.join(home, 'manifest.json'), `${JSON.stringify(manifest)}\n`);
  return home;
}

test('a home of data version 18 declares its sessions plus the bench sessions, whatever the count', () => {
  // The mock home 18 of 274 sessions: its view lists 288 rows with the bench's own sessions.
  const home = seedHome({ data_version: '18', seed: 1, session_count: 274, event_log_bytes: 0, sessions: [] });
  assert.equal(declaredViewRows(home), 274 + BENCH_SESSIONS);
  assert.equal(checkViewRows(listed(274 + BENCH_SESSIONS), home), 274 + BENCH_SESSIONS);
  fs.rmSync(home, { recursive: true });
});

test('the server\'s manager session is no seed row, and a missing or unknown session is refused with both counts', () => {
  const home = seedHome({ data_version: '18', seed: 1, session_count: 274, event_log_bytes: 0, sessions: [] });
  const declared = 274 + BENCH_SESSIONS;
  assert.equal(checkViewRows(listed(declared, DEFAULT_MANAGER_ID), home), declared);
  const refused = (held) => new RegExp(`${held} rows, not the ${declared}`);
  assert.throws(() => checkViewRows(listed(declared - 1, DEFAULT_MANAGER_ID), home), refused(declared - 1));
  assert.throws(() => checkViewRows(listed(declared, 'unknown', DEFAULT_MANAGER_ID), home), refused(declared + 1));
  fs.rmSync(home, { recursive: true });
});

test('a manager session that the manifest lists counts as a seed session', () => {
  const sessions = [{ id: DEFAULT_MANAGER_ID }];
  const home = seedHome({ data_version: '18', seed: 1, session_count: 1, event_log_bytes: 0, sessions });
  assert.equal(checkViewRows(listed(BENCH_SESSIONS, DEFAULT_MANAGER_ID), home), 1 + BENCH_SESSIONS);
  fs.rmSync(home, { recursive: true });
});

test('a manifest with no session count is refused, since the view has no declared count', () => {
  const home = seedHome({ data_version: '18', seed: 1, event_log_bytes: 0, sessions: [] });
  assert.throws(() => declaredViewRows(home), /declares no session_count/);
  fs.rmSync(home, { recursive: true });
});

test('a home with no manifest is refused by name', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-view-home-'));
  assert.throws(() => declaredViewRows(home), /cannot read the view declaration/);
  fs.rmSync(home, { recursive: true });
});
