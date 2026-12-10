// Tests of the harness identity gate: harness-identity.mjs on a synced tree, and run.sh's refusal before any side
// starts. Each case builds its git trees in a fresh directory under one scratch directory. The run.sh cases run the
// real script with stub cargo and Chrome first on PATH, and stop at its first build, so no side starts.

import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { after, test } from 'node:test';

const BENCH_DIR = path.dirname(fileURLToPath(import.meta.url));
const IDENTITY = path.join(BENCH_DIR, 'harness-identity.mjs');
const SCRATCH = fs.mkdtempSync(path.join(os.tmpdir(), 'harness-identity-'));
after(() => fs.rmSync(SCRATCH, { recursive: true, force: true }));

const FILES = {
  'dev/poor-network/bench.mjs': 'export const bench = 1;\n',
  'dev/poor-network/run.sh': '#!/usr/bin/env bash\n',
  'rust/Cargo.toml': '[workspace]\n',
};

function git(dir, args) {
  return execFileSync(
    'git',
    ['-c', 'user.name=test', '-c', 'user.email=test@example.invalid', '-c', 'commit.gpgsign=false', '-C', dir, ...args],
    { encoding: 'utf8' },
  ).trim();
}

// A git repository in a new directory, holding the files and one commit of them.
function repoWith(files, message) {
  const dir = fs.mkdtempSync(path.join(SCRATCH, 'repo-'));
  for (const [file, text] of Object.entries(files)) {
    fs.mkdirSync(path.dirname(path.join(dir, file)), { recursive: true });
    fs.writeFileSync(path.join(dir, file), text);
  }
  git(dir, ['init', '-q', '-b', 'main']);
  git(dir, ['add', '-A']);
  git(dir, ['commit', '-q', '-m', message]);
  return dir;
}

function identityOf(dir) {
  return { commit: git(dir, ['rev-parse', 'HEAD']), tree: git(dir, ['rev-parse', 'HEAD^{tree}']) };
}

// The record that the upload writes into the synced repository (dev/remote-run/common.sh).
function recordOrigin(synced, origin) {
  git(synced, ['config', 'remote-run.originCommit', origin.commit]);
  git(synced, ['config', 'remote-run.originTree', origin.tree]);
}

// An origin commit of FILES, and a synced tree of the same files with the upload's own commit, recorded as its origin.
function matchedPair() {
  const originDir = repoWith(FILES, 'origin');
  const syncedDir = repoWith(FILES, 'remote-run sync');
  const origin = identityOf(originDir);
  recordOrigin(syncedDir, origin);
  assert.equal(identityOf(syncedDir).tree, origin.tree, 'the fixture trees must match before a case changes one');
  return { syncedDir, origin, synced: identityOf(syncedDir) };
}

function identityCli(dir) {
  return spawnSync(process.execPath, [IDENTITY, dir], { encoding: 'utf8' });
}

test('a synced tree that matches its origin names the origin commit, the tree and the sync commit', () => {
  const { syncedDir, origin, synced } = matchedPair();
  const run = identityCli(syncedDir);
  assert.equal(run.status, 0, run.stderr);
  assert.deepEqual(JSON.parse(run.stdout), {
    harnessCommit: origin.commit,
    harnessTree: origin.tree,
    syncCommit: synced.commit,
  });
  assert.notEqual(synced.commit, origin.commit, 'the sync commit is the synthetic one, not the origin');
});

test('a synced tree with an uncommitted change under dev/poor-network fails and names the path', () => {
  const { syncedDir } = matchedPair();
  fs.appendFileSync(path.join(syncedDir, 'dev/poor-network/bench.mjs'), '// changed\n');
  const run = identityCli(syncedDir);
  assert.equal(run.status, 2);
  assert.equal(run.stdout, '');
  assert.match(run.stderr, /uncommitted changes/);
  assert.match(run.stderr, /dev\/poor-network\/bench\.mjs/);
});

test('a synced tree whose tree differs from its origin fails and names both tree ids', () => {
  const origin = identityOf(repoWith(FILES, 'origin'));
  const changed = { ...FILES, 'dev/poor-network/bench.mjs': 'export const bench = 2;\n' };
  const syncedDir = repoWith(changed, 'remote-run sync');
  recordOrigin(syncedDir, origin);
  const synced = identityOf(syncedDir);
  const run = identityCli(syncedDir);
  assert.equal(run.status, 2);
  assert.equal(run.stdout, '');
  assert.ok(run.stderr.includes(synced.tree), run.stderr);
  assert.ok(run.stderr.includes(origin.tree), run.stderr);
});

