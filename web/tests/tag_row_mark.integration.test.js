// ---------------------------------------------------------------------------
// The catch-up hint of an open, in a headless Chrome. The page is the chat column of web/templates/index.html with the
// page's stylesheets, and it loads the real chat/shared.js, chat/scroll.js and sidebar/last-state.js. The sidebar list
// and the websocket frame hold are stubs, so the open's catch-up runs until the test ends it.
//
// Checks:
// - a catch-up that runs past its delay shows its hint while the reader is at the bottom of #messages; the list's
//   clientHeight and scrollTop are the same before and after the hint shows.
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
const {launchChrome, stopChrome} = require('./lib/browser_driver');
const {renderJinja, openPage, until} = require('./session_page_fixture');

const WEB_DIR = path.join(__dirname, '..');
const INDEX_HTML = fs.readFileSync(path.join(WEB_DIR, 'templates', 'index.html'), 'utf8');
const SESSION_ID = 'session-under-test';
const PAGE_PATH = '/chat';
const DESKTOP = {width: 1920, height: 955};
// Rows of 40 px each make #messages scroll, so the reader has a bottom to stay at.
const MESSAGE_ROWS = 80;
const HINT_WAIT_MS = 5000;

// The chat column: from its opening tag to the end-of-tab-content comment, with Jinja removed.
function columnHtml() {
  const start = INDEX_HTML.indexOf('<div class="flex-1 flex min-h-0">');
  const endMarker = '<!-- end tab content wrapper -->';
  const end = INDEX_HTML.indexOf(endMarker);
  if (start < 0 || end < 0) throw new Error('index.html has no chat column');
  return renderJinja(INDEX_HTML.slice(start, end + endMarker.length));
}

// The page's chat-column stubs: the owners last-state.js calls that sit outside the open's own state.
const STUBS = `
window.SESSION_ID = ${JSON.stringify(SESSION_ID)};
window.registerStatusPollHold = () => {};
window.NO_LOCAL_COPY_LABEL = 'No local copy';
window.markSessionRead = () => {};
window.refreshCurrentList = () => new Promise(() => {});
window.beginFrameHold = () => {};
window.endFrameHold = () => {};
window.dropFrameHold = () => {};
window.Chat = {
  wire(fns, extra = {}) { Object.assign(window, fns, extra); },
  activeTurnEngineFor: () => null,
};
`;

function pageHtml() {
  const styles = fs.readFileSync(path.join(WEB_DIR, 'static', 'css', 'styles.css'), 'utf8');
  return `<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<style>${styles}</style>
<link rel="stylesheet" href="/static/css/tailwind.css">
</head>
<body class="dark bg-slate-900 text-slate-100 overflow-hidden" style="height:var(--app-h,100dvh)">
<div class="flex" style="height:var(--app-h,100dvh)">
<main class="flex-1 flex flex-col min-w-0">
${columnHtml()}
</main>
</div>
<script>${STUBS}</script>
<script>${iconTableScript()}</script>
<script src="/static/js/chat/shared.js"></script>
<script src="/static/js/chat/scroll.js"></script>
<script src="/static/js/sidebar/last-state.js"></script>
</body></html>`;
}

// Serves the page at PAGE_PATH and the static files under web/static.
function serve() {
  const page = pageHtml();
  const staticRoot = path.join(WEB_DIR, 'static');
  const server = http.createServer((req, res) => {
    const {pathname} = new URL(req.url, 'http://127.0.0.1');
    if (req.method !== 'GET') {
      res.writeHead(405, {'Content-Type': 'text/plain; charset=utf-8'});
      res.end('method not allowed');
      return;
    }
    if (pathname === PAGE_PATH) {
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      res.end(page);
      return;
    }
    const file = path.normalize(path.join(WEB_DIR, pathname));
    if (!file.startsWith(staticRoot + path.sep) || !fs.existsSync(file)) {
      res.writeHead(404, {'Content-Type': 'text/plain; charset=utf-8'});
      res.end('not found');
      return;
    }
    const type = file.endsWith('.css') ? 'text/css; charset=utf-8' : 'text/javascript; charset=utf-8';
    res.writeHead(200, {'Content-Type': type});
    res.end(fs.readFileSync(file));
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => resolve({server, base: `http://127.0.0.1:${server.address().port}`}));
  });
}

// Runs one check on the chat column at the desktop size, then tears everything down.
async function withChatColumn(check) {
  const {server, base} = await serve();
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tag-row-mark-chrome-'));
  let chrome = null;
  try {
    chrome = await launchChrome(profileDir, null);
    const page = await openPage(chrome.cdp, `${base}${PAGE_PATH}`, DESKTOP);
    await until(() => page.evaluate('typeof beginCatchUp === "function"'), 'the last-state owner to load', 15000);
    await check(page);
  } finally {
    if (chrome) stopChrome(chrome);
    server.closeAllConnections();
    server.close();
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
}

// The list's height and scroll place, and whether the catch-up hint has a layout box.
const LIST_STATE = `(() => {
  const list = document.getElementById('messages');
  return {
    clientHeight: list.clientHeight,
    scrollTop: list.scrollTop,
    scrollHeight: list.scrollHeight,
    hintShown: document.getElementById('catch-up-line').getClientRects().length > 0,
  };
})()`;

test('a catch-up hint that shows after its delay leaves the list height and the scroll place alone', async () => {
  await withChatColumn(async (page) => {
    await page.evaluate(`(() => {
      const list = document.getElementById('messages');
      for (let i = 0; i < ${MESSAGE_ROWS}; i++) {
        const row = document.createElement('div');
        row.style.height = '40px';
        row.textContent = 'row ' + i;
        list.appendChild(row);
      }
      list.scrollTop = list.scrollHeight;
    })()`);
    const start = await page.evaluate(LIST_STATE);
    assert.ok(start.scrollHeight > start.clientHeight, 'the list overflows, so the reader has a bottom to hold');
    assert.equal(start.scrollHeight - start.scrollTop - start.clientHeight, 0, 'the reader starts at the bottom');

    // The open's socket replay has not ended, so the catch-up runs until the hint's delay has passed.
    await page.evaluate(`beginCatchUp({
      sessionId: ${JSON.stringify(SESSION_ID)}, storedPosition: null, copyBytes: null, listPending: false, readDot: null,
    })`);
    const beforeHint = await page.evaluate(LIST_STATE);
    assert.equal(beforeHint.hintShown, false, 'the hint is not shown before its delay');

    await until(() => page.evaluate(LIST_STATE).then((s) => s.hintShown), 'the catch-up hint to show', HINT_WAIT_MS);
    const afterHint = await page.evaluate(LIST_STATE);
    assert.equal(afterHint.clientHeight, beforeHint.clientHeight, '#messages keeps its height when the hint shows');
    assert.equal(afterHint.scrollTop, beforeHint.scrollTop, '#messages keeps its scroll place when the hint shows');
  });
});
