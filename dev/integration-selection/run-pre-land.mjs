// Runs the integration tests a diff selects before a landing writes main, and classifies each failure so only a
// confirmed regression blocks: a test that fails on the head, fails again on a rerun, and passes on the merge base is
// real. One that passes on the rerun is flaky, and one that also fails on the base is base-red; both exit 0 and are
// recorded for telemetry.
//
//   node dev/integration-selection/run-pre-land.mjs [--base <ref>] [--head <sha>]
//       [--timeout-secs <N>] [--result-file <path>] [--base-tree <path>]
//
// --head must be the checked-out commit of a clean worktree, because the head round runs the worktree. --timeout-secs
// defaults to PRE_LAND_INTEGRATION_TIMEOUT_SECS, else 300, and bounds the whole run. With
// `charliebot config get remote_run.hosts` set, each round (pre-land-legs.mjs) runs through dev/remote-run/run.sh;
// without it, on this host. One round holds both legs, because run.sh locks its tree for the whole command.
// The base round runs in a `git archive` of the merge base. --base-tree names the directory that holds it: a fixed
// path keeps the remote build tree warm between runs (makeBaseTree); without it, a temporary directory is made and
// removed.
// A round that has to wait for a build slot is stopped and the run ends not_ready, which leaves the slots to landings.
// A not_ready run writes no result file, so a later run of the same head tries again.
// No round runs the Core critical tests (core-tests.mjs), which pull request CI runs, and `not_run` omits them.
// `not_run` in the result names the selected packages, binaries and Node files that narrowing left out. A run that
// would end passed or empty with such a target ends passed_partial.
// Exit: 0 passed, passed_partial, empty, not_ready or failed_flaky_or_base_red; 1 failed_real; 124 timed_out; 2 error.

import { spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync,
  writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

import { coreTests, isCoreNodeFile } from './core-tests.mjs';
import { improveSuites } from './improve-suites.mjs';
import { droppedTargets, filterScope, RESULT_MARKER, spawnWithoutInheritedFiles } from './pre-land-legs.mjs';

const selectorDirectory = path.dirname(fileURLToPath(import.meta.url));
const repositoryRoot = path.resolve(selectorDirectory, '../..');
const STRUCTURE_BINARY_ID = 'charliebot-structure::structure';
// Its tests need a user D-Bus session (`systemd-run --user`), which a remote-exec run on a build host lacks, so they
// all fail there. CI on main still runs them.
const IMPROVE_REMOTE_BINARY_ID = 'charliebot-script-tests::improve_remote';
const SCRIPT_TESTS_PACKAGE = 'charliebot-script-tests';
// A source scan under web/tests/, which the frontend-test job of CI runs.
const WEB_SOURCE_TEST = /^web\/tests\/.*\.source\.test\.m?js$/;
// A single-test rerun can hold a browser test that waits 90 s before it fails (switch_actions), plus the build host's
// sync and startup.
const RERUN_CAP_SECS = 240;
// The line remote-exec.pl prints when a run waits for a build slot. Only the whole line counts: the output of a test
// that quotes it is indented or prefixed.
const SLOT_WAIT_LINE = 'remote-exec: waiting for a build slot';
const EXIT_CODES = {
  passed: 0, passed_partial: 0, empty: 0, not_ready: 0, failed_flaky_or_base_red: 0, failed_real: 1, timed_out: 124, error: 2,
};

const rustKey = (test) => `${test.binary} ${test.name}`;
const nodeKey = (test) => `${test.file} > ${test.name}`;
const shellKey = (test) => test.file;

class TimedOut extends Error {}
class Yielded extends Error {}

// The union of filter terms without what this run leaves out: structure, which dev/check-pre-land.sh runs,
// improve_remote, and the Core critical tests. A term that is wholly left out is dropped, and what a remaining term can
// still match is subtracted. `keepCovered` keeps the terms Core covers, subtracted: rustScope() needs a non-empty
// narrow filter to narrow by, even one that matches no test.
function withoutSkipped(terms, core, { keepCovered = false } = {}) {
  const skipped = [STRUCTURE_BINARY_ID, IMPROVE_REMOTE_BINARY_ID];
  const packageOf = (id) => id.split('::')[0];
  // A mapping entry's filter is often a union of plain terms, each of which is judged alone.
  const union = /^(?:(?:binary_id|package)\([^()]+\)(?: \+ |$))+$/;
  const parts = [...new Set(terms.flatMap((term) => (union.test(term) ? term.split(' + ') : [term])))];
  const filter = parts.filter((term) => {
    const [, kind, id] = /^(binary_id|package)\(=?([^()]+)\)$/.exec(term) ?? [];
    if (id === undefined) return true;
    if (kind === 'binary_id' && skipped.includes(id)) return false;
    if (keepCovered) return true;
    return !(core.packages.includes(packageOf(id)) || (kind === 'binary_id' && core.binaries.includes(id)));
  }).join(' + ');
  if (filter === '') return '';
  // A package or rdeps() term reaches a binary without naming it.
  const reaches = (name) => filter.includes('rdeps(') || new RegExp(`package\\(=?${name}\\)`).test(filter);
  const subtracted = [
    ...skipped.filter((id) => filter.includes(id) || (id === IMPROVE_REMOTE_BINARY_ID && reaches(SCRIPT_TESTS_PACKAGE)))
      .map((id) => `binary_id(${id})`),
    ...core.packages.filter((name) => reaches(name) || filter.includes(`binary_id(${name})`))
      .map((name) => `package(=${name})`),
    ...core.binaries.filter((id) => reaches(packageOf(id)) || filter.includes(id)).map((id) => `binary_id(=${id})`),
  ];
  return subtracted.length === 0 ? filter : [`(${filter})`, ...subtracted].join(' - ');
}

// The script-tests binaries that hold every changed file of that package, or null when a file is outside all of them
// (the manifest, src/, tests/common/): such a file can reach any binary.
function scriptTestBinaries(changedFiles, crate, trackedFiles) {
  const binaries = new Set();
  for (const file of changedFiles.filter((candidate) => candidate.startsWith(`${crate.path}/`))) {
    const name = /^tests\/([^/]+)\//.exec(file.slice(crate.path.length + 1))?.[1];
    if (name === undefined || !trackedFiles.includes(`${crate.path}/tests/${name}/main.rs`)) return null;
    binaries.add(name);
  }
  return [...binaries];
}

// The directly touched crates and the binary_id entries the diff matches, which replace an all() or a large rdeps()
// selection. A change inside script-tests' own test binaries selects those binaries only.
function narrowTerms(changedFiles, mapping) {
  const terms = new Set();
  for (const file of changedFiles) {
    const crate = mapping.cratePackages.filter((candidate) => file.startsWith(`${candidate.path}/`))
      .sort((left, right) => right.path.length - left.path.length)[0];
    if (crate !== undefined) {
      const binaries = crate.name === SCRIPT_TESTS_PACKAGE
        ? scriptTestBinaries(changedFiles, crate, mapping.trackedFiles) : null;
      if (binaries === null) terms.add(`package(=${crate.name})`);
      else for (const name of binaries) terms.add(`binary_id(=${SCRIPT_TESTS_PACKAGE}::${name})`);
    }
    for (const entry of mapping.entries) {
      if (entry.rust === undefined || !entry.matchers.some((matcher) => matcher.match(file))) continue;
      for (const [term] of entry.rust.matchAll(/binary_id\(=?[^)]+\)/g)) terms.add(term);
    }
  }
  return [...terms].sort();
}

