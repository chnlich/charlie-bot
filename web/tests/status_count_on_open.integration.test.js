// ---------------------------------------------------------------------------
// The waiting count on the Status tab of a session that opens in another view, in a headless Chrome. The page is the
// chat page of chat_page.fixture.js with the status panel's loader as the document carries it: the panel module and its
// helpers travel only when the loader asks for them. The server answers the status poll's has_waiting_items flag and
// the status read, and the tests never select the Status view.
//
// Checks:
// - a login ask alone, of a session the sidebar lists no row for, counts on the first load;
// - a login ask counts on a switch to a session from the row fact the list holds, before any poll answers it;
// - an ask that starts on an open page counts after the next poll, and leaves once it ends;
// - a session with no stored item and no ask downloads none of the panel's files.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {answerChatRequest, chatPageHtml, createChatStore, openChatPage, sessionBootstrap} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {until} = require('./session_page_fixture');

const ASKING = 'demo-login-wait';
const QUIET = 'demo-quiet';
const PANEL_FILES = ['/static/js/comment_post.js', '/static/js/reply_shortcuts.js',
  '/static/js/chat/status-shortcuts.js', '/static/js/chat/status-panel.js'];
const COUNT_WAIT_MS = 8000;

const LOGIN_ROW = {
  login: 'alpha', link: '/host-auth#login:alpha', text: 'Log in to Alpha', context: null,
  shown_since: '2026-11-19T08:00:00Z', own_item: null,
  sources: [{kind: 'login_watch', session_id: ASKING, name: 'Holder', task: null}],
};

let profileDir = null;
let chrome = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'status-count-chrome-'));
  chrome = await launchChrome(profileDir, '1280,900');
});
after(() => {
  if (chrome) stopChrome(chrome);
  fs.rmSync(profileDir, {recursive: true, force: true});
});

const storeOf = (sessionId) => Object.assign(createChatStore(sessionId), {profile: 'manager'});

// The page's socket: every open and subscribe answers with a finished catch-up, which releases the status poll as on
// a live page. `window.__notice` delivers a server frame on the open socket.
const SOCKET_STUB = `<script>
window.WebSocket = class {
  static OPEN = 1;
  constructor() {
    this.readyState = 0;
    window.__notice = (frame) => this.frame(frame);
    setTimeout(() => {
      this.readyState = 1;
      this.onopen?.({});
      this.catchUp(SESSION_ID, 0);
    });
  }
  frame(frame) { this.onmessage?.({data: JSON.stringify(frame)}); }
  catchUp(sessionId, subscription) {
    this.frame({type: 'catchup_complete', session_id: sessionId, subscription, event_total: 0, uptime_ms: 0,
      asset_version: STATIC_ASSET_VERSION});
  }
  send(text) {
    const {type, session_id, subscription} = JSON.parse(text);
    if (type !== 'subscribe') return;
    setTimeout(() => {
      this.frame({type: 'subscribed', session_id, subscription});
      this.catchUp(session_id, subscription);
    });
  }
  close() {}
};
</script>`;

// The chat page as the document carries it: the fixture runs a loaded-on-demand module's helpers ahead of it, so
// their tags leave again and only the loader can bring them.
function documentHtml(store) {
  let html = chatPageHtml(store);
  for (const file of PANEL_FILES) html = html.replace(`<script src="${file}"></script>`, '');
  // The fixture's sidebar holds no list, and the boot writes one (restoreSidebarFromUrl) before it starts the poll.
  return html.replace('<body ', `${SOCKET_STUB}<body `)
    .replace('<div id="sidebar" style="display:none">', '<div id="sidebar" style="display:none"><div id="session-list"></div>');
}

