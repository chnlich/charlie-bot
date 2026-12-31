// Runs one round of selected integration tests in the current tree and prints the failures as one JSON line.
// run-pre-land.mjs starts it on a build host, in the head tree and in a tree of the base commit, so it imports only
// Node builtins: the base tree may predate this file and receives a copy.
//
//   node pre-land-legs.mjs <base64 JSON request> [--cargo-build]
//
// --cargo-build is read by dev/remote-run/run.sh, which checks a build host's free space for a command naming cargo.
// The request is {timeoutSecs, rustFilter, narrowFilter, rustTests, nodeFiles, nodeTests, shellFiles, shellTests,
// onBase}. A round runs either a filter and whole node and shell test files, or the listed failed tests again. The file
// is also the Node test reporter that records failures.

import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync } from 'node:fs';
import path from 'node:path';
import { availableParallelism, tmpdir } from 'node:os';
import process from 'node:process';
import { fileURLToPath } from 'node:url';

import { runFilterset } from './run-filter.mjs';

export const RESULT_MARKER = 'PRE_LAND_RESULT ';
// SIGTERM cleanup has to finish inside the Rust runner's 25 s STOP_GRACE, so the TERM-to-KILL grace stays well
// below it.
export const PROCESS_GROUP_STOP_GRACE_MS = 10_000;

// A child process must not hold the parent's inherited lock files. Node passes such open descriptors on, so each
// command starts through a shell that closes every descriptor above stderr before `exec`; the shell keeps only the
// standard streams that the spawn options set. The process id and process group stay the command's own.
export function spawnWithoutInheritedFiles(command, args, options) {
  const closeFiles = 'for entry in /proc/self/fd/*; do ' +
    'fd=${entry##*/}; ' +
    "case $fd in ''|*[!0-9]*|[012]) ;; *) eval \"exec $fd>&-\";; esac; " +
    'done; exec "$@"';
  return spawn('bash', ['-c', closeFiles, 'close-inherited-files', command, ...args], options);
}

// Watches every child process group the round starts, and on SIGTERM ends each group, waits until it is gone, and only
// then exits. Children start through spawnWithoutInheritedFiles, so the inherited lock descriptors stay with this
// process and the locks are released when it exits; waiting here is what keeps a compile from outliving them.
// A process that ignores SIGTERM is killed after graceMs. The runners' synthetic scripts exercise this path.
export function stopProcessGroupsOnSigterm({
  graceMs = PROCESS_GROUP_STOP_GRACE_MS,
  exit = (code) => process.exit(code),
} = {}) {
  const groups = new Set();
  let stopping = false;
  let forceSent = false;
  let finished = false;

  const groupAlive = (pid) => {
    try {
      process.kill(-pid, 0);
      return true;
    } catch (error) {
      return error.code === 'EPERM';
    }
  };
  const scan = () => {
    for (const pid of groups) if (!groupAlive(pid)) groups.delete(pid);
    if (stopping && groups.size === 0 && !finished) {
      finished = true;
      clearInterval(scanTimer);
      if (forceTimer) clearTimeout(forceTimer);
      exit(143);
    }
  };
  const scanTimer = setInterval(scan, 50);
  scanTimer.unref();
  let forceTimer = null;

  process.on('SIGTERM', () => {
    if (stopping) return;
    stopping = true;
    scanTimer.ref();
    forceTimer = setTimeout(() => {
      forceSent = true;
      for (const pid of groups) {
        try { process.kill(-pid, 'SIGKILL'); } catch { /* The group ended first. */ }
      }
    }, graceMs);
    for (const pid of groups) {
      try { process.kill(-pid, 'SIGTERM'); } catch { /* The group ended first. */ }
    }
    scan();
  });

  return {
    childStarted(child) {
      if (!child.pid) return;
      groups.add(child.pid);
      child.once('close', () => setTimeout(scan, 10));
      if (stopping) {
        try { process.kill(-child.pid, forceSent ? 'SIGKILL' : 'SIGTERM'); } catch { /* The group ended first. */ }
      }
    },
    stopRequested: () => stopping,
  };
}

