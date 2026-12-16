// The screenshot driver of an improve-ux side. It captures one page view at each window size that ux-input-profile.mjs
// names, and each capture runs under that size's input profile.
//
//   IMPROVE_BROWSER=<pinned Chrome> CHARLIEBOT_ACCESS_KEY=<key> \
//     node dev/improve/ux-shot.mjs <base url> <view path> <out prefix>
//
// Each size opens a document in a target of its own. The size's profile is applied to the blank page before the view
// loads, so the view's first document carries that size's input mode and no state from another size. After the load,
// checkInputProfile reads the page's hover and pointer answers, and the capture follows only a passing check. A refused
// size stops the run before any file is written, so a run writes either the PNG of every size or none.
//
// The access gate is the one scripts/live-shot.mjs applies: the key reaches the base URL's origin only, the view must
// answer 200, a keyless request to the view must answer 401, and the page must show neither the access-key login page
// nor the app's access-key prompt. The request guard (live-read-guard.mjs) and the page facts (live-page-facts.mjs)
// hold that gate, and both captures import them.
//
// Each capture freezes the page first, so two captures of one commit match: reduced motion is emulated, every CSS
// animation and transition ends at its final state, the caret is hidden, and native audio controls are hidden with
// their boxes kept, all without changing the app's code or CSS. ux-freeze.mjs holds the freeze, which runs after the
// page's check and before its capture.
//
// Each PNG is written as <out prefix>-<WIDTH>x<HEIGHT>.png. The command exits 0 when every size passes, 1 when a size
// fails (the message names the view, the size and the reason), and 2 on a usage error.

import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { gateProbeStatus, refuseNonAppPage, renderedPageFacts } from './live-page-facts.mjs';
import { installAccessKey, installLiveReadGuard } from './live-read-guard.mjs';
import { freezePage } from './ux-freeze.mjs';
import { applyInputProfile, checkInputProfile, INPUT_BROWSER_ARGS, WINDOW_SIZES } from './ux-input-profile.mjs';

// The pause after a view's load, so the app's own scripts draw the page before the check and the capture.
const SETTLE_MS = 1000;
export const LOAD_WAIT_MS = 15000;
// How long close() waits for the browser to exit after Browser.close before it kills the browser.
const CLOSE_WAIT_MS = 10000;

export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function sizeName({ width, height }) {
  return `${width}x${height}`;
}

function describeReadings(readings) {
  return Object.entries(readings).map(([query, value]) => `${query} ${value}`).join(', ');
}

// The DevTools protocol over the browser's pipes: one JSON message per NUL-terminated frame in each direction.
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
}

// The pinned Chrome that IMPROVE_BROWSER names. A value that names no executable file fails the run before any browser
// starts.
export function pinnedBrowser() {
  const browserPath = process.env.IMPROVE_BROWSER;
  const stat = browserPath ? fs.statSync(browserPath, { throwIfNoEntry: false }) : undefined;
  if (!stat?.isFile() || (stat.mode & 0o111) === 0) {
    throw new Error(`IMPROVE_BROWSER must name the pinned Chrome; it names ${browserPath || 'nothing'}`);
  }
  return browserPath;
}

// Starts the Chrome at BINARY, by default the pinned Chrome, on a fresh profile that close() removes. Resolves to a
// browser whose openPage opens one document of a view at a time, and whose openDriverPage opens a driver's document.
export async function launchChrome(binary = pinnedBrowser()) {
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'ux-shot-'));
  let browser;
  try {
    browser = await launchChromeOnProfile(binary, profile);
  } catch (error) {
    fs.rmSync(profile, { recursive: true, force: true });
    throw error;
  }
  return {
    openPage: browser.openPage,
    openDriverPage: browser.openDriverPage,
    async close() {
      try {
        await browser.close();
      } finally {
        fs.rmSync(profile, { recursive: true, force: true });
      }
    },
  };
}

// Kills the browser's process group. A group that has already ended is not an error.
function killGroup(pid) {
  try {
    process.kill(-pid, 'SIGKILL');
  } catch (error) {
    if (error.code !== 'ESRCH') throw error;
  }
}

