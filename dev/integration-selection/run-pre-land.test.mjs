import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, utimesSync,
  writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import reporter, { buildScope, filterScope, namePatterns, nodeConcurrency, parseNextestFailures, runInOrder,
  rustScope, withEmptyHome } from './pre-land-legs.mjs';
import { classify, makeBaseTree, planRounds, runPreLand, spawnRound, writeResult } from './run-pre-land.mjs';
import * as select from './select.mjs';

const FAILED = { binary: 'a::t', name: 'x' };
const round = (rustFailures = [], extra = {}) => ({
  rustFailures, nodeFailures: [], shellFailures: [], rustFilter: 'f', ...extra,
});

// Runs with a scripted sequence of round results and returns the outcome and the trees the rounds ran in.
async function run(results, plan = { rustFilter: 'f', narrowFilter: '', nodeFiles: [], shellFiles: [], notRun: [], narrowedReason: null }) {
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
  const done = await run([], { rustFilter: '', narrowFilter: '', nodeFiles: [], shellFiles: [], notRun: [], narrowedReason: null });
  assert.deepEqual([done.record.outcome, done.exitCode, done.trees], ['empty', 0, []]);
});

test('a first-run pass is passed', async () => {
  const done = await run([round()]);
  assert.deepEqual([done.record.outcome, done.exitCode, done.record.not_run], ['passed', 0, []]);
});

test('a pass that left selected targets out is passed_partial', async () => {
  const done = await run([round([], { notRun: ['b'] })],
    { rustFilter: 'f', narrowFilter: 'n', nodeFiles: [], shellFiles: [], notRun: ['a'], narrowedReason: null });
  assert.deepEqual([done.record.outcome, done.exitCode, done.record.not_run], ['passed_partial', 0, ['a', 'b']]);
});

test('a failure that passes on rerun is flaky and does not block', async () => {
  const done = await run([round([FAILED]), round()]);
  assert.deepEqual([done.record.outcome, done.exitCode, done.record.flaky_failures, done.trees],
    ['failed_flaky_or_base_red', 0, ['a::t x'], ['head', 'head']]);
});

test('a rerun gets 240 s, or the rest of the run budget when that is less', async () => {
  for (const [remaining, expected] of [[600, 240], [100, 100]]) {
    const caps = [];
    await classify({ rustFilter: 'f', narrowFilter: '', nodeFiles: [], shellFiles: [] }, {}, async ({ timeoutSecs }) => {
      caps.push(timeoutSecs);
      return caps.length === 1 ? round([FAILED]) : round();
    }, () => remaining);
    assert.deepEqual(caps, [remaining, expected]);
  }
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
    prepare: async () => ({ plan: { rustFilter: 'f', narrowFilter: '', nodeFiles: [], shellFiles: [], notRun: [], narrowedReason: null },
      headSha: 'h', baseSha: 'b' }),
    runRound: () => spawnRound('sh', ['-c', script], tmpdir(), 30),
  });
  assert.deepEqual([done.record.outcome, done.exitCode], ['not_ready', 0]);
});

test('a SIGTERM reaches the round once, and the run waits for the round to clean up', async () => {
  const root = mkdtempSync(path.join(tmpdir(), 'pre-land-stop-'));
  const cleaned = path.join(root, 'cleaned');
  const script = `trap 'sleep 0.02; touch "${cleaned}"; exit' TERM; echo ready >&2; while :; do sleep 0.005; done`;
  const write = process.stderr.write;
  // The script's ready line shows that its trap is set.
  process.stderr.write = (chunk) => {
    if (String(chunk).includes('ready')) {
      process.emit('SIGTERM');
      process.emit('SIGTERM');
    }
    return true;
  };
  try {
    const result = await spawnRound('bash', ['-c', script], root, 30);
    assert.deepEqual(result, { yielded: 'stopped by SIGTERM' });
    assert.equal(existsSync(cleaned), true);
    assert.equal(process.listenerCount('SIGTERM'), 0);
  } finally {
    process.stderr.write = write;
    rmSync(root, { recursive: true, force: true });
  }
});