// An rdeps() filter that reaches more packages than this runs the narrow filter instead. The workspace's sets hold
// either at most 9 packages or about 40, and a run of 40 takes most of the run budget, so no landing would see it end.
const MAX_PACKAGES = 10;
// Its tests are slow enough that an rdeps() filter which reaches it without naming it runs its mapped binaries only.
const SLOW_PACKAGE = 'charliebot-script-tests';
// dev/check-pre-land.sh runs it, so a run that leaves it out drops nothing.
const STRUCTURE_PACKAGE = 'charliebot-structure';
// The programs a package's tests look up beside their test binary that its Cargo dependencies do not include.
const TEST_PROGRAM_PACKAGES = {
  'charliebot-script-tests': ['charliebot-server', 'charliebot-mock-home', 'charliebot-improve-sandbox'],
  'charliebot-server': ['charliebot-cli'],
};

export default async function* reporter(source) {
  const started = new Map(); // By file: the name of the latest started test at each nesting level.
  for await (const event of source) {
    if (event.type !== 'test:start' && event.type !== 'test:fail') continue;
    const { name, file, nesting, details } = event.data;
    const names = started.get(file) ?? started.set(file, []).get(file);
    if (event.type === 'test:start') {
      names[nesting] = name;
      continue;
    }
    if (details?.type === 'suite' || details?.error?.failureType === 'subtestsFailed') continue;
    const failure = { file: file && path.relative(process.cwd(), file), name, parents: names.slice(0, nesting) };
    yield `${JSON.stringify(failure)}\n`;
  }
}

// Each Node test file may run a browser, and a round shares the memory limit of its remote run (remote-exec.pl) with
// everything it starts, so the count stays low on a host with many cores.
export const nodeConcurrency = (cpus = availableParallelism()) => Math.min(6, Math.max(1, cpus));

// Runs the legs one at a time, because two together exceed that memory limit. A null leg is absent. A failed leg does
// not stop the next one; a timeout does. Returns the legs that ran, in the form of Promise.allSettled.
export async function runInOrder(legs, timedOut) {
  const settled = [];
  for (const leg of legs.filter(Boolean)) {
    try {
      settled.push({ status: 'fulfilled', value: await leg() });
    } catch (reason) {
      settled.push({ status: 'rejected', reason });
    }
    if (timedOut()) break;
  }
  return settled;
}

// Calls `use` with the environment tests run in: `base` with a new HOME, removed afterwards. CI runners have no
// workspace directory under HOME, so a test that reaches the build host's one must fail here too. The toolchains keep
// their homes, and the browser cache stays reachable for dev/poor-network/chrome-binary.mjs, which looks under HOME.
export async function withEmptyHome(base, use) {
  const home = mkdtempSync(path.join(tmpdir(), 'pre-land-home-'));
  try {
    mkdirSync(path.join(home, '.cache'));
    symlinkSync(path.join(base.HOME, '.cache', 'ms-playwright'), path.join(home, '.cache', 'ms-playwright'));
    return await use({
      CARGO_HOME: path.join(base.HOME, '.cargo'), RUSTUP_HOME: path.join(base.HOME, '.rustup'), ...base, HOME: home,
    });
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
}

// The options that run the failed tests again. A subtest runs only when its parents are selected too: a pattern of
// its own name alone runs nothing, exits 0, and would pass for a rerun that passed.
export function namePatterns(tests) {
  const names = new Set(tests.flatMap((test) => [...test.parents, test.name]));
  return [...names].map((name) => `--test-name-pattern=^${name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}$`);
}

const unescapeXml = (text) => text.replace(/&(lt|gt|quot|apos|amp);/g,
  (_, name) => ({ lt: '<', gt: '>', quot: '"', apos: "'", amp: '&' })[name]);

// The failed testcases of a nextest JUnit report. The classname of each is its binary id.
export function parseNextestFailures(xml) {
  const failures = [];
  for (const [, attributes, body] of xml.matchAll(/<testcase\b([^>]*?)(?:\/>|>([\s\S]*?)<\/testcase>)/g)) {
    if (!/<(failure|error)\b/.test(body ?? '')) continue;
    const attribute = (key) => unescapeXml(new RegExp(`\\b${key}="([^"]*)"`).exec(attributes)[1]);
    failures.push({ binary: attribute('classname'), name: attribute('name') });
  }
  return failures;
}

// The workspace packages a filter can match, from a `cargo metadata --no-deps` document, without compiling anything.
// `named` holds the packages its terms name; `matched` adds, for each rdeps() term, every package that depends on the
// named one. `whole` holds the packages a package() or rdeps() term takes entirely, `binaries` the binary_id terms. A
// test() restriction or a subtracted binary only removes tests, so neither is read. A subtracted package stays in
// `matched`, which cargo compiles, and leaves `whole`. Returns null for a filter with any
// other term.
export function filterScope(filter, metadata) {
  const test = String.raw`test\(\/[^/]*\/\)`;
  const subtracted = new Set();
  const terms = filter.replace(new RegExp(String.raw`&\s*(?:${test}|\(\s*${test}(?:\s*\|\s*${test})*\s*\))`, 'g'), '')
    .replace(/-\s*binary_id\([^)]*\)/g, '')
    .replace(/-\s*package\(=?([\w-]+)\)/g, (_, name) => {
      subtracted.add(name);
      return '';
    });
  const term = /(rdeps|package|binary_id)\(=?([\w-]+)((?:::[\w/-]+)?)\)/g;
  if (!/^[\s+()]*$/.test(terms.replace(term, ''))) return null;
  const named = new Set();
  const matched = new Set();
  const whole = new Set();
  const binaries = new Set();
  for (const [, kind, name, binary] of terms.matchAll(term)) {
    named.add(name);
    const found = new Set([name]);
    // A Set's iteration visits the entries added during it, so this follows the dependents transitively.
    for (const dependency of kind === 'rdeps' ? found : []) {
      for (const entry of metadata.packages) {
        if (entry.dependencies.some((candidate) => candidate.name === dependency)) found.add(entry.name);
      }
    }
    for (const entry of found) {
      matched.add(entry);
      if (kind !== 'binary_id') whole.add(entry);
    }
    if (kind === 'binary_id') binaries.add(`${name}${binary}`);
  }
  for (const name of subtracted) whole.delete(name);
  return { named, matched, whole, binaries };
}