// Starts the Chrome at BINARY on PROFILE, a user-data directory that the caller owns, with the launch arguments of the
// input profile. close() shuts the browser down through the protocol, so the profile is written to disk, and it leaves
// PROFILE in place: a second launch on PROFILE is a warm profile.
export async function launchChromeOnProfile(binary, profile) {
  const child = spawn(binary, [
    '--headless=new', '--no-sandbox', '--disable-gpu', '--no-first-run', '--no-default-browser-check',
    '--disable-background-networking', '--disable-component-update', '--disable-sync', '--metrics-recording-only',
    '--password-store=basic', '--use-mock-keychain', ...INPUT_BROWSER_ARGS,
    `--user-data-dir=${profile}`, '--remote-debugging-pipe', 'about:blank',
  ], { detached: true, stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe'] });
  const exited = new Promise((resolve) => {
    child.once('exit', resolve);
    child.once('error', resolve);
  });
  const cdp = new Cdp(child.stdio[3], child.stdio[4]);
  child.once('exit', (code, signal) => cdp.fail(new Error(`the browser exited (${code ?? signal})`)));
  child.once('error', (error) => cdp.fail(error));
  child.stdio[3].on('error', (error) => cdp.fail(error));
  child.stdio[4].on('error', (error) => cdp.fail(error));
  const browser = {
    openPage: (target) => openPage(cdp, target),
    openDriverPage: (target) => openDriverPage(cdp, target),
    async close() {
      // The browser may exit before it answers Browser.close, so the exit below decides the outcome, not the answer.
      let closeError = null;
      cdp.send('Browser.close').catch((error) => {
        closeError = error;
      });
      const exitedInTime = await Promise.race([exited.then(() => true), sleep(CLOSE_WAIT_MS).then(() => false)]);
      if (!exitedInTime) {
        console.error(`ux-shot: the browser did not exit ${CLOSE_WAIT_MS} ms after Browser.close `
          + `(${closeError?.message ?? 'no answer'}); killing it`);
        killGroup(child.pid);
        await exited;
      }
      child.stdio[3].destroy();
      child.stdio[4].destroy();
    },
  };
  try {
    await cdp.send('Browser.getVersion');
  } catch (error) {
    await browser.close();
    throw error;
  }
  return browser;
}

// Opens a target for one document of a view. `install(send)` installs the target's request guard before the view is
// navigated and resolves to the guard's `answer(paused)`.
async function openTarget(cdp, install) {
  const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });
  const send = (method, params = {}) => cdp.send(method, params, sessionId);
  const loaded = new Set();
  const statuses = new Map();
  const responses = [];
  const interceptions = new Set();
  let open = true;
  let interceptFailure = null;
  cdp.on('Page.lifecycleEvent', (message) => {
    if (message.sessionId === sessionId && message.params.name === 'load') loaded.add(message.params.loaderId);
  });
  cdp.on('Network.responseReceived', (message) => {
    if (message.sessionId !== sessionId) return;
    const { type, loaderId, response } = message.params;
    responses.push({ url: response.url, status: response.status });
    if (type === 'Document') statuses.set(loaderId, response.status);
  });
  await send('Page.enable');
  await send('Page.setLifecycleEventsEnabled', { enabled: true });
  await send('Runtime.enable');
  await send('Network.enable');
  const guard = await install(send);
  cdp.on('Fetch.requestPaused', (message) => {
    if (message.sessionId !== sessionId || !open) return;
    const answer = guard.answer(message.params).catch((error) => {
      interceptFailure ??= error;
    });
    interceptions.add(answer);
    answer.finally(() => interceptions.delete(answer));
  });
  return {
    send,
    // The number of requests the target's guard has refused so far.
    refused: () => guard.refused,
    // Every response the target has received so far, as { url, status }.
    responses: () => responses.map((response) => ({ ...response })),
    // Resolves to the status the view's document answered with, once the document has loaded.
    async navigate(url) {
      const { loaderId, errorText } = await send('Page.navigate', { url });
      if (errorText) throw new Error(`the navigation failed: ${errorText}`);
      const deadline = Date.now() + LOAD_WAIT_MS;
      while (!loaded.has(loaderId)) {
        if (Date.now() > deadline) throw new Error('the page never finished loading');
        await sleep(50);
      }
      return statuses.get(loaderId);
    },
    async close() {
      open = false;
      await Promise.all(interceptions);
      await cdp.send('Target.closeTarget', { targetId });
      if (interceptFailure) throw interceptFailure;
    },
  };
}

