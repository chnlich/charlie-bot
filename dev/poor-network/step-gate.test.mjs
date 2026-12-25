// Tests of the bench's step gate: the yield rule (a queued process gets the lock at a step's end, and the takers' wait
// counts lock-free time only, within the lock-wait budget), the cap (a step past its cap is stopped and runs once
// more), and the descriptor (no child of the bench holds the lock). The tests run the real lock functions on a scratch
// lock file (BENCH_LOCK_FILE), so no test waits on a real run's lock.

import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, afterEach, test } from 'node:test';

import { closeAllLive, trackLive } from './live.mjs';
import { BenchGate, LockWaitTimeout } from './step-gate.mjs';

const savedHome = process.env.HOME;
const savedLockFile = process.env.BENCH_LOCK_FILE;
const home = fs.mkdtempSync(path.join(os.tmpdir(), 'step-gate-'));
process.env.HOME = home;
// The gates take the scratch lock: lock.sh names the user's own lock otherwise, and a test must not wait on a real run.
const lockFile = path.join(home, 'pn-runs', '.bench.lock');
process.env.BENCH_LOCK_FILE = lockFile;
// Every gate a test opens is closed when that test ends, a failed assertion included: afterEach runs after each test
// whether it passed or failed. after() closes any gate still open at the end of the file.
const gates = [];
async function closeGates() {
  for (const gate of gates.splice(0)) {
    await gate.close();
  }
}
afterEach(closeGates);
after(async () => {
  await closeGates();
  process.env.HOME = savedHome;
  if (savedLockFile === undefined) {
    delete process.env.BENCH_LOCK_FILE;
  } else {
    process.env.BENCH_LOCK_FILE = savedLockFile;
  }
  fs.rmSync(home, { recursive: true, force: true });
});

async function waitUntil(check, timeoutMs = 10000) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    if (await check()) {
      return;
    }
    if (Date.now() >= deadline) {
      throw new Error('condition not met in time');
    }
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

async function openGate(capMs = 60000, options = {}) {
  const gate = new BenchGate({ lockWaitSeconds: 30, capMs, ...options });
  gates.push(gate);
  await gate.open();
  return gate;
}

// A process outside the bench that queues for the lock, touches `done` once it holds it, and holds it for a moment.
// `closed` resolves with its exit code; it is listened for from the spawn, since the waiter may exit during a yield.
function queueOutsideWaiter(done) {
  const child = spawn('flock', ['-w', '60', lockFile, 'sh', '-c', 'touch "$1"; sleep 0.2', 'sh', done], { stdio: 'ignore' });
  const closed = once(child, 'close').then(([code]) => code);
  return { closed };
}

// A process outside the bench that queues with `wait` seconds of patience, then runs `sh -c script` with `args` once it
// holds the lock. `-o` keeps the lock with flock, so the script's child does not hold it. `child` is flock's process,
// the holder /proc/locks names; `closed` resolves with the exit code.
function queueWaiter(wait, script, args) {
  const flockArgs = ['-o', '-w', String(wait), lockFile, 'sh', '-c', script, 'sh', ...args];
  const child = spawn('flock', flockArgs, { stdio: 'ignore' });
  const closed = once(child, 'close').then(([code]) => code);
  return { child, closed };
}

// The message for a waiter list: a heading with the count, then one line per pid with its command line (NUL bytes
// shown as spaces) and its start time in clock ticks. A pid whose /proc entry is gone is named as gone; any other read
// error is named with its code and message. The function does not throw.
function describeWaiterPids(pids, heading) {
  const lines = [`${heading} lists ${pids.length} pid(s):`];
  for (const pid of pids) {
    try {
      const cmdline = fs.readFileSync(`/proc/${pid}/cmdline`, 'utf8').replace(/\0/g, ' ');
      const stat = fs.readFileSync(`/proc/${pid}/stat`, 'utf8');
      // The command name sits in parentheses and may hold ')', so the fields start after the last ')'. Index 0 of
      // those fields is field 3, so starttime (field 22) is index 19.
      const starttime = stat.slice(stat.lastIndexOf(')') + 2).split(' ')[19];
      lines.push(`  pid ${pid}: cmdline "${cmdline}", starttime ${starttime} ticks`);
    } catch (error) {
      if (error.code === 'ENOENT') {
        lines.push(`  pid ${pid}: gone`);
      } else {
        lines.push(`  pid ${pid}: read failed: ${error.code} ${error.message}`);
      }
    }
  }
  return lines.join('\n');
}