// The Node files of the entries the diff matches, plus the integration tests it changes. A source scan under web/tests/
// selects none. `select` is select.mjs, which loads only after its packages are installed.
function narrowNodeFiles(changedFiles, mapping, select) {
  const mapped = changedFiles.filter((file) => !WEB_SOURCE_TEST.test(file)
    && mapping.entries.some((entry) => entry.matchers.some((matcher) => matcher.match(file))));
  const changedTests = select.nodeIntegrationFiles(changedFiles.filter((file) => mapping.trackedFiles.includes(file)));
  // Every file passed here matches an entry, so none of them selects all().
  const entryFiles = select.selectIntegrationTests(mapped.filter((file) => !select.isWorkspaceFile(file)),
    mapping).nodeFiles;
  return [...new Set([...entryFiles, ...changedTests])].sort();
}

// The selection of one diff as the first round runs it.
export function planRounds(selection, changedFiles, mapping, select) {
  const core = coreTests(repositoryRoot);
  const local = (file) => !isCoreNodeFile(file, core, repositoryRoot);
  const terms = narrowTerms(changedFiles, mapping);
  const improve = improveSuites(changedFiles, mapping.trackedFiles, repositoryRoot);
  const nodeFiles = [...new Set([...narrowNodeFiles(changedFiles, mapping, select), ...improve.nodeFiles])]
    .filter(local).sort();
  const { shellFiles } = improve;
  const droppedNodeFiles = selection.nodeFiles.filter((file) => local(file) && !nodeFiles.includes(file));
  if (selection.rustFilter === 'all()') {
    const workspace = { packages: mapping.cratePackages.map(({ name }) => ({ name, dependencies: [] })) };
    const names = mapping.cratePackages.filter(({ name }) => !core.packages.includes(name))
      .map(({ name }) => `package(=${name})`).join(' + ');
    const narrow = withoutSkipped(terms, core);
    const notRun = [...droppedTargets(filterScope(names, workspace), filterScope(narrow, workspace)),
      ...droppedNodeFiles];
    return { rustFilter: narrow, narrowFilter: '', nodeFiles, shellFiles, notRun,
      narrowedReason: 'all() selected: running directly touched crates and mapped binaries' };
  }
  const rustFilter = withoutSkipped(selection.rustFilters, core);
  // Only an rdeps() filter can grow past the budget, and the head round counts its packages.
  const narrow = rustFilter.includes('rdeps(') ? withoutSkipped(terms, core, { keepCovered: true }) : '';
  return { rustFilter, narrowFilter: narrow, nodeFiles, shellFiles, notRun: droppedNodeFiles,
    narrowedReason: null };
}

