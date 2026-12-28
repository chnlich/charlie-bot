// What a session's listened places draw on the real chat page in a headless Chrome (chat_page.fixture.js, with the
// chat_threads page scripts): the header pill and the sidebar line name chat places and count pull requests, For you
// draws no listener row on a load, a live event or an older page, and Everything draws them all.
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
const {readPackageStatic} = require('./lib/static_sources');
const {until} = require('./session_page_fixture');

const featureScript = (name) => `<script>${readPackageStatic('features', 'chat_threads', name)}</script>`;
const PARTS = {
  header_scripts: `<style>${readPackageStatic('features', 'chat_threads', 'listener-ui.css')}</style>`
    + featureScript('listener-ui.js'),
  scripts: featureScript('listeners.js'),
};

const pull = (number) => ({platform: 'github', place: `example.tools.${number}`,
  label: `GitHub example/tools#${number}`, scope: 'pull_request'});
const NINE = Array.from({length: 9}, (_, i) => pull(101 + i));
const thread = (name) => ({platform: 'slack', place: name, label: `Slack #${name} thread 1.2`, scope: 'thread'});
const KINDS = ['attached', 'removed', 'moved_here', 'moved_away', 'not_found', 'switched'];

const listenerRow = (kind, id) => ({role: 'listener', id, kind, label: 'GitHub example/tools#101',
  scope: 'pull_request', count: 0, other_session_id: 'other', other_session_name: 'Other', content: kind,
  timestamp: null});
const row = (role, id, content) => ({role, id, content, timestamp: null});

// The session's places as the session read answers them; a test changes them before it sends a live event.
const sessions = new Map();
const stores = new Map();
const rowRefreshes = [];
let server = null;
let chrome = null;
let profileDir = null;

function addSession(id, messages, listeners, older = null) {
  const store = createChatStore(id);
  store.profile = 'manager';
  store.messages = messages.map((message, index) => ({...message, event_index: index}));
  if (older) store.returning = {lastSeenSeq: messages.length, newCount: 0};
  stores.set(id, {store, older});
  sessions.set(id, listeners);
}

addSession('rows', [row('user', 'u1', 'Please fix the findings.'), ...KINDS.map((kind) => listenerRow(kind, kind)),
  row('web_reply', 'r1', 'All nine are open.')], NINE);
addSession('only', KINDS.map((kind) => listenerRow(kind, kind)), NINE);
addSession('older', [row('user', 'u1', 'Go on.'), row('web_reply', 'r1', 'Done.')], NINE,
    [row('web_reply', 'r0', 'An older answer.'), ...KINDS.map((kind) => listenerRow(kind, `old-${kind}`))]);

function answer(req, res) {
  const url = new URL(req.url, 'http://127.0.0.1');
  const json = (body) => {
    res.writeHead(200, {'Content-Type': 'application/json'});
    res.end(JSON.stringify(body));
  };
  if (url.searchParams.has('ids')) rowRefreshes.push(url.searchParams.get('ids'));
  const [, api, resource, id, sub] = url.pathname.split('/');
  if (api === 'api' && resource === 'sessions' && sessions.has(id)) {
    if (!sub) return json({id, name: id, status: 'active', archived: false, listeners: sessions.get(id)});
    const before = url.searchParams.get('before');
    if (sub === 'events' && stores.get(id).older && before !== String(Number.MAX_SAFE_INTEGER)) {
      return json({messages: stores.get(id).older, has_more: false, next_before: 0});
    }
  }
  const entry = stores.get(url.searchParams.get('session'));
  if (url.pathname === '/' && entry) {
    res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
    return res.end(chatPageHtml(entry.store, PARTS));
  }
  const fileOwner = stores.get(id) ?? stores.get('rows');
  if (!answerChatRequest(req, res, fileOwner.store)) {
    res.writeHead(404);
    res.end();
  }
}

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'listener-places-'));
  chrome = await launchChrome(profileDir, '1280,900');
  server = http.createServer(answer);
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
});

after(async () => {
  await stopChrome(chrome);
  server.closeAllConnections();
  await new Promise((resolve) => server.close(resolve));
  fs.rmSync(profileDir, {recursive: true, force: true});
});

const open = async (id) =>
  (await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, id)).page;
const PILL = 'document.querySelector("#header-session-platform .listener-pill")';
const pillText = (page) => page.evaluate(`(${PILL}?.textContent ?? '').replace(/\\s+/g, ' ').trim()`);
const listenerRows = (page) =>
  page.evaluate('document.querySelectorAll(\'#messages [data-message-role="listener"]\').length');

test('a session with listener rows counts its pull requests and For you draws none of the rows', async () => {
  const page = await open('rows');
  await until(() => page.evaluate('document.querySelector(\'#messages [data-message-id="r1"]\') !== null'),
    'the reply to paint');
  await saveProofScreenshot(page);
  assert.equal(await listenerRows(page), 0);
  assert.match(await pillText(page), /9 PRs/);
  await page.evaluate('Chat.setChatView("everything")');
  await until(async () => (await listenerRows(page)) === KINDS.length, 'Everything to draw every listener row');
});

