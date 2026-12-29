// One page and viewport of the release check in scripts/live-capture.sh, saved as a PNG.
//
//   node scripts/live-shot.mjs --preflight  (start Chrome and check its DevTools pipe)
//   CHARLIEBOT_ACCESS_KEY=<key> node scripts/live-shot.mjs <base url> <view path> <width> <height> <out file>
//     [<deadline ms>]
//
// <deadline ms> is the time, in epoch milliseconds, by which the capture ends itself (scripts/action-deadline.mjs),
// whatever it is doing then; its reason names the step it was on and the host's load average.
//
// The key travels in the environment: a command line is readable from every process, and the server serves the
// page only to a caller that carries the key. The key reaches the CharlieBot origin only. A script that runs before
// any page script of a document sets the key in that origin's localStorage, where the page's own script reads it,
// and the capture adds it as the Authorization header of each request to that origin. Other origins get no key, and
// no cookie is written: a cookie reaches every port on the host. The page's requests pass the capture form of
// dev/improve/live-read-guard.mjs: a GET or HEAD of any path continues, a CORS preflight continues, and any other
// request is held until the screenshot is taken, then fails. The capture names no path table, so each view a release
// switch captures loads, and a request to another origin loads without the key.
//
// The capture loads the view itself, with the key in place, so its first document is the view's. A document loaded
// before the key is set opens the app's own access-key prompt (`initAuth` in web/static/js/config.js), and a capture
// that photographed it would show a login card for the app. The capture never waits on an earlier document.
//
// It drives Chrome through dev/improve/chrome-pipe.mjs. The emulated viewport is the requested CSS size at device pixel
// ratio 1, so the PNG's pixel
// size must equal it; a capture that came out at another size fails here instead of passing a screenshot the release's
// check would refuse.
//
// Each capture runs under the input profile of its window size, which dev/improve/ux-input-profile.mjs gives: a touch
// size reports touch with no hover, and each desktop size reports a fine pointer that hovers. The profile is applied
// before the view loads and checked on the loaded page. A page that does not take it fails the capture, and no PNG is
// written. The size must be one of the module's WINDOW_SIZES; any other size exits 2 before Chrome starts.
//
// A capture is a picture of the app only when the rendered page shows so: the view must answer 200, the same view must
// answer 401 to a request that carries no key (every page the server renders sits behind its access gate), and the
// page must show neither the access-key login page nor the app's own access-key prompt. Any other page fails the
// capture, and no PNG is written.
//
// Chrome resolves from LIVE_SHOT_CHROME, then the newest Playwright Chromium under ~/.cache/ms-playwright,
// then `chromium`, `chromium-browser` and `google-chrome`.
//
// The capture waits up to 60 s for the page's load event. LIVE_SHOT_LOAD_TIMEOUT_MS sets another limit in whole
// milliseconds; a value that is not one exits 2 before Chrome starts.
//
// LIVE_SHOT_FAIL_ON_PAGE_ERROR=1 fails the capture when the page raises an uncaught script error, for a caller whose
// page must run clean; unset, the capture keeps its picture-only checks.
//
// Failure: the message goes to stderr and the process exits 1, so the capture stage reports the failure. A refused
// input profile names its error class, InputProfileRefused, with the size and both readings. A page whose load event
// does not come in time names how long the capture waited, how many requests were still open and the host's load
// average. A passing capture prints the page's hover and pointer answers on stdout, one line per capture.

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { chromeBinary, launchThrowawayChrome, loadAverage } from '../dev/improve/chrome-pipe.mjs';
import { gateProbeStatus, refuseNonAppPage, renderedPageFacts } from '../dev/improve/live-page-facts.mjs';
import { installCaptureGuard } from '../dev/improve/live-read-guard.mjs';
import {
  applyInputProfile,
  checkInputProfile,
  INPUT_BROWSER_ARGS,
  InputProfileRefused,
  WINDOW_SIZES,
} from '../dev/improve/ux-input-profile.mjs';
import { armDeadline, msUntil, parseDeadline, trackBrowser } from './action-deadline.mjs';

