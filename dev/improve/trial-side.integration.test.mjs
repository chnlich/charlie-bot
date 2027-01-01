// Tests of dev/improve/trial-side.sh beside the bench lock: a lockless side never waits for the lock and never
// refuses to run because of its holder. A holder read that fails is recorded as unreadable, with the reader's reason,
// and the side's exit code stays its command's. The stop tests send SIGTERM to a side and check that its trial ends,
// that the lock is free and that the side record shows the stop. The tree tests check that the trial's own cleanup
// removes the trial tree after a stop, so the next side for the commit starts; a side whose trial a SIGKILL ended stops
// the trial's serve unit and removes the trial's paths; one of them signals the whole side tree at once, as a call
// guard does, and checks that the cleanup still ends and that the stop line still names the trial pid. Two lockless
// sides of one round share the round's lock in its marker root. The bench lock is a scratch file, so no case takes the
// host's lock. Each case runs its sides under its own directory and TMPDIR, and its lockless sides under a scratch root
// of its own, so cleanupTest removes only the case's directories and its own stop<pid>x<n> marker roots; no case names
// the ux root.
// A test file's name ends in .test.mjs, so the bench-lock naming check in
// dev/poor-network/lock.integration.test.mjs reads it as a test.

import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const IMPROVE_DIR = path.dirname(fileURLToPath(import.meta.url));
const TRIAL_SIDE = path.join(IMPROVE_DIR, 'trial-side.sh');
const LOCK = path.join(path.dirname(IMPROVE_DIR), 'poor-network', 'lock.sh');
const LOCK_FILE = 'pn-runs/.bench.lock';
const REAL_GREP = execFileSync('bash', ['-c', 'command -v grep'], { encoding: 'utf8' }).trim();
const REAL_CAT = execFileSync('bash', ['-c', 'command -v cat'], { encoding: 'utf8' }).trim();
const REAL_SLEEP = execFileSync('bash', ['-c', 'command -v sleep'], { encoding: 'utf8' }).trim();

function scratch(prefix) {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix));
}

// The TMPDIR of one case's side: a directory inside the case's own directory, so the side's trial-pid file and its
// trial tree sit under it and go with the case.
function perTestTmp(dir) {
  const tmp = path.join(dir, 'tmp');
  fs.mkdirSync(tmp, { recursive: true });
  return tmp;
}

// The one cleanup of a case: removes the case's own directories and its own marker roots. A marker direction must be a
// stop<pid>x<n> name, which this file makes for its stop sides. Any other name, ux included, throws before anything is
// removed, so a refused call leaves every root in place.
const OWN_DIRECTION = /^stop\d+x\d+$/;
function cleanupTest({ roots, directions = [] }) {
  for (const direction of directions) {
    if (!OWN_DIRECTION.test(direction)) {
      throw new Error(`refusing to remove /tmp/improve-${direction}: this file removes only its stop<pid>x<n> roots`);
    }
  }
  for (const root of roots) {
    fs.rmSync(root, { recursive: true, force: true });
  }
  for (const direction of directions) {
    fs.rmSync(path.join('/tmp', `improve-${direction}`), { recursive: true, force: true });
  }
}

// The environment of a process whose bench lock is the scratch file, so the test never reaches the host's lock.
function scratchEnv(home) {
  return { ...process.env, HOME: home, BENCH_LOCK_FILE: path.join(home, LOCK_FILE) };
}

// A directory holding a `grep` that the side's holder scan runs. It behaves like grep until BLIND_GREP_FLAG names an
// existing file; then it finds nothing, the way the scan finds nothing for a holder whose descriptor it cannot read.
function blindGrep(binDir) {
  fs.mkdirSync(binDir);
  const stub = path.join(binDir, 'grep');
  fs.writeFileSync(
    stub,
    [
      '#!/usr/bin/env bash',
      'if [[ -n ${BLIND_GREP_FLAG:-} && -e $BLIND_GREP_FLAG ]]; then',
      '  exit 1',
      'fi',
      `exec ${JSON.stringify(REAL_GREP)} "$@"`,
      '',
    ].join('\n'),
    { mode: 0o755 },
  );
  return `${binDir}:${process.env.PATH}`;
}

// A directory holding a `cat` that answers `cat -- /proc/loadavg` with the fixture file's content and runs the real
// cat for every other call, so a serve side's capacity gate reads the fixture load average and no case depends on
// the host's real load.
function stubLoadavg(dir, fixture) {
  const binDir = path.join(dir, 'loadavg-bin');
  fs.mkdirSync(binDir, { recursive: true });
  const stub = path.join(binDir, 'cat');
  fs.writeFileSync(
    stub,
    [
      '#!/usr/bin/env bash',
      'if [[ "$1" == -- && "$2" == /proc/loadavg ]]; then',
      `  exec ${JSON.stringify(REAL_CAT)} ${JSON.stringify(fixture)}`,
      'fi',
      `exec ${JSON.stringify(REAL_CAT)} "$@"`,
      '',
    ].join('\n'),
    { mode: 0o755 },
  );
  return `${binDir}:${process.env.PATH}`;
}

// One lockless side: dev/improve/trial-side.sh runs `bash -c <body>` under a scratch home, the case's evidence
// directory and the case's TMPDIR. The side names direction ux, as a lockless side must. Its marker root is a scratch
// root of the case, so its lock never reaches the host's live ux round.
function locklessSide(home, dir, body, args, extraEnv = {}) {
  return spawnSync('bash', [TRIAL_SIDE, 'bash', '-c', body, 'bash', ...args], {
    env: {
      ...scratchEnv(home),
      IMPROVE_DIRECTION: 'ux',
      IMPROVE_TRIAL_USE_LOCK: '0',
      IMPROVE_TRIAL_LOCK_WAIT_SECONDS: '5',
      IMPROVE_SCRATCH_ROOT: path.join(dir, 'scratch'),
      CHARLIEBOT_RELEASE_RUN_DIR: path.join(dir, 'evidence'),
      TMPDIR: perTestTmp(dir),
      ...extraEnv,
    },
    encoding: 'utf8',
    timeout: 30000,
  });
}

// Starts a process that holds the bench lock through its own descriptor until `marker.release` exists. The lock
// belongs to the descriptor, so the shell outlives the flock helper that took it.
function startHolder(home, marker) {
  const keeper = path.join(path.dirname(marker), 'keeper.sh');
  fs.writeFileSync(
    keeper,
    [
      '#!/usr/bin/env bash',
      'set -euo pipefail',
      'source "$1"',
      'exec 3>"$(bench_lock_path)"',
      'bench_lock_fd_take 3 10',
      'touch "$2"',
      'while [[ ! -e "$2.release" ]]; do sleep 0.05; done',
      '',
    ].join('\n'),
    { mode: 0o755 },
  );
  const child = spawn('bash', [keeper, LOCK, marker], { env: scratchEnv(home), stdio: 'ignore' });
  return { child, exited: once(child, 'exit') };
}

// The pids /proc/locks lists as holding a file lock on `file`: fields are id, kind, advisory, mode, pid, device:inode.
function heldLockPids(file) {
  const inode = String(fs.statSync(file).ino);
  return fs
    .readFileSync('/proc/locks', 'utf8')
    .split('\n')
    .flatMap((line) => {
      const fields = line.trim().split(/\s+/);
      return fields[1] === 'FLOCK' && fields[5]?.endsWith(`:${inode}`) ? [Number(fields[4])] : [];
    });
}

