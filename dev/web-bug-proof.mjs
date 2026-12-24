// Proves that a browser test reproduces a web bug: the test fails on an assertion at the base commit and passes in the
// current checkout.
//
//   node dev/web-bug-proof.mjs <base-commit> <test-file> <output-dir> [<test-name>]
//
// <test-file> is a file under web/tests/; <test-name> is the exact name of one test in it. The base run uses a
// temporary checkout of <base-commit> that carries the current web/tests/ tree. The output directory receives base.log,
// current.log, base.png and current.png. A test hands over its picture by calling saveProofScreenshot
// (web/tests/lib/browser_driver.js) on the page state that its assertion reads.
//
// Exit 0: proved. Exit 1: not proved, with the reason. Exit 2: the command could not run.
//
// No test runs on a host that has the charliebot CLI and remote_run.hosts: both runs go to a build host through
// dev/remote-run/run.sh. The command starts no CharlieBot server, and the test processes get no CHARLIEBOT_* variable
// besides the browser and screenshot ones.
//
// This file is also the node:test reporter of the two runs (the default export): one JSON line per finished test.
import {execFileSync, spawn} from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {fileURLToPath, pathToFileURL} from 'node:url';

const SELF = fileURLToPath(import.meta.url);
const ROOT = path.dirname(path.dirname(SELF));
const RUNS = ['base', 'current'];
const USAGE = 'usage: node dev/web-bug-proof.mjs <base-commit> <test-file> <output-dir> [<test-name>]';

export default async function* reporter(source) {
  for await (const {type, data} of source) {
    if (type !== 'test:pass' && type !== 'test:fail') continue;
    const error = data.details?.error;
    yield JSON.stringify({
      passed: type === 'test:pass',
      name: data.name,
      file: data.file,
      suite: data.details?.type === 'suite',
      skipped: data.skip !== undefined || data.todo !== undefined,
      failureType: error?.failureType,
      code: error?.cause?.code,
      message: String(error?.cause?.message ?? error?.message ?? '').split('\n')[0],
    }) + '\n';
  }
}

// What one run showed: 'pass', 'assertion' (every failure is a failed assertion), or 'other' with the reason.
export function classify(events, exitCode) {
  // The runner reports the file itself as a test when it fails to load, and when no test in it ran.
  const isFile = (event) => event.file !== undefined && (event.name === event.file
    || event.name === path.basename(event.file) || event.file.endsWith(`${path.sep}${event.name}`));
  const fileFailure = events.find((event) => isFile(event) && !event.passed);
  const tests = events.filter((event) => !isFile(event) && !event.suite && !event.skipped
    && event.failureType !== 'subtestsFailed');
  const failures = tests.filter((event) => !event.passed);
  const other = failures.find((event) => event.failureType !== 'testCodeFailure' || event.code !== 'ERR_ASSERTION');
  if (other) return {kind: 'other', reason: `${other.name}: ${other.failureType}: ${other.message}`};
  if (failures.length > 0) return {kind: 'assertion'};
  if (fileFailure) return {kind: 'other', reason: 'load error: the test file did not load or crashed (see the log)'};
  if (tests.length === 0) return {kind: 'other', reason: 'no test matched'};
  if (exitCode !== 0) return {kind: 'other', reason: `the runner exited ${exitCode} with no failed test (see the log)`};
  return {kind: 'pass'};
}

export function verdict(base, current) {
  const no = (text) => ({proved: false, text: `not proved: ${text}`});
  if (base.kind === 'other') return no(`the base run failed without an assertion: ${base.reason}`);
  if (current.kind === 'assertion') return no('the current run fails: the bug is not fixed');
  if (current.kind === 'other') return no(`the current run fails, so the bug is not fixed: ${current.reason}`);
  if (base.kind === 'pass') return no('the test does not reproduce the bug: it passes on the base too, so rewrite it');
  return {proved: true, text: 'proved: the base run fails on an assertion and the current run passes'};
}

