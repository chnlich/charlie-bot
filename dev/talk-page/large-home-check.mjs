// ---------------------------------------------------------------------------
// The talk tab, the home page and the chat page in a headless Chrome, against a CharlieBot server on a synthetic home
// with about 150 open sessions and long histories. Each page opens once: its load time, its console errors, and what it
// shows. The talk tab is opened but never started, so it mints no voice token and spends nothing. The chat check opens
// one long session, confirms its history renders and its composer is enabled, and sends one message. The message POST
// is answered by the network layer, not the server: a real send starts an agent run on this home's backends. The
// page's send path runs unchanged; the server's own send path is not exercised here.
//
// Usage: CHARLIEBOT_TEST_CHROME_BIN=<chrome> TALK_ACCESS_KEY=<the server home's access key> \
//   CHECK_CHAT_SESSION=<id of the session with the longest history> \
//   node dev/talk-page/large-home-check.mjs <server-base-url> <out-dir>
// Exit 0 when every check passes. The results are written to <out-dir>/large-home.json.
// ---------------------------------------------------------------------------
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';

const require = createRequire(import.meta.url);
const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const {launchChrome, stopChrome} = require(path.join(repo, 'web/tests/lib/browser_driver.js'));
const {Page} = await import(path.join(repo, 'dev/poor-network/chrome.mjs'));

const [base, outDir] = process.argv.slice(2);
if (!base || !outDir) throw new Error('usage: large-home-check.mjs <server-base-url> <out-dir>');
const ACCESS_KEY = process.env.TALK_ACCESS_KEY;
if (!ACCESS_KEY) throw new Error('TALK_ACCESS_KEY must hold the access key of the server home');
// The long session is named by the run's environment, not by this file, so no session id lives in the repository.
const CHAT_SESSION = process.env.CHECK_CHAT_SESSION;
if (!CHAT_SESSION) throw new Error('CHECK_CHAT_SESSION must name the session with the longest history');
fs.mkdirSync(outDir, {recursive: true});