// Runs the first round and, for its failures, the rerun and the base round. `runRound(request, tree)` returns the
// legs result; `tree` is 'head' or 'base'. Fills `record` as it goes, so a stopped run keeps what it learned.
export async function classify(plan, record, runRound, remainingSecs) {
  if (plan.rustFilter === '' && plan.nodeFiles.length === 0 && plan.shellFiles.length === 0) return 'empty';
  const round = async (request, tree, cap = Infinity, keep = () => {}) => {
    const timeoutSecs = Math.min(remainingSecs(), cap);
    if (timeoutSecs <= 0) throw new TimedOut();
    const result = await runRound({ ...request, timeoutSecs }, tree);
    keep(result);
    if (result.timedOut) throw new TimedOut();
    if (result.yielded) throw new Yielded(result.yielded);
    if (result.error !== undefined) throw new Error(result.error);
    return result;
  };

  // A round that stops early still reports the filter it chose.
  const keepFilter = ({ rustFilter, narrowed, notRun }) => {
    if (notRun?.length) record.not_run = [...new Set([...record.not_run, ...notRun])];
    if (rustFilter !== undefined) record.rust_filter = rustFilter;
    if (narrowed) Object.assign(record, { narrowed: true, narrowed_reason: narrowed });
  };
  const first = await round({ rustFilter: plan.rustFilter, narrowFilter: plan.narrowFilter,
    nodeFiles: plan.nodeFiles, shellFiles: plan.shellFiles }, 'head', Infinity, keepFilter);
  const failed = { rust: first.rustFailures, node: first.nodeFailures, shell: first.shellFailures };
  if (failed.rust.length + failed.node.length + failed.shell.length === 0) return 'passed';

  const rerun = await round({ rustTests: failed.rust, nodeTests: failed.node, shellTests: failed.shell }, 'head', RERUN_CAP_SECS);
  const stillRust = new Set(rerun.rustFailures.map(rustKey));
  const stillNode = new Set(rerun.nodeFailures.map(nodeKey));
  const stillShell = new Set(rerun.shellFailures.map(shellKey));
  record.flaky_failures = [
    ...failed.rust.map(rustKey).filter((key) => !stillRust.has(key)),
    ...failed.node.map(nodeKey).filter((key) => !stillNode.has(key)),
    ...failed.shell.map(shellKey).filter((key) => !stillShell.has(key)),
  ];
  const twice = {
    rust: failed.rust.filter((test) => stillRust.has(rustKey(test))),
    node: failed.node.filter((test) => stillNode.has(nodeKey(test))),
    shell: failed.shell.filter((test) => stillShell.has(shellKey(test))),
  };
  if (twice.rust.length + twice.node.length + twice.shell.length === 0) return 'failed_flaky_or_base_red';

  const base = await round({ rustTests: twice.rust, nodeTests: twice.node, shellTests: twice.shell, onBase: true }, 'base');
  const red = new Set([...base.rustFailures.map(rustKey), ...base.nodeFailures.map(nodeKey),
    ...base.shellFailures.map(shellKey)]);
  const keys = [...twice.rust.map(rustKey), ...twice.node.map(nodeKey), ...twice.shell.map(shellKey)];
  record.base_red_failures = keys.filter((key) => red.has(key));
  record.real_failures = keys.filter((key) => !red.has(key));
  return record.real_failures.length > 0 ? 'failed_real' : 'failed_flaky_or_base_red';
}

export async function runPreLand(options, { prepare, runRound, now = Date.now }) {
  const started = now();
  const record = {
    schema_version: 1, head_sha: null, base_sha: null, outcome: 'error', narrowed: false, narrowed_reason: null,
    rust_filter: '', node_files: [], real_failures: [], flaky_failures: [], base_red_failures: [],
    not_run: [], duration_ms: 0, finished_at: null,
  };
  const remainingSecs = () => options.timeoutSecs - Math.floor((now() - started) / 1000);
  try {
    const { plan, headSha, baseSha } = await prepare(options);
    Object.assign(record, { head_sha: headSha, base_sha: baseSha, node_files: plan.nodeFiles,
      not_run: plan.notRun, rust_filter: plan.rustFilter, narrowed: plan.narrowedReason !== null, narrowed_reason: plan.narrowedReason });
    record.outcome = await classify(plan, record, runRound, remainingSecs);
    if (record.not_run.length > 0 && (record.outcome === 'passed' || record.outcome === 'empty')) {
      record.outcome = 'passed_partial';
    }
  } catch (error) {
    if (error instanceof TimedOut) {
      record.outcome = 'timed_out';
    } else if (error instanceof Yielded) {
      record.outcome = 'not_ready';
      process.stderr.write(`run-pre-land: ${error.message}; yielded\n`);
    } else {
      process.stderr.write(`run-pre-land: ${error.stack}\n`);
    }
  }
  record.duration_ms = now() - started;
  record.finished_at = new Date(now()).toISOString();
  return { record, exitCode: EXIT_CODES[record.outcome] };
}

function capture(command, args, cwd = repositoryRoot) {
  const done = spawnSync(command, args, { cwd, encoding: 'utf8', maxBuffer: 1 << 28 });
  if (done.error !== undefined) throw new Error(`${command} could not start: ${done.error.message}`);
  if (done.status !== 0) throw new Error(`${command} ${args.join(' ')} exited ${done.status}: ${done.stderr.trim()}`);
  return done.stdout;
}

