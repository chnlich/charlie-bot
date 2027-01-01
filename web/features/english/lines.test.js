const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const {answerChatRequest, chatPageHtml, createChatStore, openChatPage} = require('../../tests/chat_page.fixture');
const {launchChrome, stopChrome} = require('../../tests/lib/browser_driver');
const {until} = require('../../tests/session_page_fixture');

const template = file => fs.readFileSync(path.join(__dirname, 'templates/english', file), 'utf8');
const part = template('page_scripts.html').replace(/{% include .*?%}/, () => template('lines.js'))
  .replace(/{%.*?%}/g, '');
const row = {
  event_id: 'saved',
  en: 'Can we **rule out** a stale cache before we change the retry policy?',
  why: 'Use rule out to exclude one possible cause.',
};

test('English lines follow the echo, repaint and reconnect and treat both fields as text', async t => {
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'english-lines-'));
  const chrome = await launchChrome(profile, '1280,900');
  t.after(async () => {
    await stopChrome(chrome);
    fs.rmSync(profile, {recursive: true, force: true});
  });
  const store = createChatStore('cache-test');
  store.profile = 'manager';
  const message = (role, id, content) => ({role, id, content, timestamp: '2026-10-08T12:00:00Z'});
  store.messages = [
    message('user', 'first', 'What did the retry trace show?'),
    message('web_reply', 'answer', 'Both requests returned an old result. The cache entry was still valid.'),
    message('user', 'temp', 'Before the retry change, can we drop the stale cache idea?'),
  ].map((msg, event_index) => ({...msg, event_index}));
  const rows = [];
  const server = http.createServer((req, res) => {
    if (req.url.startsWith('/?session=')) {
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      return res.end(chatPageHtml(store, {scripts: part}));
    }
    if (req.url.endsWith('/english-lines')) return res.end(JSON.stringify(rows));
    if (!answerChatRequest(req, res, store)) res.writeHead(404).end();
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  t.after(() => {
    server.closeAllConnections();
    server.close();
  });
  const base = 'http://127.0.0.1:' + server.address().port;
  const {page} = await openChatPage(chrome.cdp, base, store.sessionId);
  const line = 'document.querySelector("[data-message-id=saved] .english-line")';
  const wait = () => until(() => page.evaluate('Boolean(' + line + ')'), 'line under the saved message');
  await until(() => page.evaluate('!!document.querySelector("[data-message-id=temp]")'), 'the outgoing message');
  await page.evaluate(`Chat.activeTurnEngineFor(document.getElementById('messages'))
    .rekeyMessage({id:'temp',role:'user'}, {id:'saved',role:'user'})`);
  await page.evaluate(`wsMessageHandlers.get('english_line').handler(${JSON.stringify(row)})`);
  await wait();
  assert.equal(await page.evaluate(line + '.querySelector("strong").textContent'), 'rule out');
  assert.equal(await page.evaluate(`(() => {
    const button = ${line};
    const bubble = button.parentElement.querySelector('.user-msg-bubble');
    return button.getBoundingClientRect().right - bubble.getBoundingClientRect().right;
  })()`), 0);
  await page.evaluate(line + '.focus()');
  for (const type of ['keyDown', 'keyUp']) {
    await page.send('Input.dispatchKeyEvent', {type, key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13,
      text: type === 'keyDown' ? '\r' : undefined});
  }
  assert.equal(await page.evaluate(line + '.getAttribute("aria-expanded")'), 'true');
  await page.evaluate(line + '.click()');
  assert.equal(await page.evaluate(line + '.getAttribute("aria-expanded")'), 'false');
  for (const view of ['everything', 'foryou']) {
    await page.evaluate(`setChatView('${view}')`);
    await wait();
  }
  const html = '<img src=x onerror=alert(1)>';
  rows.push({event_id: 'first', en: html, why: html});
  await page.evaluate('Promise.all(wsConnectHandlers.map(fn => fn({afterNetworkLoss:true})))');
  const first = 'document.querySelector("[data-message-id=first] .english-line")';
  assert.equal(await page.evaluate(first + '.textContent'), html + html);
  assert.equal(await page.evaluate(first + '.querySelectorAll("img").length'), 0);
  store.messages[2].id = 'saved';
  rows.splice(0, rows.length, row);
  await page.evaluate('window.reloadingTestPage = true');
  await page.send('Page.reload');
  await until(() => page.evaluate('!window.reloadingTestPage && window.sessionRendered >= 1'), 'reload');
  await wait();
  await until(() => page.evaluate('!!document.querySelector("[data-message-id=first]")'), 'the reloaded history');
  const scroll = await page.evaluate(`(() => {
    const list = document.getElementById('messages');
    const fragment = document.createDocumentFragment();
    for (let i = 0; i < 32; i++) {
      const node = document.createElement('div');
      node.dataset.messageId = 'late' + i;
      node.dataset.messageRole = 'user';
      node.style.minHeight = '65px';
      node.innerHTML = '<div class="user-msg-bubble">Which file changed?</div>';
      fragment.append(node);
    }
    list.append(fragment);
    const line = wsMessageHandlers.get('english_line').handler;
    const add = id => line({...${JSON.stringify(row)}, event_id: id});
    const anchor = list.querySelector('[data-message-id=late12]');
    list.scrollTop += anchor.getBoundingClientRect().top - list.getBoundingClientRect().top + 5;
    const before = anchor.getBoundingClientRect().top;
    add('late1');
    const change = anchor.getBoundingClientRect().top - before;
    list.scrollTop = list.scrollHeight;
    add('late31');
    return [change, list.scrollHeight - list.clientHeight - list.scrollTop];
  })()`);
  assert.ok(scroll.every(delta => Math.abs(delta) <= 1), JSON.stringify(scroll));
});