// The start time of a process: field 22 of /proc/<pid>/stat, in clock ticks since boot.
function startTicks(pid) {
  const stat = fs.readFileSync(`/proc/${pid}/stat`, 'utf8');
  // Field 2 is the command name in parentheses; field 3, the state, follows its last ")".
  const fields = stat.slice(stat.lastIndexOf(') ') + 2).split(' ');
  return Number(fields[19]);
}

// The lines of the side's one bench-lock record.
function benchLockLines(evidence) {
  const records = fs.readdirSync(evidence).filter((name) => name.startsWith('bench-lock-'));
  assert.equal(records.length, 1, `expected one bench-lock record in ${evidence}, found ${records.length}`);
  return fs.readFileSync(path.join(evidence, records[0]), 'utf8').trim().split('\n');
}

// The pid of the /proc/locks holder that an unreadable-holder line names, and the reason's claim.
function unreadableHolder(line, point) {
  const prefix = ` side ${point}: bench lock holder unreadable: bench lock: /proc/locks lists pid `;
  const start = line.indexOf(prefix);
  assert.ok(start >= 0, `${line} does not record an unreadable holder at the side ${point}`);
  const reason = line.slice(start + prefix.length);
  const match = /^(\d+) as the holder, but no process holds the descriptor of (.+)$/.exec(reason);
  assert.ok(match, line);
  return { pid: Number(match[1]), descriptor: match[2] };
}

async function waitFor(predicate, timeoutMs = 30000) {
  const deadline = Date.now() + timeoutMs;
  while (!predicate()) {
    if (Date.now() > deadline) {
      throw new Error('the condition did not hold in time');
    }
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
}

test('a lockless side records an unreadable holder at both points and runs its command', {
  timeout: 60000,
}, async () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  const marker = path.join(dir, 'held');
  const evidence = path.join(dir, 'evidence');
  const ran = path.join(dir, 'ran');
  const lockFile = path.join(home, LOCK_FILE);
  const holder = startHolder(home, marker);
  try {
    await waitFor(() => fs.existsSync(marker));
    // The scan is blind from the first read, so the side never learns the holder of the lock it runs beside.
    const holderPids = heldLockPids(lockFile);
    assert.equal(holderPids.length, 1, `expected one held lock, found ${holderPids.length}`);
    const side = locklessSide(home, dir, 'touch "$1"; exit "$2"', [ran, '3'], {
      PATH: blindGrep(path.join(dir, 'bin')),
      BLIND_GREP_FLAG: marker,
    });
    assert.equal(side.status, 3, side.stderr);
    assert.match(side.stderr, /the bench lock holder at the side start is unreadable/);
    assert.equal(fs.existsSync(ran), true, 'the trial command did not run beside an unreadable holder');

    const [start, end] = benchLockLines(evidence);
    for (const [line, point] of [[start, 'start'], [end, 'end']]) {
      const named = unreadableHolder(line, point);
      assert.equal(named.pid, holderPids[0], `the record names another holder: ${line}`);
      assert.equal(named.descriptor, lockFile, `the record names another lock file: ${line}`);
    }
  } finally {
    fs.writeFileSync(`${marker}.release`, '');
    await holder.exited;
    cleanupTest({ roots: [home, dir] });
  }
});

test('a holder that becomes unreadable at the side end keeps the command\'s exit code', {
  timeout: 60000,
}, async () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  const marker = path.join(dir, 'held');
  const evidence = path.join(dir, 'evidence');
  const ran = path.join(dir, 'ran');
  const flag = path.join(dir, 'blind');
  const lockFile = path.join(home, LOCK_FILE);
  const holder = startHolder(home, marker);
  try {
    await waitFor(() => fs.existsSync(marker));
    // The command makes the scan blind before it exits, so the start read names the holder and the end read cannot.
    const side = locklessSide(home, dir, 'touch "$1"; touch "$2"; exit "$3"', [ran, flag, '4'], {
      PATH: blindGrep(path.join(dir, 'bin')),
      BLIND_GREP_FLAG: flag,
    });
    assert.equal(side.status, 4, side.stderr);
    assert.equal(fs.existsSync(ran), true, 'the trial command did not run with the lock held');

    const [start, end] = benchLockLines(evidence);
    const named = / side start: bench lock holder (\d+) start=(\d+) /.exec(start);
    assert.ok(named, `the start read did not name the holder: ${start}`);
    assert.equal(Number(named[1]), holder.child.pid, `the start record names another process: ${start}`);
    assert.equal(Number(named[2]), startTicks(holder.child.pid), `the start record names another start time: ${start}`);

    const failed = unreadableHolder(end, 'end');
    assert.equal(failed.pid, heldLockPids(lockFile)[0], `the end record names another holder: ${end}`);
    assert.equal(failed.descriptor, lockFile, `the end record names another lock file: ${end}`);
  } finally {
    fs.writeFileSync(`${marker}.release`, '');
    await holder.exited;
    cleanupTest({ roots: [home, dir] });
  }
});

test('the trial and its server do not see a trial-pid variable in their environment', () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  const envFile = path.join(dir, 'trial-env');
  try {
    const side = locklessSide(home, dir, 'env > "$1"', [envFile]);
    assert.equal(side.status, 0, side.stderr);
    // The pid file reaches the launcher as an argument, so the trial keeps the side's environment as main has it.
    const names = fs.readFileSync(envFile, 'utf8').split('\n').map((line) => line.slice(0, line.indexOf('=')));
    assert.ok(!names.includes('TRIAL_PID_FILE'), 'the trial environment carries TRIAL_PID_FILE');
  } finally {
    cleanupTest({ roots: [home, dir] });
  }
});

test('a lockless side keeps its trial-pid file under its TMPDIR while the trial runs', () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  const evidence = path.join(dir, 'evidence');
  try {
    // Once the launcher has written the trial's pid, the trial lists the trial-pid files under its TMPDIR and reads
    // them. The file must hold the trial's own pid, which is the pid of the body's shell.
    const body = 'sleep 0.5; find "$TMPDIR" -maxdepth 1 -name "trial-side.*" > "$CHARLIEBOT_RELEASE_RUN_DIR/listing"; '
      + 'find "$TMPDIR" -maxdepth 1 -name "trial-side.*" -exec cat {} + > "$CHARLIEBOT_RELEASE_RUN_DIR/content"; '
      + 'printf "%s\\n" "$$" > "$CHARLIEBOT_RELEASE_RUN_DIR/trial.pid"';
    const side = locklessSide(home, dir, body, []);
    assert.equal(side.status, 0, side.stderr);
    const listing = fs.readFileSync(path.join(evidence, 'listing'), 'utf8').trim().split('\n');
    assert.equal(listing.length, 1, `expected one trial-pid file under TMPDIR, found: ${listing.join(' ')}`);
    assert.equal(path.dirname(listing[0]), path.join(dir, 'tmp'), `the pid file is not under TMPDIR: ${listing[0]}`);
    const trialPid = fs.readFileSync(path.join(evidence, 'trial.pid'), 'utf8').trim();
    assert.equal(fs.readFileSync(path.join(evidence, 'content'), 'utf8').trim(), trialPid,
      'the trial-pid file does not hold the trial pid');
    assert.equal(fs.existsSync(listing[0]), false, 'the side left its trial-pid file behind');
  } finally {
    cleanupTest({ roots: [home, dir] });
  }
});

