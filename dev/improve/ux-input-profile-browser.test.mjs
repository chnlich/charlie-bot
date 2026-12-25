// Tests of the improve-ux input profile in the pinned Chrome. Each case starts the browser that IMPROVE_BROWSER names,
// with INPUT_BROWSER_ARGS, and drives one chain of the window sizes on one page. The fake-page cases are in
// ux-input-profile.test.mjs. ci.yml's node-integration-support job runs this file with the pinned Chrome installed, and the build
// host runs it through dev/remote-run/run.sh with IMPROVE_BROWSER set to its pinned Chrome.

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import {
  applyInputProfile,
  checkInputProfile,
  INPUT_BROWSER_ARGS,
  WINDOW_SIZES,
} from './ux-input-profile.mjs';
import { EXPECTED, sizeKey } from './ux-input-profile-expected.mjs';

// Each case drives one chain of sizes on one page in the driver's order: the first size's profile, the navigation,
// then each later size's profile followed by its check. Run them where the pinned build is installed:
//   IMPROVE_BROWSER=<pinned Chrome> node --test dev/improve/ux-input-profile-browser.test.mjs

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const LOAD_WAIT_MS = 20000;

function requirePinnedBrowser() {
  const browserPath = process.env.IMPROVE_BROWSER;
  if (!browserPath || !fs.existsSync(browserPath)) {
    throw new Error(`IMPROVE_BROWSER must name the pinned Chrome; it names ${browserPath || 'nothing'}`);
  }
  return browserPath;
}

// Read at load: without the pinned Chrome the file throws here, before any case starts, so no case runs or passes.
const PINNED_BROWSER = requirePinnedBrowser();

// The four input-mode transitions as chains that one page takes in turn: desktop to desktop; desktop to touch, then
// touch to touch; and touch to desktop, which reloads the page. Every size of the list is in a chain, and each chain
// starts at a desktop size or a touch size. Every order of the list would grow factorially with its size count.
const DESKTOP_SIZES = WINDOW_SIZES.filter((size) => !size.touch);
const TOUCH_SIZES = WINDOW_SIZES.filter((size) => size.touch);
const CHAINS = [
  DESKTOP_SIZES,
  [DESKTOP_SIZES[0], ...TOUCH_SIZES],
  [TOUCH_SIZES[0], DESKTOP_SIZES[0]],
];

// A CDP session over the browser's pipes. Each message ends with a NUL byte, as the driver's session reads them.
class PipeCdp {
  constructor(writable, readable) {
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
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
        const listener = this.listeners.get(message.method);
        if (listener) listener(message);
        continue;
      }
      const waiter = this.pending.get(message.id);
      this.pending.delete(message.id);
      if (message.error) waiter.reject(new Error(`${waiter.method}: ${message.error.message}`));
      else waiter.resolve(message.result || {});
    }
  }

  send(method, params = {}, sessionId = undefined) {
    const id = this.nextId;
    this.nextId += 1;
    const message = sessionId ? { id, method, params, sessionId } : { id, method, params };
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method });
      this.writable.write(`${JSON.stringify(message)}\0`);
    });
  }
}

// Starts the pinned Chrome and one page, and returns the page's send, a navigation to URL and a close.
async function openPage(browserPath, url) {
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'ux-input-profile-'));
  const child = spawn(browserPath, [
    '--headless=new', '--no-sandbox', '--disable-gpu', '--no-first-run', '--no-default-browser-check',
    ...INPUT_BROWSER_ARGS, `--user-data-dir=${profile}`, '--remote-debugging-pipe', 'about:blank',
  ], { detached: true, stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe'] });
  const exited = new Promise((resolve) => {
    child.once('exit', resolve);
    child.once('error', resolve);
  });
  const cdp = new PipeCdp(child.stdio[3], child.stdio[4]);
  await cdp.send('Browser.getVersion');
  const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });
  const send = (method, params = {}) => cdp.send(method, params, sessionId);
  const loaded = new Set();
  cdp.listeners.set('Page.lifecycleEvent', (message) => {
    if (message.sessionId === sessionId && message.params.name === 'load') loaded.add(message.params.loaderId);
  });
  await send('Page.enable');
  await send('Page.setLifecycleEventsEnabled', { enabled: true });
  await send('Runtime.enable');
  return {
    send,
    async navigate() {
      const navigation = await send('Page.navigate', { url });
      if (navigation.errorText) throw new Error(`navigation to ${url} failed: ${navigation.errorText}`);
      const deadline = Date.now() + LOAD_WAIT_MS;
      while (!loaded.has(navigation.loaderId)) {
        if (Date.now() > deadline) throw new Error(`${url} did not finish loading`);
        await sleep(50);
      }
    },
    async close() {
      try { process.kill(-child.pid, 'SIGTERM'); } catch (error) { if (error.code !== 'ESRCH') throw error; }
      await Promise.race([exited, sleep(5000)]);
      try { process.kill(-child.pid, 'SIGKILL'); } catch (error) { if (error.code !== 'ESRCH') throw error; }
      cdp.writable.destroy();
      fs.rmSync(profile, { recursive: true, force: true });
    },
  };
}

for (const chain of CHAINS) {
  test(`the input profile takes effect at each size in the chain ${chain.map(sizeKey).join(' -> ')}`, {
    timeout: 120000,
  }, async () => {
    const server = http.createServer((request, response) => {
      response.writeHead(200, { 'content-type': 'text/html' });
      response.end('<!doctype html><title>input profile</title><p>input profile</p>');
    });
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    const page = await openPage(PINNED_BROWSER, `http://127.0.0.1:${server.address().port}/`);
    try {
      await applyInputProfile(page.send, chain[0]);
      await page.navigate();
      for (const [index, size] of chain.entries()) {
        if (index > 0) await applyInputProfile(page.send, size);
        assert.deepEqual(await checkInputProfile(page.send, size), EXPECTED.get(sizeKey(size)), sizeKey(size));
      }
    } finally {
      await page.close();
      server.close();
    }
  });
}
