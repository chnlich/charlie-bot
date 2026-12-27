// The newest text of a running manager turn under the Thinking timer (chat/thinking-text.js), on the real page in a
// headless Chrome (chat_page.fixture.js). The socket's frames go to the page's own registered handlers.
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

const store = createChatStore('thinking-text');
store.profile = 'manager';
const row = (role, id, eventIndex, content) => ({role, id, content, event_index: eventIndex, timestamp: null});
store.messages.push(
  row('user', 'u0', 0, 'Is the nightly report ready?'),
  row('assistant', 'a0', 1, 'An earlier turn wrote this.'),
  row('separator', 's0', 2, ''),
  row('user', 'u1', 3, 'And the weekly one?'),
);

let server = null;
let chrome = null;
let profileDir = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'thinking-text-'));
  chrome = await launchChrome(profileDir, '1280,900');
  server = http.createServer((req, res) => {
    // A send stays unanswered, so it stays in flight until its echo frame arrives.
    if (req.method === 'POST' && req.url.startsWith('/api/chat/')) return;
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

// The line as a reader sees it: its text, and whether it takes space.
const LINE = `(() => {
  const line = document.getElementById('thinking-text');
  return {text: line.textContent, shown: line.getClientRects().length > 0, elements: line.childElementCount};
})()`;
const HIDDEN = {text: '', shown: false, elements: 0};
const shows = (text) => ({text, shown: true, elements: 0});

const open = async () => (await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, store.sessionId))
    .page;
const frame = (page, type, event) => page.evaluate(
    `wsMessageHandlers.get(${JSON.stringify(type)}).handler(${JSON.stringify(event)})`);
const stream = (page, append) => frame(page, 'stream', {reset: true, append, length: append.length});
const commit = (page, message) => frame(page, 'message', {message});

test('the line follows the running turn\'s newest text', async () => {
  const page = await open();
  await page.evaluate('startThinking({})');
  assert.deepEqual(await page.evaluate(LINE), HIDDEN);

  await frame(page, 'stream', {reset: true, thinking_append: 'private thought', thinking_length: 15,
    tools: [{name: 'Bash', input: {command: 'ls'}}]});
  assert.deepEqual(await page.evaluate(LINE), HIDDEN);

  await stream(page, '## Checking\n- the **weekly** run in `run_log` <img src=x>');
  assert.deepEqual(await page.evaluate(LINE), shows('Checking the weekly run in run_log <img src=x>'));
  await saveProofScreenshot(page);

  // The first block commits and the next one opens.
  await commit(page, row('assistant', 'a1', 4, 'The first block.'));
  assert.deepEqual(await page.evaluate(LINE), shows('The first block.'));
  await stream(page, 'The second block.');
  assert.deepEqual(await page.evaluate(LINE), shows('The second block.'));

  await page.evaluate('document.querySelector(\'[data-chat-view-option="everything"]\').click()');
  assert.equal((await page.evaluate(LINE)).shown, false);
  await page.evaluate('document.querySelector(\'[data-chat-view-option="foryou"]\').click()');
  assert.deepEqual(await page.evaluate(LINE), shows('The second block.'));

  // A send clears the line at press. The server commits the open block ahead of the echo, which stays cleared.
  await page.evaluate('document.getElementById("msg-input").value = "Skip the charts"; void sendMessage()');
  await until(async () => !(await page.evaluate(LINE)).shown, 'the send to clear the line');
  const requestId = await page.evaluate('Array.from(pendingUserRequestIds)[0]');
  await commit(page, row('assistant', 'a2', 5, 'The second block.'));
  assert.deepEqual(await page.evaluate(LINE), HIDDEN);
  await commit(page, {...row('user', 'u2', 6, 'Skip the charts'), request_id: requestId});
  assert.deepEqual(await page.evaluate(LINE), HIDDEN);
  await stream(page, 'Skipping them.');
  assert.deepEqual(await page.evaluate(LINE), shows('Skipping them.'));

  // Another page's message clears it too.
  await commit(page, row('assistant', 'a3', 7, 'Skipping them.'));
  await frame(page, 'stream', {reset: true});
  await commit(page, row('user', 'u3', 8, 'And the totals.'));
  assert.deepEqual(await page.evaluate(LINE), HIDDEN);

  await stream(page, 'Adding the totals.');
  await commit(page, row('assistant', 'a4', 9, 'Adding the totals.'));
  await frame(page, 'master_done', {id: 's1', event_index: 10, still_thinking: false});
  assert.equal((await page.evaluate(LINE)).shown, false);

  // A turn that no user message started counts from its own start.
  await page.evaluate('startThinking({})');
  assert.deepEqual(await page.evaluate(LINE), HIDDEN);
});

test('a page load in the middle of a turn shows the text', async () => {
  const before = store.messages.length;
  store.messages.push(row('assistant', 'a1', 4, 'Committed before the load.'));
  try {
    const committed = await open();
    await committed.evaluate('startThinking({})');
    assert.deepEqual(await committed.evaluate(LINE), shows('Committed before the load.'));

    store.pendingDraft = {role: 'assistant', content: 'Still streaming at the load.', event_index: 5, id: 'a2'};
    const streaming = await open();
    await streaming.evaluate('startThinking({})');
    assert.deepEqual(await streaming.evaluate(LINE), shows('Still streaming at the load.'));
  } finally {
    store.messages.length = before;
    delete store.pendingDraft;
  }
});