// The stop tests. A serve side runs a stub as its trial: the stub stands in for scripts/release/trial.sh, runs one
// child process, writes both pids under STUB_DIR, and on TERM ends its child, writes a teardown mark and exits 143, as
// trial.sh does. With STUB_IGNORE_TERM=1 it ignores TERM, so only a SIGKILL ends it.
const STOP_COMMIT = '0123456789abcdef0123456789abcdef01234567';
const TRIAL_STUB = [
  '#!/usr/bin/env bash',
  'if [[ ${STUB_IGNORE_TERM:-0} == 1 ]]; then',
  "  trap '' TERM",
  'else',
  '  teardown() {',
  '    kill -TERM "$child" 2>/dev/null',
  '    wait "$child"',
  '    : > "$STUB_DIR/teardown"',
  '    exit 143',
  '  }',
  '  trap teardown TERM',
  'fi',
  'sleep 60 &',
  'child=$!',
  'printf "%s\\n" "$$" > "$STUB_DIR/trial.pid"',
  'printf "%s\\n" "$child" > "$STUB_DIR/child.pid"',
  'wait "$child"',
  '',
].join('\n');

let stopCount = 0;

// The kit that a serve side of one case runs, under the case's directory. Its scripts/release/trial.sh is the case's
// stub, and its dev/ links to this checkout's dev/, so the side's own modules are the real ones. Each call makes a kit of
// its own, so no side reads a stub that a later call rewrites. The env names the side's checkout and kit, which no stub
// reads. Returns the trial-side path and that env.
let kitCount = 0;
function kitWithTrial(dir, body) {
  kitCount += 1;
  const kit = path.join(dir, `kit-${kitCount}`);
  fs.mkdirSync(path.join(kit, 'scripts', 'release'), { recursive: true });
  fs.symlinkSync(path.dirname(IMPROVE_DIR), path.join(kit, 'dev'));
  fs.writeFileSync(path.join(kit, 'scripts', 'release', 'trial.sh'), body, { mode: 0o755 });
  return {
    trialSide: path.join(kit, 'dev', 'improve', 'trial-side.sh'),
    env: { CHARLIEBOT_REPO_ROOT: path.join(dir, 'checkout'), IMPROVE_KIT_DIR: kit },
  };
}

// A serve side that runs the stub as its trial, with its stderr collected. Each side names its own direction, so its
// marker directory in /tmp is its own.
function startStopSide(home, dir, extraEnv = {}) {
  const binary = path.join(dir, 'server');
  fs.writeFileSync(binary, 'server binary');
  fs.writeFileSync(`${binary}.source-commit`, `${STOP_COMMIT}\n`);
  const kit = kitWithTrial(dir, TRIAL_STUB);
  stopCount += 1;
  const direction = `stop${process.pid}x${stopCount}`;
  const child = spawn('bash', [kit.trialSide, '--serve', STOP_COMMIT, binary, '--', 'driver'], {
    env: {
      ...scratchEnv(home),
      ...kit.env,
      IMPROVE_DIRECTION: direction,
      CHARLIEBOT_RELEASE_RUN_DIR: path.join(dir, 'evidence'),
      TMPDIR: perTestTmp(dir),
      STUB_DIR: dir,
      ...extraEnv,
    },
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  let stderr = '';
  child.stderr.on('data', (chunk) => {
    stderr += chunk;
  });
  return { child, direction, stderr: () => stderr };
}

// Whether a process runs: a zombie has ended, and a process whose stat file is gone has ended.
function processAlive(pid) {
  try {
    const stat = fs.readFileSync(`/proc/${pid}/stat`, 'utf8');
    return !/^\d+ \(.*\) [ZX] /.test(stat);
  } catch (error) {
    if (error.code === 'ENOENT') {
      return false;
    }
    throw error;
  }
}

function pidFile(dir, name) {
  return Number(fs.readFileSync(path.join(dir, name), 'utf8'));
}

// Whether another process holds the bench lock: flock -n fails while it does.
function lockFree(lockFile) {
  return spawnSync('flock', ['-n', lockFile, 'true']).status === 0;
}

// The lines of the one side record in an evidence directory.
function sideRecordLines(evidence) {
  const records = fs.readdirSync(evidence).filter((name) => name.startsWith('side-record-'));
  assert.equal(records.length, 1, `expected one side record in ${evidence}, found ${records.length}`);
  return fs.readFileSync(path.join(evidence, records[0]), 'utf8').trim().split('\n');
}

// The cleanup throws before it removes anything, so the case directory survives every refused call.
test('the cleanup refuses ux and each other direction before it removes anything', () => {
  const dir = scratch('trial-side-run-');
  try {
    for (const direction of ['ux', '', 'stop1x', 'stop1x2/../..']) {
      assert.throws(() => cleanupTest({ roots: [dir], directions: [direction] }), /refusing to remove \/tmp\/improve-/);
    }
    assert.equal(fs.existsSync(dir), true, 'a refused cleanup removed the case directory');
  } finally {
    cleanupTest({ roots: [dir] });
  }
});

test('a SIGTERM to a running side stops its trial, frees the lock and records the stop', {
  timeout: 60000,
}, async () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  const lockFile = path.join(home, LOCK_FILE);
  const side = startStopSide(home, dir);
  try {
    await waitFor(() => fs.existsSync(path.join(dir, 'child.pid')));
    const trialPid = pidFile(dir, 'trial.pid');
    const childPid = pidFile(dir, 'child.pid');
    assert.equal(heldLockPids(lockFile).length, 1, 'the running trial does not hold the bench lock');

    side.child.kill('SIGTERM');
    const [code] = await once(side.child, 'close');
    assert.equal(code, 143, side.stderr());
    assert.match(side.stderr(), new RegExp(`improve trial side stopped by TERM: trial pid ${trialPid};`));
    assert.equal(fs.existsSync(path.join(dir, 'teardown')), true, 'the trial did not run its teardown');
    await waitFor(() => !processAlive(trialPid) && !processAlive(childPid));
    assert.equal(lockFree(lockFile), true, 'the side left the bench lock held');
    const record = sideRecordLines(path.join(dir, 'evidence'));
    assert.ok(record.includes('exit_status=143'), `the side record does not show the stop: ${record.join(' | ')}`);
  } finally {
    cleanupTest({ roots: [home, dir], directions: [side.direction] });
  }
});

test('a trial that ignores SIGTERM is SIGKILLed at the stop bound, and its side still stops', {
  timeout: 60000,
}, async () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  const lockFile = path.join(home, LOCK_FILE);
  const side = startStopSide(home, dir, { STUB_IGNORE_TERM: '1', IMPROVE_TRIAL_STOP_WAIT_SECONDS: '2' });
  try {
    await waitFor(() => fs.existsSync(path.join(dir, 'child.pid')));
    const trialPid = pidFile(dir, 'trial.pid');
    const childPid = pidFile(dir, 'child.pid');

    side.child.kill('SIGTERM');
    const [code] = await once(side.child, 'close');
    assert.equal(code, 143, side.stderr());
    assert.match(side.stderr(), new RegExp(
      `improve trial side stopped by TERM: trial pid ${trialPid};.*did not end within 2 s, so SIGKILL`,
    ));
    await waitFor(() => !processAlive(trialPid) && !processAlive(childPid));
    assert.equal(lockFree(lockFile), true, 'the side left the bench lock held');
    const record = sideRecordLines(path.join(dir, 'evidence'));
    assert.ok(record.includes('exit_status=143'), `the side record does not show the stop: ${record.join(' | ')}`);
  } finally {
    cleanupTest({ roots: [home, dir], directions: [side.direction] });
  }
});

