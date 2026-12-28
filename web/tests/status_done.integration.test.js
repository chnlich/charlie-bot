// ---------------------------------------------------------------------------
// The done checkbox of a Waiting on you item, clicked in its owner's Status view in a headless Chrome. The page loads
// the real sidebar/namespace.js, chat/status-panel.js, chat/status-shortcuts.js, reply_shortcuts.js, comment_post.js,
// view-requests.js and icons.js with a stubbed Chat namespace and fetch, the way the chat page loads them, and answers
// GET /api/internal/web/status with a parent
// whose own stored item has no answer and whose one open child holds an item.
//
// Checks:
// - the own item's row holds one checkbox, and the child's item holds none;
// - checking the box and unchecking it inside the undo window sends nothing;
// - checking it again sends, after the undo window, one click message to the owner in the landed format: the header,
//   the reference with the item's id and its since time, and the answer Done. The message carries neither the item's
//   text nor its context;
// - at desktop width the Waiting on you label is drawn in the label column the Now row uses, level with the first
//   item's line and before it, and the heading does not stretch to the row's height;
// - at mobile width the label is drawn above the first item, at the row's left edge;
// - a login ask that the session holds counts on the Status tab beside the stored items, and one that a session below
//   holds does not;
// - checking the last stored item keeps the session's waiting mark while a login ask still waits;
// - a login that recovers leaves the open view, the count and the mark once the view re-reads.
// The page loads the built tailwind.css, so the layout is the app's.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');

const {iconTableScript} = require('./lib/static_sources');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');

const WEB_DIR = path.join(__dirname, '..');
const PARENT = 'parent-session';
const CHILD = 'child-session';
const SINCE = '2026-11-19T08:00:00Z';
// The item ids the server derives from each item's text, context and link.
const OWN_ID = 'b10818d6144c1e88';
const CHILD_ID = 'ea29d443a033f88a';
const PAGE_PATH = '/chat';
// The undo window is five seconds; the wait leaves room for the post.
const SEND_WAIT_MS = 9000;

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// The status read's answer: the parent's own stored item, and its one child's item.
const STATUS = {
  session_id: PARENT,
  own_task_state: 'open',
  web_status: {
    goal: null,
    now: null,
    remaining: [],
    waiting: [{
      text: 'Own decision', context: 'Own context '.repeat(12), link: null, since: SINCE, item_id: OWN_ID, answered: false,
    }],
    updated_at: '2026-11-19T08:05:00Z',
  },
  descendants: [{
    session_id: CHILD,
    name: 'Child',
    updated_at: '2026-11-19T08:05:00Z',
    waiting: [{text: 'Child decision', context: 'Child context', link: null, since: SINCE, item_id: CHILD_ID, answered: false}],
  }],
  children: [],
  derived_waiting: [],
  login_waiting: [],
};

// A merged login row as the status read returns it, held by the login watch of `holder`.
function loginRow(holder) {
  return {
    login: 'alpha', link: '/host-auth#login:alpha', text: 'Log in to Alpha', context: null, shown_since: SINCE,
    own_item: null, sources: [{kind: 'login_watch', session_id: holder, name: 'Holder', task: null}],
  };
}

// The status read with the login rows, and with or without the parent's own stored item.
function statusWith(loginRows, {stored = true} = {}) {
  const waiting = stored ? STATUS.web_status.waiting : [];
  return {...STATUS, web_status: {...STATUS.web_status, waiting}, login_waiting: loginRows};
}

