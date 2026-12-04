// The request order of one page load on one serve side of round 20261203T1340Z.
//
//   CHARLIEBOT_SERVE_AUTH_HEADER='Authorization: Bearer <key>' IMPROVE_KIT_DIR=<kit> IMPROVE_BROWSER=<chrome> \
//     node capture-requests.mjs <serve url> <view path> <out file>
//
// The round's Chrome loads the view on the serve trial directly, with no link shaping, and records each same-origin GET
// the page sends from navigation start until 4 s after the load event (WINDOW_AFTER_LOAD_S). The list holds the
// document, the page's GET API responses and its static files, in the order the browser asked for them, with one entry
// per URL. pageloads.mjs counts that list's requests in Chromium behind the shaping link. The desktop input profile's
// launch arguments come from the kit's dev/improve/ux-input-profile.mjs, as the screenshot driver uses them.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

// The window of a load: the requests sent up to this many seconds after the load event.
const WINDOW_AFTER_LOAD_S = 4.0;

// The requests of one load's window, in the order they were sent. Each entry is a DevTools request record with `url`
// and `timestamp` in seconds, and `loadAt` is the load event's timestamp on the same clock. The result has favicons
// dropped and one entry per URL, the URL's first request in the window.
export function windowRequests(entries, loadAt) {
  const seen = new Set();
  return entries
    .filter((entry) => entry.timestamp <= loadAt + WINDOW_AFTER_LOAD_S)
    .filter((entry) => !new URL(entry.url).pathname.endsWith('/favicon.ico'))
    .sort((a, b) => a.timestamp - b.timestamp)
    .filter((entry) => {
      if (seen.has(entry.url)) return false;
      seen.add(entry.url);
      return true;
    });
}

// The DevTools protocol over the pipe: one JSON message per NUL-terminated frame in each direction.
class Cdp {
  constructor(writable, readable) {
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
    this.buffer = '';
    this.writable = writable;
    readable.setEncoding('utf8');
    readable.on('data', (chunk) => {
      this.buffer += chunk;
      for (;;) {
        const end = this.buffer.indexOf('\0');
        if (end < 0) return;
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
    });
  }
  send(method, params = {}, sessionId = undefined) {
    const id = this.nextId++;
    const message = sessionId ? { id, method, params, sessionId } : { id, method, params };
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method });
      this.writable.write(`${JSON.stringify(message)}\0`);
    });
  }
  on(method, listener) {
    this.listeners.set(method, listener);
  }
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function launch(chrome, inputArgs) {
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'capture-requests-'));
  const child = spawn(chrome, [
    '--headless=new', '--no-sandbox', '--disable-gpu', '--no-first-run',
    '--no-default-browser-check', '--disable-background-networking', '--disable-component-update', '--disable-sync',
    '--metrics-recording-only', '--password-store=basic', '--use-mock-keychain',
    ...inputArgs,
    `--user-data-dir=${profile}`, '--remote-debugging-pipe', 'about:blank',
  ], { detached: true, stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe'] });
  child.stdio[3].on('error', () => {});
  child.stdio[4].on('error', () => {});
  const exited = new Promise((resolve) => {
    child.once('exit', resolve);
    child.once('error', resolve);
  });
  const cdp = new Cdp(child.stdio[3], child.stdio[4]);
  const failed = new Promise((_, reject) => {
    child.once('exit', (code, signal) => {
      reject(new Error(`the browser exited (${code ?? signal}) before its pipe answered`));
    });
  });
  failed.catch(() => {});
  await Promise.race([cdp.send('Browser.getVersion'), failed]);
  return {
    cdp,
    async close() {
      try {
        process.kill(-child.pid, 'SIGKILL');
      } catch (error) {
        if (error.code !== 'ESRCH') throw error;
      }
      await exited;
      cdp.writable.destroy();
      fs.rmSync(profile, { recursive: true, force: true });
    },
  };
}

async function main() {
  const [serveUrl, view, outFile] = process.argv.slice(2);
  if (!serveUrl || !view || !outFile) {
    console.error('usage: capture-requests.mjs <serve url> <view path> <out file>');
    process.exit(2);
  }
  const kitDir = process.env.IMPROVE_KIT_DIR || '';
  const chrome = process.env.IMPROVE_BROWSER || '';
  const authHeader = process.env.CHARLIEBOT_SERVE_AUTH_HEADER || '';
  if (!kitDir || !chrome || !authHeader) {
    console.error('capture-requests: IMPROVE_KIT_DIR, IMPROVE_BROWSER and CHARLIEBOT_SERVE_AUTH_HEADER must be set');
    process.exit(2);
  }
  const profileModule = pathToFileURL(path.join(kitDir, 'dev/improve/ux-input-profile.mjs')).href;
  const { INPUT_BROWSER_ARGS } = await import(profileModule);
  const key = authHeader.replace(/^Authorization:\s*Bearer\s+/i, '').trim();
  const origin = new URL(serveUrl).origin;
  const url = new URL(view, serveUrl).href;

  const browser = await launch(chrome, INPUT_BROWSER_ARGS);
  try {
    const requests = [];
    let loadAt = null;
    browser.cdp.on('Network.requestWillBeSent', (message) => {
      const { requestId, request, timestamp, type } = message.params;
      if (request.method !== 'GET' || !request.url.startsWith(`${origin}/`)) return;
      requests.push({ requestId, url: request.url, type: type ?? 'Other', timestamp });
    });
    browser.cdp.on('Page.loadEventFired', (message) => {
      loadAt = message.params.timestamp;
    });

    const { targetId } = await browser.cdp.send('Target.createTarget', { url: 'about:blank' });
    const { sessionId } = await browser.cdp.send('Target.attachToTarget', { targetId, flatten: true });
    const page = (method, params) => browser.cdp.send(method, params, sessionId);
    await page('Page.enable');
    await page('Network.enable');
    await page('Network.setExtraHTTPHeaders', { headers: { Authorization: `Bearer ${key}` } });
    await page('Page.addScriptToEvaluateOnNewDocument', {
      source: `if (location.origin === ${JSON.stringify(origin)}) ` +
        `localStorage.setItem('charliebot_access_key', ${JSON.stringify(key)});`,
    });
    const navigation = await page('Page.navigate', { url });
    if (navigation.errorText) throw new Error(`the navigation to ${url} failed: ${navigation.errorText}`);

    const deadline = Date.now() + 120000;
    while (loadAt === null) {
      if (Date.now() > deadline) throw new Error(`the load event of ${view} did not fire within 120 s`);
      await sleep(50);
    }
    await sleep(WINDOW_AFTER_LOAD_S * 1000);

    const inWindow = windowRequests(requests, loadAt);
    if (inWindow.length === 0 || new URL(inWindow[0].url).href !== url) {
      throw new Error(`the first request of ${view} is not the document: ${JSON.stringify(inWindow[0])}`);
    }
    const first = inWindow[0].timestamp;
    const result = {
      view,
      url,
      load_event_after_first_request_ms: Math.round((loadAt - first) * 1000),
      requests: inWindow.map((entry) => ({
        path: new URL(entry.url).pathname + new URL(entry.url).search,
        type: entry.type,
        t_ms: Math.round((entry.timestamp - first) * 1000),
      })),
    };
    fs.writeFileSync(outFile, `${JSON.stringify(result, null, 2)}\n`);
    console.log(`CAPTURE ${view} requests=${result.requests.length} ` +
      `load_ms=${result.load_event_after_first_request_ms}`);
  } finally {
    await browser.close();
  }
}

if (process.argv[1] && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await main();
}