test('a yield hands the lock to a process queued during the step, and the gate queues again', async () => {
  const gate = await openGate();
  await gate.take();
  let captureYieldWaiters = false;
  let yieldWaiterDetails = '';
  const waiters = gate.waiters.bind(gate);
  gate.waiters = async () => {
    const pids = await waiters();
    if (captureYieldWaiters) {
      captureYieldWaiters = false;
      yieldWaiterDetails = describeWaiterPids(pids, 'queued waiters before release');
    }
    return pids;
  };
  const done = path.join(home, 'waiter-done');
  const { closed } = queueOutsideWaiter(done);
  await waitUntil(async () => (await gate.waiters()).length > 0);
  captureYieldWaiters = true;
  const record = await gate.yieldIfWaited();
  assert.equal(await closed, 0);
  assert.ok(fs.existsSync(done), 'the queued process ran once the gate released the lock');
  assert.ok(record !== null, 'a queued process means a yield');
  if (record.waiterPids.length !== 1) {
    const description = [
      yieldWaiterDetails,
      describeWaiterPids(record.waiterPids, 'record.waiterPids after yield'),
    ].join('\n');
    assert.equal(record.waiterPids.length, 1, description);
  }
  assert.ok(record.seenToReleaseMs >= 0);
  assert.ok(record.takersWaitMs >= 0);
  assert.equal(gate.held, true, 'the gate queues again after the yield');
  assert.equal(gate.yields.length, 1);
});

test('a step ends with the yield rule: a process queued during the step gets the lock when the step returns', async () => {
  const gate = await openGate();
  await gate.take();
  const done = path.join(home, 'queued-during-step');
  const { closed } = queueOutsideWaiter(done);
  const result = await gate.step('measure', 'queued during', async () => {
    await waitUntil(async () => (await gate.waiters()).length > 0);
    return 'value';
  });
  assert.equal(await closed, 0);
  assert.ok(fs.existsSync(done), 'the queued process ran before the gate queued again');
  assert.equal(result.status, 'ok');
  assert.equal(result.yielded, true);
  assert.equal(gate.yields.length, 1);
  assert.equal(gate.held, true, 'the gate queues again after the yield');
  const quiet = await gate.step('measure', 'nothing queued', () => 'value');
  assert.equal(quiet.yielded, false);
});

test('nothing queued means no yield, and the gate keeps the lock', async () => {
  const gate = await openGate();
  await gate.take();
  assert.equal(await gate.yieldIfWaited(), null);
  assert.equal(gate.held, true);
});

// Both waiters queue before the yield. The one that takes the lock first makes the marker and holds it past the
// gate's take budget, so the other stays queued while a holder keeps the lock. The budget is two seconds here: the
// rule the test proves, that held time never counts toward the take budget, is the same at any size, and a smaller
// budget keeps the proof in seconds instead of a minute. The holder stamps its release on the shell's clock (ms since
// the epoch, the clock Date.now reads) before it exits. The takers' wait ends when the second waiter takes the lock,
// which is after that release, so the wait's end on the gate's record (releasedAt + takersWaitMs) must not come before
// the stamp. No margin is compared with a wall-clock interval.
test('a yield waits out a taker that holds past the take budget, then retakes', { timeout: 30000 }, async () => {
  const takeMs = 2000;
  const gate = await openGate(60000, { lockWaitSeconds: 30, takeMs });
  await gate.take();
  const marker = path.join(home, 'first-taker');
  const script = 'if mkdir "$1" 2>/dev/null; then sleep "$2"; date +%s%3N > "$1/released-at"; else sleep 0.2; fi';
  const holdSeconds = String(takeMs / 1000 + 2);
  const waiters = [queueWaiter(300, script, [marker, holdSeconds]), queueWaiter(300, script, [marker, holdSeconds])];
  await waitUntil(async () => (await gate.waiters()).length === 2);
  const record = await gate.yieldIfWaited();
  assert.deepEqual(await Promise.all(waiters.map(({ closed }) => closed)), [0, 0]);
  assert.equal(record.waiterPids.length, 2);
  const holderReleasedAt = Number(fs.readFileSync(path.join(marker, 'released-at'), 'utf8'));
  const takersEndedAt = Date.parse(record.releasedAt) + record.takersWaitMs;
  assert.ok(
    takersEndedAt >= holderReleasedAt,
    `the takers' wait ended at ${takersEndedAt} ms, before the holder released the lock at ${holderReleasedAt} ms: ` +
      JSON.stringify(record),
  );
  assert.equal(gate.held, true, 'the gate queues again after the yield');
});

