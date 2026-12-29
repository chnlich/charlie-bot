// "Also in <Platform>" in For you, on the real page in a headless Chrome (chat_page.fixture.js): a chat post that
// repeats a web reply of its round has no row, and the reply opens it. Every message here is made up.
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

const row = (role, id, content, extra = {}) => ({role, id, content, timestamp: '2026-01-05T10:05:00Z', ...extra});
const web = (id, content) => row('web_reply', id, content);
const post = (id, content, platform = 'slack') => row('thread_reply', id, content, {platform});
let events = 0;
const end = (id) => row('separator', id, '', {event_index: ++events});

const PAGE = '/absolute_filepath/srv/pages/export_wait.html';
const REPORT = 'The export finished at 10:03. All 42 files are there, and the check found no error.';

// One round per case. FOLDED names the posts that get no row, with the reply that holds each.
const ROUNDS = {
  samePage: [
    web('page-web', `The export waits for your approval. Read the [waiting page](${PAGE}?v=2#top) first.`),
    post('page-post', `The export waits for your approval. <http://127.0.0.1${PAGE}|Open it>, then answer here.`),
    post('retelling', `Please decide today. http://127.0.0.1${PAGE}#decision`),
    post('short', `Yes ${PAGE}`),
  ],
  externalPage: [
    web('external-web', `The export is ready. https://other.example${PAGE}`),
    post('external-post', `Please decide today. https://other.example${PAGE}`),
  ],
  textOnly: [
    post('text-post', 'The export finished at 10:03, all 42 files are there.'),
    web('text-web', REPORT),
  ],
  otherChats: [
    web('chats-web', REPORT),
    post('discord-post', 'All 42 files are there, and the check found no error.', 'discord'),
    post('feishu-post', 'The export finished at 10:03.', 'feishu'),
    row('system', 'legacy-post', 'Posted to Slack: The check found no error.'),
  ],
  twoReplies: [
    web('best-web', 'The nightly import is done and every table loaded.'),
    web('other-web', 'I will look at the import logs next.'),
    post('best-post', 'The nightly import is done and every table loaded.'),
  ],
  tie: [
    web('tie-old', 'The build passed on both hosts.'),
    web('tie-new', 'The build passed on both hosts.'),
    post('tie-post', 'The build passed on both hosts.'),
  ],
  outsideLink: [
    web('link-web', 'I opened [the change](https://example.com/pull/7) and asked for a review.'),
    post('link-post', 'Could you look at this when you have time? https://example.com/pull/7'),
  ],
  colleague: [
    web('ask-web', '已经请同事看这个改动了，链接在这里：[改动](https://example.com/pull/8)。'),
    post('ask-post', 'Hi, could you review the retry change? https://example.com/pull/8'),
  ],
  thanks: [
    web('thanks-web', 'The quota fix is in, so the job runs again.'),
    post('thanks-post', 'Thank you for spotting that so quickly, <@U1>!'),
  ],
  otherMatter: [
    web('matter-web', REPORT),
    post('matter-post', 'I asked the storage team for more space. They answer tomorrow.'),
  ],
  onlyPost: [post('only-post', REPORT)],
};
const FOLDED = {
  retelling: 'page-web',
  'page-post': 'page-web', 'text-post': 'text-web', 'discord-post': 'chats-web', 'feishu-post': 'chats-web',
  'legacy-post': 'chats-web', 'best-post': 'best-web', 'tie-post': 'tie-new',
};

const store = createChatStore('also-in');
store.profile = 'manager';
store.olderForYou = [post('head-post', 'The backup of the wiki is complete.'),
  web('head-web', 'The backup of the wiki is complete.'), end('head-end')];
for (const [name, rows] of Object.entries(ROUNDS)) store.messages.push(...rows, end(`${name}-end`));

const liveStore = createChatStore('also-in-live');
liveStore.profile = 'manager';
for (let i = 0; i < 30; i++) liveStore.messages.push(row('user', `u${i}`, `Question number ${i}.`));
liveStore.messages.push(post('early-post', 'The restore of the staging database is complete.'),
  ...Array.from({length: 30}, (_, i) => row('user', `later${i}`, `Later question ${i}.`)));

const engine = 'Chat.activeTurnEngineFor(document.getElementById("messages"))';
const rowIds = 'Array.from(document.querySelectorAll("#messages > [data-message-id]"), (n) => n.dataset.messageId)';
const holders = 'Object.fromEntries(Array.from(document.querySelectorAll("#messages [data-folded-message-id]"), '
  + '(n) => [n.dataset.foldedMessageId, n.closest("[data-message-id]").dataset.messageId]))';
const toggle = (id) => `[data-message-id="${id}"] .also-in-toggle`;
const toggleTexts = (id) => `Array.from(document.querySelectorAll('${toggle(id)}'), (b) => b.textContent)`;
const panelShown = (id) => `document.querySelector('[data-folded-message-id="${id}"]').offsetHeight > 0`;

