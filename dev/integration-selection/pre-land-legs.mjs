// Runs one round of selected integration tests in the current tree and prints the failures as one JSON line.
// run-pre-land.mjs starts it on a build host, in the head tree and in a tree of the base commit, so it imports only
// Node builtins: the base tree may predate this file and receives a copy.
//
//   node pre-land-legs.mjs <base64 JSON request> [--cargo-build]
//
// --cargo-build is read by dev/remote-run/run.sh, which checks a build host's free space for a command naming cargo.
// The request is {timeoutSecs, rustFilter, narrowFilter, rustTests, nodeFiles, nodeTests, onBase}. A round runs
// either a filter and whole node files, or the listed failed tests again. The file is also the Node test reporter
// that records failures.

import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, rmSync } from 'node:fs';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';

import { runFilterset } from './run-filter.mjs';

export const RESULT_MARKER = 'PRE_LAND_RESULT ';
const MAX_BINARIES = 40;
const MAX_TESTS = 600;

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

// The counts of a `cargo nextest list --message-format json` document: what the filter matches.
export function countMatches(list) {
  let binaries = 0;
  let tests = 0;
  for (const suite of Object.values(list['rust-suites'])) {
    const matched = Object.values(suite.testcases ?? {}).filter((test) => test['filter-match'].status === 'matches');
    if (matched.length > 0) binaries += 1;
    tests += matched.length;
  }
  return { binaries, tests };
}

// The packages that a filter of only package() and binary_id() terms names, so cargo builds no other test binary.
// Returns null for any other filter.
export function filterPackages(filter) {
  const packages = new Set();
  for (const term of filter.split('+')) {
    const match = /^\s*(?:package\(=?([\w-]+)\)|binary_id\(=?([\w-]+)(?:::[\w/-]+)?\))\s*$/.exec(term);
    if (match === null) return null;
    packages.add(match[1] ?? match[2]);
  }
  return [...packages].sort();
}