// Opens a live view's target: installLiveReadGuard applies the read table, the key and the Service Worker removal.
function openPage(cdp, { origin, key }) {
  return openTarget(cdp, (send) => installLiveReadGuard(send, origin, key));
}

// Opens a driver's target on a side's copy: installAccessKey sets the key and continues each request, so the copy's
// Service Worker and its writes go through as they do for a user of that copy.
function openDriverPage(cdp, { origin, key }) {
  return openTarget(cdp, (send) => installAccessKey(send, origin, key));
}

// Refuses a page that is not the app, as a capture does: the page of `send` after its load, the view's load status and
// the view's URL.
export async function checkAppPage(send, url, status) {
  refuseNonAppPage(status, await renderedPageFacts(send), await gateProbeStatus(url));
}

// The IHDR width and height of a PNG buffer.
function pngSize(buffer) {
  const signature = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  if (!buffer.subarray(0, 8).equals(signature) || buffer.subarray(12, 16).toString('latin1') !== 'IHDR') {
    throw new Error('the browser returned no PNG capture');
  }
  return { width: buffer.readUInt32BE(16), height: buffer.readUInt32BE(20) };
}

// Captures the view at one size. The profile is applied before the view loads, and the check reads the loaded page.
async function shootSize(openPageFor, size, url, settleMs) {
  const page = await openPageFor();
  try {
    await applyInputProfile(page.send, size);
    const status = await page.navigate(url);
    await sleep(settleMs);
    const readings = await checkInputProfile(page.send, size);
    refuseNonAppPage(status, await renderedPageFacts(page.send), await gateProbeStatus(url));
    await freezePage(page.send);
    const { data } = await page.send('Page.captureScreenshot', { format: 'png' });
    const png = Buffer.from(data, 'base64');
    const dimensions = pngSize(png);
    if (dimensions.width !== size.width || dimensions.height !== size.height) {
      const captured = `${dimensions.width}x${dimensions.height}`;
      throw new Error(`the capture is ${captured}, not ${sizeName(size)} at device pixel ratio 1`);
    }
    return { size, png, readings };
  } finally {
    await page.close();
  }
}

// Captures the view at each of SIZES, in order. Resolves to every capture only when every size passes its check.
// settleMs is the pause after each view's load, so a fake page's tests pass 0.
export async function shootView(openPageFor, url, sizes, settleMs = SETTLE_MS) {
  const captures = [];
  for (const size of sizes) captures.push(await shootSize(openPageFor, size, url, settleMs));
  return captures;
}

// Writes each capture as <prefix>-<WIDTH>x<HEIGHT>.png and returns the captures with the file each one wrote.
export function writeCaptures(captures, prefix) {
  return captures.map((capture) => {
    const file = `${prefix}-${sizeName(capture.size)}.png`;
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, capture.png);
    return { ...capture, file };
  });
}

// The command: captures the view at each window size and writes the PNGs. Returns the exit status.
export async function main(argv, launch = launchChrome, settleMs = SETTLE_MS) {
  const [baseUrl, view, prefix, ...rest] = argv;
  if (!baseUrl || !view || !prefix || rest.length > 0) {
    console.error('usage: ux-shot.mjs <base url> <view path> <out prefix>');
    return 2;
  }
  let browser;
  try {
    const key = process.env.CHARLIEBOT_ACCESS_KEY;
    if (!key) throw new Error('CHARLIEBOT_ACCESS_KEY is not set');
    const origin = new URL(baseUrl).origin;
    browser = await launch();
    const captures = await shootView(
      () => browser.openPage({ origin, key }),
      `${baseUrl}${view}`,
      WINDOW_SIZES,
      settleMs,
    );
    for (const written of writeCaptures(captures, prefix)) {
      console.log(`ux-shot: wrote ${written.file}; the page reads ${describeReadings(written.readings)}`);
    }
    return 0;
  } catch (error) {
    console.error(`ux-shot: ${view}: ${error.message}`);
    return 1;
  } finally {
    await browser?.close();
  }
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) {
  process.exitCode = await main(process.argv.slice(2));
}
