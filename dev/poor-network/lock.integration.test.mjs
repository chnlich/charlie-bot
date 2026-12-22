// Tests of the poor-network runner and bench lock. Both sides use the bench tree's trial script, and each side attempt
// takes the bench lock file lock.sh names. Each run takes the host's run lock; a test that runs one names a scratch run
// lock (BENCH_RUN_LOCK_FILE) with its scratch bench lock, so the test never waits on a host run. The one option that
// skips the lock is an improve-ux trial side's IMPROVE_TRIAL_USE_LOCK=0, which records the lock's holder instead.

import assert from 'node:assert/strict';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import { fileURLToPath } from 'node:url';

const BENCH_DIR = path.dirname(fileURLToPath(import.meta.url));
const DEV_DIR = path.dirname(BENCH_DIR);
const LOCK = path.join(BENCH_DIR, 'lock.sh');
const RUN = path.join(BENCH_DIR, 'run.sh');
const IMPROVE_SIDE = path.join(DEV_DIR, 'improve', 'trial-side.sh');
const LOCK_FILE = 'pn-runs/.bench.lock';
const RUN_LOCK_FILE = 'pn-runs/.bench-run.lock';
// The round direction the improve side tests name. Its marker root is this run's own /tmp/improve-<direction>.
const DIRECTION = `trialsidetest_${process.pid}`;
const MARKER_ROOT = `/tmp/improve-${DIRECTION}`;
after(() => fs.rmSync(MARKER_ROOT, { recursive: true, force: true }));

function scratch(prefix) {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix));
}

// The environment of a process under `home` that names no lock file: lock.sh resolves the bench lock and the run lock.
function hostEnv(home) {
  const env = { ...process.env, HOME: home };
  delete env.BENCH_LOCK_FILE;
  delete env.BENCH_RUN_LOCK_FILE;
  return env;
}

// The environment of a process under a scratch `home` whose bench lock and run lock are scratch files, so the test
// never reaches the host's locks.
function scratchEnv(home) {
  return {
    ...process.env,
    HOME: home,
    BENCH_LOCK_FILE: path.join(home, LOCK_FILE),
    BENCH_RUN_LOCK_FILE: path.join(home, RUN_LOCK_FILE),
  };
}

// A variable of the lock module, read from a shell that sources the module under the given environment.
function lockVariable(env, name) {
  return execFileSync('bash', ['-c', 'source "$1"; printf "%s" "${!2}"', 'bash', LOCK, name], {
    env,
    encoding: 'utf8',
  });
}

// Every dev/ source that a reader or a script could carry the lock's name in, except the tests.
function devSources(dir) {
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      return entry.name === 'node_modules' ? [] : devSources(full);
    }
    return /\.(sh|mjs|md)$/.test(entry.name) && !entry.name.endsWith('.test.mjs') ? [full] : [];
  });
}

// Runs an improve trial side under a scratch home with a short wait. Its command touches `ran`, writes the serve port
// range it saw to `ran.ports` and exits with `code`.
function improveSide(home, ran, waitSeconds, code, extraEnv = {}) {
  const command = [
    'touch "$1"',
    'printf "%s %s\\n" "${TRIAL_PORT_MIN:-unset}" "${TRIAL_PORT_MAX:-unset}" >"$1.ports"',
    'exit "$2"',
  ].join('; ');
  const env = {
    ...scratchEnv(home),
    IMPROVE_DIRECTION: DIRECTION,
    IMPROVE_TRIAL_LOCK_WAIT_SECONDS: String(waitSeconds),
  };
  delete env.IMPROVE_TRIAL_USE_LOCK;
  Object.assign(env, extraEnv);
  return spawnSync('bash', [IMPROVE_SIDE, 'bash', '-c', command, 'bash', ran, String(code)], {
    env,
    encoding: 'utf8',
    timeout: 30000,
  });
}

// Whether /proc/locks lists the process as a waiter for a file lock, a line whose lock is `-> FLOCK`.
function listedAsWaiter(pid) {
  return fs
    .readFileSync('/proc/locks', 'utf8')
    .split('\n')
    .some((line) => line.includes('-> FLOCK') && line.split(/\s+/).includes(String(pid)));
}

// The pids /proc/locks lists as holding a file lock on `file`. Fields: id, kind, advisory, mode, pid, device:inode, ...
// A blocked request's line has `->` in the kind's place, so only held locks match.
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
  // Field 2 is the command name in parentheses and may hold spaces; field 3, the state, follows its last ")".
  const fields = stat.slice(stat.lastIndexOf(') ') + 2).split(' ');
  return Number(fields[19]);
}

// The bench-lock record that a side with the lock off writes to its evidence directory: a line at start and at end.
function benchLockRecord(evidence) {
  const records = fs.readdirSync(evidence).filter((name) => name.startsWith('bench-lock-'));
  assert.equal(records.length, 1, `expected one bench-lock record in ${evidence}, found ${records.length}`);
  return fs.readFileSync(path.join(evidence, records[0]), 'utf8').trim().split('\n');
}

