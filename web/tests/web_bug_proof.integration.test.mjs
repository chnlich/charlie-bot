// ---------------------------------------------------------------------------
// dev/web-bug-proof.mjs on a throwaway repository: its verdicts, and where its test runs happen. Each case's "browser
// test" is a plain node test that reads the page state from web/state and writes its own picture, so no browser runs.
// The charliebot CLI and dev/remote-run/run.sh are stubs, so no case reaches a build host.
// ---------------------------------------------------------------------------
import assert from 'node:assert/strict';
import {execFileSync, spawnSync} from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import {fileURLToPath} from 'node:url';

const TOOL = fileURLToPath(new URL('../../dev/web-bug-proof.mjs', import.meta.url));

const BUG_TEST = `
import assert from 'node:assert/strict';
import fs from 'node:fs';
import test, {before} from 'node:test';
const state = fs.readFileSync(new URL('../state', import.meta.url), 'utf8').trim();
if (state === 'load-error') await import('./no-such-module.mjs');
before(() => { if (state === 'no-browser') throw new Error('CHARLIEBOT_TEST_CHROME_BIN must name a binary'); });
test('the header (wrapped) is clear', {timeout: 500}, async () => {
  if (process.env.RUN_MARKER) fs.appendFileSync(process.env.RUN_MARKER, 'ran');
  if (state === 'timeout') await new Promise((resolve) => setTimeout(resolve, 1000));
  if (state === 'crash') throw new Error('plain failure');
  fs.writeFileSync(process.env.CHARLIEBOT_PROOF_SCREENSHOT, state);
  assert.equal(state, 'fixed');
});
`;

// A repository whose base commit holds `base` as the page state and whose working tree holds `current`.
function makeRepo(t, {base, current, hosts = null}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'web-bug-proof-test-'));
  t.after(() => fs.rmSync(dir, {recursive: true, force: true}));
  const repo = path.join(dir, 'repo');
  const write = (name, text, mode) => {
    fs.mkdirSync(path.dirname(path.join(dir, name)), {recursive: true});
    fs.writeFileSync(path.join(dir, name), text, {mode});
  };
  const git = (...args) => execFileSync('git', ['-C', repo, ...args], {encoding: 'utf8'});
  write('repo/dev/web-bug-proof.mjs', fs.readFileSync(TOOL, 'utf8'));
  write('repo/dev/remote-run/run.sh', `#!/bin/sh\necho "$@" > '${dir}/remote-call'\nexit 87\n`, 0o755);
  write('repo/web/state', base);
  write('bin/charliebot', hosts === null
    ? '#!/bin/sh\necho "config key remote_run.hosts is unset" >&2\nexit 1\n'
    : `#!/bin/sh\necho '${hosts}'\n`, 0o755);
  fs.mkdirSync(path.join(dir, 'tmp'));
  execFileSync('git', ['init', '-q', repo]);
  git('add', '-A');
  git('-c', 'user.name=t', '-c', 'user.email=t@localhost', 'commit', '-q', '-m', 'base');
  // The test is new in the working tree, as a bug's test is.
  write('repo/web/tests/bug.test.mjs', BUG_TEST);
  write('repo/web/state', current);
  return {dir, repo, git};
}

function prove({dir, repo}, testName = 'the header (wrapped) is clear') {
  const env = {...process.env, PATH: `${dir}/bin:${process.env.PATH}`, TMPDIR: `${dir}/tmp`, RUN_MARKER: `${dir}/ran`};
  delete env.REMOTE_RUN_EXEC;
  delete env.NODE_TEST_CONTEXT;
  const result = spawnSync(process.execPath,
    ['dev/web-bug-proof.mjs', 'HEAD', 'web/tests/bug.test.mjs', `${dir}/out`, testName],
    {cwd: repo, env, encoding: 'utf8'});
  return {status: result.status, text: result.stdout + result.stderr};
}

