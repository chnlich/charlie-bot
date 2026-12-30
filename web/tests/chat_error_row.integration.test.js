// The red error row of a stored run error, on the real page in a headless Chrome (chat_page.fixture.js): For you shows
// one error prefix and the reader's local time, and keeps every other character. All texts are invented.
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

const INSTANT = '2026-12-30T12:34:56.123456+00:00';
const SENTENCE = 'The agent process ended while no server watched it, so its exit status is unknown; it last wrote output at ';
// A stderr hint after the sentence: its own "Error:" and its own UTC time are the run's text, not the row's.
const HINT = ' Error: upload stopped at 2026-12-30T12:00:00+00:00';

const store = createChatStore('error-row');
store.profile = 'manager';
store.messages.push(
  {role: 'user', id: 'ask', content: 'Run the nightly export.', timestamp: '2026-12-30T12:00:00Z'},
  {role: 'system', id: 'error', content: `Error: Agent error: ${SENTENCE}${INSTANT}.${HINT}`, timestamp: INSTANT},
);

let server = null;
let chrome = null;
let profileDir = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'error-row-'));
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

test('For you dates a stored run error in local time behind one error prefix', async () => {
  const {page} = await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, store.sessionId);
  await until(() => page.evaluate('document.querySelector(\'[data-message-id="error"]\') !== null'), 'the error row');
  await saveProofScreenshot(page);
  const local = await page.evaluate(`formatTimeLabel('${INSTANT}')`);
  assert.equal(await page.evaluate('document.querySelector(\'[data-message-id="error"]\').innerText.trim()'),
      `Agent error: ${SENTENCE}${local}.${HINT}`);
});