test('all() narrows to the touched crates and the mapped binaries', () => {
  const mapping = {
    trackedFiles: [],
    cratePackages: [{ path: 'rust/crates/x', name: 'x' }],
    entries: [{ rust: 'binary_id(y::z) + binary_id(charliebot-structure::structure)',
      matchers: [{ match: (file) => file === 'rust/crates/x/a.rs' }] }],
  };
  const plan = planRounds({ rustFilter: 'all()', rustFilters: ['all()'], nodeFiles: [] },
    ['rust/crates/x/a.rs', 'Cargo.lock'], mapping, select);
  assert.equal(plan.rustFilter, 'binary_id(y::z) + package(=x)');
  assert.deepEqual(plan.notRun, []);
  mapping.cratePackages.push({ path: 'rust/crates/w', name: 'w' });
  assert.deepEqual(planRounds({ rustFilter: 'all()', rustFilters: ['all()'], nodeFiles: ['n.integration.test.js'] },
    ['Cargo.lock'], mapping, select).notRun, ['w', 'x', 'n.integration.test.js']);
});

const SCRIPT_TESTS = 'rust/crates/app/script-tests';
const WEB_TESTS = ['web/tests/a.integration.test.js', 'web/tests/b.integration.test.mjs'];
const IMPROVE_REMOTE = 'binary_id(charliebot-script-tests::improve_remote)';

// Plans a diff against the committed mapping, over a small set of tracked files.
function plan(...changedFiles) {
  const mapping = select.parseIntegrationPaths(
    readFileSync(new URL('../integration-paths.toml', import.meta.url), 'utf8'));
  mapping.trackedFiles = [...WEB_TESTS, 'dev/poor-network/lock.integration.test.mjs',
    'dev/improve/trial-side.integration.test.mjs', 'dev/improve/side-record.integration.test.mjs', `${SCRIPT_TESTS}/tests/switch_server/main.rs`,
    `${SCRIPT_TESTS}/tests/improve_remote/main.rs`, 'dev/improve/round-merge.test.sh',
    'dev/improve/round-job.test.sh'];
  mapping.cratePackages = [{ path: SCRIPT_TESTS, name: 'charliebot-script-tests' },
    { path: 'rust/crates/x', name: 'x' }];
  return planRounds(select.selectIntegrationTests(changedFiles, mapping), changedFiles, mapping, select);
}

test('an all() diff of scripts and the mapping runs no Node file and never improve_remote', () => {
  const planned = plan('dev/integration-paths.toml', 'scripts/switch-server.sh');
  assert.deepEqual(planned.nodeFiles, []);
  assert.match(planned.rustFilter, /switch_server/);
  assert.doesNotMatch(planned.rustFilter, /improve_remote/);
});

// A store or usage-read change reaches too many crates for its rdeps() filter, so only the entry keeps the switch check.
test('a reply-delivery or usage-read change keeps the switch check in the narrowed filter', () => {
  const mapping = select.parseIntegrationPaths(
    readFileSync(new URL('../integration-paths.toml', import.meta.url), 'utf8'));
  mapping.trackedFiles = [];
  mapping.cratePackages = [{ path: 'rust/crates/runtime/store', name: 'charliebot-store' },
    { path: 'rust/crates/runtime/agents', name: 'charliebot-agents' }];
  const check = /binary_id\(charliebot-server::switch_actions\)/;
  for (const file of ['rust/crates/runtime/store/src/events.rs', 'rust/crates/runtime/agents/src/usage.rs']) {
    const selection = select.selectIntegrationTests([file], mapping);
    assert.match(selection.rustFilter, check);
    assert.match(planRounds(selection, [file], mapping, select).narrowFilter, check);
  }
});

// PR 8678: a tasks change broke a cron test while the narrowed filter held the tasks package only.
test('a tasks source change keeps the cron tests in the narrowed filter', () => {
  const mapping = select.parseIntegrationPaths(
    readFileSync(new URL('../integration-paths.toml', import.meta.url), 'utf8'));
  mapping.trackedFiles = [];
  mapping.cratePackages = [{ path: 'rust/crates/runtime/tasks', name: 'charliebot-tasks' }];
  const file = 'rust/crates/runtime/tasks/src/git.rs';
  const planned = planRounds(select.selectIntegrationTests([file], mapping), [file], mapping, select);
  assert.match(planned.narrowFilter, /package\(=charliebot-tasks\)/);
  assert.match(planned.narrowFilter, /binary_id\(charliebot-cron\)/);
});

// PR 8592 broke the kit's side-record tests, which only a push to main ran.
test('a kit change runs the kit suites that build hosts can run, and other changes do not', () => {
  const kit = plan('dev/improve/github-post.sh');
  assert.deepEqual(kit.shellFiles, ['dev/improve/round-merge.test.sh']);
  // side-record.test.mjs runs once, through the integration file that imports it.
  assert.ok(kit.nodeFiles.includes('dev/improve/side-record.integration.test.mjs'));
  assert.ok(!kit.nodeFiles.includes('dev/improve/side-record.test.mjs'));
  assert.ok(kit.nodeFiles.includes('dev/improve/page-load/page-load.test.mjs'));
  assert.deepEqual(plan('rust/crates/x/a.rs').shellFiles, []);
});

