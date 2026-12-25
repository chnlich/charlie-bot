// What an open page sees while its server is replaced, in the old form (stop, then start) and the new form (a holder
// keeps the port while the server restarts, scripts/switch/holder.sh).
//
//   node dev/poor-network/switch-gap.mjs <dir with charliebot-server, charliebot, mock-home> <out dir> [gap seconds]
//
// Each form runs on its own synthetic home and Chrome. A tab is open in the middle of a long chat with unsent text.
// During the gap it types more, sends the message, opens another session and returns; a second tab loads the page.
// It writes <out dir>/<form>.json and screenshots before, during and after the gap. It runs on a build host: it starts
// and signals its own server.

import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';

import {LOGIN_COOKIE_NAME, loginCookieValue} from '../../scripts/login_cookie.js';
import { CdpConnection, Page } from './chrome.mjs';
import { chromeBinary } from './chrome-binary.mjs';
import { pageAccessScript } from './page-access.mjs';
import { pollFor, sleep } from './tabs.mjs';

const [binDir, outDir, gapSeconds = '7'] = process.argv.slice(2);
const repoRoot = path.resolve(path.dirname(new URL(import.meta.url).pathname), '../..');
const KEY = 'switch-gap-key';
const GAP_MS = Number(gapSeconds) * 1000;
const DRAFT = 'unsent draft typed before the gap';
const DURING = ', and more typed during it';

const freePort = () => new Promise((resolve) => {
  const probe = net.createServer().listen(0, '127.0.0.1', () => {
    const { port } = probe.address();
    probe.close(() => resolve(port));
  });
});

async function waitText(file, pattern, ms) {
  const found = await pollFor(async () => fs.existsSync(file) && pattern.test(fs.readFileSync(file, 'utf8')), ms);
  if (!found) throw new Error(`${file} never held ${pattern}: ${fs.readFileSync(file, "utf8").slice(-1500)}`);
}

function makeHome(root, port) {
  const home = path.join(root, 'home');
  fs.mkdirSync(home);
  const generated = spawnSync(path.join(binDir, 'mock-home'),
    ['generate', path.join(home, 'sessions'), '--sessions', '8', '--shape', 'view'], { encoding: 'utf8' });
  if (generated.status !== 0) throw new Error(generated.stderr);
  fs.writeFileSync(path.join(home, 'config.yaml'), `server:
  host: 127.0.0.1
  port: ${port}
  session_memory_max_mb: 0
  session_swap_max_mb: 0
  session_tasks_max: 0
  min_free_disk_gib: 0
  enable_local_work_guard: false
backends:
  options:
    - id: charlie-code-bench
      label: Bench endpoint
      type: charlie-code
      model: bench/stub
      prompt_overlay: none
      api_base: http://127.0.0.1:9/v1
  calls:
    new_session: charlie-code-bench
    probe: charlie-code-bench
`);
  fs.writeFileSync(path.join(home, 'credentials.yaml'), `charliebot:\n  access_key: ${KEY}\n`, { mode: 0o600 });
  return home;
}

function launch(command, args, env, log) {
  const out = fs.openSync(log, 'a');
  const child = spawn(command, args, { cwd: repoRoot, env, stdio: ['ignore', out, out] });
  fs.closeSync(out);
  return child;
}

const exited = (child) => new Promise((resolve) => {
  if (child.exitCode !== null || child.signalCode !== null) resolve();
  else child.once('exit', resolve);
});

