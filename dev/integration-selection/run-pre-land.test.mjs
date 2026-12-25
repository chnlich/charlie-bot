import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, utimesSync,
  writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import reporter, { countMatches, filterPackages, namePatterns, parseNextestFailures } from './pre-land-legs.mjs';
import { makeBaseTree, planRounds, runPreLand, spawnRound } from './run-pre-land.mjs';

const FAILED = { binary: 'a::t', name: 'x' };
const round = (rustFailures = [], extra = {}) => ({ rustFailures, nodeFailures: [], rustFilter: 'f', ...extra });

// Runs with a scripted sequence of round results and returns the outcome and the trees the rounds ran in.
async function run(results, plan = { rustFilter: 'f', narrowFilter: '', nodeFiles: [], narrowedReason: null }) {
  const trees = [];
  const done = await runPreLand({ timeoutSecs: 300 }, {
    prepare: async () => ({ plan, headSha: 'h', baseSha: 'b' }),
    runRound: async (_, tree) => {
      trees.push(tree);
      return results[trees.length - 1];
    },
  });
  return { ...done, trees };
}

test('an empty selection runs nothing and passes', async () => {
  const done = await run([], { rustFilter: '', narrowFilter: '', nodeFiles: [], narrowedReason: null });
  assert.deepEqual([done.record.outcome, done.exitCode, done.trees], ['empty', 0, []]);
});

test('a first-run pass is passed', async () => {
  const done = await run([round()]);
  assert.deepEqual([done.record.outcome, done.exitCode], ['passed', 0]);
});

test('a failure that passes on rerun is flaky and does not block', async () => {
  const done = await run([round([FAILED]), round()]);
  assert.deepEqual([done.record.outcome, done.exitCode, done.record.flaky_failures, done.trees],
    ['failed_flaky_or_base_red', 0, ['a::t x'], ['head', 'head']]);
});

test('a failure that the base shares does not block', async () => {
  const done = await run([round([FAILED]), round([FAILED]), round([FAILED])]);
  assert.deepEqual([done.record.outcome, done.exitCode, done.record.base_red_failures],
    ['failed_flaky_or_base_red', 0, ['a::t x']]);
});

test('a failure twice on head that passes on base blocks', async () => {
  const done = await run([round([FAILED]), round([FAILED]), round()]);
  assert.deepEqual([done.record.outcome, done.exitCode, done.record.real_failures, done.trees],
    ['failed_real', 1, ['a::t x'], ['head', 'head', 'base']]);
});

test('a timed out round stops the landing', async () => {
  const late = await run([round([], { timedOut: true })]);
  assert.deepEqual([late.record.outcome, late.exitCode], ['timed_out', 124]);
});

test('a wait for a build slot stops the round and ends not_ready', async () => {
  const script = "echo 'remote-exec: waiting for a build slot' >&2; exec sleep 30";
  const done = await runPreLand({ timeoutSecs: 300 }, {
    prepare: async () => ({ plan: { rustFilter: 'f', narrowFilter: '', nodeFiles: [], narrowedReason: null },
      headSha: 'h', baseSha: 'b' }),
    runRound: () => spawnRound('sh', ['-c', script], tmpdir(), 30),
  });
  assert.deepEqual([done.record.outcome, done.exitCode], ['not_ready', 0]);
});

test('all() narrows to the touched crates and the mapped binaries', () => {
  const mapping = {
    cratePackages: [{ path: 'rust/crates/x', name: 'x' }],
    entries: [{ rust: 'binary_id(y::z) + binary_id(charliebot-structure::structure)',
      matchers: [{ match: (file) => file === 'rust/crates/x/a.rs' }] }],
  };
  const plan = planRounds({ rustFilter: 'all()', rustFilters: ['all()'], nodeFiles: [] },
    ['rust/crates/x/a.rs', 'Cargo.lock'], mapping);
  assert.equal(plan.rustFilter, 'binary_id(y::z) + package(=x)');
});

test('a fixed base tree path is reused and keeps the file time of unchanged files only', () => {
  const root = mkdtempSync(path.join(tmpdir(), 'pre-land-base-tree-'));
  const fixed = path.join(root, 'base');
  const commit = path.join(root, 'commit');
  mkdirSync(fixed);
  mkdirSync(commit);
  // Both versions of changed.rs have one size and an archive date older than the tree, as an older commit's would.
  const old = new Date('2001-01-01T00:00:00Z');
  const built = new Date('2002-01-01T00:00:00Z');
  for (const [file, before, after] of [['same.rs', 'same', 'same'], ['changed.rs', 'one', 'two']]) {
    writeFileSync(path.join(fixed, file), before);
    utimesSync(path.join(fixed, file), built, built);
    writeFileSync(path.join(commit, file), after);
    utimesSync(path.join(commit, file), old, old);
  }
  writeFileSync(path.join(fixed, 'stale.txt'), 'an older base commit');
  // Only the archive step is stubbed, with the files of `commit`.
  const run = (command, args) => {
    const [name, argv] = command === 'git'
      ? ['tar', ['-cf', args.find((arg) => arg.startsWith('--output=')).slice('--output='.length), '-C', commit, '.']]
      : [command, args];
    assert.equal(spawnSync(name, argv).status, 0);
  };
  const directory = makeBaseTree('base-sha', fixed, run);
  assert.equal(directory, path.resolve(fixed));
  assert.equal(existsSync(path.join(directory, 'stale.txt')), false);
  assert.equal(existsSync(path.join(directory, '.pre-land/pre-land-legs.mjs')), true);
  assert.equal(existsSync(path.join(directory, '.pre-land/run-filter.mjs')), true);
  assert.equal(statSync(path.join(directory, 'same.rs')).mtimeMs, built.getTime());
  assert.equal(readFileSync(path.join(directory, 'changed.rs'), 'utf8'), 'two');
  assert.ok(statSync(path.join(directory, 'changed.rs')).mtimeMs > built.getTime());
  rmSync(root, { recursive: true, force: true });
});

test('the nextest report, list and filter readers', () => {
  const xml = '<testcase name="ok" classname="a::t"/><testcase name="x" classname="a::t"><failure/></testcase>';
  assert.deepEqual(parseNextestFailures(xml), [FAILED]);
  const suite = { testcases: { x: { 'filter-match': { status: 'matches' } } } };
  assert.deepEqual(countMatches({ 'rust-suites': { a: suite } }), { binaries: 1, tests: 1 });
  assert.deepEqual(filterPackages('package(=a) + binary_id(b::c)'), ['a', 'b']);
  assert.equal(filterPackages('rdeps(=a)'), null);
});

test('a failed subtest is run again together with its parents', async () => {
  const events = [['test:start', 'parent', 0], ['test:start', 'leaf (1)', 1], ['test:fail', 'leaf (1)', 1]]
    .map(([type, name, nesting]) => ({ type, data: { name, nesting, file: 'a.js' } }));
  const failures = [];
  for await (const line of reporter(events)) failures.push(JSON.parse(line));
  assert.deepEqual(namePatterns(failures), ['--test-name-pattern=^parent$', '--test-name-pattern=^leaf \\(1\\)$']);
});