// The server's state. `asks` holds the sessions that hold a login ask; `polled` those the status poll answers a row for.
function startServer(server) {
  const respond = (res, type, body) => {
    res.writeHead(200, {'Content-Type': type});
    res.end(body);
  };
  const json = (res, body) => respond(res, 'application/json', JSON.stringify(body));
  const http_ = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    server.requests.push(url.pathname);
    const session = url.searchParams.get('session');
    if (url.pathname === '/' && session) return respond(res, 'text/html; charset=utf-8', documentHtml(storeOf(session)));
    const bootstrap = url.pathname.match(/^\/api\/sessions\/([^/]+)\/bootstrap$/);
    if (bootstrap) return json(res, sessionBootstrap(storeOf(bootstrap[1])));
    if (url.pathname === '/api/sessions/status') {
      const rows = Object.fromEntries(server.polled.map((id) => [id, {
        has_unread: false, has_running_tasks: false, thinking_since: null, has_waiting_items: server.asks.has(id),
      }]));
      return json(res, {token: 'token-' + server.requests.length, rows, gone: []});
    }
    if (url.pathname === '/api/internal/web/status') {
      const id = url.searchParams.get('session_id');
      return json(res, {
        session_id: id, own_task_state: 'open', web_status: null, descendants: [], children: [], derived_waiting: [],
        login_waiting: server.asks.has(id) ? [LOGIN_ROW] : [],
      });
    }
    if (answerChatRequest(req, res, storeOf(ASKING))) return undefined;
    return json(res, {});
  });
  return new Promise((resolve) => http_.listen(0, '127.0.0.1', () => resolve(http_)));
}

async function withPage(sessionId, {asks = [], polled = [ASKING, QUIET]}, check) {
  const server = {asks: new Set(asks), polled, requests: []};
  const listening = await startServer(server);
  try {
    const {page, targetId} = await openChatPage(
      chrome.cdp, `http://127.0.0.1:${listening.address().port}`, sessionId);
    try {
      await check(page, server);
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId});
    }
  } finally {
    listening.closeAllConnections();
    listening.close();
  }
}

// The count the Status tab shows, or '' while it shows none.
const shownCount = (page) => page.evaluate(`(() => {
  const badge = document.getElementById('status-waiting-count');
  return badge.classList.contains('hidden') ? '' : badge.textContent.trim();
})()`);

// Waits for the tab to show `expected`, then returns what it shows, so a page that never does fails on an assertion.
async function countAfterWait(page, expected) {
  await until(async () => (await shownCount(page)) === expected, 'the count', COUNT_WAIT_MS).catch(() => {});
  return shownCount(page);
}

const panelRequests = (server) => server.requests.filter((pathname) => PANEL_FILES.includes(pathname));

const statusViewHidden = (page) => page.evaluate(
  'document.getElementById("status-panel").classList.contains("hidden")');

test('a login ask of a session with no sidebar row counts on the Status tab as the page loads',
  () => withPage(ASKING, {asks: [ASKING]}, async (page) => {
    const count = await countAfterWait(page, '1');
    await saveProofScreenshot(page);
    assert.equal(count, '1');
    assert.equal(await statusViewHidden(page), true, 'the count needs no visit to the Status view');
  }));

test('a switch to a session whose listed row waits counts the ask before any poll answers it',
  () => withPage(QUIET, {asks: [ASKING], polled: [QUIET]}, async (page) => {
    await page.evaluate(`Sidebar.applyListingFacts(
      [{id: '${ASKING}', status: 'active', has_waiting_items: true}], Sidebar.factSeqAtRequest())`);
    await page.evaluate(`switchSession('${ASKING}')`);
    assert.equal(await countAfterWait(page, '1'), '1');
  }));

test('an ask that starts on an open page counts after a poll, and leaves once it ends',
  () => withPage(ASKING, {}, async (page, server) => {
    await page.evaluate('pollSessionStatus()');
    assert.deepEqual(panelRequests(server), [], 'nothing waits yet');
    server.asks.add(ASKING);
    await page.evaluate('pollSessionStatus()');
    assert.equal(await countAfterWait(page, '1'), '1');
    server.asks.delete(ASKING);
    await page.evaluate(`window.__notice({type: 'web_status_subtree'})`);
    assert.equal(await countAfterWait(page, ''), '');
  }));

test('a session with no stored item and no login ask downloads none of the panel files',
  () => withPage(QUIET, {asks: [ASKING]}, async (page, server) => {
    await page.evaluate('pollSessionStatus()');
    await page.evaluate('pollSessionStatus()');
    assert.equal(await shownCount(page), '');
    assert.deepEqual(panelRequests(server), []);
  }));
