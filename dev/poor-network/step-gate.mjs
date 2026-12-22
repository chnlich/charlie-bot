// The bench's step gate. The bench holds the host's bench lock one step at a time, so a process queued behind it waits for
// at most one step's cap. A step is one preparation stage or one measurement; the probe that starts a segment runs
// inside its measurement's step, so one hold covers both. The gate takes and releases the lock through lock.sh's
// functions, caps each step, stops what a capped step started, and gives the lock up after a step when a process is
// queued for it.

import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { closeAllLive, liveNames } from './live.mjs';

const LOCK_SH = path.join(path.dirname(fileURLToPath(import.meta.url)), 'lock.sh');
// One step's cap, in ms (design value). The longest step the bench measured before this gate ran 381.7 s (REPORT §1.1),
// and search's broadcast drain stops at 600 s (search.mjs:31).
export const STEP_CAP_MS = 600000;
// How often the gate reads /proc/locks while it holds the lock, so a queued process is seen within this time (design
// value).
export const WAITER_POLL_MS = 5000;
// How long a queued process may stay queued while the lock has no holder, counted from the gate's release (design
// value). The time a holder keeps the lock does not count toward it.
export const RELEASE_TAKE_MS = 60000;
// The status flock exits with when its wait runs out (lock.sh BENCH_LOCK_TIMEOUT_EXIT).
export const LOCK_TIMEOUT_EXIT = 75;
// The descriptor the lock functions lock: the child's fd 3, which spawn gives it from this gate's descriptor.
const LOCK_FD_ARG = '3';

export class LockWaitTimeout extends Error {}

const CAPPED = Symbol('capped');

function isoOf(ms) {
  return new Date(ms).toISOString();
}

// Runs one lock.sh function under bash. `fd`, when set, is the gate's lock descriptor, given to the child as its fd 3.
function lockCall(name, args, fd = null) {
  return new Promise((resolve, reject) => {
    const stdio = ['ignore', 'pipe', 'pipe'];
    if (fd !== null) {
      stdio.push(fd);
    }
    const child = spawn('bash', ['-c', 'source "$1"; shift; "$@"', 'bash', LOCK_SH, name, ...args], { stdio });
    let stdout = '';
    let stderr = '';
    child.stdout.setEncoding('utf8');
    child.stdout.on('data', (chunk) => {
      stdout += chunk;
    });
    child.stderr.setEncoding('utf8');
    child.stderr.on('data', (chunk) => {
      stderr += chunk;
    });
    child.once('error', reject);
    child.once('close', (code) => resolve({ code, stdout, stderr }));
  });
}

function pidsIn(stdout) {
  return stdout.split('\n').filter((line) => line.length > 0);
}

// Whether the process at `pid` is still running. A zombie has exited, so it does not count, and a pid with no /proc
// entry is gone.
function processLives(pid) {
  let stat;
  try {
    stat = fs.readFileSync(`/proc/${pid}/stat`, 'utf8');
  } catch (error) {
    if (error.code === 'ENOENT') {
      return false;
    }
    throw error;
  }
  // The state is the first field after the command name, which sits in parentheses and may hold ')'.
  const state = stat.charAt(stat.lastIndexOf(')') + 2);
  return state !== 'Z' && state !== 'X';
}

export class BenchGate {
  #lockWaitSeconds;
  #capMs;
  #takeMs;
  #fd = null;
  #held = false;
  #poll = null;
  #pollReading = null;
  #pollError = null;
  #waitSeenAt = null;
  // Every step's record, in run order: the bench adds its own fields to a record it is given.
  units = [];
  // Every yield's record, in run order.
  yields = [];

  constructor({ lockWaitSeconds, capMs = STEP_CAP_MS, takeMs = RELEASE_TAKE_MS }) {
    this.#lockWaitSeconds = lockWaitSeconds;
    this.#capMs = capMs;
    this.#takeMs = takeMs;
  }

  get held() {
    return this.#held;
  }

  // The lock descriptor's number in this process, for the tests that check no child inherits it.
  get descriptor() {
    return this.#fd;
  }

  // Opens the lock file's descriptor and starts reading /proc/locks. node opens the file close-on-exec (libuv sets
  // O_CLOEXEC on every file it opens), so no child the bench starts inherits the descriptor: a child that a capped step
  // leaves running cannot keep the lock.
  async open() {
    const { code, stdout, stderr } = await lockCall('bench_lock_path', []);
    if (code !== 0) {
      throw new Error(`bench_lock_path failed (${code}): ${stderr.trim()}`);
    }
    this.#fd = fs.openSync(stdout.trim(), 'a');
    this.#poll = setInterval(() => this.#observe(), WAITER_POLL_MS);
  }