test('a SIGTERM while a side waits for the bench lock starts no trial and leaves the holder its lock', {
  timeout: 60000,
}, async () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  const marker = path.join(dir, 'held');
  const lockFile = path.join(home, LOCK_FILE);
  const holder = startHolder(home, marker);
  let side = null;
  try {
    await waitFor(() => fs.existsSync(marker));
    side = startStopSide(home, dir, { IMPROVE_TRIAL_LOCK_WAIT_SECONDS: '60' });
    // The side is waiting for the lock whether or not its wait has begun, so the stop has the same outcome either way.
    await new Promise((resolve) => setTimeout(resolve, 1000));
    side.child.kill('SIGTERM');
    const [code] = await once(side.child, 'close');
    assert.equal(code, 143, side.stderr());
    assert.match(side.stderr(), /improve trial side stopped by TERM: trial pid none;/);
    assert.equal(fs.existsSync(path.join(dir, 'trial.pid')), false, 'a trial started during the lock wait');
    assert.equal(lockFree(lockFile), false, 'the stop freed the lock the holder keeps');
  } finally {
    fs.writeFileSync(`${marker}.release`, '');
    await holder.exited;
    cleanupTest({ roots: [home, dir], directions: side === null ? [] : [side.direction] });
  }
});

// The tree tests. Their stub stands in for the tree that scripts/release/trial.sh keeps: it refuses, as the trial's
// preflight does, when the tree path exists; it creates the tree and the temp root, runs one child and, on TERM, exits
// 143 through its cleanup, which a further INT, TERM or HUP does not stop, as scripts/release/trial.sh's cleanup
// does. The cleanup removes both paths through a child that runs for a second, as rm -rf of a seeded tree does, so a
// stop has a window while the removal runs. With STUB_IGNORE_TERM=1 the stub ignores TERM and has no cleanup; with
// STUB_QUICK=1 it ends through its cleanup at once.
const TREE_STUB = [
  '#!/usr/bin/env bash',
  'if [[ -e $STUB_TREE ]]; then',
  '  printf "preflight failed: the trial tree path already exists: %s\\n" "$STUB_TREE" >&2',
  '  exit 2',
  'fi',
  'mkdir -p "$STUB_TREE/home" "$STUB_TEMP_ROOT" || exit 1',
  'if [[ ${STUB_IGNORE_TERM:-0} == 1 ]]; then',
  "  trap '' TERM",
  'else',
  '  cleanup() {',
  '    local status=$?',
  "    trap '' INT TERM HUP",
  '    trap - EXIT',
  '    bash -c \'sleep 1 && rm -rf -- "$@"\' remove "$STUB_TREE" "$STUB_TEMP_ROOT"',
  '    exit "$status"',
  '  }',
  '  trap cleanup EXIT',
  "  trap 'exit 143' TERM",
  'fi',
  'if [[ ${STUB_QUICK:-0} == 1 ]]; then',
  '  exit 0',
  'fi',
  'sleep 60 &',
  'child=$!',
  'printf "%s\\n" "$$" > "$STUB_DIR/trial.pid"',
  'printf "%s\\n" "$child" > "$STUB_DIR/child.pid"',
  'wait "$child"',
  '',
].join('\n');

// The trial tree and temp root that trial.sh names for a commit under a TMPDIR, as its header gives them.
function trialPaths(tmpdir, commit) {
  const uid = process.getuid();
  const key = crypto.createHash('sha256').update(`${uid} ${commit}\n`).digest('hex');
  return {
    tree: path.join(tmpdir, `charliebot-release-trial-${uid}-${commit.slice(0, 12)}`),
    tempRoot: path.join(tmpdir, `t-${key.slice(0, 12)}`),
  };
}

// A serve side whose trial is the tree stub, with its TMPDIR, its evidence and the stub's pid files in `dir`.
// useLock is the side's IMPROVE_TRIAL_USE_LOCK: '1' holds the scratch bench lock, and '0' runs beside it, as an
// improve-ux side does.
function treeSideArgs(home, dir, useLock, evidence, extraEnv) {
  const binary = path.join(dir, 'server');
  fs.writeFileSync(binary, 'server binary');
  fs.writeFileSync(`${binary}.source-commit`, `${STOP_COMMIT}\n`);
  const kit = kitWithTrial(dir, TREE_STUB);
  const tmpdir = perTestTmp(dir);
  const { tree, tempRoot } = trialPaths(tmpdir, STOP_COMMIT);
  stopCount += 1;
  const direction = useLock === '0' ? 'ux' : `stop${process.pid}x${stopCount}`;
  const env = {
    ...scratchEnv(home),
    ...kit.env,
    TMPDIR: tmpdir,
    IMPROVE_DIRECTION: direction,
    IMPROVE_TRIAL_USE_LOCK: useLock,
    IMPROVE_SCRATCH_ROOT: path.join(dir, 'scratch'),
    CHARLIEBOT_RELEASE_RUN_DIR: path.join(dir, evidence),
    STUB_DIR: dir,
    STUB_TREE: tree,
    STUB_TEMP_ROOT: tempRoot,
    ...extraEnv,
  };
  return { args: [kit.trialSide, '--serve', STOP_COMMIT, binary, '--', 'driver'], env, direction, tree, tempRoot };
}

function startTreeSide(home, dir, useLock, evidence, extraEnv = {}) {
  const side = treeSideArgs(home, dir, useLock, evidence, extraEnv);
  const child = spawn('bash', side.args, { env: side.env, stdio: ['ignore', 'ignore', 'pipe'] });
  let stderr = '';
  child.stderr.on('data', (chunk) => {
    stderr += chunk;
  });
  return { ...side, child, stderr: () => stderr };
}