let server = null;
let chrome = null;
let profileDir = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'also-in-'));
  chrome = await launchChrome(profileDir, '1280,900');
  server = http.createServer((req, res) => {
    if ([store, liveStore].some((chatStore) => answerChatRequest(req, res, chatStore))) return;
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

async function openStore(chatStore) {
  const {page} = await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, chatStore.sessionId);
  await until(() => page.evaluate('document.querySelector("#messages .round-buttons, #messages > [data-message-id]") '
    + '!== null'), 'the list to paint');
  return page;
}

async function append(page, msg) {
  await page.evaluate(`Chat.appendMessageObject(${JSON.stringify(msg)}, SESSION_ID, false)`);
}

test('a post that repeats a web reply of its round folds into it, any other post keeps its row', async () => {
  const page = await openStore(store);
  const folded = {...FOLDED, 'head-post': 'head-web'};
  await until(async () => Object.keys(await page.evaluate(holders)).length === Object.keys(folded).length,
    'the posts to fold');
  await saveProofScreenshot(page);
  assert.deepEqual(await page.evaluate(holders), folded);
  assert.deepEqual(await page.evaluate(toggleTexts('page-web')), ['Also in Slack']);
  const all = ['head-web', ...Object.values(ROUNDS).flat().map((msg) => msg.id)];
  assert.deepEqual(await page.evaluate(rowIds), all.filter((id) => !folded[id]));
  assert.deepEqual(await page.evaluate(toggleTexts('chats-web')),
    ['Also in Discord', 'Also in Feishu', 'Also in Slack']);
  assert.equal(await page.evaluate('document.querySelector("#messages [data-folded-message-id] .round-buttons")'),
    null, 'a folded post has no buttons of its own');

  // A jump to a folded post's id lands on the reply that holds it.
  assert.equal(await page.evaluate(`${engine}.revealMessage("page-post").dataset.messageId`), 'page-web');

  await page.evaluate('setChatView("everything")');
  await until(() => page.evaluate('document.querySelector("#messages .also-in-toggle, '
    + '#messages [data-folded-message-id]") === null'), 'Everything to drop the buttons and the posts');
});

test('the button opens the post by keyboard and pointer, and it stays open over a new projection', async () => {
  const page = await openStore(store);
  await until(() => page.evaluate(`document.querySelector('${toggle('page-web')}') !== null`), 'the button');
  const expanded = `document.querySelector('${toggle('page-web')}').getAttribute('aria-expanded')`;
  assert.equal(await page.evaluate(expanded), 'false');
  assert.equal(await page.evaluate(panelShown('page-post')), false);

  await page.evaluate(`document.querySelector('${toggle('page-web')}').focus()`);
  for (const type of ['keyDown', 'keyUp']) {
    await page.send('Input.dispatchKeyEvent', {type, key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13,
      ...(type === 'keyDown' ? {text: '\r'} : {})});
  }
  await until(async () => (await page.evaluate(expanded)) === 'true', 'Enter to open the post');
  assert.equal(await page.evaluate(panelShown('page-post')), true);
  assert.equal(await page.evaluate(panelShown('retelling')), true);
  assert.match(await page.evaluate('document.querySelector(\'[data-folded-message-id="page-post"]\').textContent'),
    /Posted to Slack thread/);

  await append(page, web('after', 'One more thing.'));
  await page.evaluate('setChatView("everything")');
  await page.evaluate('setChatView("foryou")');
  await until(() => page.evaluate(`document.querySelector('${toggle('page-web')}') !== null`), 'For you again');
  assert.equal(await page.evaluate(expanded), 'true');

  await pointerClick(page, toggle('page-web'));
  assert.equal(await page.evaluate(expanded), 'false');
  assert.equal(await page.evaluate(panelShown('page-post')), false);

  await page.send('Emulation.setDeviceMetricsOverride', {width: 411, height: 830, deviceScaleFactor: 1, mobile: true});
  assert.ok(await page.evaluate('(() => { const list = document.getElementById("messages"); '
    + 'return list.scrollWidth <= list.clientWidth && Array.from(list.querySelectorAll(".bubble-time-row *"), '
    + '(el) => el.getBoundingClientRect().right <= el.closest(".bubble-time-row").getBoundingClientRect().right + 0.5)'
    + '.every(Boolean); })()'), 'the buttons and the round\'s group fit in their bubbles on a phone');
});

test('a post folds when its web reply arrives or an older page brings it, and the reader keeps the place', async () => {
  const page = await openStore(liveStore);
  await until(() => page.evaluate('document.querySelector(\'[data-message-id="early-post"]\') !== null'),
    'the post to have its own row before the reply');

  // The reader scrolls up to the post itself, the row that is about to go.
  const above = '(() => { const list = document.getElementById("messages"); '
    + 'return document.querySelector(\'[data-message-id="u29"]\').getBoundingClientRect().top '
    + '- list.getBoundingClientRect().top; })()';
  // Two scrolls: the engine reads a scroll's direction against the one before it.
  const toPost = 'list.scrollTop += document.querySelector(\'[data-message-id="early-post"]\')'
    + '.getBoundingClientRect().top - list.getBoundingClientRect().top';
  for (const move of ['list.scrollTop -= 5', toPost]) {
    await page.evaluate(`new Promise((resolve) => { const list = document.getElementById("messages"); ${move}; `
      + 'requestAnimationFrame(() => requestAnimationFrame(resolve)); })');
  }
  await until(() => page.evaluate(`${engine}.pinnedIntent === false`), 'the list to unpin');
  const before = await page.evaluate(above);

  await append(page, web('late-web', 'The restore of the staging database is complete.'));
  await until(async () => (await page.evaluate(holders))['early-post'] === 'late-web', 'the post to fold');
  assert.ok(Math.abs(await page.evaluate(above) - before) <= 1, 'the rows above the post stay where they were');

  // A post after its reply never takes a row.
  await append(page, end('live-end'));
  await append(page, web('live-web', 'The index rebuild took four minutes.'));
  await append(page, post('live-post', 'The index rebuild took four minutes.'));
  await until(async () => (await page.evaluate(holders))['live-post'] === 'live-web', 'the live post to fold');
  assert.ok(!(await page.evaluate(rowIds)).includes('live-post'));

  await page.evaluate(`${engine}.prependMessages(${JSON.stringify(
    [web('old-web', 'The old report is filed.'), post('old-post', 'The old report is filed.'), end('old-end')])})`);
  await until(async () => (await page.evaluate(holders))['old-post'] === 'old-web', 'the older post to fold');
});
