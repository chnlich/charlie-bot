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

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { killGroup, spawnChrome } from './chrome-pipe.mjs';
import { gateProbeStatus, pngSize, refuseNonAppPage, renderedPageFacts } from './live-page-facts.mjs';
import { installAccessKey, installCaptureGuard, installLiveReadGuard, startWriteProxy } from './live-read-guard.mjs';
import { freezePage } from './ux-freeze.mjs';
import { scrollOneScreen } from './ux-scroll.mjs';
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
// browser whose openPage opens one document of a view at a time, and whose openDriverPage opens a driver's document
// under the write guard.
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
    openUnguardedPage: browser.openUnguardedPage,
    async close() {
      try {
        await browser.close();
      } finally {
        fs.rmSync(profile, { recursive: true, force: true });
      }
    },
  };
}

// Starts the Chrome at BINARY on PROFILE, a user-data directory that the caller owns, with the launch arguments of the
// input profile. close() shuts the browser down through the protocol, so the profile is written to disk, and it leaves
// PROFILE in place: a second launch on PROFILE is a warm profile.
export async function launchChromeOnProfile(binary, profile) {
  const { child, exited, cdp } = spawnChrome(binary, {
    profile, extraArgs: INPUT_BROWSER_ARGS, output: 'ignore', env: process.env,
  });
  child.once('exit', (code, signal) => cdp.fail(new Error(`the browser exited (${code ?? signal})`)));
  child.once('error', (error) => cdp.fail(error));
  child.stdio[3].on('error', (error) => cdp.fail(error));
  child.stdio[4].on('error', (error) => cdp.fail(error));
  // The write proxies of the driver's pages still open.
  const proxies = new Set();
  const browser = {
    openPage: (target) => openPage(cdp, target),
    openDriverPage: (target) => openDriverPage(cdp, proxies, target),
    openUnguardedPage: (target) => openUnguardedPage(cdp, target),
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
      // After the browser's exit, so whatever a page sent while closing met its proxy.
      for (const proxy of proxies) proxy.close();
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
async function openTarget(cdp, install, browserContextId = undefined) {
  const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank', browserContextId });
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
    // Those requests, each as { method, path }. On a driver's page they are the refused writes.
    refusedRequests: () => guard.refusedRequests.map((request) => ({ ...request })),
    // Fails each request the guard holds, so the page shows its failure state.
    release: () => guard.release(),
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

// Opens a driver's target on a side's copy under installCaptureGuard, so a click writes nothing but what `writes`
// names, each as { method, path }. The target has a browser context of its own, whose network goes through a write
// proxy: it covers what the page's Fetch domain does not, a new tab and a request sent as the page closes included.
async function openDriverPage(cdp, proxies, { origin, key, writes }) {
  const proxy = await startWriteProxy(origin, writes);
  proxies.add(proxy);
  const { browserContextId } = await cdp.send('Target.createBrowserContext', {
    proxyServer: proxy.url,
    // Chrome sends loopback requests past a proxy unless this rule takes the default away.
    proxyBypassList: '<-loopback>',
  });
  const page = await openTarget(cdp, (send) => installCaptureGuard(send, origin, key, writes), browserContextId);
  return {
    ...page,
    refusedRequests: () => [...page.refusedRequests(), ...proxy.refusedRequests.map((request) => ({ ...request }))],
    async close() {
      try {
        await page.close();
      } finally {
        await cdp.send('Target.disposeBrowserContext', { browserContextId });
        proxy.close();
        proxies.delete(proxy);
      }
    },
  };
}

// Opens a target with no write guard: installAccessKey sets the key and continues each request, so the copy's Service
// Worker and writes go through as in a user's own load. It is for the first-screen check, which measures that load.
function openUnguardedPage(cdp, { origin, key }) {
  return openTarget(cdp, (send) => installAccessKey(send, origin, key));
}

// Refuses a page that is not the app, as a capture does: the page of `send` after its load, the view's load status and
// the view's URL.
export async function checkAppPage(send, url, status) {
  refuseNonAppPage(status, await renderedPageFacts(send), await gateProbeStatus(url));
}

// Captures the view at one size. The profile is applied before the view loads, and the check reads the loaded page. With
// `scroll`, a page that can scroll is captured one screen down, and the capture says so in `scrolled`.
async function shootSize(openPageFor, size, url, settleMs, scroll) {
  const page = await openPageFor();
  try {
    await applyInputProfile(page.send, size);
    const status = await page.navigate(url);
    await sleep(settleMs);
    const readings = await checkInputProfile(page.send, size);
    refuseNonAppPage(status, await renderedPageFacts(page.send), await gateProbeStatus(url));
    const scrolled = scroll && await scrollOneScreen(page.send);
    // The page draws what the scroll brought into view.
    if (scrolled) await sleep(settleMs);
    await freezePage(page.send);
    const { data } = await page.send('Page.captureScreenshot', { format: 'png' });
    const png = Buffer.from(data, 'base64');
    const dimensions = pngSize(png);
    if (dimensions.width !== size.width || dimensions.height !== size.height) {
      const captured = `${dimensions.width}x${dimensions.height}`;
      throw new Error(`the capture is ${captured}, not ${sizeName(size)} at device pixel ratio 1`);
    }
    return { size, png, readings, scrolled };
  } finally {
    await page.close();
  }
}

// Captures the view at each of SIZES, in order. Resolves to every capture only when every size passes its check.
// settleMs is the pause after each view's load, so a fake page's tests pass 0. With `scrollOne`, the first size whose page
// can scroll is captured one screen down instead of at its first screen.
export async function shootView(openPageFor, url, sizes, settleMs = SETTLE_MS, { scrollOne = false } = {}) {
  const captures = [];
  let scroll = scrollOne;
  for (const size of sizes) {
    const capture = await shootSize(openPageFor, size, url, settleMs, scroll);
    if (capture.scrolled) scroll = false;
    captures.push(capture);
  }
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