for (const useLock of ['1', '0']) {
  test(`a SIGTERM to a side (IMPROVE_TRIAL_USE_LOCK=${useLock}) lets the trial's cleanup remove its tree, and the next `
    + 'side for the commit starts', { timeout: 60000 }, async () => {
    const home = scratch('trial-side-home-');
    const dir = scratch('trial-side-run-');
    const lockFile = path.join(home, LOCK_FILE);
    const side = startTreeSide(home, dir, useLock, 'evidence-stopped');
    let next = null;
    try {
      await waitFor(() => fs.existsSync(path.join(dir, 'child.pid')));
      const trialPid = pidFile(dir, 'trial.pid');
      const childPid = pidFile(dir, 'child.pid');
      assert.equal(fs.existsSync(side.tree), true, 'the stub did not create the trial tree');

      side.child.kill('SIGTERM');
      const [code] = await once(side.child, 'close');
      assert.equal(code, 143, side.stderr());
      const stopLine = side.stderr().split('\n').find((line) => line.startsWith('improve trial side stopped by TERM:'));
      assert.match(stopLine, new RegExp(`trial pid ${trialPid}; the trial ended after the signal`));
      assert.ok(!stopLine.includes(side.tree) && !stopLine.includes(side.tempRoot), stopLine);
      // The side exits after the trial's cleanup has ended, so both paths are gone when it does.
      assert.equal(fs.existsSync(side.tree), false, `the trial tree remains: ${side.stderr()}`);
      assert.equal(fs.existsSync(side.tempRoot), false, `the trial temp root remains: ${side.stderr()}`);
      assert.equal(processAlive(trialPid) || processAlive(childPid), false, 'a trial process outlived the side');
      if (useLock === '1') {
        assert.equal(lockFree(lockFile), true, 'the side left the bench lock held');
      }
      const record = sideRecordLines(path.join(dir, 'evidence-stopped'));
      assert.ok(record.includes('exit_status=143'), `the side record does not show the stop: ${record.join(' | ')}`);

      next = treeSideArgs(home, dir, useLock, 'evidence-next', { STUB_QUICK: '1' });
      const run = spawnSync('bash', next.args, { env: next.env, encoding: 'utf8', timeout: 30000 });
      assert.equal(run.status, 0, run.stderr);
      assert.doesNotMatch(run.stderr, /preflight failed/);
    } finally {
      // A lock-free side names ux, the round's own root, so only a locked side's stop roots are removed here.
      const directions = useLock === '1' ? [side.direction] : [];
      if (useLock === '1' && next !== null) {
        directions.push(next.direction);
      }
      cleanupTest({ roots: [home, dir], directions });
    }
  });
}

// A systemctl stand-in for the serve unit of a trial that a SIGKILL left. list-units names the unit of the stub trial's
// pid, and stop records the unit's name in stopped-units under STUB_DIR. Any other call fails, so a case shows it.
const SERVE_UNIT_PREFIX = 'charliebot-release-trial-serve-20261204T000000Z-';
function systemctlStub(dir) {
  const bin = path.join(dir, 'bin');
  fs.mkdirSync(bin, { recursive: true });
  fs.writeFileSync(path.join(bin, 'systemctl'), [
    '#!/usr/bin/env bash',
    'case "$2" in',
    '  list-units)',
    `    printf '%s.scope loaded active running stub\\n' "${SERVE_UNIT_PREFIX}$(cat "$STUB_DIR/trial.pid")" ;;`,
    '  stop) printf "%s\\n" "$3" >>"$STUB_DIR/stopped-units" ;;',
    '  *) printf "unexpected systemctl call: %s\\n" "$*" >&2; exit 1 ;;',
    'esac',
    '',
  ].join('\n'), { mode: 0o755 });
  return bin;
}

test('a trial that ignores SIGTERM is SIGKILLed at the bound, and the side removes its paths and serve unit', {
  timeout: 60000,
}, async () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  const side = startTreeSide(home, dir, '0', 'evidence', {
    STUB_IGNORE_TERM: '1',
    IMPROVE_TRIAL_STOP_WAIT_SECONDS: '2',
    PATH: `${systemctlStub(dir)}:${process.env.PATH}`,
  });
  try {
    await waitFor(() => fs.existsSync(path.join(dir, 'child.pid')));
    const trialPid = pidFile(dir, 'trial.pid');
    const childPid = pidFile(dir, 'child.pid');

    side.child.kill('SIGTERM');
    const [code] = await once(side.child, 'close');
    assert.equal(code, 143, side.stderr());
    const stopLine = side.stderr().split('\n').find((line) => line.startsWith('improve trial side stopped by TERM:'));
    assert.match(stopLine, new RegExp(`trial pid ${trialPid};.*did not end within 2 s, so SIGKILL`));
    assert.match(stopLine, /the trial serve unit, if it had one, is stopped; these trial paths were removed: /);
    for (const gone of [side.tree, side.tempRoot]) {
      assert.equal(fs.existsSync(gone), false, `the side left ${gone} after the SIGKILL`);
      assert.ok(stopLine.includes(gone), `the stop line does not name ${gone}: ${stopLine}`);
    }
    const stopped = fs.readFileSync(path.join(dir, 'stopped-units'), 'utf8').trim().split('\n');
    assert.deepEqual(stopped, [`${SERVE_UNIT_PREFIX}${trialPid}.scope`], 'the side did not stop its trial serve unit');
    assert.equal(processAlive(trialPid) || processAlive(childPid), false, 'a trial process outlived the side');
    const record = sideRecordLines(path.join(dir, 'evidence'));
    assert.ok(record.includes('exit_status=143'), `the side record does not show the stop: ${record.join(' | ')}`);
  } finally {
    cleanupTest({ roots: [home, dir] });
  }
});

// Two lockless sides of one round, each with its own evidence directory and the round's shared TMPDIR and marker root.
// The second side starts its trial only after the first side's trial has stopped, so the round holds one trial tree.
test('two lockless sides of one round never run their trials at once', {
  timeout: 60000,
}, async () => {
  const home = scratch('trial-side-home-');
  const dirA = scratch('trial-side-run-');
  const dirB = scratch('trial-side-run-');
  const scratchRoot = scratch('trial-side-scratch-');
  const tmpdir = perTestTmp(dirA);
  const { tree, tempRoot } = trialPaths(tmpdir, STOP_COMMIT);
  const shared = { IMPROVE_SCRATCH_ROOT: scratchRoot, TMPDIR: tmpdir, STUB_TREE: tree, STUB_TEMP_ROOT: tempRoot };
  const sideA = startTreeSide(home, dirA, '0', 'evidence', shared);
  let sideB = null;
  try {
    await waitFor(() => fs.existsSync(path.join(dirA, 'child.pid')));
    assert.equal(fs.existsSync(path.join(scratchRoot, 'improve-ux', 'serve-side.lock')), true,
      'the lockless side made no lock in the round\'s marker root');
    sideB = startTreeSide(home, dirB, '0', 'evidence', shared);
    await new Promise((resolve) => setTimeout(resolve, 1500));
    assert.equal(fs.existsSync(path.join(dirB, 'trial.pid')), false,
      'the second lockless side started its trial while the first side held the lock');

    sideA.child.kill('SIGTERM');
    const [codeA] = await once(sideA.child, 'close');
    assert.equal(codeA, 143, sideA.stderr());
    await waitFor(() => fs.existsSync(path.join(dirB, 'child.pid')));
    sideB.child.kill('SIGTERM');
    const [codeB] = await once(sideB.child, 'close');
    assert.equal(codeB, 143, sideB.stderr());
  } finally {
    sideA.child.kill('SIGKILL');
    sideB?.child.kill('SIGKILL');
    cleanupTest({ roots: [home, dirA, dirB, scratchRoot] });
  }
});

// The pids of a process and of each process it is an ancestor of, from one read of /proc. A process that exited
// before the read has no stat file left, so the read skips it.
function treePids(root) {
  const byParent = new Map();
  for (const name of fs.readdirSync('/proc')) {
    if (!/^\d+$/.test(name)) {
      continue;
    }
    try {
      const stat = fs.readFileSync(`/proc/${name}/stat`, 'utf8');
      const ppid = Number(stat.slice(stat.lastIndexOf(') ') + 2).split(' ')[1]);
      if (!byParent.has(ppid)) {
        byParent.set(ppid, []);
      }
      byParent.get(ppid).push(Number(name));
    } catch {
      // The process exited between the readdir and the stat read.
      continue;
    }
  }
  const pids = [];
  const queue = [root];
  while (queue.length > 0) {
    const pid = queue.pop();
    pids.push(pid);
    queue.push(...(byParent.get(pid) ?? []));
  }
  return pids;
}