// Starts one side attempt: the side script runs under the bench lock and records its start and end times in `log`.
function sideAttempt(home, body, log) {
  const child = spawn('bash', ['-c', 'source "$1"; bench_lock bash "$2" "$3"', 'bash', LOCK, body, log], {
    env: scratchEnv(home),
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  return { child, exited: once(child, 'exit') };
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

function attemptEvents(log) {
  return fs
    .readFileSync(log, 'utf8')
    .trim()
    .split('\n')
    .map((line) => {
      const [kind, at] = line.split(' ');
      return { kind, at: Number(at) };
    });
}

test('the run lock is the host file whatever bench lock a caller names', () => {
  const home = scratch('pn-run-lock-path-');
  try {
    // A caller that moves the bench lock to a scratch file keeps the host's run lock: the run lock never lies beside a
    // scratch bench lock.
    const env = { ...process.env, HOME: home, BENCH_LOCK_FILE: path.join(home, LOCK_FILE) };
    delete env.BENCH_RUN_LOCK_FILE;
    assert.equal(
      lockVariable(env, 'BENCH_RUN_LOCK_FILE'),
      path.join(os.userInfo().homedir, RUN_LOCK_FILE),
    );
  } finally {
    fs.rmSync(home, { recursive: true, force: true });
  }
});

test('the bench takes its lock under the user\'s passwd home, and only lock.sh names the file', () => {
  const home = scratch('pn-lock-home-');
  try {
    assert.equal(lockVariable(hostEnv(home), 'BENCH_LOCK_FILE'), path.join(os.userInfo().homedir, LOCK_FILE));

    const naming = devSources(DEV_DIR).filter((file) =>
      /pn-runs\/\.bench\.lock|BENCH_LOCK_FILE/.test(fs.readFileSync(file, 'utf8')),
    );
    assert.deepEqual(
      naming,
      [LOCK],
      `the lock file is named outside lock.sh in ${naming.map((file) => path.relative(DEV_DIR, file)).join(', ')}`,
    );
    const flockCalls = devSources(DEV_DIR).filter((file) => {
      const source = fs.readFileSync(file, 'utf8');
      return /pn-runs\/\.bench\.lock|BENCH_LOCK_FILE/.test(source) && /\bflock\s+-/.test(source);
    });
    assert.deepEqual(
      flockCalls,
      [LOCK],
      `the bench lock's flock call is outside lock.sh in ${
        flockCalls.map((file) => path.relative(DEV_DIR, file)).join(', ')
      }`,
    );
  } finally {
    fs.rmSync(home, { recursive: true, force: true });
  }
});

test('two side attempts serialize on the one lock, and the second waits for the first', { timeout: 60000 }, async () => {
  const home = scratch('pn-lock-home-');
  const dir = scratch('pn-lock-run-');
  const log = path.join(dir, 'attempts.log');
  const body = path.join(dir, 'side.sh');
  fs.writeFileSync(
    body,
    '#!/usr/bin/env bash\nset -euo pipefail\n' +
      'printf "start %s\\n" "$(date +%s%N)" >>"$1"\nsleep 2\nprintf "end %s\\n" "$(date +%s%N)" >>"$1"\n',
  );
  const first = sideAttempt(home, body, log);
  let second = null;
  try {
    // The first attempt is inside its work before the second starts, so the second meets a held lock.
    await waitFor(() => fs.existsSync(log) && fs.readFileSync(log, 'utf8').includes('start'));
    second = sideAttempt(home, body, log);
    await new Promise((resolve) => setTimeout(resolve, 500));
    assert.equal(second.child.exitCode, null, 'the second attempt ended while the first still held the lock');
    assert.equal(
      fs.readFileSync(log, 'utf8').split('start').length - 1,
      1,
      'the second attempt started while the first held the lock',
    );

    const [firstCode] = await first.exited;
    const [secondCode] = await second.exited;
    assert.equal(firstCode, 0);
    assert.equal(secondCode, 0);

    const events = attemptEvents(log);
    assert.deepEqual(events.map((event) => event.kind), ['start', 'end', 'start', 'end']);
    assert.ok(events[2].at >= events[1].at, 'the second attempt started before the first ended');
  } finally {
    first.child.kill('SIGKILL');
    second?.child.kill('SIGKILL');
    fs.rmSync(home, { recursive: true, force: true });
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a process under a trial HOME takes the user\'s passwd-home lock, not one under HOME', () => {
  const trialHome = scratch('pn-lock-trial-');
  try {
    // The trial replaces HOME for the bench it runs; the lock stays the user's, from the passwd entry.
    assert.equal(
      lockVariable(hostEnv(trialHome), 'BENCH_LOCK_FILE'),
      path.join(os.userInfo().homedir, LOCK_FILE),
    );
  } finally {
    fs.rmSync(trialHome, { recursive: true, force: true });
  }
});

test('the bench refuses a caller-chosen lock file and takes the lock itself', { timeout: 30000 }, async () => {
  const home = scratch('pn-lock-home-');
  const chosen = path.join(home, 'chosen.lock');
  try {
    const child = spawn('bash', [RUN, '--lock', chosen], {
      env: scratchEnv(home),
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stderr = '';
    child.stderr.on('data', (chunk) => {
      stderr += chunk;
    });
    const [code] = await once(child, 'close');
    assert.equal(code, 2, 'the bench accepted a caller-chosen lock file');
    assert.match(stderr, /--lock/);
    assert.equal(fs.existsSync(chosen), false);
  } finally {
    fs.rmSync(home, { recursive: true, force: true });
  }
});

test('an improve side times out under the held lock without running its command', { timeout: 60000 }, async () => {
  const home = scratch('pn-lock-home-');
  const dir = scratch('pn-lock-run-');
  const held = path.join(dir, 'held');
  const ran = path.join(dir, 'ran');
  const body = path.join(dir, 'hold.sh');
  // The bench side holds the lock until the test writes the release file beside its marker.
  fs.writeFileSync(body, '#!/usr/bin/env bash\ntouch "$1"\nwhile [[ ! -e "$1.release" ]]; do sleep 0.1; done\n');
  const holder = sideAttempt(home, body, held);
  try {
    await waitFor(() => fs.existsSync(held));
    const side = improveSide(home, ran, 1, 0);
    assert.equal(side.status, Number(lockVariable(home, 'BENCH_LOCK_TIMEOUT_EXIT')), side.stderr);
    assert.match(side.stderr, /improve trial side stopped: the bench lock stayed held for 1 s/);
    assert.equal(fs.existsSync(ran), false, 'the trial command ran while the bench lock was held');
  } finally {
    fs.writeFileSync(`${held}.release`, '');
    await holder.exited;
    fs.rmSync(home, { recursive: true, force: true });
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('an improve trial side runs its command on a free lock and passes the exit code on', { timeout: 60000 }, () => {
  const home = scratch('pn-lock-home-');
  const dir = scratch('pn-lock-run-');
  const ran = path.join(dir, 'ran');
  try {
    const side = improveSide(home, ran, 5, 3);
    assert.equal(side.status, 3, side.stderr);
    assert.equal(fs.existsSync(ran), true, 'the trial command did not run with the bench lock free');
    assert.equal(side.stderr, '');
    // The switch is unset, so the side holds the lock and serves on trial.sh's own port range.
    assert.equal(fs.readFileSync(`${ran}.ports`, 'utf8'), 'unset unset\n');

    const ran75 = path.join(dir, 'ran-75');
    const side75 = improveSide(home, ran75, 5, 75);
    assert.equal(side75.status, 75, side75.stderr);
    assert.equal(fs.existsSync(ran75), true, 'the trial command did not run with the bench lock free');
    assert.equal(side75.stderr, '', 'a command exit of 75 was reported as a lock timeout');
  } finally {
    fs.rmSync(home, { recursive: true, force: true });
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a lock-off improve side runs beside a held lock and records the holder', { timeout: 60000 }, async () => {
  const home = scratch('pn-lock-home-');
  const dir = scratch('pn-lock-run-');
  const held = path.join(dir, 'held');
  const ran = path.join(dir, 'ran');
  const evidence = path.join(dir, 'evidence');
  const body = path.join(dir, 'hold.sh');
  fs.writeFileSync(body, '#!/usr/bin/env bash\ntouch "$1"\nwhile [[ ! -e "$1.release" ]]; do sleep 0.1; done\n');
  const holder = sideAttempt(home, body, held);
  let waiter = null;
  try {
    await waitFor(() => fs.existsSync(held));
    // A second side queues behind the holder and /proc/locks lists it as a waiter; the record still names the holder.
    waiter = sideAttempt(home, body, path.join(dir, 'waiter'));
    await waitFor(() => listedAsWaiter(waiter.child.pid));
    // The wait is 1 s: a side that queued behind the held lock would stop with the lock timeout instead of running.
    const side = improveSide(home, ran, 1, 3, {
      IMPROVE_DIRECTION: 'ux',
      IMPROVE_TRIAL_USE_LOCK: '0',
      CHARLIEBOT_RELEASE_RUN_DIR: evidence,
    });
    assert.equal(side.status, 3, side.stderr);
    assert.equal(fs.existsSync(ran), true, 'the trial command did not run beside the held lock');
    assert.equal(fs.readFileSync(`${ran}.ports`, 'utf8'), '18670 18689\n', 'the side kept the bench port range');

    const [start, end] = benchLockRecord(evidence);
    const pid = holder.child.pid;
    assert.ok(start.includes(` side start: bench lock holder ${pid} `) && start.includes(body), start);
    assert.ok(end.includes(` side end: bench lock holder ${pid} `) && end.includes(body), end);
  } finally {
    waiter?.child.kill('SIGKILL');
    await waiter?.exited;
    fs.writeFileSync(`${held}.release`, '');
    await holder.exited;
    fs.rmSync(home, { recursive: true, force: true });
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a lock-off side names the live holder, not the exited flock helper', { timeout: 60000 }, async () => {
  const home = scratch('pn-lock-home-');
  const dir = scratch('pn-lock-run-');
  const lock = path.join(home, LOCK_FILE);
  const marker = path.join(dir, 'taken');
  const evidence = path.join(dir, 'evidence');
  const ran = path.join(dir, 'ran');
  const keeper = path.join(dir, 'keeper.sh');
  // The step gate's holder shape: this shell opens the lock on fd 3 and takes it through bench_lock_fd_take, whose
  // flock helper exits at once. A child the shell starts inherits fd 3 too. The shell holds the lock until the test
  // releases it.
  fs.writeFileSync(
    keeper,
    [
      '#!/usr/bin/env bash',
      'set -euo pipefail',
      'source "$1"',
      'exec 3>"$(bench_lock_path)"',
      'bench_lock_fd_take 3 10',
      'sleep 300 &',
      'child=$!',
      'touch "$2"',
      'while [[ ! -e "$2.release" ]]; do sleep 0.1; done',
      'kill "$child"',
      '',
    ].join('\n'),
  );
  const holder = spawn('bash', [keeper, LOCK, marker], { env: scratchEnv(home), stdio: 'ignore' });
  const holderExited = once(holder, 'exit');
  let waiter = null;
  let waiterExited = null;
  try {
    await waitFor(() => fs.existsSync(marker));
    // /proc/locks names the flock helper, which has exited, while the shell still holds the lock.
    const helpers = heldLockPids(lock);
    assert.equal(helpers.length, 1, `expected one held lock, found ${helpers.length}`);
    assert.notEqual(helpers[0], holder.pid, '/proc/locks names the holder, not its flock helper');
    // In a PID namespace the taker stays alive, so that /proc/locks keeps listing the lock.
    if (fs.readlinkSync('/proc/self/ns/pid') === 'pid:[4026531836]') {
      assert.equal(fs.existsSync(`/proc/${helpers[0]}`), false, 'the flock helper is still alive');
    }

    // A second take queues behind the holder; a queued process is a waiter, never the record's holder.
    waiter = spawn('flock', ['-w', '60', lock, 'true'], { env: scratchEnv(home), stdio: 'ignore' });
    waiterExited = once(waiter, 'exit');
    await waitFor(() => listedAsWaiter(waiter.pid));
    const queued = execFileSync('bash', ['-c', 'source "$1"; bench_lock_waiter_pids', 'bash', LOCK], {
      env: scratchEnv(home),
      encoding: 'utf8',
    });
    assert.equal(queued.trim(), String(waiter.pid), 'the bench lock did not list the queued waiter');

    const side = improveSide(home, ran, 1, 3, {
      IMPROVE_DIRECTION: 'ux',
      IMPROVE_TRIAL_USE_LOCK: '0',
      CHARLIEBOT_RELEASE_RUN_DIR: evidence,
    });
    assert.equal(side.status, 3, side.stderr);
    const records = benchLockRecord(evidence);
    assert.equal(records.length, 2, `expected a start and an end record, found ${records.length}`);
    for (const record of records) {
      const named = / side (?:start|end): bench lock holder (\d+) start=(\d+) (.+)$/.exec(record);
      assert.ok(named, `the record does not name a holder with a start time: ${record}`);
      assert.equal(Number(named[1]), holder.pid, `the record names another process: ${record}`);
      assert.equal(Number(named[2]), startTicks(holder.pid), `the record's start time is not the holder's: ${record}`);
      assert.ok(named[3].includes(keeper), record);
    }
  } finally {
    waiter?.kill('SIGKILL');
    await waiterExited;
    fs.writeFileSync(`${marker}.release`, '');
    await holderExited;
    fs.rmSync(home, { recursive: true, force: true });
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test(
  'bench_lock_holder returns none when the lock is released mid-scan, and fails when it stays held',
  { timeout: 60000 },
  async () => {
  const home = scratch('pn-lock-home-');
  const dir = scratch('pn-lock-run-');
  const binDir = path.join(dir, 'bin');
  fs.mkdirSync(binDir);
  const held = path.join(dir, 'held');
  const body = path.join(dir, 'hold.sh');
  fs.writeFileSync(body, '#!/usr/bin/env bash\ntouch "$1"\nwhile [[ ! -e "$1.release" ]]; do sleep 0.1; done\n');
  const holder = sideAttempt(home, body, held);
  try {
    await waitFor(() => fs.existsSync(held));

    // Stub grep so the scan always finds zero descriptors while the lock stays held: must fail loudly.
    const emptyGrep = path.join(binDir, 'grep');
    fs.writeFileSync(emptyGrep, '#!/usr/bin/env bash\nexit 1\n');
    fs.chmodSync(emptyGrep, 0o755);
    const heldEnv = { ...scratchEnv(home), PATH: `${binDir}:${process.env.PATH}` };
    const stillHeld = spawnSync('bash', ['-c', 'source "$1"; bench_lock_holder', 'bash', LOCK], {
      env: heldEnv,
      encoding: 'utf8',
    });
    assert.equal(stillHeld.status, 1, stillHeld.stdout);
    assert.match(stillHeld.stderr, /no process holds the descriptor/);

    // Stub grep so the holder releases the lock during the scan: must return empty with exit 0.
    const releaseGrep = path.join(dir, 'release-bin');
    fs.mkdirSync(releaseGrep);
    const releaseStub = path.join(releaseGrep, 'grep');
    const lockInode = fs.statSync(path.join(home, LOCK_FILE)).ino;
    fs.writeFileSync(
      releaseStub,
      [
        '#!/usr/bin/env bash',
        `touch "${held}.release"`,
        `while awk -v pat=":${lockInode}$" '$2 == "FLOCK" && $6 ~ pat { found = 1 } END { exit !found }' /proc/locks; do`,
        '  sleep 0.05',
        'done',
        'exit 1',
        '',
      ].join('\n'),
    );
    fs.chmodSync(releaseStub, 0o755);
    const releasedEnv = { ...scratchEnv(home), PATH: `${releaseGrep}:${process.env.PATH}` };
    const released = spawnSync('bash', ['-c', 'source "$1"; bench_lock_holder', 'bash', LOCK], {
      env: releasedEnv,
      encoding: 'utf8',
      timeout: 15000,
    });
    assert.equal(released.status, 0, released.stderr);
    assert.equal(released.stdout, '');
  } finally {
    fs.writeFileSync(`${held}.release`, '');
    await holder.exited;
    fs.rmSync(home, { recursive: true, force: true });
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The holder of the race tests, run by a parent shell. The holder takes the lock on fd 9, touches its
// marker, then execs a long sleep, so the sleep is the process that holds the lock. The parent records
// the holder's pid, waits for the holder so it is reaped when it exits, and a TERM to the parent ends
// the holder too.
const HOLDER = `#!/usr/bin/env bash
# $1 the lock file, $2 the marker the holder touches once it holds the lock, $3 the file that names the holder's pid,
# $4 the lock module, which takes the lock as the bench's holders do.
bash -c 'source "$3"; exec 9>"$1"; bench_lock_fd_take 9 600 && touch "$2"; exec sleep 600' _ "$1" "$2" "$4" &
holder=$!
trap 'kill "$holder" 2>/dev/null; exit 0' TERM
printf '%s\\n' "$holder" >"$3"
wait "$holder"
`;

// The lock module under a wrapper of its stat read. The wrapper kills the holder that $HOLDER_FILE
// names once that holder's stat is read, and prints the stat only after the holder's parent has reaped
// it: the command-line read that follows finds no process, as it does when a holder exits in that
// window. With $AWAIT_PID set, the wrapper also waits until that process runs sleep, which a holder does
// only after it takes the lock, so a replacement holder has the lock before the lookup goes on.
const RACE_DRIVER = `#!/usr/bin/env bash
source "$1"
eval "$(declare -f _bench_lock_stat_fields | sed '1s/^_bench_lock_stat_fields/_bench_lock_stat_fields_real/')"
_bench_lock_stat_fields() {
  local fields holder i
  fields=$(_bench_lock_stat_fields_real "$1") || return $?
  read -r holder <"$HOLDER_FILE"
  if [[ $1 == "$holder" ]]; then
    kill -TERM "$holder"
    for ((i = 0; i < 200; i++)); do
      [[ -e /proc/$holder ]] || break
      sleep 0.05
    done
    if [[ -e /proc/$holder ]]; then
      echo "the holder $holder was not reaped" >&2
      return 1
    fi
    if [[ -n $AWAIT_PID ]]; then
      for ((i = 0; i < 200; i++)); do
        [[ $(tr '\\0' ' ' 2>/dev/null </proc/$AWAIT_PID/cmdline) == sleep* ]] && break
        sleep 0.05
      done
      if [[ $(tr '\\0' ' ' 2>/dev/null </proc/$AWAIT_PID/cmdline) != sleep* ]]; then
        echo "the new holder $AWAIT_PID did not take the lock" >&2
        return 1
      fi
    fi
  fi
  printf '%s\\n' "$fields"
}
bench_lock_holder
`;

// The lock module with the scan naming $DEAD_PID, a process that has exited, and with its stat reading
// as a live process. The command line of that process cannot be read, and each scan is appended to
// $SCANS.
const UNREADABLE_HOLDER = `#!/usr/bin/env bash
source "$1"
_bench_lock_fd_holders() {
  echo "$DEAD_PID"
  echo scan >>"$SCANS"
}
_bench_lock_stat_fields() {
  echo "1 1"
}
bench_lock_holder
`;

// Starts a holder under `home`: a parent shell runs HOLDER with the lock, the marker and the pid file of
// `name` in `dir`.
function startHolder(home, dir, name, holderScript) {
  const marker = path.join(dir, `${name}.taken`);
  const pidFile = path.join(dir, `${name}.pid`);
  const parent = spawn('bash', [holderScript, path.join(home, LOCK_FILE), marker, pidFile, LOCK], {
    env: scratchEnv(home),
    stdio: 'ignore',
  });
  return { parent, exited: once(parent, 'exit'), marker, pidFile };
}

// The pid of a started holder, once its parent has recorded it in whole.
async function recordedPid(holder) {
  await waitFor(() => fs.existsSync(holder.pidFile) && fs.readFileSync(holder.pidFile, 'utf8').endsWith('\n'));
  return Number(fs.readFileSync(holder.pidFile, 'utf8'));
}

// Runs the lookup through the race driver, which kills the holder that `holderFile` names after its stat is read.
function raceLookup(home, dir, holderFile, extraEnv = {}) {
  const driver = path.join(dir, 'race.sh');
  fs.writeFileSync(driver, RACE_DRIVER);
  return spawnSync('bash', [driver, LOCK], {
    env: { ...scratchEnv(home), HOLDER_FILE: holderFile, ...extraEnv },
    encoding: 'utf8',
    timeout: 30000,
  });
}

test(
  'bench_lock_holder hands a released lock to its caller when the holder exits before its command line is read',
  { timeout: 60000 },
  async () => {
    const home = scratch('pn-lock-home-');
    const dir = scratch('pn-lock-run-');
    fs.mkdirSync(path.join(home, 'pn-runs'), { recursive: true });
    fs.writeFileSync(path.join(dir, 'holder.sh'), HOLDER);
    const holder = startHolder(home, dir, 'holder', path.join(dir, 'holder.sh'));
    try {
      await waitFor(() => fs.existsSync(holder.marker));
      const pid = await recordedPid(holder);
      const lookup = raceLookup(home, dir, holder.pidFile);
      assert.equal(lookup.status, 0, lookup.stderr);
      assert.equal(lookup.stdout, '', `a released lock names no holder; the holder was pid ${pid}`);
      assert.equal(fs.existsSync(`/proc/${pid}`), false, 'the holder is still in /proc after the lookup');
      const caller = spawnSync('flock', ['-n', path.join(home, LOCK_FILE), 'true'], { env: scratchEnv(home) });
      assert.equal(caller.status, 0, 'the lock is still held after the lookup');
    } finally {
      holder.parent.kill('SIGTERM');
      await holder.exited;
      fs.rmSync(home, { recursive: true, force: true });
      fs.rmSync(dir, { recursive: true, force: true });
    }
  },
);

test(
  'bench_lock_holder names the new holder when the lock passes to another process before the command-line read',
  { timeout: 60000 },
  async () => {
    const home = scratch('pn-lock-home-');
    const dir = scratch('pn-lock-run-');
    fs.mkdirSync(path.join(home, 'pn-runs'), { recursive: true });
    fs.writeFileSync(path.join(dir, 'holder.sh'), HOLDER);
    const script = path.join(dir, 'holder.sh');
    const first = startHolder(home, dir, 'first', script);
    let second;
    try {
      await waitFor(() => fs.existsSync(first.marker));
      await recordedPid(first);
      // The second holder starts once the first holds the lock, so it queues on the lock behind the first.
      second = startHolder(home, dir, 'second', script);
      const secondPid = await recordedPid(second);
      const lookup = raceLookup(home, dir, first.pidFile, { AWAIT_PID: String(secondPid) });
      assert.equal(lookup.status, 0, lookup.stderr);
      // The new holder is named with its pid, start time and command line, as a live holder is.
      assert.equal(lookup.stdout, `${secondPid} start=${startTicks(secondPid)} sleep 600\n`, lookup.stderr);
    } finally {
      first.parent.kill('SIGTERM');
      await first.exited;
      if (second) {
        second.parent.kill('SIGTERM');
        await second.exited;
      }
      fs.rmSync(home, { recursive: true, force: true });
      fs.rmSync(dir, { recursive: true, force: true });
    }
  },
);

test(
  'bench_lock_holder looks up a held lock a bounded number of times, then fails with the unreadable holder',
  { timeout: 60000 },
  async () => {
    const home = scratch('pn-lock-home-');
    const dir = scratch('pn-lock-run-');
    fs.mkdirSync(path.join(home, 'pn-runs'), { recursive: true });
    fs.writeFileSync(path.join(dir, 'holder.sh'), HOLDER);
    const holder = startHolder(home, dir, 'holder', path.join(dir, 'holder.sh'));
    const unreadable = path.join(dir, 'unreadable.sh');
    const scans = path.join(dir, 'scans');
    fs.writeFileSync(unreadable, UNREADABLE_HOLDER);
    fs.writeFileSync(scans, '');
    // spawnSync reaps its child, so the pid it returns names a process that has exited.
    const exited = spawnSync('true').pid;
    try {
      await waitFor(() => fs.existsSync(holder.marker));
      const lookup = spawnSync('bash', [unreadable, LOCK], {
        env: { ...scratchEnv(home), DEAD_PID: String(exited), SCANS: scans },
        encoding: 'utf8',
        timeout: 30000,
      });
      assert.equal(lookup.status, 1, lookup.stdout);
      assert.equal(lookup.stderr, `bench lock: holder pid ${exited} exited while its command line was read\n`);
      const attempts = Number(lockVariable(scratchEnv(home), 'BENCH_LOCK_HOLDER_ATTEMPTS'));
      const lookups = fs.readFileSync(scans, 'utf8').split('\n').length - 1;
      assert.equal(lookups, attempts, 'the lookups did not stop at the attempt bound');
    } finally {
      holder.parent.kill('SIGTERM');
      await holder.exited;
      fs.rmSync(home, { recursive: true, force: true });
      fs.rmSync(dir, { recursive: true, force: true });
    }
  },
);

// The lock module whose first fdinfo scan lists no descriptor, as a scan does when it passes a process before that
// process takes the lock, and whose later scans are the real ones. $MISSED_MARK marks the first scan.
const SCAN_MISSED = `#!/usr/bin/env bash
source "$1"
eval "$(declare -f _bench_lock_fd_holders | sed '1s/^_bench_lock_fd_holders/_bench_lock_fd_holders_real/')"
_bench_lock_fd_holders() {
  if [[ ! -e $MISSED_MARK ]]; then
    touch "$MISSED_MARK"
    return 0
  fi
  _bench_lock_fd_holders_real "$@"
}
bench_lock_holder
`;

test(
  'bench_lock_holder names a holder that took the lock after the scan passed it',
  { timeout: 60000 },
  async () => {
    const home = scratch('pn-lock-home-');
    const dir = scratch('pn-lock-run-');
    fs.mkdirSync(path.join(home, 'pn-runs'), { recursive: true });
    fs.writeFileSync(path.join(dir, 'holder.sh'), HOLDER);
    const holder = startHolder(home, dir, 'holder', path.join(dir, 'holder.sh'));
    try {
      await waitFor(() => fs.existsSync(holder.marker));
      const pid = await recordedPid(holder);
      await waitFor(() => fs.readFileSync(`/proc/${pid}/cmdline`, 'utf8').startsWith('sleep'));
      const driver = path.join(dir, 'missed.sh');
      fs.writeFileSync(driver, SCAN_MISSED);
      const lookup = spawnSync('bash', [driver, LOCK], {
        env: { ...scratchEnv(home), MISSED_MARK: path.join(dir, 'missed') },
        encoding: 'utf8',
        timeout: 30000,
      });
      assert.equal(lookup.status, 0, lookup.stderr);
      assert.equal(lookup.stdout, `${pid} start=${startTicks(pid)} sleep 600\n`, lookup.stderr);
    } finally {
      holder.parent.kill('SIGTERM');
      await holder.exited;
      fs.rmSync(home, { recursive: true, force: true });
      fs.rmSync(dir, { recursive: true, force: true });
    }
  },
);

test('an improve side with the bench lock off records none when the lock file is free', () => {
  const home = scratch('pn-lock-home-');
  const dir = scratch('pn-lock-run-');
  const evidence = path.join(dir, 'evidence');
  try {
    // A side with the lock on creates the lock file and releases it, so the lock file exists with no holder.
    const warm = improveSide(home, path.join(dir, 'warm'), 5, 0);
    assert.equal(warm.status, 0, warm.stderr);
    const ran = path.join(dir, 'ran');
    const side = improveSide(home, ran, 1, 0, {
      IMPROVE_DIRECTION: 'ux',
      IMPROVE_TRIAL_USE_LOCK: '0',
      CHARLIEBOT_RELEASE_RUN_DIR: evidence,
    });
    assert.equal(side.status, 0, side.stderr);
    assert.equal(fs.existsSync(ran), true, 'the trial command did not run with the lock off');
    const [start, end] = benchLockRecord(evidence);
    assert.match(start, / side start: bench lock holder none$/);
    assert.match(end, / side end: bench lock holder none$/);
  } finally {
    fs.rmSync(home, { recursive: true, force: true });
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a lock-off improve side refuses a direction other than ux', () => {
  const home = scratch('pn-lock-home-');
  const dir = scratch('pn-lock-run-');
  const ran = path.join(dir, 'ran');
  const evidence = path.join(dir, 'evidence');
  try {
    const side = improveSide(home, ran, 1, 0, {
      IMPROVE_TRIAL_USE_LOCK: '0',
      CHARLIEBOT_RELEASE_RUN_DIR: evidence,
    });
    assert.equal(side.status, 2, side.stderr);
    assert.match(side.stderr, /IMPROVE_TRIAL_USE_LOCK=0 requires IMPROVE_DIRECTION=ux/);
    assert.equal(fs.existsSync(ran), false, 'the trial command ran for a non-UX direction');
    assert.equal(fs.existsSync(evidence), false, 'the side created evidence for a non-UX direction');
  } finally {
    fs.rmSync(home, { recursive: true, force: true });
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The side markers under this run's marker root: one `trial-side.<pid>.<random>` directory per side.
function sideMarkers() {
  if (!fs.existsSync(MARKER_ROOT)) {
    return [];
  }
  return fs.readdirSync(MARKER_ROOT).filter((name) => name.startsWith('trial-side.'));
}

test('an improve side keeps its marker through a cleanup of its TMPDIR during the lock wait', { timeout: 60000 }, async () => {
  const home = scratch('pn-lock-home-');
  const dir = scratch('pn-lock-run-');
  const tmp = path.join(dir, 'trial-tmp');
  fs.mkdirSync(tmp);
  const held = path.join(dir, 'held');
  const ran = path.join(dir, 'ran');
  const body = path.join(dir, 'hold.sh');
  fs.writeFileSync(body, '#!/usr/bin/env bash\ntouch "$1"\nwhile [[ ! -e "$1.release" ]]; do sleep 0.1; done\n');
  const holder = sideAttempt(home, body, held);
  let side = null;
  try {
    await waitFor(() => fs.existsSync(held));
    side = spawn('bash', [IMPROVE_SIDE, 'bash', '-c', 'touch "$1"; exit 0', 'bash', ran], {
      env: { ...scratchEnv(home), TMPDIR: tmp, IMPROVE_DIRECTION: DIRECTION, IMPROVE_TRIAL_LOCK_WAIT_SECONDS: '60' },
      stdio: ['ignore', 'ignore', 'pipe'],
    });
    let stderr = '';
    side.stderr.on('data', (chunk) => {
      stderr += chunk;
    });
    const exited = once(side, 'exit');
    await waitFor(() => sideMarkers().length === 1);
    // A trial's cleanup removes the TMPDIR that the side was started with, while the side waits for the lock.
    fs.rmSync(tmp, { recursive: true, force: true });
    fs.writeFileSync(`${held}.release`, '');
    const [code] = await exited;
    assert.equal(stderr, '', 'the side reported a problem after its TMPDIR was cleaned');
    assert.equal(code, 0);
    assert.equal(fs.existsSync(ran), true, 'the side did not run its command after the lock was released');
    assert.deepEqual(sideMarkers(), [], 'the side left its marker behind');
  } finally {
    fs.writeFileSync(`${held}.release`, '');
    await holder.exited;
    side?.kill('SIGKILL');
    fs.rmSync(home, { recursive: true, force: true });
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a marker that a dead side left is named and removed, and it never counts as a start', { timeout: 60000 }, async () => {
  const home = scratch('pn-lock-home-');
  const dir = scratch('pn-lock-run-');
  const held = path.join(dir, 'held');
  const ran = path.join(dir, 'ran');
  const body = path.join(dir, 'hold.sh');
  fs.writeFileSync(body, '#!/usr/bin/env bash\ntouch "$1"\nwhile [[ ! -e "$1.release" ]]; do sleep 0.1; done\n');
  // The shell that prints its own pid has ended by the time the test reads it, so no process has this pid.
  const deadPid = execFileSync('bash', ['-c', 'echo $$'], { encoding: 'utf8' }).trim();
  const stale = path.join(MARKER_ROOT, `trial-side.${deadPid}.stale001`);
  fs.mkdirSync(stale, { recursive: true });
  // The stale marker says the command started. A side that trusted it would not report the lock timeout.
  fs.writeFileSync(path.join(stale, 'started'), '');
  const holder = sideAttempt(home, body, held);
  try {
    await waitFor(() => fs.existsSync(held));
    const side = improveSide(home, ran, 1, 0);
    assert.equal(side.status, Number(lockVariable(home, 'BENCH_LOCK_TIMEOUT_EXIT')), side.stderr);
    assert.match(side.stderr, /improve trial side stopped: the bench lock stayed held for 1 s/);
    assert.match(side.stderr, new RegExp(`removed the marker of dead side ${deadPid}`));
    assert.equal(fs.existsSync(stale), false, 'the dead side marker was left in place');
    assert.equal(fs.existsSync(ran), false, 'the trial command ran while the bench lock was held');
  } finally {
    fs.writeFileSync(`${held}.release`, '');
    await holder.exited;
    fs.rmSync(home, { recursive: true, force: true });
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('both bench sides use the trial script from the bench tree', () => {
  const source = fs.readFileSync(RUN, 'utf8');
  assert.match(source, /bench_trial_script="\$tree\/scripts\/release\/trial\.sh"/);
  assert.match(source, /run_staged_side before "\$before_src" "\$bench_trial_script"/);
  assert.match(source, /run_staged_side after "\$after_src" "\$bench_trial_script"/);
});

// trial.sh's preflight refuses a socket path of 108 bytes or more. Its trial tree is <root>/trial-<12 hex>, its temp
// root is the tree's tmp, and Chrome's singleton socket sits 45 bytes below that temp root.
const SIDE_ROOT = path.join(BENCH_DIR, 'side-root.sh');
const SOCKET_BYTE_LIMIT = 108;

test('a side root keeps Chrome\'s socket path under trial.sh\'s limit for a 25-byte TMPDIR', () => {
  // A 25-byte TMPDIR under /tmp, named for this test process; os.tmpdir() can be longer than 24 bytes on a remote run.
  const tmpdir = path.join('/tmp', `pnroot${process.pid}`.padEnd(20, 'x'));
  fs.mkdirSync(tmpdir);
  try {
    assert.equal(Buffer.byteLength(tmpdir), 25);
    const env = { ...process.env, TMPDIR: tmpdir };
    const root = execFileSync('bash', [SIDE_ROOT], { encoding: 'utf8', env }).trim();
    assert.ok(root.startsWith(`${tmpdir}/pn-`), root);
    const socket = path.join(root, `trial-${'0'.repeat(12)}`, 'tmp', 'org.chromium.Chromium.XXXXXX', 'SingletonSocket');
    assert.ok(
      Buffer.byteLength(socket) < SOCKET_BYTE_LIMIT,
      `Chrome's socket path is ${Buffer.byteLength(socket)} bytes: ${socket}`,
    );
  } finally {
    fs.rmSync(tmpdir, { recursive: true, force: true });
  }
});

// run.sh names each side's commit in the bench tree before that side's trial starts, because trial.sh reads the commit
// and its origin/main merge base from that tree.
const SIDE_COMMIT = path.join(BENCH_DIR, 'side-commit.sh');

test('side-commit.sh fetches a commit the bench tree lacks from its source and names it origin/main', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-side-commit-'));
  try {
    const env = {
      ...process.env,
      GIT_AUTHOR_NAME: 'bench',
      GIT_AUTHOR_EMAIL: 'bench@example.invalid',
      GIT_COMMITTER_NAME: 'bench',
      GIT_COMMITTER_EMAIL: 'bench@example.invalid',
    };
    const git = (cwd, ...args) =>
      execFileSync('git', ['-C', cwd, ...args], { encoding: 'utf8', env, stdio: ['ignore', 'pipe', 'pipe'] }).trim();
    const source = path.join(dir, 'source');
    const tree = path.join(dir, 'tree');
    fs.mkdirSync(source);
    fs.mkdirSync(tree);
    git(source, 'init', '-q');
    git(source, 'commit', '--allow-empty', '-q', '-m', 'baseline');
    const baseline = git(source, 'rev-parse', 'HEAD');
    git(tree, 'init', '-q');
    git(tree, 'commit', '--allow-empty', '-q', '-m', 'upload');
    assert.throws(() => git(tree, 'cat-file', '-e', `${baseline}^{commit}`), 'the tree starts without the baseline');

    execFileSync('bash', [SIDE_COMMIT, tree, baseline, source], { env });

    git(tree, 'cat-file', '-e', `${baseline}^{commit}`);
    assert.equal(git(tree, 'rev-parse', 'refs/remotes/origin/main'), baseline);
    assert.equal(git(tree, 'merge-base', 'origin/main', baseline), baseline);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// trial.sh reads its probe endpoint from the live home's `backends.calls.probe` through that home's server, and the
// bench host runs no server. The bench home names one stand-in option, so run.sh hands the trial that option's answer.
test('run.sh answers the trial\'s probe with the bench home\'s stand-in endpoint', () => {
  const source = fs.readFileSync(RUN, 'utf8');
  const yaml = source.slice(source.indexOf('cat >"$live_home/config.yaml"'), source.indexOf('\nYAML\n'));
  const json = source.slice(source.indexOf('{"option"'), source.indexOf('\nJSON\n'));
  const field = (text, name) => new RegExp(`^\\s+${name}: (\\S+)$`, 'm').exec(text)[1];
  const option = { id: field(yaml, '- id'), model: field(yaml, 'model'), api_base: field(yaml, 'api_base') };
  assert.deepEqual(JSON.parse(json).option, option);
  const assigned = source.indexOf('probe_answer="$live_home/probe-answer.json"');
  const exported = source.indexOf('export CHARLIEBOT_TRIAL_PROBE_ANSWER=$probe_answer');
  assert.ok(assigned > 0 && assigned < exported, 'the answer file is named before the trial reads its path');
});

test('run.sh names each side\'s commit in the bench tree before that side\'s trial starts', () => {
  const source = fs.readFileSync(RUN, 'utf8');
  const beforeNamed = source.indexOf('name_trial_commit "$before_commit"');
  const beforeRun = source.indexOf('run_staged_side before "$before_src" "$bench_trial_script"');
  const afterNamed = source.indexOf('name_trial_commit "$after_commit"');
  const afterRun = source.indexOf('run_staged_side after "$after_src" "$bench_trial_script"');
  assert.ok(beforeNamed > 0 && beforeNamed < beforeRun, 'the before commit is named after the before trial starts');
  assert.ok(afterNamed > 0 && afterNamed < afterRun, 'the after commit is named after the after trial starts');
});

test('run.sh --side after with --before-run passes stored targets and enforces seed, Chrome, and bench-code identity', () => {
  const dir = scratch('pn-after-only-');
  const gitEnv = {
    ...process.env,
    GIT_AUTHOR_NAME: 'bench',
    GIT_AUTHOR_EMAIL: 'bench@example.invalid',
    GIT_COMMITTER_NAME: 'bench',
    GIT_COMMITTER_EMAIL: 'bench@example.invalid',
  };
  const git = (cwd, ...args) =>
    execFileSync('git', ['-C', cwd, ...args], { encoding: 'utf8', env: gitEnv, stdio: ['ignore', 'pipe', 'pipe'] }).trim();

  try {
    const repo = path.join(dir, 'repo');
    const pnDir = path.join(repo, 'dev', 'poor-network');
    fs.mkdirSync(pnDir, { recursive: true });
    fs.mkdirSync(path.join(repo, 'rust'), { recursive: true });
    fs.copyFileSync(RUN, path.join(pnDir, 'run.sh'));
    fs.chmodSync(path.join(pnDir, 'run.sh'), 0o755);
    for (const file of [
      'lock.sh', 'build-side.sh', 'harness-identity.mjs', 'before-store.mjs', 'report.mjs', 'profile.mjs',
      'background-definition.mjs', 'reply-text.mjs', 'chrome-binary.mjs', 'chrome-binary-path.mjs',
    ]) {
      fs.copyFileSync(path.join(BENCH_DIR, file), path.join(pnDir, file));
    }
    // build-side.sh sources the round's target-cache.sh, which run.sh reaches through the same relative path.
    fs.mkdirSync(path.join(repo, 'dev', 'improve'), { recursive: true });
    fs.copyFileSync(path.join(DEV_DIR, 'improve', 'target-cache.sh'), path.join(repo, 'dev', 'improve', 'target-cache.sh'));
    // run.sh sources the trial's serve-check library before any side starts.
    fs.mkdirSync(path.join(repo, 'scripts', 'release'), { recursive: true });
    fs.copyFileSync(
      path.join(DEV_DIR, '..', 'scripts', 'release', 'trial-side-cli.sh'),
      path.join(repo, 'scripts', 'release', 'trial-side-cli.sh'),
    );
    fs.writeFileSync(path.join(pnDir, 'bench.mjs'), '// bench\n');
    fs.writeFileSync(path.join(pnDir, 'README.md'), '# readme\n');
    fs.writeFileSync(path.join(pnDir, 'open.test.mjs'), '// test\n');
    git(repo, 'init', '-q');
    git(repo, 'add', '.');
    git(repo, 'commit', '-q', '-m', 'before bench');
    const beforeBenchRev = git(repo, 'rev-parse', 'HEAD');

    // Allowed edits (run.sh, README.md, *.test.mjs) advance HEAD past beforeBenchRev.
    fs.appendFileSync(path.join(pnDir, 'README.md'), 'note\n');
    fs.appendFileSync(path.join(pnDir, 'open.test.mjs'), '// extra\n');
    git(repo, 'add', '.');
    git(repo, 'commit', '-q', '-m', 'allowed bench edits');

    // run.sh's identity gate, before it reads the bench diff, needs the tree clean and equal to its recorded origin.
    // A fixture that stands in for a synced tree names its own HEAD as the origin after each commit.
    const recordOrigin = () => {
      git(repo, 'config', 'remote-run.originCommit', git(repo, 'rev-parse', 'HEAD'));
      git(repo, 'config', 'remote-run.originTree', git(repo, 'rev-parse', 'HEAD^{tree}'));
    };
    recordOrigin();

    const seedDir = path.join(dir, 'seed');
    fs.mkdirSync(seedDir);
    fs.writeFileSync(path.join(seedDir, 'sessions.json'), '[]\n');
    const seedSha = execFileSync(
      'bash',
      ['-c', 'cd "$1" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -d" " -f1', 'bash', seedDir],
      { encoding: 'utf8' },
    ).trim();

    const beforeRun = path.join(dir, 'before-run');
    fs.mkdirSync(beforeRun);
    fs.writeFileSync(path.join(beforeRun, 'seed.sha256'), `${seedSha}  ${seedDir}\n`);
    fs.writeFileSync(path.join(beforeRun, 'before.json'), JSON.stringify({
      side: 'before',
      status: 'measured',
      chrome: { version: 'Chrome/149.0.7827.0' },
      open: {
        cpu: { rate: 4.56 },
        reference: { id: 'reference A link rate 1', reps: [{ rep: 1, newestTargetIdentity: 'web_reply_notice@139' }] },
        cells: [],
      },
    }));

    const binDir = path.join(dir, 'bin');
    fs.mkdirSync(binDir);
    const chromeGood = path.join(binDir, 'chrome-good');
    fs.writeFileSync(chromeGood, '#!/usr/bin/env bash\nprintf "Chromium 149.0.7827.0\\n"\n');
    fs.chmodSync(chromeGood, 0o755);
    const chromeBad = path.join(binDir, 'chrome-bad');
    fs.writeFileSync(chromeBad, '#!/usr/bin/env bash\nprintf "Google Chrome for Testing 156.0.8078.4\\n"\n');
    fs.chmodSync(chromeBad, 0o755);
    const cargoStop = path.join(binDir, 'cargo');
    fs.writeFileSync(cargoStop, '#!/usr/bin/env bash\nexit 99\n');
    fs.chmodSync(cargoStop, 0o755);

    const outDir = path.join(dir, 'out');
    const baseArgs = [
      path.join(pnDir, 'run.sh'),
      '--side', 'after',
      '--out-dir', outDir,
      '--build-dir', path.join(dir, 'build'),
      '--before-run', beforeRun,
      '--before-bench-rev', beforeBenchRev,
      '--open-cpu-rate', '4.56',
      '--scenarios', 'open,foryou',
      '--seed-home', seedDir,
    ];
    const runWith = (chromeBin, extraArgs = []) => spawnSync('bash', [...baseArgs, ...extraArgs], {
      env: {
        ...process.env,
        PATH: `${binDir}:${process.env.PATH}`,
        POOR_NETWORK_CHROME: chromeBin,
        BENCH_LOCK_FILE: path.join(dir, 'pn-runs', '.bench.lock'),
        BENCH_RUN_LOCK_FILE: path.join(dir, 'pn-runs', '.bench-run.lock'),
      },
      encoding: 'utf8',
    });

    // 1. Chrome mismatch refuses with exit 2 before creating a run or building.
    const badChrome = runWith(chromeBad);
    assert.equal(badChrome.status, 2, badChrome.stderr);
    assert.match(badChrome.stderr, /Chrome version mismatch/);

    // 2. Seed checksum mismatch refuses with exit 2.
    const wrongSeedDir = path.join(dir, 'wrong-seed');
    fs.mkdirSync(wrongSeedDir);
    fs.writeFileSync(path.join(wrongSeedDir, 'sessions.json'), '[{"id":"x"}]\n');
    const badSeed = spawnSync('bash', [
      path.join(pnDir, 'run.sh'),
      '--side', 'after',
      '--out-dir', outDir,
      '--build-dir', path.join(dir, 'build'),
      '--before-run', beforeRun,
      '--before-bench-rev', beforeBenchRev,
      '--open-cpu-rate', '4.56',
      '--scenarios', 'open,foryou',
      '--seed-home', wrongSeedDir,
    ], {
      env: {
        ...process.env,
        PATH: `${binDir}:${process.env.PATH}`,
        POOR_NETWORK_CHROME: chromeGood,
        BENCH_LOCK_FILE: path.join(dir, 'pn-runs', '.bench.lock'),
        BENCH_RUN_LOCK_FILE: path.join(dir, 'pn-runs', '.bench-run.lock'),
      },
      encoding: 'utf8',
    });
    assert.equal(badSeed.status, 2, badSeed.stderr);
    assert.match(badSeed.stderr, /seed checksum mismatch/);

    // 3. Disallowed change to bench.mjs refuses with exit 2. The identity gate refuses an uncommitted change before
    // run.sh reads the bench diff, so the fixture commits the change and names the new HEAD as the origin.
    fs.appendFileSync(path.join(pnDir, 'bench.mjs'), '// changed\n');
    git(repo, 'add', 'dev/poor-network/bench.mjs');
    git(repo, 'commit', '-q', '-m', 'disallowed bench edit');
    recordOrigin();
    const badBench = runWith(chromeGood);
    assert.equal(badBench.status, 2, badBench.stderr);
    assert.match(badBench.stderr, /disallowed path.*bench\.mjs/);
    git(repo, 'reset', '-q', '--hard', 'HEAD~1');
    recordOrigin();

    // 4. Matching seed, Chrome, and allowed-only diff passes preflight and records bench-identity.json before cargo.
    const ok = runWith(chromeGood);
    assert.equal(ok.status, 99, `${ok.stdout}\n${ok.stderr}`);
    assert.match(ok.stdout, /stored benchTree/);
    const runs = fs.readdirSync(outDir).filter((name) => /^\d{8}T\d{6}Z$/.test(name));
    assert.equal(runs.length, 1);
    const identity = JSON.parse(fs.readFileSync(path.join(outDir, runs[0], 'bench-identity.json'), 'utf8'));
    assert.equal(identity.beforeBenchCommit, beforeBenchRev);
    assert.ok(identity.comparedFiles.includes('dev/poor-network/bench.mjs'));

    // 5. run.sh wires --expect-targets from before_run/before.json and compares against it in report.mjs.
    const runSource = fs.readFileSync(RUN, 'utf8');
    assert.match(runSource, /expect_args=\(--expect-targets "\$before_run\/before\.json"\)/);
    assert.match(runSource, /report\.mjs" "\$before_run\/before\.json" "\$run_dir\/after\.json"/);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The seed-copy fixture. The trial script is a stub: it logs the seed home the side reads, then writes the side's JSON,
// or holds the side while SIDE_HOLD is set. cargo, systemd-run and the Chrome binary are stubs on PATH.
const SEED_TRIAL_STUB = `#!/usr/bin/env bash
seed=
out=
while (($#)); do
  case $1 in
    --seed-home) seed=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    *) shift ;;
  esac
done
printf 'seed %s\\ncontent %s\\n' "$seed" "$(cat "$seed/sessions.json")" >> "$SIDE_LOG"
if [[ -n \${SIDE_HOLD:-} ]]; then
  sleep 300
fi
printf '{"side":"after","status":"seeded"}\\n' > "$out"
`;
const SEED_STUBS = {
  cargo: `#!/usr/bin/env bash
args=" $* "
[[ -z \${CARGO_LOG:-} ]] || printf '%s\\n' "$*" >> "$CARGO_LOG"
target=target
if [[ -n $CARGO_TARGET_DIR ]]; then
  target=$CARGO_TARGET_DIR
fi
built=0
if [[ $args == *" -p charliebot-mock-home "* ]]; then
  mkdir -p "$target/release"
  printf '#!/usr/bin/env bash\\necho mock-test\\n' > "$target/release/mock-home"
  chmod +x "$target/release/mock-home"
  built=1
fi
if [[ $args == *" -p charliebot-server "* ]]; then
  mkdir -p "$target/release"
  printf '#!/usr/bin/env bash\\nexit 0\\n' > "$target/release/charliebot-server"
  chmod +x "$target/release/charliebot-server"
  built=1
fi
if (( built == 0 )); then
  printf 'cargo stub: no stub for %s\\n' "$*" >&2
  exit 98
fi
`,
  'systemd-run': `#!/usr/bin/env bash
if [[ -n \${SYSTEMD_ARGS_LOG:-} ]]; then
  printf '%s\n' "$@" > "$SYSTEMD_ARGS_LOG"
  exit 0
fi
# Runs the trial script that run.sh names, with the arguments after it.
while (($#)) && [[ $1 != */trial.sh ]]; do shift; done
exec "$@"
`,
  chrome: '#!/usr/bin/env bash\nprintf "Chromium 149.0.7827.0\\n"\n',
};

// Returns the sha256 of a file's content, as sha256sum prints it.
function sha256Of(file) {
  return execFileSync('sha256sum', [file], { encoding: 'utf8' }).split(' ')[0];
}

// The content hash of a seed home, computed as run.sh's seed_content_hash computes it.
function seedContentHash(home) {
  return execFileSync(
    'bash',
    ['-c', 'cd "$1" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -d" " -f1', 'bash', home],
    { encoding: 'utf8' },
  ).trim();
}

// Builds a synced tree that runs run.sh's side after on a seed home of the test's own. Returns the paths the tests read.
function seedRunFixture(dir) {
  const gitEnv = {
    ...process.env,
    GIT_AUTHOR_NAME: 'bench',
    GIT_AUTHOR_EMAIL: 'bench@example.invalid',
    GIT_COMMITTER_NAME: 'bench',
    GIT_COMMITTER_EMAIL: 'bench@example.invalid',
  };
  const git = (...args) =>
    execFileSync('git', ['-C', repo, ...args], { encoding: 'utf8', env: gitEnv, stdio: ['ignore', 'pipe', 'pipe'] }).trim();
  const repo = path.join(dir, 'repo');
  const pnDir = path.join(repo, 'dev', 'poor-network');
  for (const sub of [pnDir, path.join(repo, 'rust'), path.join(repo, 'scripts', 'release'), path.join(repo, 'dev', 'improve')]) {
    fs.mkdirSync(sub, { recursive: true });
  }
  fs.copyFileSync(RUN, path.join(pnDir, 'run.sh'));
  for (const file of [
    'lock.sh', 'build-side.sh', 'side-commit.sh', 'side-root.sh', 'harness-identity.mjs', 'before-store.mjs', 'report.mjs',
    'profile.mjs', 'background-definition.mjs', 'reply.mjs', 'reply-fixture.txt', 'reply-text.mjs', 'chrome-binary.mjs',
    'chrome-binary-path.mjs', 'view-home.mjs',
  ]) {
    fs.copyFileSync(path.join(BENCH_DIR, file), path.join(pnDir, file));
  }
  fs.copyFileSync(path.join(DEV_DIR, 'improve', 'target-cache.sh'), path.join(repo, 'dev', 'improve', 'target-cache.sh'));
  // run.sh sources the trial's serve-check library before any side starts.
  fs.copyFileSync(
    path.join(DEV_DIR, '..', 'scripts', 'release', 'trial-side-cli.sh'),
    path.join(repo, 'scripts', 'release', 'trial-side-cli.sh'),
  );
  fs.writeFileSync(path.join(pnDir, 'bench.mjs'), '// bench\n');
  fs.writeFileSync(path.join(repo, 'scripts', 'release', 'trial.sh'), SEED_TRIAL_STUB);
  fs.chmodSync(path.join(repo, 'scripts', 'release', 'trial.sh'), 0o755);
  // The cargo stub writes the mock binary under rust/target, which a run's clean-tree check must not see.
  fs.writeFileSync(path.join(repo, '.gitignore'), 'rust/target/\n');
  git('init', '-q');
  git('add', '.');
  git('commit', '-q', '-m', 'seed fixture');
  // harness-identity.mjs reads the origin commit and its tree from the repo's config.
  git('config', 'remote-run.originCommit', git('rev-parse', 'HEAD'));
  git('config', 'remote-run.originTree', git('rev-parse', 'HEAD^{tree}'));

  const seedDir = path.join(dir, 'seed');
  fs.mkdirSync(seedDir);
  fs.writeFileSync(path.join(seedDir, 'sessions.json'), '[]\n');
  // run.sh reads the view's row count from this manifest (view-home.mjs), so the fixture declares its session count.
  fs.writeFileSync(path.join(seedDir, 'manifest.json'), '{"seed":1,"session_count":1}\n');

  const binDir = path.join(dir, 'bin');
  fs.mkdirSync(binDir);
  for (const [name, body] of Object.entries(SEED_STUBS)) {
    fs.writeFileSync(path.join(binDir, name), body);
    fs.chmodSync(path.join(binDir, name), 0o755);
  }
  const sideLog = path.join(dir, 'side.log');
  const outDir = path.join(dir, 'out');
  return {
    seedDir,
    seedSha: seedContentHash(seedDir),
    outDir,
    sideLog,
    runArgs: [
      path.join(pnDir, 'run.sh'), '--side', 'after', '--out-dir', outDir, '--build-dir', path.join(dir, 'build'),
      '--seed-home', seedDir,
    ],
    // The bench lock is the scratch file, and the run lock lies beside it: no run here takes the host's locks.
    env: (extra = {}) => ({
      ...process.env,
      PATH: `${binDir}:${process.env.PATH}`,
      POOR_NETWORK_CHROME: path.join(binDir, 'chrome'),
      SIDE_LOG: sideLog,
      BENCH_LOCK_FILE: path.join(dir, 'pn-runs', '.bench.lock'),
      BENCH_RUN_LOCK_FILE: path.join(dir, 'pn-runs', '.bench-run.lock'),
      ...extra,
    }),
  };
}

test('run.sh --detach forwards an explicitly empty POOR_NETWORK_CHROME', () => {
  const dir = scratch('pn-detach-chrome-');
  try {
    const fixture = seedRunFixture(dir);
    const argsLog = path.join(dir, 'systemd-run-args.txt');
    const result = spawnSync('bash', [...fixture.runArgs, '--detach'], {
      env: fixture.env({ POOR_NETWORK_CHROME: '', SYSTEMD_ARGS_LOG: argsLog }),
      encoding: 'utf8',
    });
    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`);
    const args = fs.readFileSync(argsLog, 'utf8').trimEnd().split('\n');
    assert.ok(args.includes('--setenv=POOR_NETWORK_CHROME='), args.join('\n'));
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The record of one sha256 line, as run.sh writes it: the hash and the path it names.
function recordLine(file) {
  const [hash, recordPath] = fs.readFileSync(file, 'utf8').trimEnd().split('  ');
  return { hash, recordPath };
}

// The seed home and content line that a side logged, read from the fixture's side log.
function sideReads(sideLog) {
  const [seedLine, contentLine] = fs.readFileSync(sideLog, 'utf8').trimEnd().split('\n');
  return { seedHome: seedLine.replace(/^seed /, ''), content: contentLine.replace(/^content /, '') };
}

test('run.sh gives each side a scratch copy of the seed outside the run directory, and removes it when the run ends', () => {
  const dir = scratch('pn-seed-scratch-');
  try {
    const fixture = seedRunFixture(dir);
    const result = spawnSync('bash', [...fixture.runArgs, '--seed-only'], { env: fixture.env(), encoding: 'utf8' });
    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`);

    const runs = fs.readdirSync(fixture.outDir).filter((name) => /^\d{8}T\d{6}Z$/.test(name));
    assert.equal(runs.length, 1);
    const runDir = path.join(fixture.outDir, runs[0]);
    // The run directory keeps the records, and holds no seed copy.
    assert.equal(fs.existsSync(path.join(runDir, 'seed')), false);
    assert.deepEqual(recordLine(path.join(runDir, 'seed.sha256')), { hash: fixture.seedSha, recordPath: fixture.seedDir });
    const manifest = path.join(fixture.seedDir, 'manifest.json');
    assert.deepEqual(recordLine(path.join(runDir, 'seed-manifest.sha256')), { hash: sha256Of(manifest), recordPath: manifest });

    // The side record names the scratch directory: a dot-prefixed directory under the out directory.
    const side = recordLine(path.join(runDir, 'after-seed.sha256'));
    assert.equal(side.hash, fixture.seedSha);
    assert.equal(path.dirname(side.recordPath), fixture.outDir);
    assert.match(path.basename(side.recordPath), /^\.seed-after-/);
    // The side read its copy from that scratch directory, and the copy held the seed when the side started.
    assert.deepEqual(sideReads(fixture.sideLog), {
      seedHome: path.join(side.recordPath, path.basename(fixture.seedDir)),
      content: '[]',
    });
    // The run removed the scratch directory when it ended.
    assert.equal(fs.existsSync(side.recordPath), false);
    assert.deepEqual(fs.readdirSync(fixture.outDir).filter((name) => name.startsWith('.seed-')), []);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('run.sh removes a side\'s scratch copy when TERM ends the run during the side', { timeout: 180000 }, async () => {
  const dir = scratch('pn-seed-term-');
  let child;
  let output = '';
  try {
    const fixture = seedRunFixture(dir);
    // Detached, so the run, its side and the side's sleep share one process group that the cleanup below can end.
    child = spawn('bash', fixture.runArgs, {
      env: fixture.env({ SIDE_HOLD: '1' }),
      detached: true,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    child.stdout.on('data', (chunk) => { output += chunk; });
    child.stderr.on('data', (chunk) => { output += chunk; });
    const deadline = Date.now() + 150000;
    while (!(fs.existsSync(fixture.sideLog) && fs.readFileSync(fixture.sideLog, 'utf8').includes('content'))) {
      assert.ok(child.exitCode === null, `run.sh exited before the side started:\n${output}`);
      assert.ok(Date.now() < deadline, `the side never started:\n${output}`);
      await new Promise((resolve) => setTimeout(resolve, 100));
    }

    child.kill('SIGTERM');
    const [code] = await once(child, 'exit', { signal: AbortSignal.timeout(30000) });
    assert.equal(code, 143, output);

    const [runDirName] = fs.readdirSync(fixture.outDir).filter((name) => /^\d{8}T\d{6}Z$/.test(name));
    const runDir = path.join(fixture.outDir, runDirName);
    assert.equal(fs.existsSync(path.join(runDir, 'seed')), false);
    const side = recordLine(path.join(runDir, 'after-seed.sha256'));
    assert.equal(side.hash, fixture.seedSha);
    assert.equal(sideReads(fixture.sideLog).seedHome, path.join(side.recordPath, 'seed'));
    assert.equal(fs.existsSync(side.recordPath), false, 'the scratch directory outlived the TERM');
  } finally {
    if (child) {
      // The side's processes outlive run.sh's TERM trap; this ends them with the run's group.
      try {
        process.kill(-child.pid, 'SIGKILL');
      } catch (error) {
        if (error.code !== 'ESRCH') {
          throw error;
        }
      }
    }
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a run waits on the run lock and exits 75 while another run holds it', { timeout: 150000 }, async () => {
  const dir = scratch('pn-run-lock-');
  let holder;
  let queued;
  try {
    const fixture = seedRunFixture(dir);
    // The first run holds the run lock from its start to its end; the trial stub holds its side open.
    holder = spawn('bash', fixture.runArgs, {
      env: fixture.env({ SIDE_HOLD: '1' }),
      detached: true,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let holderOutput = '';
    holder.stdout.on('data', (chunk) => { holderOutput += chunk; });
    holder.stderr.on('data', (chunk) => { holderOutput += chunk; });
    const deadline = Date.now() + 120000;
    while (!(fs.existsSync(fixture.sideLog) && fs.readFileSync(fixture.sideLog, 'utf8').includes('content'))) {
      assert.ok(holder.exitCode === null, `the first run exited before its side started:\n${holderOutput}`);
      assert.ok(Date.now() < deadline, `the first run's side never started:\n${holderOutput}`);
      await new Promise((resolve) => setTimeout(resolve, 100));
    }

    // The second run waits its --lock-wait and exits 75 at the lock: it builds nothing and starts no side.
    const cargoLog = path.join(dir, 'cargo.log');
    const second = spawnSync('bash', [...fixture.runArgs, '--lock-wait', '1'], {
      env: fixture.env({ CARGO_LOG: cargoLog }),
      encoding: 'utf8',
      timeout: 60000,
    });
    assert.equal(second.status, 75, `${second.stdout}\n${second.stderr}`);
    assert.match(
      `${second.stdout}${second.stderr}`,
      /held by \d+ start=\d+ flock -o -w \d+ -E 75 \S+ bash /,
      'the refused run does not name the run lock holder',
    );
    assert.equal(fs.existsSync(cargoLog), false, 'the second run built before it took the run lock');
    const sideLines = fs.readFileSync(fixture.sideLog, 'utf8').split('\n');
    assert.equal(sideLines.filter((line) => line.startsWith('content ')).length, 1, 'the second run started a side');
    assert.equal(fs.readdirSync(fixture.outDir).filter((name) => /^\d{8}T\d{6}Z$/.test(name)).length, 1);

    // A TERM to a run still queued for the run lock ends it at once, while the holder keeps the lock: the run starts
    // nothing, so it is not left to take the lock once the holder ends.
    queued = spawn('bash', [...fixture.runArgs, '--lock-wait', '120'], {
      env: fixture.env(),
      detached: true,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let queuedOutput = '';
    queued.stdout.on('data', (chunk) => { queuedOutput += chunk; });
    queued.stderr.on('data', (chunk) => { queuedOutput += chunk; });
    const queuedDeadline = Date.now() + 30000;
    while (!queuedOutput.includes('waiting up to')) {
      assert.ok(Date.now() < queuedDeadline, `the second run never waited for the lock:\n${queuedOutput}`);
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    // The run's trap is set before its flock starts to wait; the pause lets flock queue.
    await new Promise((resolve) => setTimeout(resolve, 1000));
    queued.kill('SIGTERM');
    const [queuedCode] = await once(queued, 'exit', { signal: AbortSignal.timeout(30000) });
    assert.equal(queuedCode, 143, queuedOutput);

    // The run lock is a file of its own: an improve side takes the bench lock and runs beside the holding run.
    const ran = path.join(dir, 'ran');
    const side = improveSide(dir, ran, 5, 0);
    assert.equal(side.status, 0, side.stderr);
    assert.equal(fs.existsSync(ran), true, 'the improve side did not run beside the holding run');

    // A TERM to the holding run's own pid reaches the run, which ends with its side's cleanup and releases the
    // lock: the side the run left running (sleeping under the trial stub) holds no lock, so the next run takes it.
    holder.kill('SIGTERM');
    const [holderCode] = await once(holder, 'exit', { signal: AbortSignal.timeout(60000) });
    assert.equal(holderCode, 143, holderOutput);
    const released = spawnSync('bash', [...fixture.runArgs, '--seed-only', '--lock-wait', '5'], {
      env: fixture.env(),
      encoding: 'utf8',
      timeout: 60000,
    });
    assert.equal(released.status, 0, `${released.stdout}\n${released.stderr}`);
  } finally {
    // The run's side outlives run.sh's exit; this ends each run's processes with their group.
    for (const run of [holder, queued]) {
      if (!run) {
        continue;
      }
      try {
        process.kill(-run.pid, 'SIGKILL');
      } catch (error) {
        if (error.code !== 'ESRCH') {
          throw error;
        }
      }
    }
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test(
  'run.sh waits for a run lock whose holder it cannot read, and starts when the lock is free',
  { timeout: 150000 },
  async () => {
    const dir = scratch('pn-run-lock-unreadable-');
    const held = path.join(dir, 'held');
    const lock = path.join(dir, 'pn-runs', '.bench-run.lock');
    let holderExited;
    let run;
    try {
      const fixture = seedRunFixture(dir);
      // The holder scan cannot read the holder's /proc fdinfo, as under a signal scope that the holder is outside of.
      const hidden = path.join(dir, 'hidden-bin');
      fs.mkdirSync(hidden);
      const realGrep = execFileSync('bash', ['-c', 'command -v grep'], { encoding: 'utf8' }).trim();
      fs.writeFileSync(
        path.join(hidden, 'grep'),
        `#!/usr/bin/env bash\nfor arg; do [[ $arg != /proc/*/fdinfo ]] || exit 2; done\nexec ${realGrep} "$@"\n`,
        { mode: 0o755 },
      );
      const env = fixture.env({ PATH: `${hidden}:${path.join(dir, 'bin')}:${process.env.PATH}` });
      const unreadable = /held by unreadable: bench lock: \/proc\/locks lists pid \d+ as the holder/;

      fs.mkdirSync(path.dirname(lock), { recursive: true });
      const hold = 'touch "$1"; while [[ ! -e "$1.release" ]]; do sleep 0.1; done';
      const holder = spawn('flock', ['-o', lock, 'bash', '-c', hold, 'bash', held], { stdio: 'ignore' });
      holderExited = once(holder, 'exit');
      await waitFor(() => fs.existsSync(held));

      const refused = spawnSync('bash', [...fixture.runArgs, '--seed-only', '--lock-wait', '1'], {
        env,
        encoding: 'utf8',
        timeout: 60000,
      });
      assert.equal(refused.status, 75, `${refused.stdout}\n${refused.stderr}`);
      assert.match(refused.stderr, /the run lock was not taken within 1 s; /);
      assert.match(refused.stderr, unreadable);

      // In a PID namespace /proc/locks leaves out a lock whose owner is outside it, so the lookup finds no holder.
      const unlisted = path.join(dir, 'unlisted-bin');
      fs.mkdirSync(unlisted);
      const realCat = execFileSync('bash', ['-c', 'command -v cat'], { encoding: 'utf8' }).trim();
      fs.writeFileSync(
        path.join(unlisted, 'cat'),
        `#!/usr/bin/env bash\n[[ $1 == /proc/locks ]] || exec ${realCat} "$@"\n`,
        { mode: 0o755 },
      );
      const silent = spawnSync('bash', [...fixture.runArgs, '--seed-only', '--lock-wait', '1'], {
        env: fixture.env({ PATH: `${unlisted}:${path.join(dir, 'bin')}:${process.env.PATH}` }),
        encoding: 'utf8',
        timeout: 60000,
      });
      assert.equal(silent.status, 75, `${silent.stdout}\n${silent.stderr}`);
      assert.match(silent.stderr, /the run lock was not taken within 1 s; the holder is not visible from here/);

      run = spawn('bash', [...fixture.runArgs, '--seed-only', '--lock-wait', '120'], {
        env,
        detached: true,
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      let output = '';
      run.stdout.on('data', (chunk) => { output += chunk; });
      run.stderr.on('data', (chunk) => { output += chunk; });
      const exited = once(run, 'close');
      await waitFor(() => output.includes('waiting up to') || run.exitCode !== null);
      assert.match(output, unreadable);
      assert.equal(fs.existsSync(fixture.sideLog), false, 'the run started a side beside the holder');
      fs.writeFileSync(`${held}.release`, '');
      await holderExited;
      const [code] = await exited;
      assert.equal(code, 0, output);
      assert.equal(fs.existsSync(fixture.sideLog), true, 'the run did not start after the release');
    } finally {
      fs.writeFileSync(`${held}.release`, '');
      await holderExited;
      if (run && run.exitCode === null) {
        process.kill(-run.pid, 'SIGKILL');
      }
      fs.rmSync(dir, { recursive: true, force: true });
    }
  },
);
