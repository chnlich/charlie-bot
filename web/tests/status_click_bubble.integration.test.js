// ---------------------------------------------------------------------------
// The user bubble of a Status button click, on the session's chat page in a headless Chrome. The messages are built by
// comment_post.js and chat/status-shortcuts.js's reference lines, and the item's name arrives through the page's own
// status read.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {answerChatRequest, createChatStore, openChatPage} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {until} = require('./session_page_fixture');

const SESSION = 'click-bubble';
const HEADER = '[Status · Waiting on you]';
const ITEM_ID = '0123456789abcdef';
const GONE_ID = 'fedcba9876543210';
const ITEM_TEXT = 'Approve the sample release notes';
const SINCE = '2026-11-06T16:50:57.123456Z';
const click = (reference, ...answers) => [HEADER, '', `1. ▸ ${reference}`, ...answers.map((a) => `   ↳ ${a}`)].join('\n');
const itemRef = (itemId) => `Waiting on you · session ${SESSION} · item ${itemId} · since ${SINCE}`;

const CLICKS = {
  done: click(itemRef(ITEM_ID), 'Done'),
  // The form with no blank line under the header, which the server reads too.
  bare: click(itemRef(ITEM_ID), 'Done').replace('\n\n', '\n'),
  gone: click(itemRef(GONE_ID), 'Explain', 'Explain this item.'),
  reply: click(itemRef(ITEM_ID), 'Reply', 'Ship it <b>today</b>.\n   \n   Then tell me.'),
  list: click(`Waiting on you · session ${SESSION} · whole list`, 'Consolidate', 'Merge the items.'),
  status: click(`Status · session ${SESSION}`, 'Update', 'Update the status.'),
};
const OTHERS = {
  typed: `See this:\n${click(itemRef(ITEM_ID), 'Done')}`,
  trailing: `${click(itemRef(ITEM_ID), 'Done')}\nand one more line`,
};

const store = createChatStore(SESSION);
store.profile = 'manager';
Object.values({...CLICKS, ...OTHERS}).forEach((content, i) => store.messages.push(
  {role: 'user', id: Object.keys({...CLICKS, ...OTHERS})[i], content, timestamp: null, event_index: i}));

let server = null;
let chrome = null;
let profileDir = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'click-bubble-'));
  chrome = await launchChrome(profileDir, '1280,900');
  server = http.createServer((req, res) => {
    if (answerChatRequest(req, res, store)) return;
    if (req.url.startsWith('/api/internal/web/status')) {
      res.writeHead(200, {'Content-Type': 'application/json'});
      res.end(JSON.stringify({
        web_status: {waiting: [{item_id: ITEM_ID, text: ITEM_TEXT, since: SINCE}], updated_at: SINCE},
        descendants: [], children: [], derived_waiting: [], login_waiting: [],
      }));
      return;
    }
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

test('a Status click bubble shows no session id, item id or time, and other text stays as typed', async () => {
  const {page} = await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, SESSION);
  const bubble = (id) => page.evaluate(
    `document.querySelector('#messages [data-message-id="${id}"] .user-msg-clamp').textContent`);
  await until(() => page.evaluate('document.querySelector(\'#messages [data-message-id="trailing"]\') !== null'),
    'the messages to paint');
  await saveProofScreenshot(page);
  for (const id of Object.keys(CLICKS)) {
    const text = await bubble(id);
    for (const hidden of [SESSION, ITEM_ID, GONE_ID, SINCE]) assert.ok(!text.includes(hidden), `${id}: ${text}`);
  }
  assert.equal(await bubble('done'), `${HEADER}\n\n1. ▸ Waiting on you · one item\n   ↳ Done`);

  await page.evaluate('document.querySelector(\'[data-chat-view-option="status"]\').click()');
  await until(async () => (await bubble('done')).includes(ITEM_TEXT), 'the status read to name the item');
  assert.equal(await bubble('done'), `${HEADER}\n\n1. ▸ Waiting on you · ${ITEM_TEXT}\n   ↳ Done`);
  assert.equal(await bubble('bare'), `${HEADER}\n1. ▸ Waiting on you · ${ITEM_TEXT}\n   ↳ Done`);
  assert.equal(await bubble('gone'),
    `${HEADER}\n\n1. ▸ Waiting on you · one item\n   ↳ Explain\n   ↳ Explain this item.`);
  assert.equal(await bubble('reply'), CLICKS.reply.replace(itemRef(ITEM_ID), `Waiting on you · ${ITEM_TEXT}`));
  assert.equal(await bubble('list'), CLICKS.list.replace(`session ${SESSION} · `, ''));
  assert.equal(await bubble('status'), CLICKS.status.replace(` · session ${SESSION}`, ''));
  for (const [id, content] of Object.entries(OTHERS)) assert.equal(await bubble(id), content);
});
