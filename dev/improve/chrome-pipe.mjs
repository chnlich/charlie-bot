// The tool scripts' driver of headless Chrome over the DevTools protocol on a pipe, which needs no npm package.
//
// The switch's page checks, the improve kit and the README capture import it. It reaches each of them only where it is
// listed or exported: scripts/switch/target-tree.sh for a release switch, the kit's dev/improve for a round. It imports
// node built-ins only.

import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

// The host's load average, which a timeout's message names, as scripts/switch/ready-actions.sh's timeout_words
// prints it.
export function loadAverage() {
  try {
    return fs.readFileSync('/proc/loadavg', 'utf8').trim().split(/\s+/).slice(0, 3).join(' ');
  } catch {
    return 'unavailable';
  }
}

// The environment of a browser: `env` without the access keys that the driving script reads. A browser needs neither.
function browserEnv(env) {
  const { CHARLIEBOT_ACCESS_KEY, LIVE_SAMPLE_ACCESS_KEY, ...rest } = env;
  return rest;
}

// The Chrome of the switch's page checks: LIVE_SHOT_CHROME, then the newest Playwright Chromium under
// ~/.cache/ms-playwright, then `chromium`, `chromium-browser` and `google-chrome`. probeTimeoutMs() gives the time a
// `--version` probe may take, undefined for no limit; a probe that runs out of it throws timeoutReason().
export function chromeBinary(probeTimeoutMs, timeoutReason) {
  const candidates = [];
  if (process.env.LIVE_SHOT_CHROME) {
    candidates.push(process.env.LIVE_SHOT_CHROME);
  } else {
    for (const name of ['google-chrome', 'chromium-browser', 'chromium']) {
      const found = spawnSync('sh', ['-c', `command -v ${name}`], { encoding: 'utf8' });
      if (found.status === 0 && found.stdout.trim()) candidates.push(found.stdout.trim());
    }
    const cache = path.join(os.homedir(), '.cache', 'ms-playwright');
    if (fs.existsSync(cache)) {
      for (const entry of fs.readdirSync(cache).filter((name) => name.startsWith('chromium-')).sort()) {
        for (const layout of ['chrome-linux', 'chrome-linux64']) {
          candidates.push(path.join(cache, entry, layout, 'chrome'));
        }
      }
    }
  }
  for (const candidate of candidates.reverse()) {
    if (fs.existsSync(candidate) && fs.statSync(candidate).mode & 0o111) {
      const version = spawnSync(candidate, ['--version'], {
        encoding: 'utf8', timeout: probeTimeoutMs(), env: browserEnv(process.env),
      });
      if (version.error?.code === 'ETIMEDOUT') throw new Error(timeoutReason());
      if (version.status === 0) return candidate;
    }
  }
  throw new Error('no Chrome binary: set LIVE_SHOT_CHROME to one');
}

// The DevTools protocol over the pipe: one JSON message per NUL-terminated frame in each direction.
class Cdp {
  constructor(writable, readable) {
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
    this.failure = null;
    this.buffer = '';
    this.writable = writable;
    readable.setEncoding('utf8');
    readable.on('data', (chunk) => this.receive(chunk));
  }

  receive(chunk) {
    this.buffer += chunk;
    for (let end = this.buffer.indexOf('\0'); end >= 0; end = this.buffer.indexOf('\0')) {
      const message = JSON.parse(this.buffer.slice(0, end));
      this.buffer = this.buffer.slice(end + 1);
      if (message.id === undefined) {
        this.listeners.get(message.method)?.(message);
        continue;
      }
      const waiter = this.pending.get(message.id);
      this.pending.delete(message.id);
      if (message.error) waiter.reject(new Error(`${waiter.method}: ${message.error.message}`));
      else waiter.resolve(message.result ?? {});
    }
  }

  // Rejects the calls in flight, and every later call, with the reason the browser stopped answering.
  fail(error) {
    this.failure ??= error;
    for (const waiter of this.pending.values()) waiter.reject(error);
    this.pending.clear();
  }

  send(method, params = {}, sessionId = undefined) {
    if (this.failure) return Promise.reject(this.failure);
    const id = this.nextId;
    this.nextId += 1;
    const message = sessionId ? { id, method, params, sessionId } : { id, method, params };
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method });
      this.writable.write(`${JSON.stringify(message)}\0`);
    });
  }

  // Sets the one listener of an event method; it receives each event message of that method, with its sessionId.
  on(method, listener) {
    this.listeners.set(method, listener);
  }

  close() {
    for (const waiter of this.pending.values()) waiter.reject(new Error(`${waiter.method}: the browser closed`));
    this.pending.clear();
    this.writable.destroy();
  }
}

// Kills the browser's process group. A group that has already ended is not an error.
export function killGroup(pid) {
  try {
    process.kill(-pid, 'SIGKILL');
  } catch (error) {
    if (error.code !== 'ESRCH') throw error;
  }
}

// Starts a headless Chrome in a process group of its own, on the user-data directory `profile` that the caller owns.
// `output` is where its stdout and stderr go. `exited` resolves when the process ends or fails to start. The caller
// attaches any error handling of the pipes before it yields.
export function spawnChrome(binary, { profile, extraArgs, output, env }) {
  // Chrome keeps the page's scrollbars: a layout that wraps only with a scrollbar shows in a capture.
  const child = spawn(binary, [
    '--headless=new', '--no-sandbox', '--disable-gpu', '--no-first-run',
    '--no-default-browser-check', '--disable-background-networking', '--disable-component-update', '--disable-sync',
    '--metrics-recording-only', '--password-store=basic', '--use-mock-keychain', ...extraArgs,
    `--user-data-dir=${profile}`, '--remote-debugging-pipe', 'about:blank',
  ], { detached: true, stdio: ['ignore', output, output, 'pipe', 'pipe'], env: browserEnv(env) });
  const exited = new Promise((resolve) => {
    child.once('exit', resolve);
    child.once('error', resolve);
  });
  return { child, exited, cdp: new Cdp(child.stdio[3], child.stdio[4]) };
}

// Starts a Chrome on a fresh profile under `profilePrefix` and waits for its pipe to answer. close() kills it and
// removes the profile. track(pid, profile) hears of the process as soon as it starts.
export async function launchThrowawayChrome(binary, { profilePrefix, extraArgs, output, env, track }) {
  const profile = fs.mkdtempSync(profilePrefix);
  const { child, exited, cdp } = spawnChrome(binary, { profile, extraArgs, output, env });
  // A browser that exits resets both pipes. The exit reports the failure, so the pipes need no handler of their own.
  child.stdio[3].on('error', () => {});
  child.stdio[4].on('error', () => {});
  track(child.pid, profile);
  const failed = new Promise((_, reject) => {
    child.once('exit', (code, signal) => reject(new Error(`the browser exited (${code ?? signal}) before its pipe answered`)));
  });
  failed.catch(() => {});
  await Promise.race([cdp.send('Browser.getVersion'), failed]);
  return {
    cdp,
    async close() {
      killGroup(child.pid);
      await exited;
      cdp.close();
      fs.rmSync(profile, { recursive: true, force: true });
    },
  };
}