test('a TERM to the whole side tree lets the trial\'s cleanup end, and the stop line names the trial pid', {
  timeout: 60000,
}, async () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  const side = startTreeSide(home, dir, '0', 'evidence-whole-tree');
  try {
    await waitFor(() => fs.existsSync(path.join(dir, 'child.pid')));
    const trialPid = pidFile(dir, 'trial.pid');
    const childPid = pidFile(dir, 'child.pid');

    // One TERM to every process of the side at once, as a call guard that signals the whole tree does: the side, its
    // job, the launcher, the trial and the trial's child each get it, and the side's own stop then sends its TERM
    // while the trial's cleanup removes the paths.
    spawnSync('kill', ['-TERM', ...treePids(side.child.pid).map(String)]);
    const [code] = await once(side.child, 'close');
    assert.equal(code, 143, side.stderr());
    const stopLine = side.stderr().split('\n').find((line) => line.startsWith('improve trial side stopped by TERM:'));
    assert.match(
      stopLine,
      new RegExp(`improve trial side stopped by TERM: trial pid ${trialPid}; the trial ended after the signal`),
    );
    assert.equal(fs.existsSync(side.tree), false, `the trial tree remains: ${side.stderr()}`);
    assert.equal(fs.existsSync(side.tempRoot), false, `the trial temp root remains: ${side.stderr()}`);
    assert.equal(processAlive(trialPid) || processAlive(childPid), false, 'a trial process outlived the side');
    const record = sideRecordLines(path.join(dir, 'evidence-whole-tree'));
    assert.ok(record.includes('exit_status=143'), `the side record does not show the stop: ${record.join(' | ')}`);
  } finally {
    // The side is lock-free, so its root is the ux round's, which this file never removes.
    cleanupTest({ roots: [home, dir] });
  }
});

// A serve side whose environment names the shared mock home refuses a call without --seed-home. The refusal comes before
// the side writes its record or starts a trial, so no trial serves an unseeded home to a driver that reads the variable.
// The same environment with --seed-home passes the refusal.
test('a serve side refuses a call without --seed-home while IMPROVE_MOCK_HOME is set, and starts nothing', () => {
  const dir = scratch('side-seed-');
  const home = scratch('side-seed-home-');
  try {
    const evidence = path.join(dir, 'evidence');
    const mockHome = path.join(dir, 'mock-home');
    const binary = path.join(dir, 'charliebot-server');
    fs.mkdirSync(evidence);
    const env = {
      ...scratchEnv(home),
      IMPROVE_DIRECTION: 'ux',
      IMPROVE_TRIAL_USE_LOCK: '0',
      IMPROVE_KIT_DIR: path.join(dir, 'kit'),
      CHARLIEBOT_REPO_ROOT: path.join(dir, 'repo'),
      IMPROVE_SCRATCH_ROOT: path.join(dir, 'scratch'),
      CHARLIEBOT_RELEASE_RUN_DIR: evidence,
      TMPDIR: perTestTmp(dir),
      IMPROVE_MOCK_HOME: mockHome,
    };
    const refused = spawnSync('bash', [TRIAL_SIDE, '--serve', STOP_COMMIT, binary, '--', 'true'], {
      env,
      encoding: 'utf8',
      timeout: 30000,
    });
    assert.equal(refused.status, 2, refused.stderr);
    assert.match(refused.stderr, /IMPROVE_MOCK_HOME/);
    assert.match(refused.stderr, /--seed-home/);
    assert.deepEqual(fs.readdirSync(evidence), [], 'the refused side wrote a record');

    const emptySeed = spawnSync('bash', [TRIAL_SIDE, '--serve', '--seed-home', '', STOP_COMMIT, binary, '--', 'true'], {
      env,
      encoding: 'utf8',
      timeout: 30000,
    });
    assert.equal(emptySeed.status, 2, emptySeed.stderr);
    assert.match(emptySeed.stderr, /IMPROVE_MOCK_HOME/);
    assert.deepEqual(fs.readdirSync(evidence), [], 'the empty-seed side wrote a record');

    const seeded = spawnSync(
      'bash',
      [TRIAL_SIDE, '--serve', '--seed-home', mockHome, STOP_COMMIT, binary, '--', 'true'],
      { env, encoding: 'utf8', timeout: 30000 },
    );
    assert.doesNotMatch(seeded.stderr, /IMPROVE_MOCK_HOME/, seeded.stderr);
  } finally {
    cleanupTest({ roots: [home, dir] });
  }
});

// A preload-pair side runs its setup dry run before it takes the bench lock. Under a scratch HOME with no bench build
// and no POOR_NETWORK_CHROME, the dry run fails, so the side stops before it takes the lock or writes a record. A plain
// locked side that names the same perf-side script without the switch runs no dry run.
test('a preload-pair side whose dry run fails stops before the bench lock; a side without the switch runs none', () => {
  const dir = scratch('side-preload-');
  const home = scratch('side-preload-home-');
  try {
    const evidence = path.join(dir, 'evidence');
    const kit = path.join(dir, 'kit');
    fs.mkdirSync(evidence);
    fs.mkdirSync(kit);
    // The serve side names perf-side.sh, so its capacity gate reads /proc/loadavg first; the fixture keeps the load
    // below the threshold, and the case reaches the dry run it is about.
    const loadavg = path.join(dir, 'loadavg');
    fs.writeFileSync(loadavg, '0.50 1.25 0.75 2/345 6789\n');
    const env = {
      ...scratchEnv(home),
      IMPROVE_DIRECTION: 'ux',
      IMPROVE_KIT_REVISION: '0'.repeat(40),
      IMPROVE_KIT_DIR: kit,
      IMPROVE_MOCK_HOME: home,
      IMPROVE_SCRATCH_ROOT: path.join(dir, 'scratch'),
      CHARLIEBOT_RELEASE_RUN_DIR: evidence,
      TMPDIR: perTestTmp(dir),
      PATH: stubLoadavg(dir, loadavg),
    };
    delete env.POOR_NETWORK_CHROME;
    const binary = path.join(dir, 'charliebot-server');
    const pair = spawnSync('bash', [
      TRIAL_SIDE, '--serve', '--seed-home', home, STOP_COMMIT, binary, '--', 'perf-side.sh', '--preload-pair',
      '--only-row', 'chat-repeat', 'label',
    ], { env, encoding: 'utf8', timeout: 60000 });
    assert.equal(pair.status, 1, pair.stderr);
    assert.match(pair.stderr, /the setup dry run failed; the bench lock was not taken/, pair.stderr);
    assert.match(pair.stderr, /POOR_NETWORK_CHROME is unset/, pair.stderr);
    assert.deepEqual(fs.readdirSync(evidence), [], 'the refused side wrote a record');
    assert.equal(fs.existsSync(path.join(home, LOCK_FILE)), false, 'the refused side took the bench lock');

    const plain = spawnSync('bash', [
      TRIAL_SIDE, path.resolve(IMPROVE_DIR, 'page-load', 'perf-side.sh'), '--only-row', 'chat-repeat', 'label',
    ], { env, encoding: 'utf8', timeout: 60000 });
    assert.doesNotMatch(plain.stdout + plain.stderr, /setup dry run|setup check/, plain.stdout + plain.stderr);
  } finally {
    cleanupTest({ roots: [home, dir] });
  }
});

