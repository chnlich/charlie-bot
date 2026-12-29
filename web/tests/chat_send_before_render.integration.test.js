// A message sent while the chat page still loads stays in its list. The document embeds the session's history as it was
// before the send, and the first render draws that history. The send can be answered before the render, so the list
// takes the message from its live frame. The page runs in a headless Chrome, with app.js, which starts the first
// render, held until the send is answered.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {acceptChatPost, chatPageHtml, answerChatRequest, createChatStore} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {until} = require('./session_page_fixture');

const SESSION_ID = 'synthetic-session';
const TEXT = 'Which host ran the last build?';
const REPLY = 'The first build host ran it.';

let server = null;
let chrome = null;
let profileDir = null;
let releaseApp = null;
const appReleased = new Promise((resolve) => { releaseApp = resolve; });
const store = createChatStore(SESSION_ID);
store.profile = 'manager';
const html = chatPageHtml(store);

async function readJson(req) {
  let body = '';
  for await (const chunk of req) body += chunk;
  return JSON.parse(body);
}

async function answer(req, res) {
  const {pathname} = new URL(req.url, 'http://127.0.0.1');
  if (req.method === 'POST' && pathname === `/api/chat/${SESSION_ID}/message`) {
    acceptChatPost(store, await readJson(req));
    res.writeHead(202, {'Content-Type': 'application/json'});
    res.end('{}');
    return;
  }
  if (pathname === '/') {
    res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
    res.end(html);
    return;
  }
  if (pathname === '/static/js/app.js') await appReleased;
  if (answerChatRequest(req, res, store)) return;
  res.writeHead(404);
  res.end();
}

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'send-before-render-'));
  chrome = await launchChrome(profileDir);
  server = http.createServer(answer);
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
});

after(async () => {
  if (chrome !== null) await stopChrome(chrome);
  if (server !== null) {
    server.closeAllConnections();
    server.close();
  }
  if (profileDir !== null) fs.rmSync(profileDir, {recursive: true, force: true});
});

const ROWS = `[...document.querySelectorAll('#messages [data-message-role]')]
  .map((row) => [row.dataset.messageRole, row.dataset.messageId])`;

test('a send answered before the first render stays above its reply', async () => {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId: cdpSessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(chrome.cdp, cdpSessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Emulation.setDeviceMetricsOverride',
    {width: 1280, height: 900, deviceScaleFactor: 1, mobile: false});
  await page.send('Page.navigate', {url: `http://127.0.0.1:${server.address().port}/?session=${SESSION_ID}`});
  await until(() => page.evaluate(`typeof handleWSEvent === 'function' && typeof sendMessage === 'function'
    && typeof _commitMessage === 'function'`), 'the send path to load');
  assert.equal(await page.evaluate('document.readyState'), 'loading');
  await page.evaluate(`document.getElementById('msg-input').value = ${JSON.stringify(TEXT)};
    document.addEventListener('charliebot:session-rendered', () => { window.firstRenderDone = true; });
    document.getElementById('send-btn').click();`);
  // The answered send's record leaves the browser's store.
  await until(() => page.evaluate(`localStorage.getItem('charliebot-pending-send-${SESSION_ID}') === null`),
    'the send to be answered');
  assert.equal(store.messages.length, 1);
  releaseApp();
  await until(() => page.evaluate('window.firstRenderDone === true'), 'the first render');

  const frame = (message) => page.evaluate(`handleWSEvent(${JSON.stringify({type: 'message', message})})`);
  await frame({...store.messages[0], id: 'sent', timestamp: '2026-04-02T12:00:00.000Z'});
  await frame({role: 'web_reply', id: 'reply', content: REPLY, event_index: 1, timestamp: '2026-04-02T12:01:00.000Z'});
  await saveProofScreenshot(page);
  assert.deepEqual(await page.evaluate(ROWS), [['user', 'sent'], ['web_reply', 'reply']]);
});
