// ---------------------------------------------------------------------------
// A page older than the server meets a message role it does not know, in a headless Chrome on the chat page fixture:
// the page draws one line in that message's place, and every other message renders.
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
const {until} = require('./session_page_fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');

const SESSION_ID = 'unknown-role';
const LINE = 'This page is older than the server. Reload it to see this message.';
let profileDir = null;
let chrome = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'unknown-role-chrome-'));
  chrome = await launchChrome(profileDir, '1280,900');
});
after(() => {
  if (chrome) stopChrome(chrome);
  fs.rmSync(profileDir, {recursive: true, force: true});
});

const message = (index, role, content) =>
  ({role, content, id: `m${index}`, event_index: index, timestamp: '2026-12-24T10:00:00Z'});

async function withPage(profile, messages, check) {
  const store = createChatStore(SESSION_ID);
  store.profile = profile;
  store.messages = messages;
  const server = http.createServer((req, res) => {
    if (answerChatRequest(req, res, store)) return;
    res.writeHead(404);
    res.end();
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  try {
    const {page} = await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, SESSION_ID);
    await check(page);
  } finally {
    server.closeAllConnections();
    server.close();
  }
}

const shown = (page) => page.evaluate('document.getElementById("messages").innerText');

// Waits for every expected text, then reads the list once more for the line, the hidden content and a loading mark.
async function assertTurnShows(page, texts) {
  await until(async () => {
    const list = await shown(page);
    return texts.every((text) => list.includes(text))
      && !(await page.evaluate('Boolean(document.querySelector("#messages .turn-placeholder"))'));
  }, 'every message of the turn, with no loading mark');
  const list = await shown(page);
  assert.equal(list.split(LINE).length - 1, 1, list);
  assert.doesNotMatch(list, /private text/);
}

const TURN = [
  message(0, 'user', 'the question'),
  message(1, 'assistant', 'the answer'),
  message(2, 'role_of_a_newer_server', 'private text'),
  message(3, 'web_reply', 'the reply'),
  {role: 'separator', id: 'm4', event_index: 4, thinking_seconds: 1},
];
const TURN_TEXTS = ['the question', 'the answer', 'the reply', LINE];

test('a session with an unknown role in its newest turn opens in Everything', () => withPage(null, TURN,
  async (page) => {
    await assertTurnShows(page, TURN_TEXTS);
  }));

test('For you leaves the unknown role out, and a change to Everything shows its line', () => withPage('manager', TURN,
  async (page) => {
    await until(async () => (await shown(page)).includes('the reply'), 'the For you view');
    assert.doesNotMatch(await shown(page), /older than the server|private text/);

    await page.evaluate('document.querySelector(\'[data-chat-view-option="everything"]\').click()');
    await saveProofScreenshot(page);

    await assertTurnShows(page, TURN_TEXTS);
  }));

test('a live message of an unknown role and the known one after it both show', () => withPage(null,
  [message(0, 'user', 'the question')], async (page) => {
    for (const live of [message(1, 'role_of_a_newer_server', 'private text'), message(2, 'assistant', 'the answer')]) {
      await page.evaluate(`handleWSEvent(${JSON.stringify({type: 'message', message: live, event_index: live.event_index})})`);
    }

    await assertTurnShows(page, ['the question', 'the answer', LINE]);
  }));

// The folded row titles a turn from its head message, which an unknown role is when the turn has no input.
test('a folded turn headed by an unknown role takes the line as its title', () => withPage(null, [
  message(0, 'role_of_a_newer_server', 'private text'),
  message(1, 'assistant', 'the first answer'),
  {role: 'separator', id: 'm2', event_index: 2},
  message(3, 'user', 'the next question'),
  message(4, 'assistant', 'the next answer'),
  {role: 'separator', id: 'm5', event_index: 5},
], async (page) => {
  await until(async () => (await shown(page)).includes('the next answer'), 'the newest turn');

  const list = await shown(page);
  assert.ok(list.includes(LINE), list);
  assert.doesNotMatch(list, /private text/);
}));