// The first queue read after the release lists no taker while the first taker holds the lock. A queue read can list
// nothing that still waits: the kernel takes a woken waiter off the wait list until it runs and finds the lock held, and
// a read of /proc/locks can drop entries. The takers' wait must not end on that read. The test makes the read at a fixed
// point, once the first taker holds the lock, so the early return is forced on every run and no timing window decides
// it. The first taker keeps the lock 200 ms after the read, so its release stamp comes well after the read at the
// millisecond resolution of the stamps.
test('a takers wait ends after the holder releases, though a read lists no taker', { timeout: 60000 }, async () => {
  const gate = await openGate(60000, { lockWaitSeconds: 30 });
  await gate.take();
  const marker = path.join(home, 'omitted-holder');
  const readMade = path.join(home, 'omitted-read');
  const script =
    'if mkdir "$1" 2>/dev/null; then while [ ! -e "$2" ]; do sleep 0.05; done; sleep 0.2; ' +
    'date +%s%3N > "$1/released-at"; else sleep 0.2; fi';
  const waiters = [queueWaiter(300, script, [marker, readMade]), queueWaiter(300, script, [marker, readMade])];
  await waitUntil(async () => (await gate.waiters()).length === 2);
  const queueRead = gate.waiters.bind(gate);
  gate.waiters = async () => {
    if (gate.held || fs.existsSync(readMade)) {
      return queueRead();
    }
    await waitUntil(() => fs.existsSync(marker));
    fs.writeFileSync(readMade, '');
    return [];
  };
  const record = await gate.yieldIfWaited();
  const holderReleasedAt = Number(fs.readFileSync(path.join(marker, 'released-at'), 'utf8'));
  const takersEndedAt = Date.parse(record.releasedAt) + record.takersWaitMs;
  assert.ok(
    takersEndedAt >= holderReleasedAt,
    `the takers' wait ended at ${takersEndedAt} ms, before the holder released the lock at ${holderReleasedAt} ms: ` +
      JSON.stringify(record),
  );
  assert.deepEqual(await Promise.all(waiters.map(({ closed }) => closed)), [0, 0]);
  assert.equal(gate.held, true, 'the gate queues again after the yield');
});

test('a free lock with a queued pid that never takes it fails the yield after takeMs of lock-free time', async () => {
  // The queue reading names a pid that never takes the lock, so the lock stays free while that pid is queued. A real
  // waiter on a free lock is granted it at once, and a stopped one leaves the queue, so the test supplies the queue.
  class StuckQueueGate extends BenchGate {
    async waiters() {
      return [424242];
    }
  }
  const gate = new StuckQueueGate({ lockWaitSeconds: 30, takeMs: 500 });
  gates.push(gate);
  await gate.open();
  await gate.take();
  await assert.rejects(gate.yieldIfWaited(), /queued process 424242 did not take the bench lock/);
});