async function main() {
  const request = JSON.parse(Buffer.from(process.argv[2], 'base64').toString('utf8'));
  const deadline = Date.now() + request.timeoutSecs * 1000;
  const env = { CARGO_PROFILE_DEV_DEBUG: '0', CARGO_BUILD_JOBS: '4', ...process.env };
  const result = { rustFailures: [], nodeFailures: [], narrowed: false, rustFilter: request.rustFilter, timedOut: false };

  // Output goes to stderr, so stdout carries only the result line. The child leads its own process group, so the
  // deadline stops everything it started.
  const run = (command, args, { cwd = '.', capture = false } = {}) => new Promise((resolve, reject) => {
    const child = spawn(command, args, { cwd, env, detached: true, stdio: ['ignore', capture ? 'pipe' : 2, 2] });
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

  const rustLeg = async () => {
    let filter = request.rustFilter;
    let tests = request.rustTests ?? [];
    if (!filter && tests.length === 0) return;
    const common = ['--locked', '--profile', 'integration', '--run-ignored', 'ignored-only'];
    const listed = async (scope, expression) => JSON.parse(await succeed('cargo',
      ['nextest', 'list', ...common, ...scope, '--message-format', 'json', '-E', expression],
      { cwd: 'rust', capture: true }));
    const scopeOf = (packages) => (packages === null ? ['--workspace'] : packages.flatMap((name) => ['-p', name]));
    await succeed('cargo', ['build', '--locked', '--workspace', '--bins', '--examples'], { cwd: 'rust' });
    if (request.onBase) {
      // A test whose package or binary the base lacks did not fail there; nextest refuses a filter that names it.
      const metadata = JSON.parse(await succeed('cargo',
        ['metadata', '--locked', '--no-deps', '--format-version', '1'], { cwd: 'rust', capture: true }));
      const names = new Set(metadata.packages.map((entry) => entry.name));
      tests = tests.filter((test) => names.has(test.binary.split('::')[0]));
      if (tests.length === 0) return;
      const packages = [...new Set(tests.map((test) => test.binary.split('::')[0]))];
      const suites = (await listed(scopeOf(packages), 'all()'))['rust-suites'];
      tests = tests.filter((test) => Object.hasOwn(suites, test.binary));
      if (tests.length === 0) return;
    }
    let measured = false;
    if (tests.length > 0) {
      filter = tests.map((test) => `(binary_id(=${test.binary}) and test(=${test.name}))`).join(' + ');
    } else if (request.narrowFilter) {
      measured = true;
      const { binaries, tests: count } = countMatches(await listed(['--workspace'], runFilterset(filter)));
      if (binaries > MAX_BINARIES || count > MAX_TESTS) {
        result.narrowed = `${filter} matches ${count} tests in ${binaries} binaries`;
        filter = request.narrowFilter;
        result.rustFilter = filter;
      }
    }
    // A measured filter was listed with --workspace, which built every test binary. A -p run after it changes the
    // feature set and builds them again, so it keeps that scope.
    let packages = null;
    if (tests.length > 0) packages = [...new Set(tests.map((test) => test.binary.split('::')[0]))];
    else if (!measured) packages = filterPackages(filter);
    const report = 'rust/target/nextest/integration/junit.xml';
    rmSync(report, { force: true });
    const { code } = await run('cargo', ['nextest', 'run', ...common, ...scopeOf(packages), '--no-fail-fast',
      '--no-tests=pass', '--test-threads', '6', '-E', runFilterset(filter)], { cwd: 'rust' });
    if (existsSync(report)) result.rustFailures = parseNextestFailures(readFileSync(report, 'utf8'));
    if (code !== 0 && result.rustFailures.length === 0 && !result.timedOut) {
      throw new Error(`cargo nextest run exited ${code} with no failed test`);
    }
  };

  const nodeLeg = async () => {
    const again = request.nodeTests ?? [];
    let files = again.length > 0 ? [...new Set(again.map((test) => test.file))] : request.nodeFiles ?? [];
    if (request.onBase) files = files.filter((file) => existsSync(file));
    if (files.length === 0) return;
    if (!existsSync('web/node_modules')) {
      await succeed('npm', ['install', '--no-audit', '--no-fund', '--no-package-lock'], { cwd: 'web' });
    }
    mkdirSync('web/target', { recursive: true });
    const table = path.resolve('web/target/inline-js-table.json');
    await succeed('sh', ['-c',
      `cargo run --locked --quiet -p charliebot-server --bin inline-js-table > '${table}'`], { cwd: 'rust' });
    env.CHARLIEBOT_INLINE_JS_TABLE = table;
    // A file that fails to load reports its own path as the test name, which no name pattern selects.
    const wholeFiles = again.some((test) => path.resolve(test.name) === path.resolve(test.file));
    const patterns = wholeFiles ? [] : namePatterns(again);
    const report = path.resolve('web/target/pre-land-failures.jsonl');
    rmSync(report, { force: true });
    const { code } = await run('node', ['--test', '--test-concurrency=6',
      `--test-reporter=${fileURLToPath(import.meta.url)}`, `--test-reporter-destination=${report}`,
      '--test-reporter=spec', '--test-reporter-destination=stderr', ...patterns, ...files]);
    if (existsSync(report)) {
      result.nodeFailures = readFileSync(report, 'utf8').split('\n').filter(Boolean).map((line) => JSON.parse(line));
    }
    if (code !== 0 && result.nodeFailures.length === 0 && !result.timedOut) {
      throw new Error(`node --test exited ${code} with no failed test`);
    }
  };

  const legs = await Promise.allSettled([rustLeg(), nodeLeg()]);
  const failed = legs.filter((leg) => leg.status === 'rejected').map((leg) => leg.reason.message);
  if (failed.length > 0) result.error = failed.join('; ');
  process.stdout.write(`${RESULT_MARKER}${JSON.stringify(result)}\n`);
}

// `node --test` loads this file as a reporter, where argv[1] is not this file.
if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) await main();