async function openTab(cdp, origin, url, events, name, newTarget) {
  const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank', newWindow: newTarget });
  const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });
  const page = new Page(cdp, sessionId, targetId);
  const urls = new Map();
  cdp.onMessage((message) => {
    if (message.sessionId !== sessionId) return;
    const { method, params } = message;
    const at = Date.now();
    if (method === 'Network.requestWillBeSent') {
      urls.set(params.requestId, `${params.request.method} ${params.request.url.replace(origin, '')}`);
      events.push({ tab: name, at, kind: 'request', id: params.requestId, url: urls.get(params.requestId) });
    } else if (method === 'Network.responseReceived') {
      events.push({ tab: name, at, kind: 'response', id: params.requestId, status: params.response.status });
    } else if (method === 'Network.loadingFailed') {
      events.push({ tab: name, at, kind: 'failed', id: params.requestId, error: params.errorText });
    } else if (method === 'Network.webSocketCreated') {
      events.push({ tab: name, at, kind: 'socket', id: params.requestId });
    } else if (method === 'Network.webSocketClosed') {
      events.push({ tab: name, at, kind: 'socket-closed', id: params.requestId });
    } else if (method === 'Network.webSocketFrameReceived') {
      events.push({ tab: name, at, kind: 'frame', id: params.requestId });
    }
  });
  await page.send('Page.enable');
  await page.send('Network.enable');
  await page.send('Runtime.enable');
  await page.send('Page.addScriptToEvaluateOnNewDocument', { source: pageAccessScript(KEY) });
  page.send('Page.navigate', { url: origin + url }).catch((error) => console.warn(`${name}: ${error.message}`));
  return page;
}

// A read of a tab that may not answer while its page waits for the server.
const bounded = (read, ms = 1500) => Promise.race([read.catch((error) => error.message), sleep(ms).then(() => 'no answer')]);

async function shot(page, file) {
  const { data } = await page.send('Page.captureScreenshot', { format: 'png' });
  fs.writeFileSync(file, Buffer.from(data, 'base64'));
}

// What the page shows: the scroll offset of the chat, the draft, and every visible line that reads as a problem.
const STATE = `(() => {
  const list = document.getElementById('messages');
  const scroller = [list, ...(function* up(n) { while (n && (n = n.parentElement)) yield n; })(list)]
    .find((node) => node && node.scrollHeight > node.clientHeight + 4 && /auto|scroll/.test(getComputedStyle(node).overflowY));
  const banners = [...new Set(document.body.innerText.split('\\n')
    .filter((line) => /fail|error|offline|reconnect|disconnect|unavailable|retry|updat|restart/i.test(line))
    .map((line) => line.trim().slice(0, 160)))];
  return {
    scrollTop: scroller ? Math.round(scroller.scrollTop) : null,
    scrollHeight: scroller ? scroller.scrollHeight : null,
    draft: document.getElementById('msg-input')?.value ?? null,
    banners,
    session: new URL(location.href).searchParams.get('session'),
    ready: document.readyState,
    messages: list ? list.innerText.length : 0,
  };
})()`;

const loaded = (page) => pollFor(async () => page.evaluate(
  "document.readyState === 'complete' && !!document.getElementById('msg-input') && " +
  "(document.getElementById('messages')?.innerText.length ?? 0) > 200").catch(() => false), 60000);