test('a yield whose takers outlast the budget throws with the waiting pid and holder', { timeout: 30000 }, async () => {
  const gate = await openGate(60000, { lockWaitSeconds: 1 });
  await gate.take();
  // The one that takes the lock first records its parent pid, the flock that holds the lock, and holds for 3 s: the
  // other stays queued past the 1 s budget.
  const marker = path.join(home, 'budget-takers');
  const script = 'if mkdir "$1" 2>/dev/null; then echo "$PPID" > "$1/holder"; sleep 3; else sleep 0.2; fi';
  const waiters = [queueWaiter(300, script, [marker]), queueWaiter(300, script, [marker])];
  await waitUntil(async () => (await gate.waiters()).length === 2);
  const error = await gate.yieldIfWaited().catch((caught) => caught);
  assert.ok(error instanceof LockWaitTimeout, `the yield throws a LockWaitTimeout, got ${error}`);
  const holderPid = Number(fs.readFileSync(path.join(marker, 'holder'), 'utf8'));
  const waitingPid = waiters.map(({ child }) => child.pid).find((pid) => pid !== holderPid);
  assert.match(error.message, new RegExp(`waiting pids ${waitingPid}; holder ${holderPid} start=`));
  assert.deepEqual(await Promise.all(waiters.map(({ closed }) => closed)), [0, 0]);
});

test('a yield whose retake outlasts the lock-wait budget throws with the holder', { timeout: 30000 }, async () => {
  const gate = await openGate(60000, { lockWaitSeconds: 1 });
  await gate.take();
  // The one waiter takes the lock as the gate releases it and holds for 3 s: the gate's retake outlasts the 1 s budget.
  const waiter = queueWaiter(300, 'sleep 3', []);
  await waitUntil(async () => (await gate.waiters()).length === 1);
  const error = await gate.yieldIfWaited().catch((caught) => caught);
  assert.ok(error instanceof LockWaitTimeout, `the yield throws a LockWaitTimeout, got ${error}`);
  assert.match(error.message, new RegExp(`waiting pids none; holder ${waiter.child.pid} start=`));
  assert.equal(await waiter.closed, 0);
});

test(
  'a budget that runs out beside an unreadable holder throws LockWaitTimeout with the reason',
  { timeout: 30000 },
  async () => {
    // The holder scan finds no descriptor, as under a signal scope that the holder is outside of.
    const hidden = fs.mkdtempSync(path.join(home, 'hidden-bin-'));
    fs.writeFileSync(path.join(hidden, 'grep'), '#!/usr/bin/env bash\nexit 2\n', { mode: 0o755 });
    const gate = await openGate(60000, { lockWaitSeconds: 1 });
    await gate.take();
    const waiter = queueWaiter(300, 'sleep 3', []);
    await waitUntil(async () => (await gate.waiters()).length === 1);
    const savedPath = process.env.PATH;
    process.env.PATH = `${hidden}:${savedPath}`;
    try {
      const error = await gate.yieldIfWaited().catch((caught) => caught);
      assert.ok(error instanceof LockWaitTimeout, `the yield throws a LockWaitTimeout, got ${error}`);
      assert.match(error.message, /holder unreadable: bench lock: \/proc\/locks lists pid \d+ as the holder/);
    } finally {
      process.env.PATH = savedPath;
    }
    assert.equal(await waiter.closed, 0);
  },
);

test('a step past its cap is stopped and runs once more; a second pass past the cap ends it as capped', async () => {
  const gate = await openGate(200);
  await gate.take();
  let runs = 0;
  const stopped = [];
  const result = await gate.step('measure', 'hangs', () => {
    runs += 1;
    const attempt = runs;
    trackLive(`browser-${attempt}`, async () => {
      stopped.push(attempt);
    });
    return new Promise(() => {});
  });
  assert.equal(result.status, 'capped');
  assert.equal(runs, 2);
  assert.deepEqual(stopped, [1, 2]);
  assert.deepEqual(gate.units.map((unit) => unit.status), ['capped', 'capped']);
  assert.deepEqual(gate.units[0].stopped, ['browser-1']);
  // A step after the capped ones runs as usual, and the gate still holds the lock.
  const after2 = await gate.step('measure', 'next', () => 'value');
  assert.equal(after2.status, 'ok');
  assert.equal(after2.value, 'value');
  assert.equal(gate.held, true);
});