test('a shell test that fails twice on head and passes on base blocks', async () => {
  const failed = round([], { shellFailures: [{ file: 'dev/improve/a.test.sh' }] });
  const done = await run([failed, failed, round()]);
  assert.deepEqual([done.record.outcome, done.record.real_failures], ['failed_real', ['dev/improve/a.test.sh']]);
});

test('all() keeps the Node files of the entries the diff matches', () => {
  assert.deepEqual(plan('Cargo.lock', 'web/static/app.js').nodeFiles, WEB_TESTS);
});

test('a change inside script-tests binaries selects those binaries, and a shared file selects the package', () => {
  const own = `${SCRIPT_TESTS}/tests/switch_server/disk.rs`;
  const narrowed = plan(own, 'dev/integration-paths.toml').rustFilter;
  assert.match(narrowed, /binary_id\(=charliebot-script-tests::switch_server\)/);
  assert.doesNotMatch(narrowed, /package\(/);
  for (const shared of ['Cargo.toml', 'tests/common/world.rs']) {
    assert.match(plan(own, `${SCRIPT_TESTS}/${shared}`, 'Cargo.lock').rustFilter,
      /package\(=charliebot-script-tests\)/);
  }
});

test('a web source scan selects no Node file, and other web code selects them', () => {
  const scan = 'web/tests/icon_rule.source.test.js';
  assert.deepEqual(plan(scan, 'rust/crates/x/a.rs').nodeFiles, []);
  assert.deepEqual(plan(scan, 'Cargo.lock').nodeFiles, []);
  assert.deepEqual(plan(scan, 'web/static/app.js').nodeFiles, WEB_TESTS);
});

test('improve_remote is subtracted from the filters that reach it and dropped where it is named', () => {
  const subtracted = ` - ${IMPROVE_REMOTE}`;
  const reaching = plan(`${SCRIPT_TESTS}/src/lib.rs`);
  assert.ok(reaching.rustFilter.includes('rdeps(=charliebot-script-tests)'));
  assert.ok(reaching.rustFilter.endsWith(subtracted));
  assert.ok(reaching.narrowFilter.endsWith(subtracted));
  assert.equal(plan(`${SCRIPT_TESTS}/tests/improve_remote/main.rs`, 'Cargo.lock').rustFilter, '');
  const named = plan('dev/improve/landing.sh').rustFilter;
  assert.match(named, /leak_checks/);
  assert.ok(named.endsWith(subtracted));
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

test('the nextest report reader', () => {
  const xml = '<testcase name="ok" classname="a::t"/><testcase name="x" classname="a::t"><failure/></testcase>';
  assert.deepEqual(parseNextestFailures(xml), [FAILED]);
});

// Each package as `name: [dependency names]`; a `bin:` prefix gives it a program.
const metadata = (packages) => ({ packages: Object.entries(packages).map(([key, dependencies]) => ({
  name: key.replace('bin:', ''),
  dependencies: dependencies.map((name) => ({ name })),
  targets: [{ kind: [key.startsWith('bin:') ? 'bin' : 'lib'] }],
})) });

test('an rdeps() filter narrows by the packages that depend on it, and names what it leaves out', () => {
  const chain = Object.fromEntries(Array.from({ length: 11 }, (_, i) => [`p${i}`, i ? [`p${i - 1}`] : []]));
  const graph = metadata({ ...chain, a: [], 'charliebot-server': ['a'], 'charliebot-script-tests': ['a'], structure: [] });
  const large = rustScope('rdeps(=p0) + binary_id(a::t)', 'package(=p0)', graph);
  assert.deepEqual([large.filter, large.packages, large.notRun],
    ['package(=p0)', ['p0'], [...Object.keys(chain).slice(1), 'a::t'].sort()]);
  // A small set keeps the server and leaves the unnamed script tests to their mapped binaries.
  const small = rustScope('rdeps(=a)', 'binary_id(charliebot-script-tests::x) + package(=a)', graph);
  assert.equal(small.filter,
    '((rdeps(=a)) - package(=charliebot-script-tests)) + (binary_id(charliebot-script-tests::x) + package(=a))');
  assert.deepEqual([small.packages, small.notRun],
    [['a', 'charliebot-script-tests', 'charliebot-server'], ['charliebot-script-tests']]);
  assert.deepEqual(rustScope('rdeps(=p8)', 'package(=p8)', graph),
    { filter: 'rdeps(=p8)', narrowed: false, packages: ['p10', 'p8', 'p9'], notRun: [] });
  const restricted = '(package(=a) & (test(/x/) | test(/y/)) + binary_id(b::t)) - binary_id(e::structure)';
  assert.deepEqual([...filterScope(restricted, graph).matched], ['a', 'b']);
  assert.equal(filterScope('test(/x/)', graph), null);
});

test('the build covers the programs of the selected packages, their dependencies and their test programs', () => {
  const graph = metadata({ 'bin:dep': [], lib: ['dep'], 'bin:other': [], 'bin:charliebot-cli': [],
    'bin:charliebot-server': [], 'charliebot-script-tests': ['charliebot-cli'] });
  assert.deepEqual(buildScope(['lib'], false, graph), ['-p', 'dep']);
  assert.deepEqual(buildScope(['charliebot-script-tests'], false, graph),
    ['-p', 'charliebot-cli', '-p', 'charliebot-server']);
  assert.deepEqual(buildScope([], true, graph), ['-p', 'charliebot-server']);
  assert.deepEqual(buildScope(null, false, graph), ['--workspace']);
});

test('a round that times out records the filter it chose, and a not_ready run leaves no result file', async () => {
  const done = await run([round([], { timedOut: true, narrowed: 'why', rustFilter: 'narrow' })]);
  assert.deepEqual([done.record.narrowed_reason, done.record.rust_filter], ['why', 'narrow']);
  const root = mkdtempSync(path.join(tmpdir(), 'pre-land-result-'));
  const file = path.join(root, 'result.json');
  writeResult(file, { outcome: 'passed' });
  writeResult(file, { outcome: 'not_ready' });
  assert.equal(existsSync(file), false);
  rmSync(root, { recursive: true, force: true });
});

test('a failed subtest is run again together with its parents', async () => {
  const events = [['test:start', 'parent', 0], ['test:start', 'leaf (1)', 1], ['test:fail', 'leaf (1)', 1]]
    .map(([type, name, nesting]) => ({ type, data: { name, nesting, file: 'a.js' } }));
  const failures = [];
  for await (const line of reporter(events)) failures.push(JSON.parse(line));
  assert.deepEqual(namePatterns(failures), ['--test-name-pattern=^parent$', '--test-name-pattern=^leaf \\(1\\)$']);
});

test('the node leg stays within its concurrency bound on any host', () => {
  assert.ok(nodeConcurrency(64) <= 6);
  assert.ok(nodeConcurrency(1) >= 1);
});

test('the legs do not overlap, a failed leg does not stop the next, and a timeout does', async () => {
  const events = [];
  let timedOut = false;
  const leg = (name, end = () => {}) => async () => {
    events.push(`start ${name}`);
    await new Promise((resolve) => setImmediate(resolve));
    events.push(`end ${name}`);
    end();
  };
  const failing = (name) => leg(name, () => { throw new Error(name); });
  const settled = await runInOrder([failing('rust'), failing('node')], () => timedOut);
  assert.deepEqual(events, ['start rust', 'end rust', 'start node', 'end node']);
  assert.deepEqual(settled.map((entry) => entry.reason.message), ['rust', 'node']);
  events.length = 0;
  await runInOrder([leg('rust', () => { timedOut = true; }), leg('node')], () => timedOut);
  assert.deepEqual(events, ['start rust', 'end rust']);
});

test('tests run under a new HOME without a workspace, which is removed also after a failure', async () => {
  const host = mkdtempSync(path.join(tmpdir(), 'pre-land-host-'));
  const cached = path.join(host, '.cache', 'ms-playwright', 'chrome');
  mkdirSync(path.dirname(cached), { recursive: true });
  writeFileSync(cached, '');
  mkdirSync(path.join(host, 'workspace'));
  let home;
  await assert.rejects(withEmptyHome({ HOME: host, CARGO_HOME: '/cargo' }, async (env) => {
    home = env.HOME;
    assert.notEqual(home, host);
    assert.equal(existsSync(path.join(home, 'workspace')), false);
    assert.equal(existsSync(path.join(home, '.cache', 'ms-playwright', 'chrome')), true);
    assert.deepEqual([env.CARGO_HOME, env.RUSTUP_HOME], ['/cargo', path.join(host, '.rustup')]);
    throw new Error('leg');
  }), /leg/);
  assert.equal(existsSync(home), false);
  assert.equal(existsSync(cached), true);
  rmSync(host, { recursive: true, force: true });
});