// The packages and binaries that `selected` takes and `run` does not take entirely, both as filterScope returns them.
export function droppedTargets(selected, run) {
  const packages = [...selected.whole].filter((name) => !run.whole.has(name));
  const binaries = [...selected.binaries].filter((id) => {
    const name = id.split('::')[0];
    return !run.binaries.has(id) && !run.whole.has(name) && !selected.whole.has(name);
  });
  return [...packages, ...binaries].filter((id) => id.split('::')[0] !== STRUCTURE_PACKAGE).sort();
}

// The filter a round runs, the packages cargo compiles for it (null means the whole workspace) and the selected targets
// that narrowing leaves out.
export function rustScope(filter, narrowFilter, metadata) {
  const selected = filterScope(filter, metadata);
  const kept = { filter, narrowed: false, packages: selected && [...selected.matched].sort(), notRun: [] };
  if (!narrowFilter || !filter.includes('rdeps(') || selected === null) return kept;
  const large = selected.matched.size > MAX_PACKAGES;
  if (!large && !(selected.matched.has(SLOW_PACKAGE) && !selected.named.has(SLOW_PACKAGE))) return kept;
  const run = filterScope(narrowFilter, metadata);
  let narrowed = `${filter} reaches ${selected.matched.size} packages`;
  if (!large) {
    narrowed += `, and ${SLOW_PACKAGE} runs its mapped binaries only`;
    for (const key of ['matched', 'whole']) {
      for (const name of selected[key]) if (name !== SLOW_PACKAGE) run[key].add(name);
    }
    for (const id of selected.binaries) if (!id.startsWith(`${SLOW_PACKAGE}::`)) run.binaries.add(id);
  }
  return {
    filter: large ? narrowFilter : `((${filter}) - package(=${SLOW_PACKAGE})) + (${narrowFilter})`,
    narrowed, packages: [...run.matched].sort(), notRun: droppedTargets(selected, run),
  };
}

// The `cargo build` package options for the programs a round runs: those of the selected packages, of everything they
// depend on, and of TEST_PROGRAM_PACKAGES. The Node leg runs inline-js-table of charliebot-server.
export function buildScope(packages, hasNodeFiles, metadata) {
  if (packages === null) return ['--workspace'];
  const byName = new Map(metadata.packages.map((entry) => [entry.name, entry]));
  const reached = new Set(packages.flatMap((name) => [name, ...TEST_PROGRAM_PACKAGES[name] ?? []]));
  for (const name of reached) {
    for (const dependency of byName.get(name)?.dependencies ?? []) reached.add(dependency.name);
  }
  if (hasNodeFiles) reached.add('charliebot-server');
  return [...reached].filter((name) => byName.get(name)?.targets
    .some((target) => target.kind.includes('bin') || target.kind.includes('example')))
    .sort().flatMap((name) => ['-p', name]);
}

