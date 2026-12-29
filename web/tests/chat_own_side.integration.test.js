// The side a chat platform's message stands on, on the real page in a headless Chrome (chat_page.fixture.js): the
// user's own stands on the right like a typed message, and every other one on the left. The server's sender_role
// says whose a message is. All names, ids and texts are invented.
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

const row = (role, id, content, extra = {}) => ({role, id, content, timestamp: '2026-12-24T10:00:00Z', ...extra});
const arrival = (id, platform, senderRole, content, extra = {}) => row('agent_message', id, content, {
  from_session_name: 'Sam Example',
  [platform]: {listener_arrival: 'thread', ...(senderRole && {sender_role: senderRole}), ...extra},
});

const RIGHT = ['typed', 'slack-own', 'discord-own', 'feishu-own', 'long-own'];
const LEFT = ['posted', 'colleague', 'bot', 'no-role', 'github', 'github-own', 'nudge', 'auto-reply'];

const store = createChatStore('own-side');
store.profile = 'manager';
store.messages.push(
  row('user', 'typed', 'Typed on the web page: please check the export job.'),
  arrival('slack-own', 'slack', 'operator', 'Same request from Slack: is the export done?\nSecond line.'),
  arrival('discord-own', 'discord', 'operator', 'Ask <@100200> from Discord.', {sender_user_id: '100200'}),
  arrival('feishu-own', 'feishu', 'operator', 'From Feishu.'),
  arrival('long-own', 'slack', 'operator', 'A long line of a pasted log. '.repeat(200)),
  row('thread_reply', 'posted', 'The export finished. All files are there.', {platform: 'slack'}),
  arrival('colleague', 'slack', 'other', 'Can I use the new files now?'),
  arrival('bot', 'discord', 'bot', 'Nightly build passed.'),
  arrival('no-role', 'feishu', null, 'A message whose sender is not known.'),
  arrival('github', 'github', 'other', '**Comment**: looks good'),
  arrival('github-own', 'github', 'operator', '**Comment**: I wrote this one'),
  arrival('nudge', 'slack', 'operator', 'The turn failed; answer again.', {nudge_of: 'slack-own'}),
  arrival('auto-reply', 'slack', 'other', '[AI auto reply] Done.'),
  row('separator', 's1', '', {event_index: 20, thinking_seconds: 4}),
);
// Slack's own form of a message, the text the page shows and its links as [text, target].
const URL_A = 'https://e.com/a?x=1&y=2';
const FORMS = [
  ['labelled', 'see <https://e.com/doc|the doc> now', 'see the doc now', [['the doc', 'https://e.com/doc']]],
  ['bare', 'see <https://e.com/doc> or https://e.com/typed', 'see https://e.com/doc or https://e.com/typed',
    [['https://e.com/doc', 'https://e.com/doc']]],
  ['escaped', '<https://e.com/a?x=1&amp;y=2|https://e.com/a?x=1&amp;y=2>', URL_A, [[URL_A, URL_A]]],
  ['two', '<https://e.com/1|one> &amp; <mailto:sam@e.com|two>', 'one & two',
    [['one', 'https://e.com/1'], ['two', 'mailto:sam@e.com']]],
  ['markup', '<https://e.com/q?"onmouseover="x|&lt;img src=x&gt; "quoted">', '<img src=x> "quoted"',
    [['<img src=x> "quoted"', 'https://e.com/q?"onmouseover="x']]],
  ['script', '<javascript:alert(1)|x>', '<javascript:alert(1)|x>', []],
  ['ordinary', 'a &lt; b &amp;&amp; c &gt; d, &lt;https://e.com&gt; &amp;lt;', 'a < b && c > d, <https://e.com> &lt;', []],
  ['mention', 'ask <@U100> about <https://e.com|it>', 'ask @someone about it', [['it', 'https://e.com']]],
];
const forms = createChatStore('slack-form');
forms.profile = 'manager';
for (const [name, content] of FORMS) {
  forms.messages.push(arrival(`own-${name}`, 'slack', 'operator', content),
    arrival(`other-${name}`, 'slack', 'other', content));
}
forms.messages.push(arrival('discord-form', 'discord', 'operator', '<https://e.com|x> &amp;'),
  arrival('feishu-form', 'feishu', 'other', '<https://e.com|x> &amp;'));

const live = arrival('live-own', 'slack', 'operator', 'A message that arrives while the page is open.');

