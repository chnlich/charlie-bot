// A user message drawn below a row that was logged later than it names when a run took it, in the session's chat page in
// a headless Chrome: after a load, after an older page, and from the live frames.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {acceptChatPost, answerChatRequest, createChatStore, openChatPage} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {until} = require('./session_page_fixture');

const at = (day, minute) => `2026-04-0${day}T12:${minute}:00.000Z`;
const row = (role, id, index, minute, extra = {}) =>
  ({role, id, content: `${role} ${id}`, event_index: index, timestamp: at(2, minute), ...extra});

// The older page: a turn whose reply was logged after `waited` arrived.
const OLDER = [
  row('user', 'opening', 0, '00'),
  row('web_reply', 'first-reply', 3, '33'),
  row('separator', 'first-end', 4, '33', {content: ''}),
];
// The first screen. `waited` arrived during the older turn and the next run took it. `midway` was received by a running
// turn after that turn's step. `normal` opened its own turn.
const FIRST_SCREEN = [
  row('user', 'waited', 1, '19', {picked_up_at: at(2, '34')}),
  row('web_reply', 'second-reply', 6, '35'),
  row('separator', 'second-end', 7, '35', {content: ''}),
  row('user', 'normal', 8, '40', {picked_up_at: at(2, '40')}),
  row('user', 'midway', 9, '41', {picked_up_at: at(3, '42'), received_index: 11}),
  row('web_reply', 'step-reply', 10, '41'),
];

let server = null;
let chrome = null;
let profileDir = null;
const store = createChatStore('synthetic-session');
store.profile = 'manager';
store.messages = FIRST_SCREEN;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'waited-message-'));
  chrome = await launchChrome(profileDir);
  server = http.createServer(async (req, res) => {
    if (req.method === 'POST' && req.url === `/api/chat/${store.sessionId}/message`) {
      let body = '';
      for await (const chunk of req) body += chunk;
      acceptChatPost(store, JSON.parse(body));
      res.writeHead(202, {'Content-Type': 'application/json'});
      res.end('{}');
      return;
    }
    if (answerChatRequest(req, res, store)) return;
    res.writeHead(404);
    res.end();
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
});

after(async () => {
  if (chrome !== null) await stopChrome(chrome);
  if (server !== null) {
    server.closeAllConnections();
    server.close();
  }
  if (profileDir !== null) fs.rmSync(profileDir, {recursive: true, force: true});
});

// The pick-up part of each drawn user bubble's text, by message id; null for a bubble without one.
const MARKS = `Object.fromEntries([...document.querySelectorAll('#messages [data-message-role="user"]')]
  .map((node) => [node.dataset.messageId, node.textContent.match(/picked up (.*\\d [AP]M)/)?.[1] ?? null]))`;
const ENGINE = `Chat.activeTurnEngineFor(document.getElementById('messages'))`;
const CLOCK = /^\d{1,2}:\d{2} [AP]M$/;
const DAY_AND_CLOCK = /^Apr \d, /;

async function withPage(run) {
  const {page, targetId} = await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`,
    store.sessionId);
  try {
    await run(page);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
}

// The marks of Everything, after the check that For you gives `id` the same one.
async function marksInBothViews(page, id) {
  const views = [];
  for (const view of ['foryou', 'everything']) {
    await page.evaluate(`${ENGINE}.setView('${view}')`);
    // Everything builds its turns in idle time.
    await until(() => page.evaluate(`${JSON.stringify(id)} in ${MARKS}`), `${id} in ${view}`);
    views.push(await page.evaluate(MARKS));
  }
  assert.equal(views[0][id], views[1][id]);
  return views[1];
}

test('a waited message names its pick-up time in both views, and a message in its place does not', async () => {
  await withPage(async (page) => {
    await page.evaluate(`${ENGINE}.prependMessages(${JSON.stringify(OLDER)})`);
    const marks = await marksInBothViews(page, 'waited');
    await saveProofScreenshot(page);
    assert.match(marks.waited ?? '', CLOCK);
    assert.match(marks.midway ?? '', DAY_AND_CLOCK, 'a pick-up on another day names the date');
    assert.equal(marks.normal, null);
  });
});

test('a message that waits while the page is open gets its mark from the live frames', async () => {
  await withPage(async (page) => {
    const frame = (value) => page.evaluate(`handleWSEvent(${JSON.stringify(value)})`);
    const message = (entry) => frame({type: 'message', message: entry});
    await message(row('user', 'live', 20, '50'));
    await message(row('web_reply', 'late-reply', 21, '51'));
    await message(row('separator', 'late-end', 22, '51', {content: ''}));
    await frame({type: 'message_move', id: 'live'});
    assert.equal((await marksInBothViews(page, 'live')).live, null, 'no run has taken it yet');
    await page.evaluate(`${ENGINE}.setView('foryou')`);
    await frame({type: 'message_pickup', id: 'live', picked_up_at: at(2, '52')});
    assert.match((await page.evaluate(MARKS)).live ?? '', CLOCK);
    assert.match((await marksInBothViews(page, 'live')).live ?? '', CLOCK);
  });
});

const MESSAGE_ORDER = `[...document.querySelectorAll('#messages [data-message-id]')]
  .map(node => node.dataset.messageId)`;

async function userOrders(page, count) {
  const orders = {};
  for (const view of ['foryou', 'everything']) {
    await page.evaluate(`${ENGINE}.setView('${view}')`);
    await until(() => page.evaluate(`${MESSAGE_ORDER}.length >= ${count}`), `user messages in ${view}`);
    orders[view] = await page.evaluate(MESSAGE_ORDER);
  }
  return orders;
}

for (const feed of [
  ['a', 'b', '!b'],
  ['a', 'b', '!b', 'c', '!c'],
  ['a', 'b', 'c', '!b', '!c'],
  // `<id>` after '<' was pressed before a step that the server logged first, as a replay after a reconnect delivers it.
  ['<a', '<b', '!b'],
]) {
  test(`own sends keep their loaded order through ${feed.join(' ')}`, async () => {
    store.messages = [];
    try {
      await withPage(async (page) => {
        const frame = (message, type = 'message') =>
          page.evaluate(`handleWSEvent(${JSON.stringify({type, message})})`);
        const sends = new Map();
        let index = 0;
        for (const action of feed) {
          if (action.startsWith('!')) {
            const ask = sends.get(action.slice(1));
            const step = row('assistant', 'step-' + ask.id, index++, '01');
            store.messages.push(step);
            await frame(step);
            await frame(sends.get('a'));
            ask.received_index = index++;
            await frame(ask, 'message_update');
            continue;
          }
          const late = action.startsWith('<');
          const id = late ? action.slice(1) : action;
          const size = store.messages.length;
          await page.evaluate(`document.getElementById('msg-input').value = 'Question ${id}';
            document.getElementById('send-btn').click();`);
          await until(() => store.messages.length > size, 'the message POST');
          const ask = store.messages.at(-1);
          if (late) {
            const step = row('assistant', 'before-' + id, index++, '01');
            store.messages.splice(-1, 0, step);
            await frame(step);
          }
          Object.assign(ask, {id, event_index: index++, timestamp: at(2, '00')});
          sends.set(id, ask);
          await frame(ask);
        }
        const live = await userOrders(page, sends.size);
        await saveProofScreenshot(page);
        await withPage(async (loaded) => {
          assert.deepEqual(live, await userOrders(loaded, sends.size));
        });
      });
    } finally {
      store.messages = FIRST_SCREEN;
    }
  });
}