// The capacity gate's serve side: a serve trial whose command names perf-side.sh, the page-load/perf measurement
// driver, with the cat stub answering /proc/loadavg from the case's fixture, so no case depends on the host's real
// load. loadavg is the fixture's content, or null to leave the file absent so the read itself fails. commandArgs are
// the driver's own arguments after its path. The return names the spawnSync inputs and each path a side that the
// gate refuses must leave untouched.
function perfMeasurementSide(dir, home, loadavg, trialBody, commandArgs, extraEnv = {}) {
  const evidence = path.join(dir, 'evidence');
  const binary = path.join(dir, 'server');
  fs.writeFileSync(binary, 'server binary');
  fs.writeFileSync(`${binary}.source-commit`, `${STOP_COMMIT}\n`);
  const kit = kitWithTrial(dir, trialBody);
  const tmpdir = perTestTmp(dir);
  const { tree, tempRoot } = trialPaths(tmpdir, STOP_COMMIT);
  const fixture = path.join(dir, 'loadavg');
  if (loadavg !== null) {
    fs.writeFileSync(fixture, loadavg);
  }
  stopCount += 1;
  const direction = `stop${process.pid}x${stopCount}`;
  const env = {
    ...scratchEnv(home),
    ...kit.env,
    TMPDIR: tmpdir,
    IMPROVE_DIRECTION: direction,
    IMPROVE_SCRATCH_ROOT: path.join(dir, 'scratch'),
    CHARLIEBOT_RELEASE_RUN_DIR: evidence,
    STUB_DIR: dir,
    STUB_TREE: tree,
    STUB_TEMP_ROOT: tempRoot,
    PATH: stubLoadavg(dir, fixture),
    ...extraEnv,
  };
  const perfSide = path.join(IMPROVE_DIR, 'page-load', 'perf-side.sh');
  return {
    args: [kit.trialSide, '--serve', STOP_COMMIT, binary, '--', 'bash', perfSide, ...commandArgs],
    env,
    evidence,
    lockFile: path.join(home, LOCK_FILE),
    scratchRoot: path.join(dir, 'scratch'),
    trialPid: path.join(dir, 'trial.pid'),
    tree,
    tempRoot,
  };
}

// A `sleep` stub for the gate's 15 s pause: it appends the pause to the log, writes the next load into the fixture and
// returns at once, so a case runs the wait without waiting. Every other sleep is the real one.
function stubLoadPause(dir, side, nextLoadavg) {
  const binDir = path.join(dir, 'loadavg-bin');
  const log = path.join(dir, 'load-pauses');
  fs.writeFileSync(path.join(binDir, 'sleep'), [
    '#!/usr/bin/env bash',
    'if [[ $1 == 15 ]]; then',
    `  echo "$1" >>${JSON.stringify(log)}`,
    `  printf '%s\\n' ${JSON.stringify(nextLoadavg)} >${JSON.stringify(path.join(dir, 'loadavg'))}`,
    '  exit 0',
    'fi',
    `exec ${JSON.stringify(REAL_SLEEP)} "$@"`,
    '',
  ].join('\n'), { mode: 0o755 });
  return log;
}

// A side the capacity gate refused leaves nothing behind: no evidence directory or record, no bench lock file, no
// marker root, no trial pid file and no trial tree or temp root.
function assertGateStartedNothing(side) {
  assert.equal(fs.existsSync(side.evidence), false, 'the refused side made its evidence directory');
  assert.equal(fs.existsSync(side.lockFile), false, 'the refused side took the bench lock');
  assert.equal(fs.existsSync(side.scratchRoot), false, 'the refused side made its marker root');
  assert.equal(fs.existsSync(side.trialPid), false, 'the refused side started a trial');
  for (const gone of [side.tree, side.tempRoot]) {
    assert.equal(fs.existsSync(gone), false, `the refused side made ${gone}`);
  }
}

test('a perf measurement side whose load5 stays at 10.00 or more through the whole wait exits 10 and starts nothing', () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  try {
    for (const loadavg of ['0.50 10.00 0.40 1/2 345\n', '0.50 12.34 0.40 1/2 345\n']) {
      // The preload-pair arguments put the setup dry run, which starts Chrome, on the path the gate must precede.
      const side = perfMeasurementSide(dir, home, loadavg, TRIAL_STUB,
        ['--preload-pair', '--only-row', 'chat-repeat', 'label'], { IMPROVE_TRIAL_LOAD_WAIT_SECONDS: '1' });
      const run = spawnSync('bash', side.args, { env: side.env, encoding: 'utf8', timeout: 30000 });
      const load5 = loadavg.split(' ')[1];
      assert.equal(run.status, 10, run.stderr);
      assert.match(run.stderr, /capacity-skip/);
      assert.ok(run.stderr.includes(os.hostname()), run.stderr);
      assert.ok(run.stderr.includes(`load5 ${load5}`), run.stderr);
      assert.match(run.stderr, /threshold 10/);
      assert.match(run.stderr, /measurement side was not started; waited \d+ s/);
      assert.match(run.stderr, /load wait ended after \d+ s/);
      assert.doesNotMatch(run.stderr, /setup check|setup dry run/, run.stderr);
      assertGateStartedNothing(side);
    }
  } finally {
    cleanupTest({ roots: [home, dir] });
  }
});

test('a perf measurement side waits while load5 is high and runs once it falls below 10', () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  try {
    const side = perfMeasurementSide(dir, home, '0.50 11.07 0.75 2/345 6789\n', TREE_STUB, ['label'],
      { STUB_QUICK: '1' });
    const pauses = stubLoadPause(dir, side, '0.50 9.50 0.75 2/345 6789');
    const run = spawnSync('bash', side.args, { env: side.env, encoding: 'utf8', timeout: 30000 });
    assert.equal(run.status, 0, run.stderr);
    assert.equal(fs.readFileSync(pauses, 'utf8'), '15\n');
    assert.match(run.stderr, /load wait ended after \d+ s; last load5 9\.50/);
    assert.doesNotMatch(run.stderr, /capacity-skip/);
    assert.ok(sideRecordLines(side.evidence).includes('exit_status=0'));
  } finally {
    cleanupTest({ roots: [home, dir] });
  }
});

test('a gate call with no wait argument waits for a lower load too', () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  try {
    const side = perfMeasurementSide(dir, home, '0.50 10.23 0.75 2/345 6789\n', TRIAL_STUB, ['label']);
    const pauses = stubLoadPause(dir, side, '0.50 9.50 0.75 2/345 6789');
    const run = spawnSync('bash', ['-c', 'source "$1"; side_capacity_gate', 'gate',
      path.join(IMPROVE_DIR, 'side-capacity.sh')], { env: side.env, encoding: 'utf8', timeout: 30000 });
    assert.equal(run.status, 0, run.stderr);
    assert.equal(fs.readFileSync(pauses, 'utf8'), '15\n');
    assert.match(run.stderr, /waiting up to 900 s/);
  } finally {
    cleanupTest({ roots: [home, dir] });
  }
});

