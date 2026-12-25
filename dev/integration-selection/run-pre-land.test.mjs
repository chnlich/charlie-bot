import assert from 'node:assert/strict';
import { test } from 'node:test';

import reporter, { countMatches, filterPackages, namePatterns, parseNextestFailures } from './pre-land-legs.mjs';
import { planRounds, runPreLand } from './run-pre-land.mjs';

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