// The repository's files as the working tree holds them, under `into`; `only` limits them to one directory.
function copyWorkingTree(into, only = '.') {
  const listed = execFileSync('git', ['-C', ROOT, 'ls-files', '-z', '--cached', '--others', '--exclude-standard', only],
    {encoding: 'utf8', maxBuffer: 1 << 28});
  for (const name of listed.split('\0').filter(Boolean)) {
    const from = path.join(ROOT, name);
    // A tracked file that the working tree deleted is still listed.
    if (!fs.existsSync(from)) continue;
    fs.mkdirSync(path.dirname(path.join(into, name)), {recursive: true});
    fs.cpSync(from, path.join(into, name), {verbatimSymlinks: true});
  }
}

function checkoutBase(commit, into) {
  const archive = `${into}.tar`;
  execFileSync('git', ['-C', ROOT, 'archive', `--output=${archive}`, commit]);
  fs.mkdirSync(into);
  execFileSync('tar', ['-xf', archive, '-C', into]);
  fs.rmSync(archive);
  fs.rmSync(path.join(into, 'web', 'tests'), {recursive: true, force: true});
  copyWorkingTree(into, 'web/tests');
}

// Whether this host must send test runs to a build host.
function needsBuildHost() {
  if (process.env.REMOTE_RUN_EXEC === '1') return false;
  try {
    execFileSync('charliebot', ['config', 'get', 'remote_run.hosts'], {encoding: 'utf8', stdio: 'pipe'});
    return true;
  } catch (error) {
    // No CLI (a build host, CI), or the key is unset: the tests run here.
    if (error.code === 'ENOENT') return false;
    const output = `${error.stdout}${error.stderr}`;
    if (output.includes('config key remote_run.hosts is unset')) return false;
    throw new Error(`cannot read remote_run.hosts, so no test runs here:\n${output}`);
  }
}

// The one child that runs at a time; a signal to this command goes to it alone.
let child = null;
let stoppedBy = null;

function run(command, args, options) {
  if (stoppedBy) return Promise.reject(new Error(`stopped by ${stoppedBy}`));
  return new Promise((resolve, reject) => {
    child = spawn(command, args, options);
    child.on('error', reject);
    child.on('close', (code, signal) => {
      child = null;
      if (stoppedBy) reject(new Error(`stopped by ${stoppedBy}`));
      else resolve(code ?? signal);
    });
  });
}

// Runs the test in the base and then in the current checkout, writing each run's log, events, exit code and picture
// into `out`.
async function runBoth(checkouts, testFile, testName, out) {
  fs.mkdirSync(out, {recursive: true});
  const env = Object.fromEntries(Object.entries(process.env)
    .filter(([name]) => !name.startsWith('CHARLIEBOT_') || name === 'CHARLIEBOT_TEST_CHROME_BIN'));
  // A runner that itself runs under node:test would otherwise report to that parent runner.
  delete env.NODE_TEST_CONTEXT;
  const filter = testName === undefined ? []
    : [`--test-name-pattern=^${testName.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}$`];
  for (const name of RUNS) {
    const log = fs.openSync(path.join(out, `${name}.log`), 'w');
    const code = await run(process.execPath, [
      '--test', ...filter,
      '--test-reporter=spec', '--test-reporter-destination=stdout',
      `--test-reporter=${pathToFileURL(SELF)}`, `--test-reporter-destination=${path.join(out, `${name}.events`)}`,
      path.relative('web', testFile),
    ], {
      cwd: path.join(checkouts[name], 'web'),
      env: {...env, CHARLIEBOT_PROOF_SCREENSHOT: path.join(out, `${name}.png`)},
      stdio: ['ignore', log, log],
    });
    fs.closeSync(log);
    fs.writeFileSync(path.join(out, `${name}.exit`), String(code));
  }
}