// The page's platform stub: mobile is the platform.isMobile the status panel reads for its layout.
function pageHtml(mobile, status) {
  return `<!doctype html>
<html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Status done</title>
<link rel="stylesheet" href="/static/css/tailwind.css">
<link rel="stylesheet" href="/static/css/styles.css"></head><body>
<div class="flex" style="height:100vh">
  <aside id="sidebar" class="flex-shrink-0" style="width:320px">
    <div>Parent session <span id="waiting-mark" class="hidden">!</span></div>
  </aside>
  <div id="resize-handle" class="resize-handle"></div>
  <main class="flex min-w-0 flex-1 flex-col">
    <div>Status <span id="status-waiting-count" class="hidden"></span></div>
    <div id="status-panel" class="flex-1 min-h-0 min-w-0 overflow-y-auto bg-slate-900 p-4 text-xs space-y-1"></div>
  </main>
</div>
<script>${iconTableScript()}</script>
<script src="/static/js/icons.js"></script>
<script src="/static/js/chat/pending-send.js"></script>
<script src="/static/js/comment_post.js"></script>
<script src="/static/js/view-requests.js"></script>
<script src="/static/js/artifact-link.js"></script>
<script src="/static/js/utils.js"></script>
<script>
  window.__posts = [];
  window.__statusBody = ${JSON.stringify(status)};
  window.platform = {onChange() {}, isMobile: ${mobile}};
  function relativeTime() { return 'now'; }
  window.Chat = {
    // As the page's chat namespace does, a wired module's functions become globals: shared.js's label function
    // is read by the status panel's child rows.
    wire(fns) { window.__status = fns; Object.assign(window, fns); },
    ForYou: {isManagerSession: () => true},
    disclosureIcon: () => '',
  };
  window.fetch = async (url, options = {}) => {
    if (String(url).startsWith('/api/internal/web/status')) {
      return {ok: true, status: 200, json: async () => window.__statusBody};
    }
    if (String(url).startsWith('/api/chat/')) {
      window.__posts.push({url: String(url), body: JSON.parse(options.body)});
      return {ok: true, status: 202, json: async () => ({})};
    }
    return {ok: true, status: 200, json: async () => []};
  };
</script>
<script src="/static/js/sidebar/namespace.js"></script>
<script>
  // The mark that sidebar/status.js paints from the reported fact.
  Sidebar.registerWaitingCheckWriter((sessionId, waits) => {
    window.__waits = waits;
    document.getElementById('waiting-mark').classList.toggle('hidden', !waits);
  });
</script>
<script src="/static/js/chat/shared.js"></script>
<script src="/static/js/reply_shortcuts.js"></script>
<script src="/static/js/chat/status-shortcuts.js"></script>
<script src="/static/js/chat/status-panel.js"></script>
</body></html>`;
}

function serve(mobile, status) {
  const page = pageHtml(mobile, status);
  const statics = {
    '/static/js/icons.js': path.join(WEB_DIR, 'static', 'js', 'icons.js'),
    '/static/js/chat/pending-send.js': path.join(WEB_DIR, 'static', 'js', 'chat', 'pending-send.js'),
    '/static/js/comment_post.js': path.join(WEB_DIR, 'static', 'js', 'comment_post.js'),
    '/static/js/view-requests.js': path.join(WEB_DIR, 'static', 'js', 'view-requests.js'),
    '/static/js/artifact-link.js': path.join(WEB_DIR, 'static', 'js', 'artifact-link.js'),
    '/static/js/utils.js': path.join(WEB_DIR, 'static', 'js', 'utils.js'),
    '/static/js/sidebar/namespace.js': path.join(WEB_DIR, 'static', 'js', 'sidebar', 'namespace.js'),
    '/static/js/chat/shared.js': path.join(WEB_DIR, 'static', 'js', 'chat', 'shared.js'),
    '/static/js/reply_shortcuts.js': path.join(WEB_DIR, 'static', 'js', 'reply_shortcuts.js'),
    '/static/js/chat/status-shortcuts.js': path.join(WEB_DIR, 'static', 'js', 'chat', 'status-shortcuts.js'),
    '/static/js/chat/status-panel.js': path.join(WEB_DIR, 'static', 'js', 'chat', 'status-panel.js'),
    '/static/css/tailwind.css': path.join(WEB_DIR, 'static', 'css', 'tailwind.css'),
    '/static/css/styles.css': path.join(WEB_DIR, 'static', 'css', 'styles.css'),
  };
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    if (req.method === 'GET' && url.pathname === PAGE_PATH) {
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      res.end(page);
      return;
    }
    if (req.method === 'GET' && statics[url.pathname]) {
      // A stylesheet served as text/javascript is ignored by Chrome, so the type follows the file.
      const type = url.pathname.endsWith('.css') ? 'text/css; charset=utf-8' : 'text/javascript; charset=utf-8';
      res.writeHead(200, {'Content-Type': type});
      res.end(fs.readFileSync(statics[url.pathname], 'utf8'));
      return;
    }
    res.writeHead(404, {'Content-Type': 'text/plain; charset=utf-8'});
    res.end('not found');
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => resolve({server, base: `http://127.0.0.1:${server.address().port}`}));
  });
}

// Resolves once the status panel module has wired its open function. shared.js wires window.__status before the
// module loads and carries no openSessionStatusPanel, so the object alone does not show that the module has run.
async function openPage(cdp, url) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Page.navigate', {url});
  const deadline = Date.now() + 15000;
  const wired = 'typeof window.__status === "object" && typeof window.__status.openSessionStatusPanel === "function"';
  while (!(await page.evaluate(wired))) {
    if (Date.now() > deadline) {
      throw new Error('timed out waiting for the status panel module to wire openSessionStatusPanel');
    }
    await sleep(50);
  }
  return page;
}

