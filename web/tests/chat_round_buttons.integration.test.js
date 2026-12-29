// A finished round's buttons in For you, on the real page in a headless Chrome (chat_page.fixture.js): every agent reply
// of the round carries the round's group, whether it answered on the web or in a chat thread, and a rating pressed on one
// of them shows on all. The last test walks every kind of row For you shows.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {answerChatRequest, chatPageHtml, createChatStore, openChatPage} = require('./chat_page.fixture');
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

// A thread session's round that answered in the thread alone: one Slack reply, then the round end.
const threadStore = createChatStore('thread-rounds');
threadStore.profile = 'manager';
const roundEnd = (id, eventIndex, extra = {}) => row('separator', id, '', {event_index: eventIndex, ...extra});
const slackReply = (id, content) => row('thread_reply', id, content, {platform: 'slack'});
threadStore.olderForYou = [slackReply('head', 'The export started.'), roundEnd('head-end', 2)];
threadStore.messages.push(
  row('user', 'u1', 'Is the export done?'),
  slackReply('slack', 'The export finished. All files are there.'),
  roundEnd('slack-end', 7),
);

// One row of each kind For you shows, by the names of Chat.ForYou.SHOWN_KINDS. An agent reply carries its finished
// round's group; any other row carries none.
const AGENT_REPLIES = {
  web_reply: [row('web_reply', 'web', 'On the web.')],
  thread_reply: ['slack', 'discord', 'feishu'].map(
    (platform) => row('thread_reply', `thread-${platform}`, 'In the thread.', {platform})),
  legacy_thread_reply: ['Slack', 'Discord', 'Feishu'].map(
    (label) => row('system', `legacy-${label}`, `Posted to ${label}: an older answer.`)),
};
const OTHER_ROWS = {
  user: [row('user', 'user', 'A question.')],
  web_reply_notice: [row('web_reply_notice', 'notice', 'The reply is late.')],
  draft: [row('draft', 'draft', '', {draft_id: 'd1'})],
  model_fallback_notice: [row('model_fallback_notice', 'fallback', 'Both are out. This message waits.')],
  error: [row('system', 'error', 'Error: the run failed.')],
  summon: [row('agent_message', 'summon', 'Can you check this?', {slack: {channel_id: 'C1', thread_ts: '1.0'}})],
  refused_send: [row('user', 'refused', 'This send was refused.', {refused_send: true})],
};
const kindRows = [...Object.values(AGENT_REPLIES), ...Object.values(OTHER_ROWS)].flat();
const kindStore = createChatStore('row-kinds');
kindStore.profile = 'manager';
kindStore.messages.push(
  ...kindRows,
  roundEnd('kinds-end', 30),
  slackReply('after-run', 'A run ended here.'),
  roundEnd('run-end', 32, {kind: 'run_end'}),
  slackReply('running', 'Still working.'),
);

// The part of index.html's session-action dialog that the elone button fills.
const ACTION_MODAL = '<div id="session-action-modal-overlay" class="hidden">'
  + '<h3 id="session-action-modal-title"></h3><p id="session-action-modal-body"></p>'
  + '<select id="session-action-backend"></select><button id="session-action-modal-confirm"></button></div>';

const messageIdsWithButtons = 'Array.from(document.querySelectorAll("#messages .round-buttons"), '
  + '(group) => group.closest("[data-message-id]").dataset.messageId).join()';

async function openStore(chatStore) {
  const {page} = await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, chatStore.sessionId);
  return page;
}

const posts = [];
let server = null;
let chrome = null;
let profileDir = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'round-buttons-'));
  chrome = await launchChrome(profileDir, '1280,900');
  server = http.createServer((req, res) => {
    if (req.method === 'GET' && req.url === `/?session=${threadStore.sessionId}`) {
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      res.end(chatPageHtml(threadStore, {header_scripts: ACTION_MODAL}));
      return;
    }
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
    if ([store, threadStore, kindStore].some((chatStore) => answerChatRequest(req, res, chatStore))) return;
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

test('a thread reply of a finished round has the round\'s buttons on load, after older rows, and live', async () => {
  const page = await openStore(threadStore);
  await until(() => page.evaluate('document.querySelector(\'[data-message-id="slack"]\') !== null'),
    'the Slack reply to paint');
  await saveProofScreenshot(page);
  assert.equal(await page.evaluate(messageIdsWithButtons), 'head,slack');

  const engine = 'Chat.activeTurnEngineFor(document.getElementById("messages"))';
  await page.evaluate(`${engine}.prependMessages(${JSON.stringify(
    [slackReply('old', 'An older answer.'), roundEnd('old-end', 1)])})`);
  await until(async () => (await page.evaluate(messageIdsWithButtons)) === 'head,old,slack',
    'the older reply to take its group');

  for (const msg of [slackReply('live', 'A live answer.'), roundEnd('live-end', 9)]) {
    await page.evaluate(`Chat.appendMessageObject(${JSON.stringify(msg)}, "${threadStore.sessionId}", false)`);
  }
  await until(async () => (await page.evaluate(messageIdsWithButtons)) === 'head,old,slack,live',
    'the live round end to draw the group');

  await page.evaluate('window.eloneCalls = []; const open = window.eloneSession; '
    + 'window.eloneSession = (...args) => { window.eloneCalls.push(args); return open(...args); };');
  const postsBefore = posts.length;
  await pointerClick(page, '[data-message-id="slack"] button[title^="Elon-e"]');
  assert.deepEqual(await page.evaluate('window.eloneCalls'), [[threadStore.sessionId, 7]]);
  // The dialog's script loads on the first press.
  await until(() => page.evaluate('document.getElementById("session-action-modal-title").textContent !== ""'),
    'the elone dialog to open');
  assert.equal(posts.length, postsBefore, 'opening the dialog posts nothing');
});

test('every kind of row For you shows is an agent reply with the buttons, or another row without', async () => {
  const page = await openStore(kindStore);
  await until(() => page.evaluate('document.querySelector("#messages .round-buttons") !== null'),
    'a round button group to paint');
  assert.deepEqual((await page.evaluate('Object.keys(Chat.ForYou.SHOWN_KINDS)')).sort(),
    [...Object.keys(AGENT_REPLIES), ...Object.keys(OTHER_ROWS)].sort(),
    'name a new kind of For you row in AGENT_REPLIES or OTHER_ROWS');
  for (const [kind, rows] of Object.entries({...AGENT_REPLIES, ...OTHER_ROWS})) {
    for (const msg of rows) {
      assert.ok(await page.evaluate(`Chat.ForYou.SHOWN_KINDS.${kind}(${JSON.stringify(msg)})`), `${msg.id}: ${kind}`);
    }
  }
  const replyIds = Object.values(AGENT_REPLIES).flat().map((msg) => msg.id);
  assert.equal(await page.evaluate(messageIdsWithButtons), replyIds.join());

  await page.send('Emulation.setDeviceMetricsOverride', {width: 411, height: 830, deviceScaleFactor: 1, mobile: true});
  assert.ok(await page.evaluate('Array.from(document.querySelectorAll("#messages .round-buttons"), (group) => '
    + 'group.getBoundingClientRect().right <= group.closest(".rounded-2xl").getBoundingClientRect().right).every(Boolean)'),
    'each group fits in its bubble on a phone');

  await page.evaluate('setChatView("everything")');
  await until(() => page.evaluate('document.querySelector("#messages .bubble-time-row .round-buttons") === null'),
    'Everything to strip the bubbles\' groups');
});
