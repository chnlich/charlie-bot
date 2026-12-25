// A finished round's buttons in For you, on the real page in a headless Chrome (chat_page.fixture.js): every reply of
// the round carries the round's group, and a rating pressed on one of them shows on all.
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
const {pointerClick} = require('./lib/hit_test');
const {until} = require('./session_page_fixture');

const store = createChatStore('round-buttons');
store.profile = 'manager';
const row = (role, id, content, extra = {}) => ({role, id, content, timestamp: null, ...extra});
store.messages.push(
  row('user', 'u1', 'Is the nightly report ready?'),
  row('web_reply', 'r1', 'Not yet. I am collecting the numbers.'),
  row('web_reply', 'r2', 'It is ready now.'),
  row('separator', 's1', '', {event_index: 3, thinking_seconds: 4}),
);

const posts = [];
let server = null;
let chrome = null;
let profileDir = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'round-buttons-'));
  chrome = await launchChrome(profileDir, '1280,900');
  server = http.createServer((req, res) => {
    if (req.method === 'POST' && req.url === '/api/sessions/round-buttons/rounds/s1/rate') {
      let body = '';
      req.on('data', (chunk) => { body += chunk; });
      req.on('end', () => {
        const {rating} = JSON.parse(body);
        posts.push(rating);
        res.writeHead(200, {'Content-Type': 'application/json'});
        res.end(JSON.stringify({round_ratings: {s1: rating}}));
      });
      return;
    }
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

test('every reply of a finished round has the round\'s buttons, and a rating shows on all of them', async () => {
  const {page} = await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, store.sessionId);
  await until(() => page.evaluate('document.querySelector("#messages .round-buttons") !== null'),
    'a round button group to paint');
  await saveProofScreenshot(page);
  const repliesWithButtons = 'Array.from(document.querySelectorAll("#messages .round-buttons"), '
    + '(group) => group.closest("[data-message-id]").dataset.messageId).join()';
  assert.equal(await page.evaluate(repliesWithButtons), 'r1,r2');

  await pointerClick(page, '[data-message-id="r1"] [data-round-rating="thumbs_down"]');
  const pressed = 'Array.from(document.querySelectorAll(\'#messages [data-round-rating="thumbs_down"]\'), '
    + '(button) => button.getAttribute("aria-pressed")).join()';
  await until(async () => (await page.evaluate(pressed)) === 'true,true', 'both groups to show the rating');
  assert.deepEqual(posts, ['thumbs_down']);
});