const [baseUrl, view, widthArg, heightArg, outFile, deadlineText] = process.argv.slice(2);
const width = Number(widthArg);
const height = Number(heightArg);
const key = process.env.CHARLIEBOT_ACCESS_KEY || '';
const size = { width, height };
function validateCapture() {
  if (!baseUrl || !view || !Number.isInteger(width) || !Number.isInteger(height) || !outFile) {
    console.error('usage: live-shot.mjs <base url> <view path> <width> <height> <out file> [<deadline ms>]');
    process.exit(2);
  }
  if (!WINDOW_SIZES.some((window) => window.width === width && window.height === height)) {
    const named = WINDOW_SIZES.map((window) => `${window.width}×${window.height}`).join(', ');
    console.error(`live-shot: the window size ${width}×${height} is not one of the window sizes ${named}`);
    process.exit(2);
  }
  if (!key) {
    console.error('live-shot: CHARLIEBOT_ACCESS_KEY is not set');
    process.exit(1);
  }
}
const loadTimeoutText = process.env.LIVE_SHOT_LOAD_TIMEOUT_MS ?? '60000';
if (!/^[1-9][0-9]*$/.test(loadTimeoutText)) {
  console.error(`live-shot: LIVE_SHOT_LOAD_TIMEOUT_MS is '${loadTimeoutText}', not a whole number of milliseconds`);
  process.exit(2);
}
const LOAD_TIMEOUT_MS = Number(loadTimeoutText);
const FAIL_ON_PAGE_ERROR = process.env.LIVE_SHOT_FAIL_ON_PAGE_ERROR === '1';
const DEADLINE = deadlineText === undefined ? undefined : parseDeadline(deadlineText);
// What the capture is doing, which the deadline's reason names.
let step = 'starting Chrome';

function deadlineReason() {
  return `live-shot: ${view} at ${width}×${height}: not captured by the deadline (step: ${step},`
    + ` loadavg ${loadAverage()})`;
}

