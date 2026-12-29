// ---------------------------------------------------------------------------
// The sidebar's "Show all" in a headless Chrome with the real offline shell worker: the click reads the server's list,
// falls back to the stored list while the server gives no answer, and takes the server's list once it answers again.
// The page runs the real sidebar scripts over made-up rows. CHARLIEBOT_TEST_CHROME_BIN names the Chrome binary.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {iconTableScript, readStatic, scriptParts} = require('./lib/static_sources');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {openPage, until} = require('./session_page_fixture');
const {sessionColumns} = require('./session_context_stub');

const CSS_DIR = path.join(__dirname, '..', 'static', 'css');
const css = (name) => fs.readFileSync(path.join(CSS_DIR, name), 'utf8');
const WORKER = readStatic('offline-shell-worker.js');

// The page's scripts the sidebar list runs on, in the page's order.
const SCRIPTS = ['icons.js', 'utils.js', 'page-timers.js', 'sidebar/namespace.js', 'view-requests.js',
  'chat/namespace.js', 'chat/shared.js', 'sidebar/owed-read.js', 'sidebar/quiet-fold.js', 'sidebar/status.js',
  'sidebar/groups.js', 'sidebar/search-rows.js', 'sidebar/groups-render.js', 'sidebar/filters.js',
  'sidebar/last-state.js'].flatMap(scriptParts);
const PREVIEW_ROWS = 5;

const row = (id, name, overrides = {}) => ({
  id, name, group: 'Work', status: 'active', profile: 'manager', updated_at: '2026-04-02T10:00:00Z',
  last_viewed_at: new Date().toISOString(), ...overrides,
});
const rowsWith = ({exportWaits, searchUnread, added}) => [
  row('export', 'Export tool', {has_waiting_items: exportWaits}),
  row('search', 'Search page', {has_unread: searchUnread}),
  row('billing', 'Billing report'), row('login', 'Login screen'), row('docs', 'Docs index'),
  ...(added ? [row('draft', 'New draft')] : []),
  row('notes', 'Old notes'),
];
const BEFORE = rowsWith({exportWaits: false, searchUnread: true, added: false});
const AFTER = rowsWith({exportWaits: true, searchUnread: false, added: true});

let rows = BEFORE;
let serverDown = false;

function screenPayload() {
  return {$screen: {partial: true, counts: {Work: rows.length}}, ...sessionColumns(rows.slice(0, PREVIEW_ROWS))};
}

function pageHtml() {
  const scripts = SCRIPTS.map((name) => `<script src="/js/${name}"></script>`).join('\n');
  return `<!doctype html>
<html lang="en" class="dark"><head><meta charset="utf-8">
<style>${css('styles.css')}</style>
<style>${css('tailwind.css')}</style></head>
<body class="bg-slate-900 text-slate-100">
<div style="width: 320px"><nav id="session-list" class="p-2 space-y-1" style="height: 100px"></nav></div>
<span id="freshness-mark" class="hidden">Not current</span><span id="catch-up-line" class="hidden"></span>
<div id="messages"></div>
<script>
window.SESSION_ID = 'none';
window.INITIAL_SESSIONS = ${JSON.stringify(screenPayload())};
window.INITIAL_LOAD_ERRORS = [];
window.BACKEND_OPTIONS = {};
window.BACKEND_LABELS = {};
window.BACKEND_POOLS = [];
window.registerOfflineShellListingUrl = () => {};
window.setSessionPendingTriggerTrayStatus = () => {};
${iconTableScript()}
</script>
${scripts}
<script>
restoreSidebarFromUrl();
navigator.serviceWorker.register('/offline-shell-worker.js', {scope: '/?session='});
navigator.serviceWorker.ready.then(() => { window.workerReady = true; });
</script>
</body></html>`;
}

function serve(req, res) {
  const url = new URL(req.url, 'http://127.0.0.1');
  const send = (type, body) => res.writeHead(200, {'content-type': type, 'x-asset-version': 'v1'}).end(body);
  const json = (value) => send('application/json', JSON.stringify(value));
  if (serverDown) return req.socket.destroy();
  if (url.pathname === '/offline-shell-worker.js') {
    return send('text/javascript', `const WORKER_CONFIG = {version: 'v1', enabled: true};\n${WORKER}`);
  }
  if (url.pathname === '/') return send('text/html; charset=utf-8', pageHtml());
  const name = url.pathname.startsWith('/js/') ? url.pathname.slice('/js/'.length) : null;
  if (SCRIPTS.includes(name)) return send('application/javascript; charset=utf-8', readStatic(name));
  if (url.pathname === '/api/cron/tasks') return json([]);
  if (url.pathname === '/api/sessions/status') {
    return json({rows: Object.fromEntries(rows.map((r) => [r.id, {
      has_unread: !!r.has_unread, has_waiting_items: !!r.has_waiting_items,
    }]))});
  }
  if (url.pathname === '/api/sessions/') {
    return json(url.searchParams.has('screen') ? screenPayload() : sessionColumns(rows));
  }
  res.writeHead(404).end();
}