const PHONE = {width: 411, height: 830};
const DESKTOP = {width: 1280, height: 900};
const checks = [];
const pages = [];
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function check(name, ok, detail = '') {
  checks.push({name, ok: Boolean(ok), detail});
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? ` (${detail})` : ''}`);
}

async function waitFor(page, expression, what, ms = 60000) {
  const started = Date.now();
  for (;;) {
    if (await page.evaluate(expression)) return Date.now() - started;
    if (Date.now() - started > ms) throw new Error(`timed out waiting for ${what}`);
    await sleep(100);
  }
}

async function screenshot(page, name) {
  const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
  fs.writeFileSync(path.join(outDir, `${name}.png`), Buffer.from(data, 'base64'));
}

// Opens one page with the login cookie, records its navigation timing and the errors its scripts raise.
async function openPage(chrome, label, route, size) {
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(chrome.cdp, sessionId, targetId);
  const errors = [];
  chrome.cdp.onMessage((message) => {
    if (message.sessionId !== sessionId) return;
    if (message.method === 'Runtime.exceptionThrown') {
      errors.push(`exception: ${message.params.exceptionDetails.exception?.description ?? message.params.exceptionDetails.text}`);
    }
    if (message.method === 'Runtime.consoleAPICalled' && message.params.type === 'error') {
      errors.push(`console.error: ${message.params.args.map((a) => a.value ?? a.description).join(' ')}`);
    }
  });
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Network.setCookie', {name: 'charliebot_access_key', value: ACCESS_KEY, url: base});
  await page.send('Emulation.setDeviceMetricsOverride', {...size, deviceScaleFactor: 1, mobile: size === PHONE});
  await page.send('Emulation.setTouchEmulationEnabled', {enabled: size === PHONE});
  // The page's fetch wrapper reads the key from localStorage (config.js); the cookie serves navigations only, and
  // without the stored key the auth overlay covers the page and its screenshots.
  await page.send('Page.addScriptToEvaluateOnNewDocument', {source:
    `if (location.href.startsWith('http')) localStorage.setItem('charliebot_access_key', ${JSON.stringify(ACCESS_KEY)});`});
  const started = Date.now();
  await page.send('Page.navigate', {url: `${base}${route}`});
  await waitFor(page, `document.readyState === 'complete'`, `${label} to finish loading`);
  const wall = Date.now() - started;
  const timing = await page.evaluate(`(() => {
    const n = performance.getEntriesByType('navigation')[0];
    return {domContentLoadedMs: Math.round(n.domContentLoadedEventEnd), loadMs: Math.round(n.loadEventEnd)};
  })()`);
  return {page, errors, sessionId, timing: {...timing, wallMs: wall}};
}

// The talk page's own read of the task tree, as talk-sessions.js does it: every parent's pages, following each cursor
// to its end, then the children of each row that has any.
const TREE_WALK = `(async () => {
  const started = performance.now();
  const parents = [null]; let open = 0; let rows = 0; let pages = 0; let cursorEnded = true;
  while (parents.length) {
    const parent = parents.shift();
    let cursor = null;
    do {
      const params = new URLSearchParams({limit: '500'});
      if (parent) params.set('parent_id', parent);
      if (cursor) params.set('cursor', cursor);
      const response = await fetch('/api/sessions/tree?' + params, {headers: {Accept: 'application/json'}});
      if (!response.ok) return {error: 'HTTP ' + response.status};
      const body = await response.json();
      pages += 1;
      for (const row of body.items) {
        rows += 1;
        if (row.task_state === 'open') open += 1;
        if (row.child_count > 0) parents.push(row.id);
      }
      cursor = body.next_cursor;
      if (pages > 1000) { cursorEnded = false; break; }
    } while (cursor);
  }
  return {rows, open, pages, ms: Math.round(performance.now() - started), cursorEnded};
})()`;

const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'talk-large-check-'));
let chrome = null;
try {
  chrome = await launchChrome(profileDir, `${PHONE.width},${PHONE.height}`);

  // The talk tab on the session page: `?talk=1` opens it on the configured default session (`voice.talk.session`),
  // which this home must set; nothing is pressed, so no token is minted. Its session reads are the same tree walk the
  // standalone page's picker did.
  const talk = await openPage(chrome, 'the talk tab', '/?talk=1', PHONE);
  const tabMs = await waitFor(talk.page, `document.getElementById('tab-talk')
    && !document.getElementById('tab-talk').classList.contains('hidden')
    && document.getElementById('talk-chief-name').textContent.length > 0`,
    'the talk tab on its start screen', 60000);
  const chiefName = await talk.page.evaluate(`document.getElementById('talk-chief-name').textContent`);
  const talkWalk = await talk.page.evaluate(TREE_WALK);
  await screenshot(talk.page, 'large-talk-start');
  pages.push({page: 'talk', viewport: PHONE, timing: talk.timing, talkTabMs: tabMs, chiefName,
    treeWalk: talkWalk, consoleErrors: talk.errors});
  check('the talk tab opens on the session page on the large home', chiefName.length > 0, chiefName.slice(0, 60));
  check('the talk tab reads every root page of the task tree to its cursor end', talkWalk.cursorEnded && !talkWalk.error,
    JSON.stringify(talkWalk));
  check('the talk tab shows no console error on load', talk.errors.length === 0, talk.errors.join(' | '));
  await talk.page.send('Page.navigate', {url: 'about:blank'});

  // The home page: it must show the talk card, since the synthetic config has the voice.talk block.
  const home = await openPage(chrome, 'the home page', '/home', PHONE);
  const talkCards = await home.page.evaluate(`document.querySelectorAll('a[href*="talk=1"]').length`);
  await screenshot(home.page, 'large-home');
  pages.push({page: 'home', viewport: PHONE, timing: home.timing, talkCards, consoleErrors: home.errors});
  check('the home page loads on the large home', home.timing.loadMs > 0, JSON.stringify(home.timing));
  check('the home page shows the talk card', talkCards >= 1, `${talkCards} card links`);
  check('the home page shows no console error', home.errors.length === 0, home.errors.join(' | '));
  await home.page.send('Page.navigate', {url: 'about:blank'});

  // The chat page: its session list fills, one long session opens with its history, and its composer is enabled.
  const chat = await openPage(chrome, 'the chat page', `/?session=${encodeURIComponent(CHAT_SESSION)}`, DESKTOP);
  const rowsMs = await waitFor(chat.page, `document.querySelectorAll('#session-list .session-row').length > 0`,
    'the chat session list');
  const rows = await chat.page.evaluate(`document.querySelectorAll('#session-list .session-row').length`);
  const historyMs = await waitFor(chat.page, `document.querySelectorAll('#messages > *').length > 0`,
    'the opened session history', 60000);
  const history = await chat.page.evaluate(`document.querySelectorAll('#messages > *').length`);
  const composerEnabled = await chat.page.evaluate(`(() => {
    const input = document.getElementById('msg-input');
    return Boolean(input) && !input.disabled;
  })()`);
  await screenshot(chat.page, 'large-chat');
  pages.push({page: 'chat', viewport: DESKTOP, timing: chat.timing, sessionRows: rows, sessionListMs: rowsMs,
    historyMs, historyNodes: history, composerEnabled, consoleErrors: chat.errors});
  check('the chat page fills its session list on the large home', rows > 0, `${rows} rows in ${rowsMs} ms`);
  check('the chat page opens a long session and renders its history', history > 0,
    `${history} message nodes in ${historyMs} ms`);
  check('the chat composer is enabled after the session opens', composerEnabled);

  // One message: the page posts it to the chat route, the stub accepts it, and the page shows it and clears the composer.
  const sends = [];
  chrome.cdp.onMessage((message) => {
    if (message.sessionId !== chat.sessionId || message.method !== 'Fetch.requestPaused') return;
    const {requestId, request} = message.params;
    const body = JSON.parse(request.postData || '{}');
    sends.push({method: request.method, content: body.content, request_id: body.request_id});
    chat.page.send('Fetch.fulfillRequest', {requestId, responseCode: 202,
      responseHeaders: [{name: 'Content-Type', value: 'application/json'}],
      body: Buffer.from(JSON.stringify({request_id: body.request_id})).toString('base64')})
      .catch((error) => sends.push({error: String(error)}));
  });
  await chat.page.send('Fetch.enable', {patterns: [{urlPattern: '*/api/chat/*/message', requestStage: 'Request'}]});
  const text = 'Large home check message.';
  await chat.page.evaluate(`(() => {
    const input = document.getElementById('msg-input');
    input.value = ${JSON.stringify(text)};
    input.dispatchEvent(new Event('input', {bubbles: true}));
    document.getElementById('send-btn').click();
    return true;
  })()`);
  await sleep(1500);
  const shown = await chat.page.evaluate(`Array.from(document.querySelectorAll('#messages')).some((el) => el.textContent.includes(${JSON.stringify(text)}))`);
  const cleared = await chat.page.evaluate(`document.getElementById('msg-input').value === ''`);
  await screenshot(chat.page, 'large-chat-sent');
  pages.push({page: 'chat-send', sends: sends.length, shown, cleared, consoleErrors: chat.errors});
  check('the chat page posts one message to the chat route', sends.length === 1 && sends[0].content === text && sends[0].method === 'POST',
    JSON.stringify(sends));
  check('the chat page shows the sent message and clears the composer', shown && cleared, `shown ${shown}, cleared ${cleared}`);
  check('the chat page shows no console error', chat.errors.length === 0, chat.errors.join(' | '));
} finally {
  if (chrome) await stopChrome(chrome);
  fs.rmSync(profileDir, {recursive: true, force: true});
}
fs.writeFileSync(path.join(outDir, 'large-home.json'), JSON.stringify({base, pages, checks}, null, 2));
const failed = checks.filter((c) => !c.ok);
console.log(`${checks.length - failed.length} of ${checks.length} checks passed`);
process.exit(failed.length ? 1 : 0);