async function run(form) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), `gap-${form}-`));
  const port = await freePort();
  const home = makeHome(root, port);
  const replies = path.join(root, 'replies');
  spawnSync('node', [path.join(repoRoot, 'dev/poor-network/reply.mjs'), replies], { stdio: 'inherit' });
  fs.writeFileSync(path.join(replies, 'next'), '0');
  const env = {
    PATH: `${path.join(repoRoot, 'dev/poor-network/stub')}:/usr/bin:/bin`,
    HOME: root, CHARLIEBOT_HOME: home, CHARLIEBOT_REPO_ROOT: repoRoot, POOR_NETWORK_REPLY_DIR: replies,
  };
  const serverBin = path.join(binDir, 'charliebot-server');
  const log = path.join(root, 'server.log');
  let server = launch(serverBin, [], env, log);
  await waitText(log, /server_ready/, 60000);

  const chromeLog = fs.openSync(path.join(root, 'chrome.log'), 'a');
  const chrome = spawn(chromeBinary(), ['--headless=new', '--no-sandbox', '--disable-gpu', '--no-first-run',
    '--window-size=1440,900', `--user-data-dir=${path.join(root, 'chrome')}`, '--remote-debugging-pipe', 'about:blank'],
  { stdio: ['ignore', chromeLog, chromeLog, 'pipe', 'pipe'] });
  const cdp = new CdpConnection(chrome.stdio[3], chrome.stdio[4]);
  const origin = `http://127.0.0.1:${port}`;
  const manifest = JSON.parse(fs.readFileSync(path.join(home, 'sessions/manifest.json'), 'utf8'));
  const [long, other] = [...manifest.sessions].sort((a, b) => b.event_log_bytes - a.event_log_bytes);
  const cookie = { name: LOGIN_COOKIE_NAME, value: loginCookieValue(KEY), url: origin, httpOnly: true };
  await cdp.send('Storage.setCookies', { cookies: [cookie] });

  const events = [];
  const record = { form, gapSeconds: GAP_MS / 1000 };
  const tab = await openTab(cdp, origin, `/?session=${long.id}`, events, 'open tab', false);
  await loaded(tab);
  await sleep(3000);
  // The middle of the chat, then the draft.
  await tab.evaluate(`(() => {
    const list = document.getElementById('messages');
    for (let node = list; node; node = node.parentElement) {
      if (node.scrollHeight > node.clientHeight + 4) { node.scrollTop = Math.floor(node.scrollHeight / 2); return true; }
    }
    return false;
  })()`);
  const type = (text) => tab.evaluate(`(() => {
    const input = document.getElementById('msg-input');
    input.focus();
    const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set;
    setter.call(input, input.value + ${JSON.stringify(text)});
    input.dispatchEvent(new Event('input', { bubbles: true }));
    return true;
  })()`);
  await type(DRAFT);
  await sleep(1000);
  const idle = await openTab(cdp, origin, `/?session=${long.id}`, events, 'idle tab', true);
  await loaded(idle);
  await sleep(3000);
  await idle.evaluate(`(() => {
    for (let node = document.getElementById('messages'); node; node = node.parentElement) {
      if (node.scrollHeight > node.clientHeight + 4) { node.scrollTop = Math.floor(node.scrollHeight / 2); return true; }
    }
    return false;
  })()`);
  await sleep(1000);
  record.idleBefore = await idle.evaluate(STATE);
  await shot(idle, path.join(outDir, `${form}-idle-before.png`));
  record.before = await tab.evaluate(STATE);
  await shot(tab, path.join(outDir, `${form}-before.png`));

  // The replacement. The new form holds the port from right before the SIGTERM, as scripts/switch-server.sh does.
  let holder = null;
  const socket = path.join(home, 'state/listener_handoff.sock');
  if (form === 'new') {
    const holderLog = path.join(root, 'holder.log');
    holder = launch(path.join(binDir, 'charliebot'), ['switch-helper', 'hold-listener', home, socket, '90'], env, holderLog);
    await waitText(holderLog, /holding /, 5000);
  }
  record.sigtermAt = Date.now();
  server.kill('SIGTERM');
  await exited(server);
  record.stoppedAt = Date.now();

  const duringGap = (async () => {
    await sleep(1000);
    await type(DURING);
    record.typedDraft = (await tab.evaluate(STATE)).draft;
    record.sentAt = Date.now();
    await tab.evaluate("document.getElementById('send-btn').click()");
    await sleep(1000);
    record.afterSend = await tab.evaluate(STATE);
    const second = await openTab(cdp, origin, `/?session=${long.id}`, events, 'second tab', true);
    await sleep(1000);
    record.otherOpenedAt = Date.now();
    await tab.evaluate(`(document.querySelector('a[href*="${other.id}"], [data-session-id="${other.id}"]'))?.click()`);
    await sleep(1000);
    record.during = await bounded(tab.evaluate(STATE));
    record.duringAt = Date.now();
    await bounded(shot(tab, path.join(outDir, `${form}-during.png`)));
    record.secondDuring = await bounded(second.evaluate(STATE));
    await bounded(shot(second, path.join(outDir, `${form}-during-second-tab.png`)));
    record.idleDuring = await bounded(idle.evaluate(STATE));
    await bounded(shot(idle, path.join(outDir, `${form}-idle-during.png`)));
    return second;
  })();

  await sleep(GAP_MS);
  const nextLog = path.join(root, 'server2.log');
  server = form === 'new'
    ? launch(path.join(binDir, 'charliebot'), ['switch-helper', 'take-listener', socket, '--', serverBin], env, nextLog)
    : launch(serverBin, [], env, nextLog);
  await waitText(nextLog, /server_ready/, 60000);
  record.readyAt = Date.now();
  // A new event after the restart: a message from another client, and when the idle tab shows it.
  const probe = 'probe sent after the restart';
  const posted = await fetch(`${origin}/api/chat/${long.id}/message`, {
    method: 'POST', headers: { Authorization: `Bearer ${KEY}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ content: probe, request_id: 'switch-gap-probe' }),
  });
  const shown = await pollFor(() => idle.evaluate(
    `document.getElementById('messages')?.innerText.includes(${JSON.stringify(probe)})`), 90000);
  record.probe = { status: posted.status, shownMs: shown ? Date.now() - record.readyAt : null };
  const second = await duringGap;
  await sleep(10000);
  record.otherView = await tab.evaluate(STATE);
  await tab.evaluate(`(document.querySelector('a[href*="${long.id}"], [data-session-id="${long.id}"]'))?.click()`);
  await sleep(5000);
  record.after = await tab.evaluate(STATE);
  record.idleAfter = await idle.evaluate(STATE);
  await shot(idle, path.join(outDir, `${form}-idle-after.png`));
  await shot(tab, path.join(outDir, `${form}-after.png`));
  record.secondAfter = await second.evaluate(STATE).catch((error) => error.message);
  await shot(second, path.join(outDir, `${form}-after-second-tab.png`)).catch(() => {});
  record.holderLog = holder ? fs.readFileSync(path.join(root, 'holder.log'), 'utf8') : null;
  record.messageStored = fs.readFileSync(path.join(home, 'sessions', long.id, 'data/chat_events.jsonl'), 'utf8')
    .includes(DURING.trim());

  // Every request from the SIGTERM to 5 s after readiness, with its outcome and time.
  const requests = new Map();
  for (const event of events) {
    const key = `${event.tab}:${event.id}`;
    if (event.kind === 'request' && event.at >= record.sigtermAt && event.at <= record.readyAt + 5000) {
      requests.set(key, { tab: event.tab, url: event.url, at: event.at - record.sigtermAt });
    } else if (requests.has(key) && (event.kind === 'response' || event.kind === 'failed')) {
      Object.assign(requests.get(key), {
        result: event.kind === 'response' ? event.status : event.error,
        ms: event.at - record.sigtermAt - requests.get(key).at,
      });
    }
  }
  record.requests = [...requests.values()];
  const frame = events.find((e) => e.kind === 'frame' && e.tab === 'open tab' && e.at > record.stoppedAt);
  record.firstFrameAfterReadyMs = frame ? frame.at - record.readyAt : null;
  record.readyMs = record.readyAt - record.sigtermAt;

  server.kill('SIGTERM');
  await exited(server);
  holder?.kill();
  cdp.beginTeardown();
  chrome.kill('SIGKILL');
  await exited(chrome);
  fs.writeFileSync(path.join(outDir, `${form}.json`), JSON.stringify(record, null, 2));
}

fs.mkdirSync(outDir, { recursive: true });
for (const form of ['old', 'new']) {
  await run(form);
}