let server = null;
let chrome = null;
let profileDir = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'own-side-'));
  chrome = await launchChrome(profileDir, '1280,900');
  server = http.createServer((req, res) => {
    if (answerChatRequest(req, res, store) || answerChatRequest(req, res, forms)) return;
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

async function open() {
  const {page} = await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, store.sessionId);
  await until(() => page.evaluate('document.querySelector(\'[data-message-id="typed"]\') !== null'),
    'the history to paint');
  return page;
}

// The side each shown row's bubble stands on, as {id: 'left' | 'right'}: which edge of the row it is nearer to.
const SIDES = `Object.fromEntries(Array.from(document.querySelectorAll('#messages [data-message-id]'), (row) => {
  const outer = row.getBoundingClientRect();
  const inner = row.firstElementChild?.getBoundingClientRect();
  if (!inner || inner.width === 0) return null;
  return [row.dataset.messageId, outer.right - inner.right < inner.left - outer.left ? 'right' : 'left'];
}).filter(Boolean))`;

function assertSides(sides, ids) {
  for (const id of ids) {
    if (RIGHT.includes(id) || id === 'live-own') assert.equal(sides[id], 'right', `${id} stands on the right`);
    if (LEFT.includes(id)) assert.equal(sides[id], 'left', `${id} stands on the left`);
  }
}

test('the user\'s own platform messages stand on the right in For you and in Everything', async () => {
  const page = await open();
  await saveProofScreenshot(page);
  const forYou = await page.evaluate(SIDES);
  for (const id of [...RIGHT, 'posted', 'colleague', 'bot', 'no-role', 'github', 'github-own', 'auto-reply']) {
    assert.ok(forYou[id], `For you shows ${id}`);
  }
  assertSides(forYou, Object.keys(forYou));

  await page.evaluate('document.querySelector(\'[data-chat-view-option="everything"]\').click()');
  await until(async () => (await page.evaluate(SIDES)).typed !== undefined, 'Everything to paint');
  const everything = await page.evaluate(SIDES);
  for (const id of RIGHT) assert.equal(everything[id], 'right', `${id} stands on the right in Everything`);
  assertSides(everything, Object.keys(everything));
});

test('a live arrival takes its side at once, and a long own message folds as a typed one does', async () => {
  const page = await open();
  await page.evaluate(`appendMessageObject(${JSON.stringify(live)}, 'own-side', false)`);
  await until(async () => (await page.evaluate(SIDES))['live-own'] !== undefined, 'the live arrival to paint');
  assert.equal((await page.evaluate(SIDES))['live-own'], 'right');
  await until(() => page.evaluate(
    'document.querySelector(\'[data-message-id="long-own"] .user-msg-fold\')?.dataset.overflows === "true"'),
  'the long message to fold');
});

// The contrast of each text of an own bubble's platform line against what paints behind it, lowest first.
const HEADER_CONTRAST = `(() => {
  const canvas = document.createElement('canvas').getContext('2d', {willReadFrequently: true});
  const paint = (layers) => {
    for (const color of layers) { canvas.fillStyle = color; canvas.fillRect(0, 0, 1, 1); }
    return Array.from(canvas.getImageData(0, 0, 1, 1).data.slice(0, 3), (c) => {
      const s = c / 255;
      return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
    }).reduce((sum, c, i) => sum + c * [0.2126, 0.7152, 0.0722][i], 0);
  };
  const header = document.querySelector('[data-message-id="slack-own"] .user-msg-bubble > div');
  return Math.min(...Array.from(header.querySelectorAll('span'), (span) => {
    const layers = [];
    for (let node = span; node; node = node.parentElement) {
      layers.unshift(getComputedStyle(node).backgroundColor);
    }
    const back = paint(layers);
    const fore = paint([...layers, getComputedStyle(span).color]);
    return (Math.max(fore, back) + 0.05) / (Math.min(fore, back) + 0.05);
  }));
})()`;

test('an own bubble\'s badge and small text read on the blue, and a phone width does not overflow', async () => {
  const page = await open();
  assert.ok(await page.evaluate(HEADER_CONTRAST) >= 4.5, 'contrast of the platform line');
  await page.send('Emulation.setDeviceMetricsOverride',
    {width: 411, height: 830, deviceScaleFactor: 1, mobile: true});
  await until(() => page.evaluate('window.innerWidth === 411'), 'the phone width');
  assert.equal(await page.evaluate(`Array.from(document.querySelectorAll('#messages .user-msg-bubble'))
    .filter((bubble) => {
      const box = bubble.getBoundingClientRect();
      return box.left < 0 || box.right > window.innerWidth || bubble.scrollWidth > bubble.clientWidth;
    }).length`), 0);
});

// The text of one message's body and its links.
const shown = (id) => `(() => {
  const row = document.querySelector('#messages [data-message-id="${id}"]');
  const body = row.querySelector('.whitespace-pre-wrap');
  return {text: body.textContent, elements: body.querySelectorAll('*').length,
    links: Array.from(body.querySelectorAll('a'), (a) => [a.textContent, a.getAttribute('href')])};
})()`;

test('a Slack message shows its links and escapes as Slack does, and other platforms keep their text', async () => {
  const {page} = await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, forms.sessionId);
  await until(() => page.evaluate('document.querySelector(\'[data-message-id="feishu-form"]\') !== null'),
    'the history to paint');
  await saveProofScreenshot(page);
  const check = async (view) => {
    for (const [name, , text, links] of FORMS) {
      for (const id of [`own-${name}`, `other-${name}`]) {
        assert.deepEqual(await page.evaluate(shown(id)), {text, elements: links.length, links}, `${id} in ${view}`);
      }
    }
    for (const id of ['discord-form', 'feishu-form']) {
      assert.deepEqual(await page.evaluate(shown(id)), {text: '<https://e.com|x> &amp;', elements: 0, links: []}, id);
    }
  };
  await check('For you');
  await page.evaluate('document.querySelector(\'[data-chat-view-option="everything"]\').click()');
  await until(() => page.evaluate('document.querySelector(\'[data-message-id="own-mention"]\') !== null'),
    'Everything to paint');
  await check('Everything');
  assert.equal(await page.evaluate(`(() => {
    const link = document.querySelector('[data-message-id="own-labelled"] .platform-link');
    return getComputedStyle(link).color === getComputedStyle(link.parentElement).color;
  })()`), true, 'a link on the own bubble reads in the text color');
});