// Waits until the status read has answered and the view draws its Now row.
async function waitForStatus(page) {
  const deadline = Date.now() + 15000;
  const ready = 'document.querySelectorAll(\'[data-status-row="now"]\').length === 1';
  while (!(await page.evaluate(ready))) {
    if (Date.now() > deadline) throw new Error('timed out waiting for the status view');
    await sleep(50);
  }
}

// The Status tab's count, empty when the badge is hidden.
function badge(page) {
  return page.evaluate(`(() => {
    const el = document.getElementById('status-waiting-count');
    return el.classList.contains('hidden') ? '' : el.textContent;
  })()`);
}

// Runs one check against the served Status view of the parent, then tears everything down. mobile selects the
// platform stub's layout; the check sets the viewport.
async function withStatusPanel(check, {mobile = false, status = STATUS} = {}) {
  const {server, base} = await serve(mobile, status);
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'status-done-chrome-'));
  let chrome = null;
  try {
    chrome = await launchChrome(profileDir, null);
    const page = await openPage(chrome.cdp, `${base}${PAGE_PATH}`);
    await page.evaluate('window.__status.openSessionStatusPanel({id: ' + JSON.stringify(PARENT) + '})');
    await waitForStatus(page);
    await check(page);
  } finally {
    if (chrome) stopChrome(chrome);
    server.closeAllConnections();
    server.close();
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
}

test('a done checkbox sends one click after its undo window; unchecking inside the window sends nothing', async () => {
  await withStatusPanel(async (page) => {
    assert.equal(
      await page.evaluate('document.querySelectorAll("[data-child-item] input").length'), 0,
      'a child item has no checkbox');

    // Check, then uncheck inside the window: the click is cancelled.
    await page.evaluate('document.querySelector("[data-done-check]").click()');
    await sleep(1000);
    await page.evaluate('document.querySelector("[data-done-check]").click()');
    await sleep(SEND_WAIT_MS - 1000);
    assert.equal(await page.evaluate('window.__posts.length'), 0, 'an unchecked click sends nothing');

    // Check again and let the window close: one message goes to the owner.
    await page.evaluate('document.querySelector("[data-done-check]").click()');
    await sleep(SEND_WAIT_MS);

    const posts = await page.evaluate('window.__posts');
    assert.equal(posts.length, 1, 'one checked click sends one message');
    assert.equal(posts[0].url, '/api/chat/' + PARENT + '/message', 'the message goes to the item owner');
    assert.equal(posts[0].body.content, [
      '[Status · Waiting on you]',
      '',
      `1. ▸ Waiting on you · session ${PARENT} · item ${OWN_ID} · since ${SINCE}`,
      '   ↳ Done',
    ].join('\n'));
    assert.equal(posts[0].body.content.includes('Own decision'), false, 'the reference quotes no item text');
    assert.equal(posts[0].body.content.includes('Own context'), false, 'the reference quotes no item context');
  });
});

test('at desktop width the Waiting on you label sits in the Now label column, level with the first item', async () => {
  await withStatusPanel(async (page) => {
    await page.send('Emulation.setDeviceMetricsOverride',
      {width: 1280, height: 900, deviceScaleFactor: 1, mobile: false});
    // The heading is the row's first child and its label the heading's first child. The own item's open Context keeps
    // the row taller than the heading, which holds the label and the Consolidate control, so a stretched heading would
    // be as tall as the row.
    const layout = await page.evaluate(`(() => {
      const row = document.querySelector('[data-status-row="waiting"]');
      const heading = row.firstElementChild;
      const label = heading.firstElementChild;
      const first = row.querySelector('[data-waiting-item]');
      const nowRow = document.querySelector('[data-status-row="now"]');
      const nowLabel = nowRow.firstElementChild;
      const nowValue = nowRow.lastElementChild;
      const nowUpdated = nowRow.querySelector('[data-status-updated]');
      const box = (el) => el.getBoundingClientRect();
      return {
        labelDrawn: getComputedStyle(label).visibility === 'visible' && label.textContent.trim().length > 0,
        labelLeft: box(label).left,
        labelWidth: box(label).width,
        labelHeight: box(label).height,
        labelTop: box(label).top,
        nowLabelLeft: box(nowLabel).left,
        nowLabelWidth: box(nowLabel).width,
        nowValueLeft: box(nowValue).left,
        nowUpdatedLeft: box(nowUpdated).left,
        precedesFirst: Boolean(label.compareDocumentPosition(first) & Node.DOCUMENT_POSITION_FOLLOWING),
        firstTop: box(first).top,
        headingHeight: box(heading).height,
        rowHeight: box(row).height,
      };
    })()`);
    assert.ok(layout.labelDrawn, 'the label is visible and carries text');
    assert.ok(layout.labelWidth > 0 && layout.labelHeight > 0, 'the label takes a box');
    assert.equal(layout.labelLeft, layout.nowLabelLeft, 'the label starts in the Now row\'s label column');
    assert.equal(layout.labelWidth, layout.nowLabelWidth, 'the label is as wide as the Now row\'s label column');
    assert.equal(layout.nowUpdatedLeft, layout.nowValueLeft,
      'an empty Now keeps its update time flush with the value column');
    assert.ok(layout.precedesFirst, 'the label precedes the first item in the document');
    assert.ok(Math.abs(layout.labelTop - layout.firstTop) <= 4,
      `the label's top ${layout.labelTop}px is level with the first item's top ${layout.firstTop}px`);
    // The heading keeps its own height: a stretched heading would be as tall as the row, and it is shorter.
    assert.ok(layout.headingHeight < layout.rowHeight,
      `the heading is ${layout.headingHeight}px tall, shorter than its row's ${layout.rowHeight}px`);
  });
});