async function prepare({ base, head }) {
  const headSha = capture('git', ['rev-parse', '--verify', `${head}^{commit}`]).trim();
  if (headSha !== capture('git', ['rev-parse', 'HEAD']).trim()) throw new Error(`${head} is not the checked-out commit`);
  if (capture('git', ['status', '--porcelain']) !== '') throw new Error('the worktree has uncommitted changes');
  const baseSha = capture('git', ['merge-base', base, headSha]).trim();
  if (!existsSync(path.join(selectorDirectory, 'node_modules'))) {
    capture('npm', ['ci', '--ignore-scripts', '--no-audit', '--no-fund'], selectorDirectory);
  }
  const select = await import('./select.mjs');
  const mapping = select.parseIntegrationPaths(
    readFileSync(path.join(repositoryRoot, 'dev/integration-paths.toml'), 'utf8'));
  const list = (args) => capture('git', args).split('\0').filter(Boolean);
  mapping.trackedFiles = list(['ls-files', '-z']);
  mapping.cratePackages = select.workspaceCratePackages(mapping.trackedFiles, repositoryRoot);
  const changedFiles = list(['diff', '--name-only', '-z', '--no-renames', `${baseSha}..${headSha}`]);
  const selection = select.selectIntegrationTests(changedFiles, mapping);
  return { plan: planRounds(selection, changedFiles, mapping, select), headSha, baseSha };
}

function hasBuildHosts() {
  const done = spawnSync('charliebot', ['config', 'get', 'remote_run.hosts'], { encoding: 'utf8' });
  if (done.error?.code === 'ENOENT') return false;
  return done.status === 0 && done.stdout.trim() !== '';
}

// A tree of the base commit, with the round runner copied in: the base may not hold it. A fixed path is reused, so the
// build host's tree of it keeps its build outputs between runs; a temporary one is removed after. Cargo rebuilds by
// file time and `git archive` dates every file at its commit, so a fixed path is updated from a staging extraction:
// only files whose content differs are written, dated now, and files the commit lacks are deleted.
export function makeBaseTree(baseSha, fixedPath, run = capture) {
  const staging = mkdtempSync(path.join(tmpdir(), 'pre-land-base-'));
  let directory = staging;
  if (fixedPath !== undefined) {
    directory = path.resolve(fixedPath);
    for (const source of [process.cwd(), repositoryRoot]) {
      if (path.relative(directory, source).split(path.sep)[0] !== '..') {
        throw new Error(`Refusing to clear a base tree containing ${source}`);
      }
    }
  }
  const archive = path.join(staging, '.base.tar');
  run('git', ['archive', '--format=tar', `--output=${archive}`, baseSha]);
  run('tar', ['-xf', archive, '-C', staging]);
  rmSync(archive);
  const runner = path.join(staging, '.pre-land');
  mkdirSync(runner);
  for (const file of ['pre-land-legs.mjs', 'run-filter.mjs']) {
    copyFileSync(path.join(selectorDirectory, file), path.join(runner, file));
  }
  if (fixedPath !== undefined) {
    mkdirSync(directory, { recursive: true });
    run('rsync', ['-rlp', '--checksum', '--delete', `${staging}/`, `${directory}/`]);
    rmSync(staging, { recursive: true, force: true });
  }
  return directory;
}