test('a session that holds listener rows alone offers Everything in For you', async () => {
  const page = await open('only');
  await until(() => page.evaluate('document.querySelector("#messages .for-you-empty-action") !== null'),
    'the line that offers Everything');
  assert.equal(await listenerRows(page), 0);
});

test('an older page that a scroll loads draws no listener row in For you, and Everything draws them', async () => {
  const page = await open('older');
  await page.evaluate('document.getElementById("messages").dispatchEvent(new Event("scroll"))');
  await until(() => page.evaluate('document.querySelector(\'#messages [data-message-id="r0"]\') !== null'),
    'the older page to paint');
  assert.equal(await listenerRows(page), 0);
  await page.evaluate('Chat.setChatView("everything")');
  await until(async () => (await listenerRows(page)) === KINDS.length, 'Everything to draw the older rows');
});

test('a live attach and a live removal change the counts while For you is open', async () => {
  const page = await open('rows');
  const deliver = (message) => page.evaluate(
      `wsMessageHandlers.get('message').handler({message: ${JSON.stringify(message)}})`);
  await until(async () => (await pillText(page)).includes('9 PRs'), 'the pill');
  for (const [kind, listeners, text] of [['attached', [...NINE, pull(110)], '10 PRs'],
    ['removed', NINE.slice(0, 8), '8 PRs']]) {
    sessions.set('rows', listeners);
    rowRefreshes.length = 0;
    await deliver({...listenerRow(kind, `live-${kind}`), event_index: 100 + listeners.length});
    await until(async () => (await pillText(page)).includes(text), `the pill to read ${text}`);
    await until(() => rowRefreshes.includes('rows'), 'the sidebar row to be read again');
    assert.equal(await listenerRows(page), 0);
  }
  sessions.set('rows', NINE);
});

test('the sidebar line and the pill word each mix of places, and their hover text lists each pull request',
    async () => {
      const page = await open('rows');
      const draw = (listeners, status) => page.evaluate(`(() => {
        const box = document.createElement('div');
        box.innerHTML = sidebarListenerNote({listeners: ${JSON.stringify(listeners)}, status: '${status}'}, 'all');
        setListenerHeader({id: SESSION_ID, name: 'x', listeners: ${JSON.stringify(listeners)},
          archived: ${status === 'archived'}});
        const note = box.firstElementChild;
        const pill = ${PILL};
        const words = (el) => Array.from(el.querySelectorAll('.ln-scope, .ln-text, .ln-sep, .ln-prs, .lp-scope, .lp-label, '
          + '.lp-more, .lp-prs'), (part) => part.textContent).join(' ');
        return {note: words(note), pill: words(pill), title: note.title, label: note.getAttribute('aria-label'),
          pillTitle: pill.title, pillLabel: pill.getAttribute('aria-label'),
          dot: note.querySelector('.ln-dot')?.getAttribute('class') ?? '',
          paused: note.querySelector('.ln-pause') !== null && pill.querySelector('.lp-pause') !== null};
      })()`);
      const cases = [
        [[pull(101)], 'PR #101', 'PR #101'],
        [NINE, '9 PRs', '9 PRs'],
        [[thread('alerts'), ...NINE], '1 thread in #alerts · 9 PRs', '1 thread in #alerts · 9 PRs'],
        [[thread('alerts'), thread('ops'), ...NINE], '2 · 9 PRs', '1 thread in #alerts +1 · 9 PRs'],
      ];
      for (const [listeners, note, pill] of cases) {
        const drawn = await draw(listeners, 'active');
        assert.deepEqual([drawn.note, drawn.pill], [note, pill]);
        assert.equal(drawn.label, drawn.title);
        assert.equal(drawn.pillLabel, drawn.pillTitle);
        const pulls = listeners.filter((listener) => listener.scope === 'pull_request');
        const lines = drawn.title.split('\n');
        assert.equal(lines.length, listeners.length + 1, 'one line per place and one sentence for the pull requests');
        assert.deepEqual(lines.slice(-pulls.length), pulls.map((p) => p.label.replace('GitHub ', '')));
      }
      assert.match((await draw(NINE, 'active')).dot, /ln-dot github/);
      const archived = await draw(NINE, 'archived');
      assert.equal(archived.paused, true);
      assert.equal(archived.note, '9 PRs');
      assert.match(archived.title, /Archived/);
      const escaped = await draw([{...pull(1), label: 'GitHub a"<b>/c#1'}], 'active');
      assert.equal(escaped.title.split('\n')[1], 'a"<b>/c#1');
      assert.equal(escaped.note, 'PR #1');
    });
