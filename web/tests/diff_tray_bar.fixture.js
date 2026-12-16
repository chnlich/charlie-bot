// ---------------------------------------------------------------------------
// The /diff page with its pending tray (diff_tray_bar.js, diff_comments.js) in a headless Chrome, built from the
// page's own diff.html with the scripts it includes. The diff API and the target session are answered here, with one
// modified file whose added lines fill the window. The integration test and the screenshot driver share this file.
//
// startFixture serves the page on a local port and records the POST bodies that Send makes. openDiffPage opens the page
// at one window size; a touch size carries touch input and the mobile viewport, the check mode the window sizes are
// shot in. The page-side helpers run as functions in the page.
// ---------------------------------------------------------------------------
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');

const {readPackageStatic, readStatic, iconTableScript} = require('./lib/static_sources');
const {acceptChatPost, answerChatRequest, createChatStore} = require('./chat_page.fixture');

const WEB_DIR = path.join(__dirname, '..');
const SESSION_ID = 'diff-fixture-session';
const DIFF_QUERY = 'repo=~/workspace/charlie-bot&base=7abe62829~1&head=7abe62829';
const FILE_PATH = 'web/features/artifacts/static/artifact-comments.js';
const FILE_LINES = 160;

// The page's own scripts, which diff.html includes in page order, and the partials it includes. The concurrency badge
// polls the server, which the fixture does not run, so its partial is left out.
const INCLUDES = {
  'partials/prologue.html': '<!doctype html><html lang="en"><head><meta charset="utf-8">'
    + '<meta name="viewport" content="width=device-width, initial-scale=1">',
  'partials/concurrency_badge.html': '',
  'js/icons.js': readStatic('icons.js'),
  'diff_page.js': readPackageStatic('features', 'diff_view', 'diff_page.js'),
  'diff_page_files.js': readPackageStatic('features', 'diff_view', 'diff_page_files.js'),
  'js/chat/pending-send.js': readStatic('chat', 'pending-send.js'),
  'js/comment_post.js': readStatic('comment_post.js'),
  'js/release-notice.js': readStatic('release-notice.js'),
  'js/utils.js': readStatic('utils.js'),
  'diff_tray_bar.js': readPackageStatic('features', 'diff_view', 'diff_tray_bar.js'),
  'diff_comments.js': readPackageStatic('features', 'diff_view', 'diff_comments.js'),
  'diff_comments_editor.js': readPackageStatic('features', 'diff_view', 'diff_comments_editor.js'),
};

