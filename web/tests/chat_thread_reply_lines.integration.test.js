// A thread reply card keeps the line breaks of the text the thread received, on the real page in a headless Chrome
// (chat_page.fixture.js); a chat bubble keeps markdown's own line joining. All texts are invented.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {answerChatRequest, createChatStore, openChatPage} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {until} = require('./session_page_fixture');

const REPLY = [
  'The nightly export finished.',
  '• rows: 1,200',
  '• files: 8',
  '• errors: none',
  '',
  'Next steps:',
  '',
  '- check the totals',
  '- archive the old files',
  '',
  '```',
  'export --all',
  'verify',
  '```',
  'Notes are at [the page](https://example.com/notes).',
].join('\n');

const store = createChatStore('thread-lines');
// No profile: the page opens in Everything, which shows the assistant bubble beside the reply cards.
store.profile = null;
const row = (role, id, content, extra = {}) => ({role, id, content, timestamp: '2026-12-24T10:00:00Z', ...extra});
store.messages.push(
  row('user', 'ask', 'How did the export go?'),
  row('thread_reply', 'slack', REPLY, {platform: 'slack'}),
  row('thread_reply', 'discord', 'one\ntwo', {platform: 'discord'}),
  row('thread_reply', 'feishu', 'one\ntwo', {platform: 'feishu'}),
  row('system', 'legacy', 'Posted to Slack: one\ntwo'),
  row('assistant', 'bubble', 'one\ntwo'),
);

let server = null;
let chrome = null;
let profileDir = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'thread-lines-'));
  chrome = await launchChrome(profileDir, '1280,900');
  server = http.createServer((req, res) => {
    if (answerChatRequest(req, res, store)) return;
    res.writeHead(404);
    res.end();
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
});

after(async () => {
  await stopChrome(chrome);
  server.closeAllConnections();
  await new Promise((resolve) => server.close(resolve));
  fs.rmSync(profileDir, {recursive: true, force: true});
});

test('a thread reply card shows each single-newline line on its own line', async () => {
  const {page} = await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, store.sessionId);
  await until(() => page.evaluate('document.querySelector(\'[data-message-id="slack"] .prose-msg\') !== null'),
    'the reply card to paint');
  await saveProofScreenshot(page);
  const text = (id) => page.evaluate(`document.querySelector('[data-message-id="${id}"] .prose-msg').innerText`);
  const slack = await text('slack');
  assert.match(slack, /finished\.\n• rows: 1,200\n• files: 8\n• errors: none\n/);
  for (const id of ['discord', 'feishu', 'legacy']) assert.equal((await text(id)).trim(), 'one\ntwo', id);
  // The list, the code block and the link keep their markdown forms, with no break added inside the list.
  assert.deepEqual(await page.evaluate(`(() => {
    const body = document.querySelector('[data-message-id="slack"] .prose-msg');
    return [body.querySelectorAll('ul > li').length, body.querySelectorAll('ul br').length,
      body.querySelectorAll('pre br').length, body.querySelectorAll('a[href="https://example.com/notes"]').length];
  })()`), [2, 0, 0, 1]);
  assert.equal((await text('bubble')).trim(), 'one two');
});