test('at mobile width the Waiting on you label is drawn above the first item', async () => {
  await withStatusPanel(async (page) => {
    await page.send('Emulation.setDeviceMetricsOverride',
      {width: 390, height: 900, deviceScaleFactor: 1, mobile: false});
    const layout = await page.evaluate(`(() => {
      const row = document.querySelector('[data-status-row="waiting"]');
      const label = row.firstElementChild.firstElementChild;
      const first = row.querySelector('[data-waiting-item]');
      const nowUpdated = document.querySelector('[data-status-row="now"] [data-status-updated]');
      const box = (el) => el.getBoundingClientRect();
      return {
        labelDrawn: getComputedStyle(label).visibility === 'visible' && label.textContent.trim().length > 0
          && box(label).height > 0,
        labelLeft: box(label).left,
        labelBottom: box(label).bottom,
        rowLeft: box(row).left,
        nowUpdatedLeft: box(nowUpdated).left,
        firstTop: box(first).top,
        precedesFirst: Boolean(label.compareDocumentPosition(first) & Node.DOCUMENT_POSITION_FOLLOWING),
      };
    })()`);
    assert.ok(layout.labelDrawn, 'the label is visible and carries text');
    assert.ok(layout.precedesFirst, 'the label precedes the first item in the document');
    assert.ok(layout.labelBottom <= layout.firstTop,
      `the label's bottom ${layout.labelBottom}px sits above the first item's top ${layout.firstTop}px`);
    assert.equal(layout.labelLeft, layout.rowLeft, 'the label starts at the row\'s left edge');
    assert.equal(layout.nowUpdatedLeft, layout.rowLeft,
      'an empty Now keeps its update time flush at the row\'s left edge');
  }, {mobile: true});
});

test('the Status tab counts a login that its session holds beside its stored items', async () => {
  await withStatusPanel(async (page) => {
    await saveProofScreenshot(page);
    assert.equal(await badge(page), '1', 'a login alone counts');
    assert.equal(await page.evaluate('window.__waits'), true, 'and keeps the mark');

    await page.evaluate(`window.__statusBody = ${JSON.stringify(statusWith([loginRow(PARENT)]))};
      window.__status.refreshSessionStatusPanel()`);
    assert.equal(await badge(page), '2', 'a login counts beside a stored item');
  }, {status: statusWith([loginRow(PARENT)], {stored: false})});
});

test('a login that a session below holds does not count on the parent\'s tab', async () => {
  await withStatusPanel(async (page) => {
    assert.equal(await badge(page), '1', 'the stored item alone counts');
  }, {status: statusWith([loginRow(CHILD)])});
});

test('checking the last stored item keeps the mark while a login waits, and a recovered login clears it', async () => {
  await withStatusPanel(async (page) => {
    await page.evaluate('document.querySelector("[data-done-check]").click()');
    assert.equal(await page.evaluate('window.__waits'), true, 'the login still waits');
    assert.equal(await badge(page), '1');

    // The login recovers: the open page's next read drops the row, the count and the mark.
    await page.evaluate(`window.__statusBody = ${JSON.stringify(statusWith([], {stored: false}))};
      window.__status.refreshSessionStatusPanel()`);
    assert.equal(await page.evaluate('document.querySelectorAll("[data-login-item]").length'), 0);
    assert.equal(await badge(page), '');
    assert.equal(await page.evaluate('window.__waits'), false);
  }, {status: statusWith([loginRow(PARENT)])});
});
