// Each reply card's own buttons, on the real page in a headless Chrome (chat_page.fixture.js): the buttons act on the
// reply's own event, so a reply has them while its turn still runs and two replies of one turn are rated apart. The
// last test walks every kind of row For you shows.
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

const row = (role, id, content, extra = {}) => ({role, id, content, timestamp: null, ...extra});
const webReply = (id, eventIndex, content) => row('web_reply', id, content, {event_index: eventIndex});
const slackReply = (id, eventIndex, content) => row('thread_reply', id, content,
  {platform: 'slack', event_index: eventIndex});
const roundEnd = (id, eventIndex, extra = {}) => row('separator', id, '', {event_index: eventIndex, ...extra});

function managerStore(sessionId, ...messages) {
  const store = createChatStore(sessionId);
  store.profile = 'manager';
  store.roundRatings = {};
  store.messages.push(...messages);
  return store;
}

// A turn that has not ended: one reply, then more work.
const runningStore = managerStore('running-turn',
  row('user', 'u1', 'Is the nightly report ready?'),
  webReply('r1', 1, 'Not yet. I am collecting the numbers and will write again when the last check ends.'),
);

// Two replies of one turn, with a message from the user between them.
const midTurnStore = managerStore('mid-turn',
  row('user', 'u1', 'Is the nightly report ready?'),
  webReply('r1', 1, 'Not yet. I am collecting the numbers.'),
  row('user', 'u2', 'Take your time.'),
  webReply('r2', 3, 'It is ready now.'),
);

// A thread session: its older rows carry no round end, and it answers in the thread.
const threadStore = managerStore('thread-replies',
  row('user', 'u1', 'Is the export done?'),
  slackReply('slack', 5, 'The export finished. All files are there.'),
  row('system', 'legacy', 'Posted to Discord: The export finished.', {event_index: 6}),
);
threadStore.olderForYou = [slackReply('head', 1, 'The export started.')];