test('a failed load reread ends the wait with the last valid load and starts nothing', () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  try {
    const side = perfMeasurementSide(dir, home, '0.50 10.23 0.75 2/345 6789\n', TRIAL_STUB, ['label']);
    stubLoadPause(dir, side, 'invalid load');
    const run = spawnSync('bash', side.args, { env: side.env, encoding: 'utf8', timeout: 30000 });
    assert.equal(run.status, 3, run.stderr);
    assert.match(run.stderr, /load wait ended after \d+ s; last load5 10\.23/);
    assert.doesNotMatch(run.stderr, /capacity-skip/);
    assertGateStartedNothing(side);
  } finally {
    cleanupTest({ roots: [home, dir] });
  }
});

test('a SIGTERM while a perf side waits for the load ends it with no lock, record or trial', async () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  try {
    const side = perfMeasurementSide(dir, home, '0.50 11.07 0.75 2/345 6789\n', TRIAL_STUB, ['label']);
    const child = spawn('bash', side.args, { env: side.env, stdio: ['ignore', 'ignore', 'pipe'] });
    let stderr = '';
    child.stderr.setEncoding('utf8');
    // `close` also waits for stderr's last holder, so a sleep that outlived the side would fail the time bound.
    const closed = new Promise((resolve) => child.on('close', (code) => resolve(code)));
    await new Promise((resolve) => child.stderr.on('data', (data) => {
      stderr += data;
      if (stderr.includes('waiting up to 900 s')) resolve();
    }));
    const signalled = Date.now();
    child.kill('SIGTERM');
    assert.equal(await closed, 143, stderr);
    assert.ok(Date.now() - signalled < 10000, 'the stopped side did not end at once');
    assert.match(stderr, /stopped by TERM after \d+ s of waiting/);
    assertGateStartedNothing(side);
  } finally {
    cleanupTest({ roots: [home, dir] });
  }
});

// A stop inside the wait's first moments races the gate's `sleep ... &` and the `sleep_pid=$!` after it: a signal
// between them finds the stored pid still empty, so the sleep lives on for its 15 s and keeps the gate's stderr
// open after the gate has exited. One stop cannot be aimed into that gap, so the case stops the gate
// LOAD_WAIT_STOPS times, each at a delay spread over the wait's first 2 ms, LOAD_WAIT_WIDTH stops at a time. A
// `close` that does not follow the gate's `exit` within LOAD_WAIT_CLOSE_MS names a sleep that outlived it.
const LOAD_WAIT_STOPS = 360;
const LOAD_WAIT_WIDTH = 12;
const LOAD_WAIT_CLOSE_MS = 5000;

// The delay of stop <index> in milliseconds, spread over the wait's first 2 ms: a golden-ratio step keeps the
// sequence evenly covering the interval however the timers jitter.
function loadWaitDelayMs(index) {
  return ((index * 0.6180339887498949) % 1) * 2;
}

test('a SIGTERM at a spread delay within the first 2 ms of the load wait leaves no sleep behind', {
  timeout: 60000,
}, async () => {
  const dir = scratch('trial-side-run-');
  const loadavg = path.join(dir, 'loadavg');
  fs.writeFileSync(loadavg, '0.50 12.00 0.40 1/2 345\n');
  const pathPrefix = stubLoadavg(dir, loadavg);
  const held = [];
  try {
    for (let base = 0; base < LOAD_WAIT_STOPS; base += LOAD_WAIT_WIDTH) {
      const batch = [];
      for (let slot = 0; slot < LOAD_WAIT_WIDTH && base + slot < LOAD_WAIT_STOPS; slot++) {
        const index = base + slot;
        const child = spawn('bash', ['-c', 'source "$1"; side_capacity_gate', 'gate',
          path.join(IMPROVE_DIR, 'side-capacity.sh')], {
          env: { ...process.env, PATH: pathPrefix },
          stdio: ['ignore', 'ignore', 'pipe'],
        });
        child.on('error', () => {});
        child.stderr.setEncoding('utf8');
        const exited = once(child, 'exit');
        const closed = once(child, 'close');
        let stderr = '';
        let fired = false;
        child.stderr.on('data', (data) => {
          stderr += data;
          if (!fired && stderr.includes('waiting up to')) {
            fired = true;
            setTimeout(() => child.kill('SIGTERM'), loadWaitDelayMs(index));
          }
        });
        batch.push((async () => {
          const code = await Promise.race([
            exited.then(([status]) => status),
            new Promise((resolve) => setTimeout(() => {
              child.kill('SIGKILL');
              resolve(-1);
            }, 10000)),
          ]);
          const lagged = await Promise.race([
            closed.then(() => false, () => false),
            new Promise((resolve) => setTimeout(() => resolve(true), LOAD_WAIT_CLOSE_MS)),
          ]);
          if (lagged) {
            child.stderr.destroy();
          }
          return { index, code, lagged, stderr };
        })());
      }
      for (const result of await Promise.all(batch)) {
        assert.equal(result.code, 143, `stop ${result.index}: exit ${result.code}: ${result.stderr}`);
        if (result.lagged) {
          held.push(result.index);
        }
      }
      assert.deepEqual(held, [], `stops that left the gate's sleep holding stderr: ${held.join(', ')}`);
    }
  } finally {
    cleanupTest({ roots: [dir] });
  }
});

test('a perf measurement side below load5 10 takes the lock, writes its record and runs its trial', () => {
  const home = scratch('trial-side-home-');
  const dir = scratch('trial-side-run-');
  try {
    const side = perfMeasurementSide(dir, home, '0.50 9.99 0.75 2/345 6789\n', TREE_STUB, ['label'],
      { STUB_QUICK: '1' });
    const run = spawnSync('bash', side.args, { env: side.env, encoding: 'utf8', timeout: 30000 });
    assert.equal(run.status, 0, run.stderr);
    assert.doesNotMatch(run.stderr, /capacity-skip|preflight failed/);
    const record = sideRecordLines(side.evidence);
    assert.ok(record.includes('exit_status=0'), `the side record does not show the trial's exit: ${record.join(' | ')}`);
    assert.equal(fs.existsSync(side.lockFile), true, 'the side did not take the bench lock');
  } finally {
    cleanupTest({ roots: [home, dir] });
  }
});

test('a perf measurement side whose load5 cannot be read or parsed exits 3 and starts nothing', () => {
  const home = scratch('trial-side-home-');
  const dirRead = scratch('trial-side-run-');
  const dirParse = scratch('trial-side-run-');
  try {
    // The fixture is absent, so the stubbed cat fails the read itself.
    const unreadable = perfMeasurementSide(dirRead, home, null, TRIAL_STUB, ['label']);
    const readRun = spawnSync('bash', unreadable.args, { env: unreadable.env, encoding: 'utf8', timeout: 30000 });
    assert.equal(readRun.status, 3, readRun.stderr);
    assert.match(readRun.stderr, /preflight failed: cannot read \/proc\/loadavg/);
    assert.doesNotMatch(readRun.stderr, /capacity-skip/);
    assertGateStartedNothing(unreadable);

    const unparseable = perfMeasurementSide(dirParse, home, 'not a load average\n', TRIAL_STUB, ['label']);
    const parseRun = spawnSync('bash', unparseable.args, { env: unparseable.env, encoding: 'utf8', timeout: 30000 });
    assert.equal(parseRun.status, 3, parseRun.stderr);
    assert.match(parseRun.stderr, /preflight failed: cannot parse the five-minute load average/);
    assert.doesNotMatch(parseRun.stderr, /capacity-skip/);
    assertGateStartedNothing(unparseable);
  } finally {
    cleanupTest({ roots: [home, dirRead, dirParse] });
  }
});