test('a test that fails on the base and passes now is proved, with both logs and pictures', (t) => {
  const made = makeRepo(t, {base: 'broken', current: 'fixed'});
  const before = made.git('status', '--porcelain') + made.git('rev-parse', 'HEAD') + made.git('worktree', 'list');
  const {status, text} = prove(made);
  assert.equal(status, 0, text);
  assert.match(text, /^proved:/m);
  const out = (name) => fs.readFileSync(`${made.dir}/out/${name}`, 'utf8');
  assert.equal(out('base.png'), 'broken');
  assert.equal(out('current.png'), 'fixed');
  assert.match(out('base.log'), /ERR_ASSERTION/);
  assert.ok(fs.existsSync(`${made.dir}/out/current.log`));
  assert.equal(made.git('status', '--porcelain') + made.git('rev-parse', 'HEAD') + made.git('worktree', 'list'), before);
  assert.deepEqual(fs.readdirSync(`${made.dir}/tmp`), []);
});

for (const [name, states, expected] of [
  ['both runs pass', {base: 'fixed', current: 'fixed'}, /does not reproduce the bug/],
  ['the current run fails its assertion', {base: 'broken', current: 'broken'}, /the bug is not fixed/],
  ['the base run throws', {base: 'crash', current: 'fixed'}, /without an assertion:.*plain failure/],
  ['the base run cannot load', {base: 'load-error', current: 'fixed'}, /without an assertion: load error/],
  ['the base run times out', {base: 'timeout', current: 'fixed'}, /without an assertion:.*testTimeoutFailure/],
  ['the base run has no browser', {base: 'no-browser', current: 'fixed'}, /without an assertion:.*CHROME_BIN/],
]) {
  test(`not proved when ${name}`, (t) => {
    const made = makeRepo(t, states);
    const {status, text} = prove(made);
    assert.equal(status, 1, text);
    assert.match(text, expected);
    assert.deepEqual(fs.readdirSync(`${made.dir}/tmp`), []);
  });
}

test('not proved when no test matches the name', (t) => {
  const {status, text} = prove(makeRepo(t, {base: 'broken', current: 'fixed'}), 'no such test');
  assert.equal(status, 1, text);
  assert.match(text, /no test matched/);
});

test('a host with configured build hosts starts no test itself', (t) => {
  const made = makeRepo(t, {base: 'broken', current: 'fixed', hosts: 'build-host'});
  const {status, text} = prove(made);
  assert.equal(status, 2, text);
  assert.match(fs.readFileSync(`${made.dir}/remote-call`, 'utf8'), /^node current\/dev\/web-bug-proof\.mjs --stage /);
  assert.equal(fs.existsSync(`${made.dir}/ran`), false);
  assert.deepEqual(fs.readdirSync(`${made.dir}/tmp`), []);
});

test('the build host side leaves its git tree clean, so the runner can sweep it', (t) => {
  const made = makeRepo(t, {base: 'broken', current: 'fixed'});
  // The synced tree as the runner leaves it: base/ and current/ committed, with no ignore rule for out/.
  const stage = `${made.dir}/stage`;
  for (const name of ['base', 'current']) fs.cpSync(made.repo, `${stage}/${name}`, {recursive: true});
  for (const name of ['base', 'current']) fs.rmSync(`${stage}/${name}/.git`, {recursive: true});
  const git = (...args) => execFileSync('git', ['-C', stage, ...args], {encoding: 'utf8'});
  execFileSync('git', ['init', '-q', stage]);
  git('add', '-A');
  git('-c', 'user.name=t', '-c', 'user.email=t@localhost', 'commit', '-q', '-m', 'sync');
  const env = {...process.env, REMOTE_RUN_EXEC: '1'};
  delete env.NODE_TEST_CONTEXT;
  const result = spawnSync(process.execPath, ['current/dev/web-bug-proof.mjs', '--stage', 'web/tests/bug.test.mjs'],
    {cwd: stage, env, encoding: 'utf8'});
  assert.equal(result.status, 0, result.stdout + result.stderr);
  assert.ok(fs.existsSync(`${stage}/out/base.png`));
  assert.equal(git('status', '--porcelain', '--untracked-files=all'), '');
});