  #requireOpen() {
    if (this.#fd === null) {
      throw new Error('the bench lock descriptor is not open: call open() first');
    }
  }

  // Reads /proc/locks; a queued process seen while this gate holds the lock starts the wait this gate reports.
  #observe() {
    this.#pollReading = lockCall('bench_lock_waiter_pids', [])
      .then(({ code, stdout, stderr }) => {
        if (code !== 0) {
          throw new Error(`bench_lock_waiter_pids failed (${code}): ${stderr.trim()}`);
        }
        if (this.#held && pidsIn(stdout).length > 0 && this.#waitSeenAt === null) {
          this.#waitSeenAt = Date.now();
        }
      })
      .catch((error) => {
        this.#pollError ??= error;
      });
  }

  #checkPoll() {
    if (this.#pollError !== null) {
      throw this.#pollError;
    }
  }

  // Waits for the bench lock, up to the wait. A wait that runs out throws LockWaitTimeout.
  async take() {
    this.#requireOpen();
    if (!(await this.#takeWithin(this.#lockWaitSeconds))) {
      throw new LockWaitTimeout(`the bench lock stayed held for ${this.#lockWaitSeconds} s`);
    }
  }

  // Waits up to `seconds` for the bench lock on the gate's descriptor. Returns false when the wait runs out.
  async #takeWithin(seconds) {
    const { code, stderr } = await lockCall('bench_lock_fd_take', [LOCK_FD_ARG, String(seconds)], this.#fd);
    if (code === LOCK_TIMEOUT_EXIT) {
      return false;
    }
    if (code !== 0) {
      throw new Error(`taking the bench lock failed (${code}): ${stderr.trim()}`);
    }
    this.#held = true;
    return true;
  }

  async release() {
    this.#requireOpen();
    const { code, stderr } = await lockCall('bench_lock_fd_release', [LOCK_FD_ARG], this.#fd);
    if (code !== 0) {
      throw new Error(`releasing the bench lock failed (${code}): ${stderr.trim()}`);
    }
    this.#held = false;
    this.#waitSeenAt = null;
  }

  // The pids queued for the lock now.
  async waiters() {
    const { code, stdout, stderr } = await lockCall('bench_lock_waiter_pids', []);
    if (code !== 0) {
      throw new Error(`bench_lock_waiter_pids failed (${code}): ${stderr.trim()}`);
    }
    return pidsIn(stdout).map(Number);
  }

  // Runs one step under the cap. A step that passes the cap is stopped (every browser and proxy it started) and runs
  // again, up to `attempts` passes; a pass over the cap on the last attempt ends it as capped. A step that throws fails
  // the caller. Every step ends with the yield rule: a process queued for the lock gets it, and the gate queues again
  // behind it. Returns { status: 'ok', value, unit, yielded } or { status: 'capped', unit, yielded }; the unit is the
  // gate's record of the step, and yielded says whether the step ended with a yield.
  async step(kind, name, body, { attempts = 2 } = {}) {
    this.#checkPoll();
    this.#requireOpen();
    for (let attempt = 1; ; attempt++) {
      const startedAt = Date.now();
      const outcome = await this.#runCapped(body);
      const unit = { kind, name, attempt, status: outcome.status, startedAt: isoOf(startedAt), endedAt: isoOf(Date.now()) };
      if (outcome.status === 'capped') {
        unit.stopped = outcome.stopped;
      }
      this.units.push(unit);
      this.#checkPoll();
      if (outcome.status === 'ok') {
        return { status: 'ok', value: outcome.value, unit, yielded: await this.#yieldAtStepEnd() };
      }
      if (attempt === attempts) {
        return { status: 'capped', unit, yielded: await this.#yieldAtStepEnd() };
      }
    }
  }

  // The yield rule at a step's end: true when a queued process took the lock from this gate.
  async #yieldAtStepEnd() {
    return (await this.yieldIfWaited()) !== null;
  }

  async #runCapped(body) {
    let timer = null;
    const cap = new Promise((resolve) => {
      timer = setTimeout(() => resolve(CAPPED), this.#capMs);
    });
    const run = Promise.resolve().then(body);
    // A body that finishes after its cap rejects into a race that has already settled; this keeps that rejection from
    // being reported as unhandled. A body that fails before the cap still fails the race, and the caller.
    run.catch(() => {});
    try {
      const outcome = await Promise.race([run.then((value) => ({ value })), cap]);
      if (outcome !== CAPPED) {
        return { status: 'ok', value: outcome.value };
      }
      const stopped = liveNames();
      await closeAllLive();
      return { status: 'capped', stopped };
    } finally {
      clearTimeout(timer);
    }
  }

  // Gives the lock up when a process is queued for it. The gate releases the lock, waits until each queued process has
  // taken it or left the queue (flock does not queue in arrival order, so a release alone does not hand the lock to
  // the waiter), and queues again behind it. The whole wait, takers and the retake, is bounded by the lock-wait budget
  // counted from the release. Returns the yield's record, or null when nothing was queued.
  async yieldIfWaited() {
    this.#checkPoll();
    this.#requireOpen();
    const pids = await this.waiters();
    if (pids.length === 0) {
      this.#waitSeenAt = null;
      return null;
    }
    const seenAt = this.#waitSeenAt ?? Date.now();
    await this.release();
    const releasedAt = Date.now();
    const budgetEnd = releasedAt + this.#lockWaitSeconds * 1000;
    const takersWaitMs = await this.#waitForTakers(pids, releasedAt, budgetEnd);
    await this.#retake(budgetEnd);
    const record = {
      waiterPids: pids,
      waiterSeenAt: isoOf(seenAt),
      releasedAt: isoOf(releasedAt),
      retakenAt: isoOf(Date.now()),
      seenToReleaseMs: releasedAt - seenAt,
      takersWaitMs,
    };
    this.yields.push(record);
    return record;
  }

  // Waits until each pid in `pids` has taken the lock or left the queue, and returns the wait in ms. A pid has taken
  // the lock when /proc/locks lists it as the holder, and has left when its process is gone. A live pid that is neither
  // listed as a waiter nor the holder is still on its way to the queue: the kernel takes a waiter off the wait list
  // when the lock is released, and lists it again only when it runs and finds the lock held. A queued pid is a fault
  // only when the lock has no holder while it stays queued for `takeMs` in total: a stretch in which a holder keeps the
  // lock does not count. The wait ends at the budget, which throws.
  async #waitForTakers(pids, releasedAt, budgetEnd) {
    // The lock-free time so far. A stretch counts when two samples in a row found the lock free.
    let freeMs = 0;
    let freeAt = null;
    for (;;) {
      const holder = await this.#lockHolder();
      const waiting = await this.waiters();
      const now = Date.now();
      const open = pids.filter((pid) => waiting.includes(pid) || (pid !== holder && processLives(pid)));
      if (open.length === 0) {
        return now - releasedAt;
      }
      if (holder !== null) {
        freeAt = null;
      } else {
        if (freeAt !== null) {
          freeMs += now - freeAt;
        }
        freeAt = now;
        if (freeMs >= this.#takeMs) {
          throw new Error(
            `queued process ${open.join(', ')} did not take the bench lock: the lock had no holder ` +
              `for ${this.#takeMs} ms while it stayed queued`,
          );
        }
      }
      if (now >= budgetEnd) {
        throw await this.#budgetError('queued processes took the bench lock');
      }
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
  }

  // Takes the lock again with what is left of the yield's budget.
  async #retake(budgetEnd) {
    const remainingMs = budgetEnd - Date.now();
    if (remainingMs <= 0 || !(await this.#takeWithin(remainingMs / 1000))) {
      throw await this.#budgetError('gate retook the bench lock');
    }
  }

  // The pid that /proc/locks lists as holding the bench lock now, or null when none does.
  async #lockHolder() {
    const { code, stdout, stderr } = await lockCall('bench_lock_hold_pid', []);
    if (code !== 0) {
      throw new Error(`bench_lock_hold_pid failed (${code}): ${stderr.trim()}`);
    }
    return stdout.trim() === '' ? null : Number(stdout.trim());
  }

  // The error of a yield that ran past its budget: it names the pids queued now and the lock's holder, or why the
  // holder is unreadable.
  async #budgetError(stage) {
    const waiting = await this.waiters();
    const { code, stdout, stderr } = await lockCall('bench_lock_holder_text', []);
    if (code !== 0) {
      throw new Error(`bench_lock_holder_text failed (${code}): ${stderr.trim()}`);
    }
    return new LockWaitTimeout(
      `the yield's ${this.#lockWaitSeconds} s budget ran out before the ${stage}: ` +
        `waiting pids ${waiting.join(', ') || 'none'}; holder ${stdout.trim() || 'none'}`,
    );
  }

  // Stops the poll and closes the descriptor. Closing the last copy releases a lock the gate still holds.
  async close() {
    clearInterval(this.#poll);
    this.#poll = null;
    if (this.#pollReading !== null) {
      await this.#pollReading;
    }
    if (this.#fd !== null) {
      fs.closeSync(this.#fd);
      this.#fd = null;
      this.#held = false;
    }
    this.#checkPoll();
  }
}