function findChrome() {
  return chromeBinary(() => (DEADLINE === undefined ? undefined : msUntil(DEADLINE)), deadlineReason);
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function drainPausedRequests(pending) {
  let timeout;
  try {
    const drained = await Promise.race([
      Promise.all(pending).then(() => true),
      new Promise((resolve) => {
        timeout = setTimeout(() => resolve(false), 5000);
      }),
    ]);
    if (!drained) {
      throw new Error(`a paused request did not continue before the page closed (loadavg ${loadAverage()})`);
    }
  } finally {
    clearTimeout(timeout);
  }
}

function launch(binary) {
  return launchThrowawayChrome(binary, {
    profilePrefix: path.join(os.tmpdir(), 'live-shot-'), extraArgs: INPUT_BROWSER_ARGS, output: 'ignore',
    env: process.env, track: trackBrowser,
  });
}

async function capture(browser, url) {
  step = 'opening the tab';
  const { targetId } = await browser.cdp.send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await browser.cdp.send('Target.attachToTarget', { targetId, flatten: true });
  const page = { send: (method, params = {}) => browser.cdp.send(method, params, sessionId) };
  const origin = new URL(baseUrl).origin;
  const loaded = new Set();
  const statuses = new Map();
  const pendingInterceptions = new Set();
  let capturing = true;
  let interceptFailure = null;
  let guard = null;
  browser.cdp.on('Page.lifecycleEvent', (message) => {
    if (message.sessionId === sessionId && message.params.name === 'load') loaded.add(message.params.loaderId);
  });
  browser.cdp.on('Network.responseReceived', (message) => {
    if (message.sessionId === sessionId && message.params.type === 'Document') {
      statuses.set(message.params.loaderId, message.params.response.status);
    }
  });
  // The requests the page started and has not yet finished or failed: a load timeout names how many are open.
  const openRequests = new Set();
  browser.cdp.on('Network.requestWillBeSent', (message) => {
    if (message.sessionId === sessionId) openRequests.add(message.params.requestId);
  });
  const settledRequest = (message) => {
    if (message.sessionId === sessionId) openRequests.delete(message.params.requestId);
  };
  browser.cdp.on('Network.loadingFinished', settledRequest);
  browser.cdp.on('Network.loadingFailed', settledRequest);
  const pageErrors = [];
  browser.cdp.on('Runtime.exceptionThrown', (message) => {
    if (message.sessionId === sessionId) pageErrors.push(message.params.exceptionDetails);
  });
  try {
    await page.send('Page.enable');
    await page.send('Page.setLifecycleEventsEnabled', { enabled: true });
    await page.send('Runtime.enable');
    await page.send('Network.enable');
    guard = await installCaptureGuard(page.send, origin, key);
    browser.cdp.on('Fetch.requestPaused', (message) => {
      if (message.sessionId !== sessionId || !capturing) return;
      const pending = guard.answer(message.params).catch((error) => {
        interceptFailure ??= error;
        console.error(`live-shot: a paused request was not answered: ${error.message}`);
      });
      pendingInterceptions.add(pending);
      pending.finally(() => pendingInterceptions.delete(pending));
    });
    await applyInputProfile(page.send, size);
    step = 'loading the page';
    const { loaderId, errorText } = await page.send('Page.navigate', { url });
    if (errorText) throw new Error(`the navigation failed: ${errorText}`);
    const started = Date.now();
    while (!loaded.has(loaderId)) {
      if (Date.now() - started > LOAD_TIMEOUT_MS) {
        const waited = ((Date.now() - started) / 1000).toFixed(1);
        const open = openRequests.size;
        const noun = open === 1 ? 'request' : 'requests';
        throw new Error(
          `the page never finished loading: waited ${waited} s, with ${open} ${noun} still open`
            + ` (loadavg ${loadAverage()})`,
        );
      }
      await sleep(50);
    }
    step = 'checking and capturing the loaded page';
    await sleep(1000);
    const gateStatus = await gateProbeStatus(url);
    refuseNonAppPage(statuses.get(loaderId), await renderedPageFacts(page.send), gateStatus);
    if (FAIL_ON_PAGE_ERROR && pageErrors.length > 0) {
      const first = pageErrors[0];
      const detail = first?.exception?.description ?? first?.text ?? 'unknown error';
      throw new Error(`the page raised an uncaught script error: ${String(detail).split('\n')[0]}`);
    }
    const readings = await checkInputProfile(page.send, size);
    const { data } = await page.send('Page.captureScreenshot', { format: 'png' });
    return { png: Buffer.from(data, 'base64'), readings };
  } finally {
    capturing = false;
    // The writes the page tried stay held until here, so the screenshot shows the page with no failed request. They
    // fail now, and the server still receives none of them.
    if (guard) await guard.release();
    await drainPausedRequests(pendingInterceptions);
    await browser.cdp.send('Target.closeTarget', { targetId });
    if (interceptFailure) throw interceptFailure;
  }
}

/// The IHDR width and height of a PNG buffer.
function pngSize(buffer) {
  const signature = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  if (!buffer.subarray(0, 8).equals(signature) || buffer.subarray(12, 16).toString('latin1') !== 'IHDR') {
    throw new Error('the browser returned no PNG capture');
  }
  return { width: buffer.readUInt32BE(16), height: buffer.readUInt32BE(20) };
}

if (baseUrl === '--preflight' && process.argv.length === 3) {
  const probe = await launch(findChrome());
  await probe.close();
  process.exit(0);
}

validateCapture();
const disarm = DEADLINE === undefined ? () => {} : armDeadline(DEADLINE, () => console.error(deadlineReason()));
const browser = await launch(findChrome());
try {
  const { png, readings } = await capture(browser, `${baseUrl}${view}`);
  const size = pngSize(png);
  if (size.width !== width || size.height !== height) {
    throw new Error(`the capture is ${size.width}×${size.height}, not the requested ${width}×${height} at device pixel ratio 1`);
  }
  fs.mkdirSync(path.dirname(outFile), { recursive: true });
  fs.writeFileSync(outFile, png);
  const answers = Object.entries(readings).map(([query, value]) => `${query} ${value}`).join(', ');
  console.log(`live-shot: ${view} at ${width}×${height}: the input profile passed: ${answers}`);
} catch (error) {
  const reason = error instanceof InputProfileRefused ? `${error.name}: ${error.message}` : error.message;
  console.error(`live-shot: ${view} at ${width}×${height}: ${reason}`);
  process.exitCode = 1;
} finally {
  disarm();
  await browser.close();
}