// The template's Jinja tags go, and an icon call becomes an empty box of its size. The page's icon script draws the
// icons the scripts call (cbIcon) from the icon table, which the fixture serves.
function renderJinja(markup) {
  return markup
    .replace(/\{#[\s\S]*?#\}/g, '')
    .replace(/\{\{\s*icon\('[^']*',\s*(\d+)([^}]*)\}\}/g, (_, size) =>
      `<span style="display:inline-block;width:${size}px;height:${size}px"></span>`)
    .replace(/\{\{[\s\S]*?\}\}/g, '')
    .replace(/\{%[\s\S]*?%\}/g, '');
}

function diffPageHtml() {
  const template = fs.readFileSync(path.join(WEB_DIR, 'features', 'diff_view', 'templates', 'diff.html'), 'utf8');
  const marked = template
    .replace(/\{%\s*include\s+'([^']+)'\s*%\}/g, (_, name) => `@@include:${name}@@`)
    .replace(/\{\{\s*icon_script\([^)]*\)\s*\}\}/g, '@@icon_script@@');
  return renderJinja(marked)
    .replace(/@@include:([^@]+)@@/g, (match, name) => {
      if (!(name in INCLUDES)) throw new Error(`diff.html includes ${name}, which the fixture does not supply`);
      return INCLUDES[name];
    })
    .replace('@@icon_script@@', iconTableScript());
}

// A modified file whose every line changes into a long one, so both sides of the diff carry code that fills the window
// and reaches its scroll end.
function fileDiff() {
  const lines = [];
  for (let i = 1; i <= FILE_LINES; i++) {
    lines.push(`-  const entry${i} = pendingComposer.describe(section, index${i}, { label: "line ${i} of the batch" });`);
    lines.push(`+  const entry${i} = pendingComposer.describe(section, index${i}, { label: "line ${i} of the batch", ` +
      'tone: "quiet", reason: "the reviewer reads this row in full before the batch is sent" });');
  }
  return `--- a/${FILE_PATH}\n+++ b/${FILE_PATH}\n@@ -1,${FILE_LINES} +1,${FILE_LINES} @@\n${lines.join('\n')}\n`;
}

function reply(res, status, contentType, body) {
  res.writeHead(status, {'Content-Type': contentType});
  res.end(body);
}

// The message POST answers by postControl.mode: 'answer' replies at once, 'hold' keeps each reply in postControl.held
// for the test to send, and 'down' drops the socket before the server reads the request. Every POST counts in
// postControl.attempts.
function startFixture(posted, postControl = {mode: 'answer', attempts: 0, held: []}) {
  const page = diffPageHtml();
  const diff = fileDiff();
  const chatStore = createChatStore(SESSION_ID);
  const json = (res, value) => reply(res, 200, 'application/json; charset=utf-8', JSON.stringify(value));
  const server = http.createServer((req, res) => {
    const {pathname} = new URL(req.url, 'http://127.0.0.1');
    if (req.method === 'POST' && pathname === `/api/chat/${SESSION_ID}/message`) {
      postControl.attempts += 1;
      if (postControl.mode === 'down') {
        req.socket.destroy();
        return;
      }
      let body = '';
      req.on('data', (chunk) => { body += chunk; });
      req.on('end', () => {
        posted.push(body);
        // The server holds a message it takes at once; a held answer does not hold the message back.
        acceptChatPost(chatStore, JSON.parse(body));
        if (postControl.mode === 'hold') postControl.held.push(() => json(res, {}));
        else json(res, {});
      });
      return;
    }
    if (req.method === 'GET' && answerChatRequest(req, res, chatStore)) return;
    if (req.method !== 'GET') return reply(res, 405, 'text/plain; charset=utf-8', 'method not allowed');
    if (pathname === '/diff') return reply(res, 200, 'text/html; charset=utf-8', page);
    if (pathname === '/api/git/repos') return json(res, [{path: '~/workspace/charlie-bot', label: 'charlie-bot'}]);
    if (pathname === '/api/git/branches') return json(res, ['main', '7abe62829']);
    if (pathname === '/api/git/diff/files') {
      // The totals sum the mocked files, as the live manifest sums its rows.
      const files = [{path: FILE_PATH, status: 'M', additions: FILE_LINES, deletions: FILE_LINES, old_path: null}];
      return json(res, {
        base: '7abe62829~1',
        head: '7abe62829',
        mode: 'three-dot',
        head_sha: '7abe62829f0c1d2e3a4b5c6d7e8f901234567890',
        total_files: files.length,
        total_additions: files.reduce((sum, file) => sum + file.additions, 0),
        total_deletions: files.reduce((sum, file) => sum + file.deletions, 0),
        files,
      });
    }
    if (pathname === '/api/git/diff/file') return json(res, {diff});
    if (pathname === `/api/sessions/${SESSION_ID}`) {
      return json(res, {
        id: SESSION_ID,
        name: 'Choice answers: one-click replies for Chao\'s multiple-choice decisions',
        updated_at: '2026-12-04T00:00:00Z',
      });
    }
    if (pathname.startsWith('/static/')) {
      const file = path.normalize(path.join(WEB_DIR, pathname));
      if (file.startsWith(path.join(WEB_DIR, 'static') + path.sep) && fs.existsSync(file)) {
        const type = file.endsWith('.css') ? 'text/css; charset=utf-8' : 'application/javascript; charset=utf-8';
        return reply(res, 200, type, fs.readFileSync(file));
      }
    }
    return reply(res, 404, 'text/plain; charset=utf-8', 'not found');
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => resolve({
      server, chatStore, base: `http://127.0.0.1:${server.address().port}`,
    }));
  });
}

// One page at one window size, navigated to the diff with one session as its target.
async function openDiffPage(cdp, base, size) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Emulation.setDeviceMetricsOverride', {
    width: size.width, height: size.height, deviceScaleFactor: 1, mobile: size.touch,
  });
  if (size.touch) await page.send('Emulation.setTouchEmulationEnabled', {enabled: true, maxTouchPoints: 5});
  await page.send('Page.navigate', {url: `${base}/diff?${DIFF_QUERY}&session=${SESSION_ID}`});
  return {page, targetId};
}