test('a step that passes its cap once and then finishes is kept as ok on its second pass', async () => {
  const gate = await openGate(200);
  await gate.take();
  let runs = 0;
  const result = await gate.step('measure', 'stall once', () => {
    runs += 1;
    return runs === 1 ? new Promise(() => {}) : 'second';
  });
  assert.equal(result.status, 'ok');
  assert.equal(result.value, 'second');
  assert.equal(result.unit.attempt, 2);
  assert.deepEqual(gate.units.map((unit) => unit.status), ['capped', 'ok']);
});

test('a step that throws fails the caller, and the cap does not hide the error', async () => {
  const gate = await openGate(60000);
  await gate.take();
  await assert.rejects(
    gate.step('prepare', 'broken', () => {
      throw new Error('the stage broke');
    }),
    /the stage broke/,
  );
});

test('a capped step leaves no child holding the lock: its child is stopped, and a queued process gets the lock', async () => {
  const gate = await openGate(200);
  await gate.take();
  let child = null;
  const result = await gate.step('measure', 'spawns', () => {
    child = spawn('sleep', ['30'], { stdio: 'ignore' });
    const exited = once(child, 'exit');
    trackLive('child', async () => {
      child.kill('SIGKILL');
      await exited;
    });
    return new Promise(() => {});
  });
  assert.equal(result.status, 'capped');
  assert.ok(child.exitCode !== null || child.signalCode !== null, 'the step child is stopped at the cap');
  const done = path.join(home, 'after-capped');
  const { closed } = queueOutsideWaiter(done);
  await waitUntil(async () => (await gate.waiters()).length > 0);
  const record = await gate.yieldIfWaited();
  assert.equal(await closed, 0);
  assert.ok(fs.existsSync(done));
  assert.ok(record !== null);
});

// The file each descriptor of a child process names, as the child lists them.
const LIST_FDS = 'for f in /proc/$$/fd/*; do readlink "$f" 2>/dev/null; done; exit 0';

test('the lock descriptor is close-on-exec: no child of the bench holds the lock file', async () => {
  const gate = await openGate();
  assert.equal(fs.readlinkSync(`/proc/self/fd/${gate.descriptor}`), lockFile, 'the gate holds the lock file');
  // A child the bench starts without the descriptor does not list the lock file.
  const plain = spawnSync('bash', ['-c', LIST_FDS], { encoding: 'utf8' });
  assert.ok(!plain.stdout.split('\n').includes(lockFile), 'a child inherited the lock descriptor');
  // The control: a child given the descriptor on purpose lists the lock file, so the check above can see one.
  const given = spawnSync('bash', ['-c', LIST_FDS], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe', gate.descriptor] });
  assert.ok(given.stdout.split('\n').includes(lockFile), 'the control child lists the lock file');
});

test('closing the gate releases a lock it still holds', async () => {
  const gate = await openGate();
  await gate.take();
  const done = path.join(home, 'after-close');
  const { closed } = queueOutsideWaiter(done);
  await waitUntil(async () => (await gate.waiters()).length > 0);
  await gate.close();
  assert.equal(await closed, 0);
  assert.ok(fs.existsSync(done), 'the queued process got the lock once the gate closed');
});

// The holder: its assertion fails while it holds the gate. assert.throws catches that failure, so this test passes and
// ends with the gate held, as a test whose assertion fails there does. afterEach releases the gate once it ends.
test('a test whose assertion fails while it holds the gate ends with the gate held', async () => {
  const gate = await openGate();
  await gate.take();
  assert.throws(
    () => assert.equal(gate.held, false, 'the holder fails while it holds the gate'),
    assert.AssertionError,
  );
});

// The proof: the next test takes the gate within the normal 30 s budget. Without the release, take() waits out the
// budget and throws LockWaitTimeout.
test('the test after a failed holder takes the gate within its 30 s budget', async () => {
  const gate = await openGate();
  await gate.take();
  assert.equal(gate.held, true, 'the gate is taken within the 30 s budget after a failed holder held it');
});

test('closeAllLive stops every resource it can and names the one it cannot', async () => {
  const stopped = [];
  trackLive('good', async () => {
    stopped.push('good');
  });
  trackLive('bad', async () => {
    throw new Error('stuck');
  });
  await assert.rejects(closeAllLive(), /could not stop: bad: stuck/);
  assert.deepEqual(stopped, ['good']);
  await closeAllLive();
});
