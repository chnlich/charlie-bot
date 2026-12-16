// Tests of setup-check.mjs, the preload pair's setup dry run: its row argument, and the refusals that come before it
// starts Chrome. Each case runs the script as the trial runs it, under a scratch HOME with no bench build in it, so a
// missing Chrome variable is the failure that the case meets. The check that starts Chrome on a blank page runs on the
// build host in the pair's acceptance run; no unit case starts a browser.
//   node --test dev/improve/page-load/setup-check.test.mjs

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { parseArgs } from './setup-check.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SCRIPT = path.join(HERE, 'setup-check.mjs');
const KIT_DIR = path.resolve(HERE, '../../..');

// A fixture Chrome that no case starts (each case refuses before the launch), and a PATH directory with no mock-home.
const FIXTURE = fs.mkdtempSync(path.join(os.tmpdir(), 'setup-check-fixture-'));
const FAKE_CHROME = path.join(FIXTURE, 'chrome');
const EMPTY_BIN = path.join(FIXTURE, 'empty-bin');
fs.writeFileSync(FAKE_CHROME, '#!/bin/sh\nexit 1\n');
fs.chmodSync(FAKE_CHROME, 0o755);
fs.mkdirSync(EMPTY_BIN);
after(() => fs.rmSync(FIXTURE, { recursive: true, force: true }));

// Runs the dry run with the given variables over the caller's environment, minus the Chrome variables and mock-home's
// PATH entry, which a case sets only when it says so. HOME is a new empty directory, which the case removes.
function runCheck(argv, env = {}) {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'setup-check-home-'));
  try {
    const base = { ...process.env, HOME: home, IMPROVE_KIT_REVISION: '0'.repeat(40), IMPROVE_KIT_DIR: KIT_DIR };
    base.IMPROVE_MOCK_HOME = home;
    delete base.POOR_NETWORK_CHROME;
    delete base.IMPROVE_BROWSER;
    const result = spawnSync(process.execPath, [SCRIPT, ...argv], {
      env: { ...base, ...env }, encoding: 'utf8', timeout: 60000,
    });
    if (result.error) throw result.error;
    return { status: result.status, output: result.stdout + result.stderr };
  } finally {
    fs.rmSync(home, { recursive: true, force: true });
  }
}

test('the row argument takes one repeat row; another kind, an unknown name and no row are refused', () => {
  assert.deepEqual(parseArgs(['--only-row', 'chat-repeat']).row, { page: 'chat', kind: 'repeat' });
  assert.ok(parseArgs(['--only-row', 'chat-cold']).usage.includes('is not a repeat row'));
  assert.ok(parseArgs(['--only-row', 'chat-bogus']).usage.includes('is not a row'));
  assert.ok(parseArgs([]).usage.startsWith('usage: '));
});

test('a setup dry run with no Chrome variable and no bench build fails by name, and starts no Chrome', () => {
  const { status, output } = runCheck(['--only-row', 'chat-repeat']);
  assert.equal(status, 1, output);
  assert.match(output, /setup check failed: POOR_NETWORK_CHROME is unset/);
  assert.doesNotMatch(output, /SETUP CHECK PASS/);
});

test('a POOR_NETWORK_CHROME that names no executable file fails by name before Chrome starts', () => {
  const missing = path.join(os.tmpdir(), `no-such-chrome-${process.pid}`);
  const { status, output } = runCheck(['--only-row', 'chat-repeat'], { POOR_NETWORK_CHROME: missing });
  assert.equal(status, 1, output);
  assert.match(output, /POOR_NETWORK_CHROME names no executable Chrome binary: /);
});

test('a dry run with no IMPROVE_BROWSER fails by name before Chrome starts', () => {
  const { status, output } = runCheck(['--only-row', 'chat-repeat'], { POOR_NETWORK_CHROME: FAKE_CHROME });
  assert.equal(status, 1, output);
  assert.match(output, /setup check failed: IMPROVE_BROWSER must be set/);
});

test('an IMPROVE_BROWSER that names no executable file fails by name before Chrome starts', () => {
  const missing = path.join(FIXTURE, 'no-such-browser');
  const { status, output } = runCheck(['--only-row', 'chat-repeat'], {
    POOR_NETWORK_CHROME: FAKE_CHROME, IMPROVE_BROWSER: missing,
  });
  assert.equal(status, 1, output);
  assert.match(output, /IMPROVE_BROWSER names no executable Chrome binary: /);
});

test('a dry run whose PATH has no mock-home fails by name before Chrome starts', () => {
  const { status, output } = runCheck(['--only-row', 'chat-repeat'], {
    POOR_NETWORK_CHROME: FAKE_CHROME, IMPROVE_BROWSER: FAKE_CHROME, PATH: EMPTY_BIN,
  });
  assert.equal(status, 1, output);
  assert.match(output, /mock-home is not on PATH as an executable file/);
});

test('a dry run without IMPROVE_KIT_REVISION fails by name', () => {
  const { status, output } = runCheck(['--only-row', 'chat-repeat'], { IMPROVE_KIT_REVISION: '' });
  assert.equal(status, 1, output);
  assert.match(output, /IMPROVE_KIT_REVISION must be set/);
});

test('a dry run whose mock home is not a directory fails by name', () => {
  const { status, output } = runCheck(['--only-row', 'chat-repeat'], { IMPROVE_MOCK_HOME: `${KIT_DIR}/no-such-home` });
  assert.equal(status, 1, output);
  assert.match(output, /IMPROVE_MOCK_HOME is not a directory/);
});

test('a dry run with a row that is not a repeat row exits 2 before it reads any variable', () => {
  const { status, output } = runCheck(['--only-row', 'chat-warm'], { IMPROVE_KIT_REVISION: '' });
  assert.equal(status, 2, output);
  assert.match(output, /is not a repeat row/);
});