// Runs in the page. The tray's box, its mode, the scroll area's bottom edge against the tray's top edge, the code rows
// whose visible part shows above the tray, the code elements at a 9 x 9 grid across the tray, and whether each control
// is reachable inside the tray.
function pageTrayState() {
  const tray = document.querySelector('.cbdc-tray');
  const bar = tray.getBoundingClientRect();
  const box = document.getElementById('diff-scroll').getBoundingClientRect();
  const rows = new Set();
  for (const row of document.querySelectorAll('#diff-output .cbdc-line')) {
    const r = row.getBoundingClientRect();
    // A row shows only inside the scroll area, whose clip ends at the tray's top edge.
    const top = Math.max(r.top, box.top);
    const bottom = Math.min(r.bottom, box.bottom);
    if (bottom > top && bottom > bar.top && top < bar.bottom && r.right > bar.left && r.left < bar.right) rows.add(row);
  }
  let gridHits = 0;
  for (let i = 1; i < 10; i++) {
    for (let j = 1; j < 10; j++) {
      const x = bar.left + ((bar.right - bar.left) * j) / 10;
      const y = bar.top + ((bar.bottom - bar.top) * i) / 10;
      if (document.elementsFromPoint(x, y).some((el) => el.closest && el.closest('#diff-output'))) gridHits += 1;
    }
  }
  const reachable = (selector) => {
    const el = document.querySelector(selector);
    if (!el || getComputedStyle(el).display === 'none') return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.left >= bar.left && r.right <= bar.right && r.top >= bar.top && r.bottom <= bar.bottom;
  };
  return {
    mode: tray.dataset.cbdcMode,
    sendReachable: reachable('.cbdc-send'),
    showListReachable: reachable('.cbdc-tray-expand'),
    clearReachable: reachable('.cbdc-tray-clear'),
    trayHeight: bar.height,
    trayLeft: bar.left,
    trayRight: bar.right,
    trayTop: bar.top,
    scrollBottomGap: Math.abs(box.bottom - bar.top),
    viewportWidth: window.innerWidth,
    viewportHeight: window.innerHeight,
    rowsUnderTray: rows.size,
    gridHits,
  };
}

// Runs in the page. Scrolls the diff area to the top or to the middle of its scroll.
function scrollDiffTo(where) {
  const scroller = document.getElementById('diff-scroll');
  scroller.scrollTop = where === 'top' ? 0 : (scroller.scrollHeight - scroller.clientHeight) / 2;
}

// Runs in the page. Adds one line comment on the row at the index, through the row's own comment button and the
// editor's Add.
function addCommentOnRow(index, text) {
  const rows = document.querySelectorAll('#diff-output .cbdc-line');
  rows[index].querySelector('.cbdc-add').click();
  const editor = document.querySelector('.cbdc-editor');
  editor.querySelector('textarea').value = text;
  editor.querySelector('.cbdc-primary').click();
}

module.exports = {
  SESSION_ID,
  startFixture,
  openDiffPage,
  pageTrayState,
  scrollDiffTo,
  addCommentOnRow,
};