// One round as a child process. The grace beyond the round's own limit covers the sync; past it the child is
// stopped, and run.sh passes the signal on to the build host. A wait for a build slot stops it the same way, and so does
// a SIGTERM to this process, which then waits for the child to end. The child gets one SIGTERM only: a second one would
// end run.sh while it stops the remote build.
export function spawnRound(command, args, cwd, timeoutSecs) {
  return new Promise((resolve, reject) => {
    const child = spawnWithoutInheritedFiles(command, args, { cwd, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '';
    let expired = false;
    let yielded;
    let signalled = false;
    let partialLine = '';
    const stop = () => {
      if (!signalled) child.kill('SIGTERM');
      signalled = true;
    };
    const yieldFor = (reason) => {
      yielded ??= reason;
      stop();
    };
    const terminated = () => yieldFor('stopped by SIGTERM');
    process.on('SIGTERM', terminated);
    child.stdout.on('data', (chunk) => { stdout += chunk; });
    child.stderr.on('data', (chunk) => {
      process.stderr.write(chunk);
      const lines = `${partialLine}${chunk}`.split('\n');
      partialLine = lines.pop();
      if (lines.includes(SLOT_WAIT_LINE)) yieldFor('every build slot is busy');
    });
    const timer = setTimeout(() => {
      expired = true;
      stop();
    }, (timeoutSecs + 5) * 1000);
    child.on('error', reject);
    child.on('close', (code) => {
      clearTimeout(timer);
      process.off('SIGTERM', terminated);
      const line = stdout.split('\n').find((candidate) => candidate.startsWith(RESULT_MARKER));
      const result = line === undefined ? undefined : JSON.parse(line.slice(RESULT_MARKER.length));
      if (yielded !== undefined) resolve({ yielded });
      else if (expired) resolve({ ...result, timedOut: true });
      else if (result === undefined) reject(new Error(`${command} exited ${code} with no result`));
      else resolve(result);
    });
  });
}

export function writeResult(file, record) {
  if (record.outcome === 'not_ready') {
    rmSync(file, { force: true });
    return;
  }
  writeFileSync(`${file}.tmp`, `${JSON.stringify(record, null, 2)}\n`);
  renameSync(`${file}.tmp`, file);
}

async function main() {
  const { values } = parseArgs({ options: {
    base: { type: 'string', default: 'origin/main' },
    head: { type: 'string', default: 'HEAD' },
    'timeout-secs': { type: 'string', default: process.env.PRE_LAND_INTEGRATION_TIMEOUT_SECS ?? '300' },
    'result-file': { type: 'string' },
    'base-tree': { type: 'string' },
  } });
  const timeoutSecs = Number(values['timeout-secs']);
  if (!Number.isInteger(timeoutSecs) || timeoutSecs <= 0) {
    throw new Error(`--timeout-secs must be a positive whole number: ${values['timeout-secs']}`);
  }
  const remote = hasBuildHosts();
  if (!remote) process.stderr.write('run-pre-land: remote_run.hosts is unset; running selected integration locally\n');
  let baseSha;
  let baseTree;
  const runRound = (request, tree) => {
    if (tree === 'base') baseTree = makeBaseTree(baseSha, values['base-tree']);
    const cwd = tree === 'base' ? baseTree : repositoryRoot;
    const legs = tree === 'base' ? '.pre-land/pre-land-legs.mjs' : 'dev/integration-selection/pre-land-legs.mjs';
    const args = [legs, Buffer.from(JSON.stringify(request)).toString('base64')];
    if (request.rustFilter || request.rustTests?.length || request.nodeFiles?.length || request.nodeTests?.length) {
      args.push('--cargo-build');
    }
    return remote
      ? spawnRound(path.join(repositoryRoot, 'dev/remote-run/run.sh'), ['node', ...args], cwd, request.timeoutSecs)
      : spawnRound('node', args, cwd, request.timeoutSecs);
  };
  const { record, exitCode } = await runPreLand({ base: values.base, head: values.head, timeoutSecs }, {
    prepare: async (options) => {
      const prepared = await prepare(options);
      baseSha = prepared.baseSha;
      return prepared;
    },
    runRound,
  });
  if (baseTree !== undefined && values['base-tree'] === undefined) {
    rmSync(baseTree, { recursive: true, force: true });
  }
  if (values['result-file'] !== undefined) writeResult(values['result-file'], record);
  for (const name of record.real_failures) process.stdout.write(`selected-integration failed: ${name}\n`);
  if (record.not_run.length > 0) process.stderr.write(`run-pre-land: not run: ${record.not_run.join(', ')}\n`);
  process.stdout.write(`run-pre-land: ${record.outcome} in ${Math.round(record.duration_ms / 1000)} s\n`);
  process.exitCode = exitCode;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) await main();