function readRun(out, name) {
  const events = fs.readFileSync(path.join(out, `${name}.events`), 'utf8').split('\n').filter(Boolean)
    .map((line) => JSON.parse(line));
  return classify(events, Number(fs.readFileSync(path.join(out, `${name}.exit`), 'utf8')));
}

async function prove(base, testArg, outputArg, testName) {
  const testFile = path.relative(ROOT, path.resolve(testArg));
  if (!testFile.startsWith(path.join('web', 'tests') + path.sep) || !fs.existsSync(path.join(ROOT, testFile))) {
    throw new Error(`the test file must be a file under web/tests/: ${testArg}`);
  }
  const commit = execFileSync('git', ['-C', ROOT, 'rev-parse', '--verify', `${base}^{commit}`], {encoding: 'utf8'})
    .trim();
  const output = path.resolve(outputArg);
  fs.mkdirSync(output, {recursive: true});
  const files = RUNS.flatMap((name) => [`${name}.log`, `${name}.png`]);
  // A picture of an earlier call would pass as this call's evidence.
  for (const file of files) fs.rmSync(path.join(output, file), {force: true});

  const remote = needsBuildHost();
  const stage = fs.mkdtempSync(path.join(os.tmpdir(), 'web-bug-proof-'));
  try {
    const out = path.join(stage, 'out');
    checkoutBase(commit, path.join(stage, 'base'));
    if (remote) {
      copyWorkingTree(path.join(stage, 'current'));
      const code = await run(path.join(ROOT, 'dev', 'remote-run', 'run.sh'),
        ['node', 'current/dev/web-bug-proof.mjs', '--stage', testFile, ...(testName === undefined ? [] : [testName])],
        {cwd: stage, stdio: 'inherit'});
      if (code !== 0) throw new Error(`the build host run exited ${code}`);
    } else {
      await runBoth({base: path.join(stage, 'base'), current: ROOT}, testFile, testName, out);
    }
    for (const file of files) {
      if (fs.existsSync(path.join(out, file))) fs.copyFileSync(path.join(out, file), path.join(output, file));
    }
    let result = verdict(readRun(out, 'base'), readRun(out, 'current'));
    const missing = RUNS.filter((name) => !fs.existsSync(path.join(output, `${name}.png`)));
    if (result.proved && missing.length > 0) {
      result = {proved: false, text: `not proved: no screenshot from the ${missing.join(' and ')} run: `
        + 'the test must call saveProofScreenshot before its assertion'};
    }
    console.log(`${result.text}\nlogs and screenshots: ${output}`);
    return result.proved ? 0 : 1;
  } finally {
    fs.rmSync(stage, {recursive: true, force: true});
  }
}

async function main(args) {
  // The build host's side of a remote call: the working directory holds base/ and current/.
  if (args[0] === '--stage') {
    if (process.env.REMOTE_RUN_EXEC !== '1') throw new Error('--stage runs only inside dev/remote-run/');
    const stage = process.cwd();
    // The runner's sweep keeps a tree that holds untracked files, for good once the caller's stage is gone. Ignored
    // files do not count, and the copy-back still brings them.
    fs.mkdirSync(path.join(stage, '.git', 'info'), {recursive: true});
    fs.appendFileSync(path.join(stage, '.git', 'info', 'exclude'), '/out/\n');
    await runBoth({base: path.join(stage, 'base'), current: path.join(stage, 'current')}, args[1], args[2],
      path.join(stage, 'out'));
    return 0;
  }
  if (args.length < 3 || args.length > 4) throw new Error(USAGE);
  return prove(...args);
}

if (process.argv[1] && path.resolve(process.argv[1]) === SELF) {
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
    process.on(signal, () => {
      stoppedBy = signal;
      child?.kill(signal);
    });
  }
  main(process.argv.slice(2)).then(
    (code) => { process.exitCode = code; },
    (error) => {
      console.error(`web-bug-proof: ${error.message}`);
      process.exitCode = 2;
    },
  );
}
