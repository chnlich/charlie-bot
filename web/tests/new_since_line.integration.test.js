// ---------------------------------------------------------------------------
// The nothing-new line on the chat page, in a headless Chrome at every size in dev/window-sizes.json: a session
// opened with nothing new shows it below the last message, and a send leaves nothing below the reader's bubble while
// the reply is awaited.
//
// The page is web/templates/index.html's chat column served by chat_page.fixture.js. When NEW_SINCE_SHOTS_DIR names a
// directory, both states are saved there per size as new-since-<open|sent>-<width>x<height>.png for the landing's
// evidence; the directory is not part of the repository.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {until} = require('./session_page_fixture');
const {answerChatRequest, createChatStore, openChatPage} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');

const WINDOW_SIZES = require('../../dev/window-sizes.json');
const SESSION_ID = 'new-since-line-page';

let profileDir = null;
let chrome = null;
let server = null;
let base = null;

// A returning reader's open with nothing new: two answered questions, all seen.
function chatStore() {
  const store = createChatStore(SESSION_ID);
  store.profile = 'manager';
  const rows = [
    ['user', '把昨晚失败的定时任务查一下原因', '13:20'],
    ['web_reply', '昨晚失败的是「每周用量汇总」。原因是读取用量接口超时，任务没有重试就退出了。我已经补上重试，并手动补跑了一次，结果正常。',
      '13:24'],
    ['user', '其他任务有没有同样的问题？', '13:28'],
    ['web_reply', '检查了全部定时任务，另外两个也会在超时后直接退出，已一起改好。今晚的运行结果出来后我会再核对一次。', '13:32'],
  ];
  store.messages = rows.map(([role, content, time], index) => ({
    role, content, id: `m${index}`, event_index: index, timestamp: `2026-12-27T${time}:00`, input_mode: null,
    uploaded_files: null,
  }));
  store.returning = {lastSeenSeq: 3, newCount: 0};
  return store;
}

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'new-since-chrome-'));
  chrome = await launchChrome(profileDir, '1280,900', ['--mute-audio']);
  const store = chatStore();
  server = http.createServer((req, res) => {
    // The send is taken and no reply follows: the page stays awaiting it.
    if (req.method === 'POST' && req.url === `/api/chat/${SESSION_ID}/message`) {
      res.writeHead(200, {'Content-Type': 'application/json'});
      res.end('{}');
    } else if (answerChatRequest(req, res, store)) {
      return;
    } else if (req.url.startsWith(`/api/sessions/${SESSION_ID}/events?`)) {
      res.writeHead(200, {'Content-Type': 'application/json'});
      res.end(JSON.stringify({messages: [], has_more: false, next_before: 0}));
    } else {
      res.writeHead(404);
      res.end();
    }
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  base = `http://127.0.0.1:${server.address().port}`;
});

after(async () => {
  if (chrome) await stopChrome(chrome);
  if (server) {
    server.closeAllConnections();
    server.close();
  }
  if (profileDir) fs.rmSync(profileDir, {recursive: true, force: true});
});

async function shot(page, size, state) {
  const dir = process.env.NEW_SINCE_SHOTS_DIR;
  if (!dir) return;
  fs.mkdirSync(dir, {recursive: true});
  const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
  fs.writeFileSync(path.join(dir, `new-since-${state}-${size.width}x${size.height}.png`), Buffer.from(data, 'base64'));
}

// A new tab at one window size in its input mode. A taken send leaves nothing in storage for the next tab.
async function openSizedPage(size) {
  const {page, targetId} = await openChatPage(chrome.cdp, base, SESSION_ID);
  await page.send('Emulation.setDeviceMetricsOverride',
    {width: size.width, height: size.height, deviceScaleFactor: 1, mobile: size.touch || size.width < 500});
  await page.send('Emulation.setTouchEmulationEnabled', {enabled: size.touch, maxTouchPoints: size.touch ? 5 : 1});
  await until(() => page.evaluate(`Boolean(document.querySelector('#messages [data-new-since]'))`),
    'the open to draw its marker');
  return {page, targetId};
}

async function send(page) {
  await page.evaluate(`(() => {
    document.getElementById('msg-input').value = 'status now?';
    sendMessage();
  })()`);
  await until(() => page.evaluate(`document.getElementById('messages').textContent.includes('Sent')`),
    'the send to be taken');
}

for (const size of WINDOW_SIZES) {
  const label = `${size.width}x${size.height} (${size.touch ? 'touch' : 'desktop'})`;

  test(`a send leaves nothing below the sent bubble at ${label}`, async () => {
    const {page, targetId} = await openSizedPage(size);
    try {
      await shot(page, size, 'open');
      await send(page);
      await saveProofScreenshot(page);
      await shot(page, size, 'sent');
      assert.equal(await page.evaluate(`document.querySelectorAll('#messages [data-new-since]').length`), 0);
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId});
    }
  });

  test(`the nothing-new line reads in full at ${label}`, async () => {
    const {page, targetId} = await openSizedPage(size);
    try {
      const fits = await page.evaluate(`(() => {
        const text = document.querySelector('#messages [data-new-since] .separator-label');
        if (!text) return false;
        const range = document.createRange();
        range.selectNodeContents(text);
        const rect = range.getBoundingClientRect();
        const list = document.getElementById('messages').getBoundingClientRect();
        return rect.width > 0 && rect.left >= list.left && rect.right <= list.right && rect.bottom <= list.bottom;
      })()`);
      assert.ok(fits, 'the label is visible text inside the list');
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId});
    }
  });
}