let profileDir = null;
let chrome = null;
let server = null;
before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'sidebar-show-all-chrome-'));
  chrome = await launchChrome(profileDir, '800,700');
  server = http.createServer(serve);
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
});
after(async () => {
  if (chrome) await stopChrome(chrome);
  if (server) {
    server.closeAllConnections();
    server.close();
  }
  if (profileDir) fs.rmSync(profileDir, {recursive: true, force: true});
});

// What the list shows: each row's name in paint order, the rows that carry each mark, and the group's toggle.
const SHOWN = `(() => {
  const rows = Array.from(document.querySelectorAll('a[id^="session-"]'));
  const marked = (mark) => rows.map((el) => el.id.slice('session-'.length))
      .filter((id) => { const el = document.getElementById(mark + id); return el && !el.classList.contains('hidden'); });
  return {
    ids: rows.map((el) => el.id.slice('session-'.length)),
    waiting: marked('waiting-marker-'),
    unread: marked('unread-'),
    toggle: document.querySelector('.session-group-limit-toggle')?.textContent ?? null,
  };
})()`;
const clickShowAll = 'document.querySelector(".session-group-limit-toggle").click()';

// A page the worker controls, holding the stored full list of an earlier "Show all" with the BEFORE rows.
async function openWithStoredList() {
  rows = BEFORE;
  serverDown = false;
  const page = await openPage(chrome.cdp, `http://127.0.0.1:${server.address().port}/?session=a`,
      {width: 800, height: 700});
  const reload = async () => {
    await page.evaluate('window.beforeReload = true');
    await page.send('Page.reload');
    await until(() => page.evaluate('!window.beforeReload && window.workerReady === true'), 'the reloaded page');
  };
  await until(() => page.evaluate('window.workerReady === true'), 'the worker');
  await reload();
  await page.evaluate(clickShowAll);
  await until(() => page.evaluate(`Boolean(document.getElementById('session-notes'))`), 'the first full list');
  await reload();
  return page;
}

async function serverMovesOn(page) {
  rows = AFTER;
  await page.evaluate('Sidebar.refreshSessionStatusNow()');
  await until(async () => (await page.evaluate(SHOWN)).waiting.includes('export'), 'the status answer');
}

const AFTER_IDS = AFTER.map((r) => r.id);

test('a second Show all shows the new session and the current marks', async () => {
  const page = await openWithStoredList();
  try {
    await serverMovesOn(page);
    await page.evaluate(clickShowAll);
    await until(async () => (await page.evaluate(SHOWN)).ids.includes('notes'), 'the full list');

    await saveProofScreenshot(page);
    const shown = await page.evaluate(SHOWN);
    assert.deepEqual(shown.ids.sort(), [...AFTER_IDS].sort());
    assert.deepEqual(shown.waiting, ['export']);
    assert.deepEqual(shown.unread, []);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
  }
});

test('offline, Show all paints the stored list and takes the server\'s list once it answers', async () => {
  const page = await openWithStoredList();
  try {
    await serverMovesOn(page);
    serverDown = true;
    server.closeAllConnections();
    await page.evaluate(clickShowAll);
    await until(async () => (await page.evaluate(SHOWN)).ids.includes('notes'), 'the stored list');
    const stored = await page.evaluate(SHOWN);
    assert.equal(stored.ids.includes('draft'), false, 'the stored list predates the new session');
    assert.deepEqual([stored.waiting, stored.unread], [['export'], []], 'the stored marks replace no held mark');

    serverDown = false;
    await until(async () => (await page.evaluate(SHOWN)).ids.includes('draft'), 'the server\'s list');
    const shown = await page.evaluate(SHOWN);
    assert.deepEqual(shown.ids.sort(), [...AFTER_IDS].sort());
    assert.equal(shown.toggle, 'Show less', 'the group stays expanded');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
  }
});