async function main() {
  const request = JSON.parse(Buffer.from(process.argv[2], 'base64').toString('utf8'));
  const deadline = Date.now() + request.timeoutSecs * 1000;
  const env = { CARGO_PROFILE_DEV_DEBUG: '0', CARGO_BUILD_JOBS: '4', ...process.env };
  const result = { rustFailures: [], nodeFailures: [], shellFailures: [], narrowed: false, notRun: [], rustFilter: request.rustFilter, timedOut: false };

  const groupStop = stopProcessGroupsOnSigterm();
  // Output goes to stderr, so stdout carries only the result line. The child leads its own process group, so the
  // deadline stops everything it started.
  const run = (command, args, { cwd = '.', capture = false, childEnv = env } = {}) => new Promise((resolve, reject) => {
    if (groupStop.stopRequested()) {
      reject(new Error('the round is stopping after SIGTERM'));
      return;
    }
    const stdio = ['ignore', capture ? 'pipe' : 2, 2];
    const child = spawnWithoutInheritedFiles(command, args, { cwd, env: childEnv, detached: true, stdio });
    groupStop.childStarted(child);
    let stdout = '';
    child.stdout?.on('data', (chunk) => { stdout += chunk; });
    const timer = setTimeout(() => {
      result.timedOut = true;
      process.kill(-child.pid, 'SIGKILL');
    }, Math.max(0, deadline - Date.now()));
    child.on('error', reject);
    child.on('close', (code) => {
      clearTimeout(timer);
      resolve({ code, stdout });
    });
  });
  const succeed = async (command, args, options) => {
    const done = await run(command, args, options);
    if (done.code !== 0) throw new Error(`${command} ${args.join(' ')} exited ${done.code}`);
    return done.stdout;
  };

  const common = ['--locked', '--profile', 'integration', '--run-ignored', 'ignored-only'];
  const scopeOf = (packages) => (packages === null ? ['--workspace'] : packages.flatMap((name) => ['-p', name]));
  const packagesOf = (tests) => [...new Set(tests.map((test) => test.binary.split('::')[0]))];

  // What the Rust leg runs, or null. It compiles nothing.
  const planRust = (metadata) => {
    let tests = request.rustTests ?? [];
    if (request.onBase) {
      // A test whose package or binary the base lacks did not fail there; nextest refuses a filter that names it.
      const names = new Set(metadata.packages.map((entry) => entry.name));
      tests = tests.filter((test) => names.has(test.binary.split('::')[0]));
    }
    if (tests.length > 0) return { tests, packages: packagesOf(tests) };
    if (!request.rustFilter) return null;
    const { filter, narrowed, packages, notRun } = rustScope(request.rustFilter, request.narrowFilter, metadata);
    Object.assign(result, { narrowed, notRun, rustFilter: filter });
    return { tests, filter, packages };
  };

  const rustLeg = async ({ tests, filter, packages }, testEnv) => {
    if (request.onBase) {
      const suites = JSON.parse(await succeed('cargo',
        ['nextest', 'list', ...common, ...scopeOf(packages), '--message-format', 'json', '-E', 'all()'],
        { cwd: 'rust', capture: true }))['rust-suites'];
      tests = tests.filter((test) => Object.hasOwn(suites, test.binary));
      if (tests.length === 0) return;
      packages = packagesOf(tests);
    }
    if (tests.length > 0) {
      filter = tests.map((test) => `(binary_id(=${test.binary}) and test(=${test.name}))`).join(' + ');
    }
    const report = 'rust/target/nextest/integration/junit.xml';
    rmSync(report, { force: true });
    const { code } = await run('cargo', ['nextest', 'run', ...common, ...scopeOf(packages), '--no-fail-fast',
      '--no-tests=pass', '--test-threads', '6', '-E', runFilterset(filter)], { cwd: 'rust', childEnv: testEnv });
    if (existsSync(report)) result.rustFailures = parseNextestFailures(readFileSync(report, 'utf8'));
    if (code !== 0 && result.rustFailures.length === 0 && !result.timedOut) {
      throw new Error(`cargo nextest run exited ${code} with no failed test`);
    }
  };

  const again = request.nodeTests ?? [];
  const nodeLeg = async (files, testEnv) => {
    if (!existsSync('web/node_modules')) {
      await succeed('npm', ['install', '--no-audit', '--no-fund', '--no-package-lock'], { cwd: 'web' });
    }
    // A file that fails to load reports its own path as the test name, which no name pattern selects.
    const wholeFiles = again.some((test) => path.resolve(test.name) === path.resolve(test.file));
    const patterns = wholeFiles ? [] : namePatterns(again);
    const report = path.resolve('web/target/pre-land-failures.jsonl');
    rmSync(report, { force: true });
    const { code } = await run('node', ['--test', `--test-concurrency=${nodeConcurrency()}`,
      `--test-reporter=${fileURLToPath(import.meta.url)}`, `--test-reporter-destination=${report}`,
      '--test-reporter=spec', '--test-reporter-destination=stderr', ...patterns, ...files],
      { childEnv: testEnv });
    if (existsSync(report)) {
      result.nodeFailures = readFileSync(report, 'utf8').split('\n').filter(Boolean).map((line) => JSON.parse(line));
    }
    if (code !== 0 && result.nodeFailures.length === 0 && !result.timedOut) {
      throw new Error(`node --test exited ${code} with no failed test`);
    }
  };

  // ci.yml's runner prints one "=== done" line per file.
  const shellLeg = async (files, testEnv) => {
    const { code, stdout } = await run('dev/run-improve-shell-tests.sh',
      ['true', path.resolve('dev/improve'), ...files.map((file) => path.basename(file))],
      { capture: true, childEnv: testEnv });
    process.stderr.write(stdout);
    result.shellFailures = [...stdout.matchAll(/^=== done: (\S+) exit (\d+)/gm)]
      .filter((match) => match[2] !== '0').map((match) => ({ file: `dev/improve/${match[1]}` }));
    if (code !== 0 && result.shellFailures.length === 0 && !result.timedOut) {
      throw new Error(`run-improve-shell-tests.sh exited ${code} with no failed file`);
    }
  };

  // One cargo build for the Rust and Node legs, ahead of them.
  const runLegs = async () => {
    let files = again.length > 0 ? [...new Set(again.map((test) => test.file))] : request.nodeFiles ?? [];
    if (request.onBase) files = files.filter((file) => existsSync(file));
    let shellFiles = request.shellTests?.map((test) => test.file) ?? request.shellFiles ?? [];
    if (request.onBase) shellFiles = shellFiles.filter((file) => existsSync(file));
    const shell = shellFiles.length > 0 && ((testEnv) => shellLeg(shellFiles, testEnv));
    if (!request.rustFilter && !request.rustTests?.length && files.length === 0) {
      return shell ? withEmptyHome(
        env,
        (testEnv) => runInOrder([() => shell(testEnv)], () => result.timedOut || groupStop.stopRequested()),
      ) : [];
    }
    const metadata = JSON.parse(await succeed('cargo',
      ['metadata', '--locked', '--no-deps', '--format-version', '1'], { cwd: 'rust', capture: true }));
    const rust = planRust(metadata);
    if (rust === null && files.length === 0 && !shell) return [];
    const scope = buildScope(rust === null ? [] : rust.packages, files.length > 0, metadata);
    // With no package option cargo builds the whole workspace.
    if (scope.length > 0) {
      await succeed('cargo', ['build', '--locked', ...scope, '--bins', '--examples'], { cwd: 'rust' });
    }
    if (files.length > 0) {
      // Written before the Rust leg starts: its build replaces the program.
      mkdirSync('web/target', { recursive: true });
      const table = path.resolve('web/target/inline-js-table.json');
      await succeed('sh', ['-c', `target/debug/inline-js-table > '${table}'`], { cwd: 'rust' });
      env.CHARLIEBOT_INLINE_JS_TABLE = table;
    }
    return withEmptyHome(env, (testEnv) => runInOrder(
      [rust && (() => rustLeg(rust, testEnv)), files.length > 0 && (() => nodeLeg(files, testEnv)),
        shell && (() => shell(testEnv))],
      () => result.timedOut || groupStop.stopRequested()));
  };

  const legs = await runLegs().catch((reason) => [{ status: 'rejected', reason }]);
  const failed = legs.filter((leg) => leg.status === 'rejected').map((leg) => leg.reason.message);
  if (failed.length > 0) result.error = failed.join('; ');
  process.stdout.write(`${RESULT_MARKER}${JSON.stringify(result)}\n`);
}

// `node --test` loads this file as a reporter, where argv[1] is not this file.
if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) await main();