// One row of each kind For you shows, by the names of Chat.ForYou.SHOWN_KINDS. An agent reply carries its own button
// group; any other row carries none.
const AGENT_REPLIES = {
  web_reply: [webReply('web', 40, 'On the web.')],
  thread_reply: ['slack', 'discord', 'feishu'].map(
    (platform, i) => row('thread_reply', `thread-${platform}`, 'In the thread.', {platform, event_index: 41 + i})),
  legacy_thread_reply: ['Slack', 'Discord', 'Feishu'].map(
    (label, i) => row('system', `legacy-${label}`, `Posted to ${label}: an older answer.`, {event_index: 44 + i})),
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
const kindStore = managerStore('row-kinds',
  ...[...Object.values(AGENT_REPLIES), ...Object.values(OTHER_ROWS)].flat());

const stores = [runningStore, midTurnStore, threadStore, kindStore];

// The part of index.html's session-action dialog that the elone button fills.
const ACTION_MODAL = '<div id="session-action-modal-overlay" class="hidden">'
  + '<h3 id="session-action-modal-title"></h3><p id="session-action-modal-body"></p>'
  + '<select id="session-action-backend"></select><button id="session-action-modal-confirm"></button></div>';

const engine = 'Chat.activeTurnEngineFor(document.getElementById("messages"))';
// Each group on the page as "message id:round id:event index".
const groups = 'Array.from(document.querySelectorAll("#messages .round-buttons"), (group) => '
  + '[group.closest("[data-message-id]").dataset.messageId, group.dataset.roundId, group.dataset.roundEventIndex]'
  + '.join(":")).join()';
const pressed = (id, rating = 'thumbs_up') => `Array.from(document.querySelectorAll('[data-message-id="${id}"] `
  + `[data-round-rating="${rating}"]'), (button) => button.getAttribute("aria-pressed")).join()`;

const posts = [];
let server = null;
let chrome = null;
let profileDir = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'round-buttons-'));
  chrome = await launchChrome(profileDir, '1280,900');
  server = http.createServer((req, res) => {
    const rate = req.url.match(/^\/api\/sessions\/([^/]+)\/rounds\/([^/]+)\/rate$/);
    if (req.method === 'POST' && rate) {
      let body = '';
      req.on('data', (chunk) => { body += chunk; });
      req.on('end', () => {
        const {rating} = JSON.parse(body);
        const store = stores.find((candidate) => candidate.sessionId === rate[1]);
        if (rating === null) delete store.roundRatings[rate[2]];
        else store.roundRatings[rate[2]] = rating;
        posts.push({session: rate[1], round: rate[2], rating});
        res.writeHead(200, {'Content-Type': 'application/json'});
        res.end(JSON.stringify({round_ratings: store.roundRatings}));
      });
      return;
    }
    if (req.method === 'GET' && req.url === `/?session=${threadStore.sessionId}`) {
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      res.end(chatPageHtml(threadStore, {header_scripts: ACTION_MODAL}));
      return;
    }
    if (stores.some((store) => answerChatRequest(req, res, store))) return;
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

async function openStore(store, firstRow) {
  const {page} = await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, store.sessionId);
  await until(() => page.evaluate(`document.querySelector('[data-message-id="${firstRow}"]') !== null`),
    `row ${firstRow} to paint`);
  return page;
}

async function append(page, store, msg) {
  await page.evaluate(`Chat.appendMessageObject(${JSON.stringify(msg)}, "${store.sessionId}", false)`);
}

test('a reply of a running turn has its own buttons, and its rating survives a reload', async () => {
  const page = await openStore(runningStore, 'r1');
  await saveProofScreenshot(page);
  assert.equal(await page.evaluate(groups), 'r1:r1:1');

  await pointerClick(page, '[data-message-id="r1"] [data-round-rating="thumbs_up"]');
  await until(async () => (await page.evaluate(pressed('r1'))) === 'true', 'the rating to show');
  assert.deepEqual(posts.at(-1), {session: runningStore.sessionId, round: 'r1', rating: 'thumbs_up'});

  const reloaded = await openStore(runningStore, 'r1');
  assert.equal(await reloaded.evaluate(pressed('r1')), 'true');

  await append(reloaded, runningStore, webReply('r-live', 2, 'Still counting.'));
  await until(async () => (await reloaded.evaluate(groups)) === 'r1:r1:1,r-live:r-live:2', 'the live reply\'s buttons');
});

test('two replies of one turn are rated apart, before the turn ends and after it', async () => {
  const page = await openStore(midTurnStore, 'r2');
  assert.equal(await page.evaluate(groups), 'r1:r1:1,r2:r2:3');

  await pointerClick(page, '[data-message-id="r1"] [data-round-rating="thumbs_up"]');
  await until(async () => (await page.evaluate(pressed('r1'))) === 'true', 'the first reply\'s rating');
  assert.equal(await page.evaluate(pressed('r2')), 'false');
  assert.deepEqual(posts.at(-1), {session: midTurnStore.sessionId, round: 'r1', rating: 'thumbs_up'});

  await page.evaluate('window.forks = []; window.forkSession = (...args) => window.forks.push(args);');
  await pointerClick(page, '[data-message-id="r1"] button[title="Clone to here"]');
  assert.deepEqual(await page.evaluate('window.forks'), [[midTurnStore.sessionId, 1]]);

  await append(page, midTurnStore, roundEnd('end', 5));
  await until(async () => (await page.evaluate(`${engine}.entries.some((e) => e.msg.id === "end")`)),
    'the round end to arrive');
  assert.equal(await page.evaluate(groups), 'r1:r1:1,r2:r2:3');
  assert.equal(await page.evaluate(pressed('r2')), 'false');
});

test('a thread reply and a legacy line have their own buttons from older rows, on load and live', async () => {
  const page = await openStore(threadStore, 'slack');
  await saveProofScreenshot(page);
  assert.equal(await page.evaluate(groups), 'head:head:1,slack:slack:5,legacy:legacy:6');

  await append(page, threadStore, slackReply('live', 9, 'A live answer.'));
  await until(async () => (await page.evaluate(groups)).endsWith('live:live:9'), 'the live reply\'s buttons');

  await page.evaluate('window.eloneCalls = []; const open = window.eloneSession; '
    + 'window.eloneSession = (...args) => { window.eloneCalls.push(args); return open(...args); };');
  const postsBefore = posts.length;
  await pointerClick(page, '[data-message-id="slack"] button[title^="Elon-e"]');
  assert.deepEqual(await page.evaluate('window.eloneCalls'), [[threadStore.sessionId, 5]]);
  // The dialog's script loads on the first press.
  await until(() => page.evaluate('document.getElementById("session-action-modal-title").textContent !== ""'),
    'the elone dialog to open');
  assert.equal(posts.length, postsBefore, 'opening the dialog posts nothing');
});

test('a reply keeps its buttons and rating across views, and the separator keeps its own', async () => {
  const store = managerStore('view-switch',
    row('user', 'u1', 'Is the nightly report ready?'),
    row('assistant', 'a1', 'Looking.'),
    webReply('r1', 2, 'It is ready now.'),
    roundEnd('end', 4),
  );
  stores.push(store);
  const page = await openStore(store, 'r1');
  await pointerClick(page, '[data-message-id="r1"] [data-round-rating="thumbs_up"]');
  await until(async () => (await page.evaluate(pressed('r1'))) === 'true', 'the rating to show');

  await page.evaluate('setChatView("everything")');
  await page.evaluate(`${engine}.revealMessage("r1")`);
  await until(() => page.evaluate('document.querySelector(\'[data-message-id="r1"]\') !== null'),
    'the reply in Everything');
  assert.equal(await page.evaluate(pressed('r1')), 'true');
  assert.equal(await page.evaluate('document.querySelector(\'[data-message-id="r1"] .round-buttons\').dataset.roundId'),
    'r1');
  assert.equal(await page.evaluate('document.querySelector("#messages .separator-line .round-buttons")'
    + '.dataset.roundId'), 'end');

  await page.evaluate('setChatView("foryou")');
  assert.equal(await page.evaluate(groups), 'r1:r1:2');
  assert.equal(await page.evaluate(pressed('r1')), 'true');
});

test('every kind of row For you shows is an agent reply with the buttons, or another row without', async () => {
  const page = await openStore(kindStore, 'web');
  assert.deepEqual((await page.evaluate('Object.keys(Chat.ForYou.SHOWN_KINDS)')).sort(),
    [...Object.keys(AGENT_REPLIES), ...Object.keys(OTHER_ROWS)].sort(),
    'name a new kind of For you row in AGENT_REPLIES or OTHER_ROWS');
  for (const [kind, rows] of Object.entries({...AGENT_REPLIES, ...OTHER_ROWS})) {
    for (const msg of rows) {
      assert.ok(await page.evaluate(`Chat.ForYou.SHOWN_KINDS.${kind}(${JSON.stringify(msg)})`), `${msg.id}: ${kind}`);
    }
  }
  const replyIds = Object.values(AGENT_REPLIES).flat().map((msg) => msg.id);
  assert.equal(await page.evaluate('Array.from(document.querySelectorAll("#messages .round-buttons"), '
    + '(group) => group.closest("[data-message-id]").dataset.messageId).join()'), replyIds.join());

  await page.send('Emulation.setDeviceMetricsOverride', {width: 411, height: 830, deviceScaleFactor: 1, mobile: true});
  assert.ok(await page.evaluate('Array.from(document.querySelectorAll("#messages .round-buttons"), (group) => '
    + 'group.getBoundingClientRect().right <= group.closest(".rounded-2xl").getBoundingClientRect().right).every(Boolean)'),
    'each group fits in its bubble on a phone');
});