test('a synced tree with no recorded origin fails rather than naming its own sync commit', () => {
  const run = identityCli(repoWith(FILES, 'remote-run sync'));
  assert.equal(run.status, 2);
  assert.equal(run.stdout, '');
  assert.match(run.stderr, /no origin commit is recorded/);
});

// A synced tree laid out as the bench host has it: this directory, the target-cache library that build-side.sh sources,
// the serve-check library that run.sh sources, and a Cargo workspace. Its origin is its own commit, so the tree matches
// until a case changes it.
function benchTree() {
  const dir = fs.mkdtempSync(path.join(SCRATCH, 'bench-'));
  fs.cpSync(BENCH_DIR, path.join(dir, 'dev/poor-network'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'dev/improve'), { recursive: true });
  fs.copyFileSync(path.join(BENCH_DIR, '../improve/target-cache.sh'), path.join(dir, 'dev/improve/target-cache.sh'));
  fs.mkdirSync(path.join(dir, 'scripts/release'), { recursive: true });
  fs.copyFileSync(
    path.join(BENCH_DIR, '../../scripts/release/trial-side-cli.sh'),
    path.join(dir, 'scripts/release/trial-side-cli.sh'),
  );
  fs.mkdirSync(path.join(dir, 'rust'));
  fs.writeFileSync(path.join(dir, 'rust/Cargo.toml'), '[workspace]\n');
  git(dir, ['init', '-q', '-b', 'main']);
  git(dir, ['add', '-A']);
  git(dir, ['commit', '-q', '-m', 'remote-run sync']);
  recordOrigin(dir, identityOf(dir));
  return dir;
}

// Runs run.sh for one after side of a synced tree. cargo and Chrome are stand-ins on PATH: the stand-in cargo logs its
// arguments to a file, and the stand-in Chrome prints a version, the only output run.sh reads from it.
function runSide(tree) {
  const sandbox = fs.mkdtempSync(path.join(SCRATCH, 'run-'));
  const bin = path.join(sandbox, 'bin');
  const out = path.join(sandbox, 'out');
  const cargoLog = path.join(sandbox, 'cargo.log');
  fs.mkdirSync(bin);
  fs.mkdirSync(out);
  const cargo = '#!/usr/bin/env bash\nprintf \'%s\\n\' "$*" >>"$CARGO_LOG"\n';
  fs.writeFileSync(path.join(bin, 'cargo'), cargo, { mode: 0o755 });
  const chrome = path.join(bin, 'chrome');
  fs.writeFileSync(chrome, '#!/usr/bin/env bash\necho "Chromium 999.0.0.0"\n', { mode: 0o755 });
  const env = {
    ...process.env,
    HOME: path.join(sandbox, 'home'),
    PATH: `${bin}:${process.env.PATH}`,
    POOR_NETWORK_CHROME: chrome,
    CARGO_LOG: cargoLog,
    // The bench lock and the run lock are scratch files: the run takes no host lock.
    BENCH_LOCK_FILE: path.join(sandbox, 'pn-runs', '.bench.lock'),
    BENCH_RUN_LOCK_FILE: path.join(sandbox, 'pn-runs', '.bench-run.lock'),
  };
  const run = spawnSync(
    'bash',
    [path.join(tree, 'dev/poor-network/run.sh'), '--side', 'after', '--out-dir', out,
      '--build-dir', path.join(sandbox, 'build')],
    { encoding: 'utf8', env },
  );
  return { run, out, cargoLog };
}

test('run.sh refuses a synced tree with an uncommitted change before any side starts', () => {
  const tree = benchTree();
  fs.appendFileSync(path.join(tree, 'dev/poor-network/bench.mjs'), '// changed\n');
  const { run, out, cargoLog } = runSide(tree);
  assert.equal(run.status, 2, run.stderr);
  assert.match(run.stderr, /uncommitted changes/);
  assert.match(run.stderr, /dev\/poor-network\/bench\.mjs/);
  assert.equal(fs.existsSync(cargoLog), false, 'the run built nothing');
  assert.deepEqual(fs.readdirSync(out), [], 'the run wrote no run directory');
});

test('run.sh lets a synced tree that matches its origin on to its first build', () => {
  const { run, cargoLog } = runSide(benchTree());
  assert.equal(run.status, 1, run.stderr);
  assert.match(run.stderr, /did not produce mock-home/);
  assert.equal(fs.readFileSync(cargoLog, 'utf8'), 'build --release --locked -p charliebot-mock-home\n');
});
