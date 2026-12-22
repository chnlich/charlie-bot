#!/usr/bin/env node
// DOM-level check of the new-since marker against a running server: opens a session the way the page does and
// reports the marker rows the engine drew ([data-new-since] divider/mark), the divider label text, and where the
// divider sits relative to the viewport. screenshots.mjs uses the same open path for captures.
//
//   CHARLIEBOT_TEST_CHROME_BIN=<chrome> CHARLIEBOT_ACCESS_KEY=<key> \
//     node dom-check.mjs <base url> <session id> [width height] [out.png]
//
// Prints one JSON object: {divider: bool, label, mark: bool, dividerTop, viewportHeight, scrollY}. With out.png the
// capture waits for the marker (or the message list, when the session has no position) and writes a screenshot.

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import {installAccessKey} from '../improve/live-read-guard.mjs';
import windowSizes from '../window-sizes.json' with { type: 'json' };

const require = createRequire(import.meta.url);
const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const {launchChrome, stopChrome} = require(path.join(repo, 'web/tests/lib/browser_driver.js'));

const [base, sessionId, widthArg, heightArg, outPng] = process.argv.slice(2);
if (!base || !sessionId) {
  console.error('usage: dom-check.mjs <base url> <session id> [width height] [out.png]');
  process.exit(2);
}
const width = Number(widthArg || 1280);
const height = Number(heightArg || 800);
const key = process.env.CHARLIEBOT_ACCESS_KEY || '';
if (!key) {
  console.error('CHARLIEBOT_ACCESS_KEY is not set');
  process.exit(2);
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'nsr-dom-'));
const chrome = await launchChrome(profileDir, `${width},${height}`);

const PROBE = `(() => {
  const divider = document.querySelector('[data-new-since="divider"]');
  const mark = document.querySelector('[data-new-since="mark"]');
  const label = divider ? divider.querySelector('.new-since-label') : null;
  const rect = divider ? divider.getBoundingClientRect() : null;
  return {
    divider: Boolean(divider),
    label: label ? label.textContent : null,
    mark: Boolean(mark),
    markTitle: mark ? mark.getAttribute('title') : null,
    dividerTop: rect ? Math.round(rect.top) : null,
    viewportHeight: window.innerHeight,
    scrollY: Math.round(window.scrollY),
    messages: document.querySelectorAll('#messages .msg, #messages [data-event-index]').length,
  };
})()`;

try {
  const target = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId: sid} = await chrome.cdp.send('Target.attachToTarget', {targetId: target.targetId, flatten: true});
  const send = (method, params = {}) => chrome.cdp.send(method, params, sid);
  await send('Page.enable');
  await send('Runtime.enable');
  // The key reaches the server on every request to its origin, the way live-shot's capture installs it.
  const origin = new URL(base).origin;
  const access = await installAccessKey(send, origin, key);
  chrome.cdp.onMessage((message) => {
    if (message.method === 'Fetch.requestPaused' && message.sessionId === sid) {
      access.answer(message.params).catch(() => {});
    }
  });
  // The size's input profile, the same one live-shot applies: a touch size reports touch with no hover.
  const sized = windowSizes.find((entry) => entry.width === width && entry.height === height);
  const touch = sized ? sized.touch : width < 600;
  await send('Emulation.setDeviceMetricsOverride', {
    width, height, deviceScaleFactor: 1, mobile: touch,
  });
  if (touch) await send('Emulation.setTouchEmulationEnabled', {enabled: true, maxTouchPoints: 5});
  const loaded = new Promise((resolve) => {
    chrome.cdp.onMessage((message) => {
      if (message.method === 'Page.loadEventFired' && message.sessionId === sid) resolve();
    });
  });
  await send('Page.navigate', {url: `${base}/?session=${sessionId}`});
  await Promise.race([loaded, sleep(15000)]);
  // Wait for the turn engine to mount and the marker sync to run: the message list fills first, then the marker
  // row (when the session has a read position) or one quiet interval with none.
  let last = null;
  let value = null;
  const deadline = Date.now() + 30000;
  let quietSince = null;
  while (Date.now() < deadline) {
    await sleep(400);
    last = await send('Runtime.evaluate', {expression: PROBE, returnByValue: true});
    value = last.result?.value;
    if (!value || value.messages === 0) {
      quietSince = null;
      continue;
    }
    if (value.divider || value.mark) break;
    quietSince ??= Date.now();
    if (Date.now() - quietSince > 4000) break;
  }
  // Let the scroll-to-divider settle and the prerender slices draw before the capture.
  await sleep(1200);
  last = await send('Runtime.evaluate', {expression: PROBE, returnByValue: true});
  value = last.result?.value ?? value;
  if (outPng) {
    const {data} = await send('Page.captureScreenshot', {format: 'png'});
    fs.writeFileSync(outPng, Buffer.from(data, 'base64'));
  }
  console.log(JSON.stringify(value ?? last, null, 2));
} finally {
  await stopChrome(chrome).catch(() => {});
  fs.rmSync(profileDir, {recursive: true, force: true});
}
