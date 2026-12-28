// ---------------------------------------------------------------------------
// The sidebar's "Move under…" picker (sidebar/session-move.js) in a headless
// Chrome. The page loads the app's stylesheets and the picker's scripts
// from web/static. A stub server answers the two session lists and refuses the
// move with two blockers. A page-side probe measures the choice rows, the
// list that holds them and each block of the dialog, at a desktop width and a
// phone width. The checks: a row keeps its natural height and its label is not
// clipped, the list scrolls inside the dialog, and no block overlaps another
// or leaves the dialog. Screenshots of the open picker and of the refused move
// go to web/target/session-move-picker/.
//
// The other tests hold the list request, the PATCH or both at the stub server, so
// what the dialog and the sidebar show before an answer is what the page shows on
// a slow server.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails
// when it is unset or names no file.
// ---------------------------------------------------------------------------

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import browserDriver from './lib/browser_driver.js';

import {Page} from '../../dev/poor-network/chrome.mjs';

const require = createRequire(import.meta.url);
const {iconTable} = require('./lib/static_sources');
const {launchChrome, saveProofScreenshot, stopChrome} = browserDriver;

const WEB_DIR = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');
const STATIC_DIR = path.join(WEB_DIR, 'static');
const SHOTS_DIR = path.join(WEB_DIR, 'target', 'session-move-picker');

// The stylesheets and scripts the picker's page loads, in page order. The page's config.js
// runs auth code on load, so the page defines the one global the picker reads from it.
// sidebar-interactions.css carries the picker's touch rules, so the page loads it where the
// real page's first sidebar control does.
const STYLESHEETS = ['css/styles.css', 'css/tailwind.css', 'css/sidebar-interactions.css'];
// The picker reads its rows through the sidebar's own column expander (utils.js, which groups.js re-exports), so the
// page loads both, in the page's order.
const PICKER_SCRIPTS = [
  'utils.js',
  'sidebar/namespace.js',
  'sidebar/status.js',
  'sidebar/groups.js',
  'sidebar/search-rows.js',
  'sidebar/groups-render.js',
  'sidebar/session-actions.js',
  'sidebar/session-move.js',
];

// The dialog's blocks in order: the header, the search box, the choice list, the error list and the footer.
const LIST_BLOCK = 2;
const ERROR_BLOCK = 3;
const DIALOG_BLOCKS = 5;

const VIEWPORTS = [
  {name: 'desktop', width: 1280, height: 800, mobile: false},
  {name: 'mobile', width: 390, height: 844, mobile: true},
];

const MOVED_ID = 'moved';
const MOVED_NAME = 'Move a session under another session';
const CURRENT_PARENT_ID = 'parent';
// Fourteen manager rows the moved session can go under. A long label and a CJK label test the one-line rule.
const MANAGER_NAMES = [
  'Quarterly planning notes',
  'Release checklist for the build host',
  'Review queue for open pull requests',
  'Data pipeline timing and retries',
  'Sidebar: keep the open session row inside the list',
  'Seeded reproducibility checklist',
  'Dashboard alert routing and escalation',
  'Weekly review of scheduled tasks',
  '一个很长的中文会话名称用来检查行高和省略号是否正常显示在一行之内',
  'A very long session name that keeps going well past the width of the picker so it must end in an ellipsis',
  'Gateway model choice and spend notes',
  'Access and measurement semantics',
  'Integration and delivery branches',
  'Install guide rewrite',
];
const BLOCKERS = [
  'Session “Sidebar: keep the open session row inside the list” is running a turn; stop it before the move.',
  'Session “A very long session name that keeps going well past the width of the picker” has a delayed trigger ' +
    'that would fire under its old parent.',
];

// The probe runs in the page. It returns plain numbers, and the test asserts them in Node.
const PROBE_JS = `
(() => {
  const lineHeight = (el) => parseFloat(getComputedStyle(el).lineHeight);
  const verticalPadding = (el) => {
    const style = getComputedStyle(el);
    return parseFloat(style.paddingTop) + parseFloat(style.paddingBottom);
  };
  const box = (el) => {
    const r = el.getBoundingClientRect();
    return {top: r.top, bottom: r.bottom, left: r.left, right: r.right, height: r.height};
  };
  const sized = (el) => ({
    label: el.textContent,
    rect: box(el),
    line: lineHeight(el),
    natural: lineHeight(el) + verticalPadding(el),
    flexShrink: getComputedStyle(el).flexShrink,
    minHeight: getComputedStyle(el).minHeight,
    overflowY: getComputedStyle(el).overflowY,
    scrollHeight: el.scrollHeight,
    clientHeight: el.clientHeight,
    scrollWidth: el.scrollWidth,
    clientWidth: el.clientWidth,
  });
  window.pickerProbe = {
    measure() {
      const dialog = document.getElementById('session-move-overlay').firstElementChild;
      const blocks = [...dialog.children];
      const line = (selector) => {
        const el = dialog.querySelector(selector);
        return el ? sized(el) : null;
      };
      return {
        viewport: {
          width: innerWidth,
          height: innerHeight,
          pageScrollWidth: document.documentElement.scrollWidth,
          touch: matchMedia('(hover: none)').matches,
        },
        dialog: box(dialog),
        blocks: blocks.map((el, index) => ({index, ...sized(el)})),
        header: {
          heading: line('.session-move-heading'),
          subject: line('.session-move-subject'),
        },
        rows: [...blocks[${LIST_BLOCK}].children].map(sized),
        errors: [...blocks[${ERROR_BLOCK}].children].map(sized),
      };
    },
    choose(index) {
      const dialog = document.getElementById('session-move-overlay').firstElementChild;
      dialog.children[${LIST_BLOCK}].children[index].click();
    },
  };
})();
`;

function sessionRows() {
  return [
    {id: MOVED_ID, name: MOVED_NAME, profile: 'manager', task_parent_id: CURRENT_PARENT_ID},
    {id: CURRENT_PARENT_ID, name: 'Current parent manager', profile: 'manager', task_parent_id: null},
    ...MANAGER_NAMES.map((name, index) => ({id: `mgr-${index}`, name, profile: 'manager', task_parent_id: null})),
    {id: 'worker', name: 'A worker leaf', profile: 'worker', task_parent_id: CURRENT_PARENT_ID},
  ];
}

// The rows as the route's `compact=move` column form: one cell array per field, in row order. These ids are not
// canonical UUIDs, so each id is a `~` cell of its own text, which is the form the route writes for such a home.
function columnForm(rows) {
  return {
    $encoded: {id: 'uuid-b64'},
    id: rows.map((row) => `~${row.id}`),
    name: rows.map((row) => row.name),
    profile: rows.map((row) => row.profile),
    task_parent_id: rows.map((row) => row.task_parent_id ?? null),
  };
}

function pageHtml() {
  const links = STYLESHEETS.map((href) => `<link rel="stylesheet" href="/static/${href}">`).join('\n');
  const scripts = PICKER_SCRIPTS.map((src) => `<script src="/static/js/${src}"></script>`).join('\n');
  return `<!doctype html>
<html lang="en" class="dark">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
${links}
</head>
<body class="dark bg-slate-900 text-slate-100">
<nav id="session-list" style="width: 20rem"></nav>
<script>const JSON_HEADERS = {'Content-Type': 'application/json'};
const SESSION_ID = null; let currentFilter = 'all'; const BACKEND_OPTIONS = {}; const BACKEND_LABELS = {};
const BACKEND_POOLS = []; const THINKING_SINCE = null;
const escapeHtml = (value) => String(value).replace(/[&<>"']/g, (c) => "&#" + c.charCodeAt(0) + ";");
const escapeHtmlAttr = (value) => escapeHtml(value ?? '');
const formatBubbleTime = () => '';</script>
<script>window.CB_ICON_TABLE = ${JSON.stringify(iconTable())};</script>
<script src="/static/js/icons.js"></script>
${scripts}
<script>${PROBE_JS}</script>
</body>
</html>`;
}

function reply(res, status, contentType, body) {
  res.writeHead(status, {'Content-Type': contentType});
  res.end(body);
}

function serveStatic(res, pathname) {
  const file = path.join(STATIC_DIR, pathname.slice('/static/'.length));
  if (!file.startsWith(STATIC_DIR + path.sep) || !fs.existsSync(file)) {
    reply(res, 404, 'text/plain; charset=utf-8', 'not found');
    return;
  }
  const type = file.endsWith('.css') ? 'text/css; charset=utf-8' : 'application/javascript; charset=utf-8';
  reply(res, 200, type, fs.readFileSync(file));
}

// The stub server: the picker's page, the static files, the two session lists, and a PATCH that is refused with
// blockers. Each PATCH body is recorded in state.patches. A test sets state.hold.list or state.hold.patch to keep that
// request unanswered; its answerer then waits in state.held under the same key.
function startStubServer() {
  const state = {patches: [], listingUrls: [], hold: {list: false, patch: false}, held: {}};
  const answer = (key, send) => {
    if (state.hold[key]) state.held[key] = send;
    else send();
  };
  const server = http.createServer((req, res) => {
    const {pathname} = new URL(req.url, 'http://127.0.0.1');
    const sessionPath = /^\/api\/sessions\/([^/]+)$/.exec(pathname);
    if (req.method === 'GET' && pathname === '/picker') {
      reply(res, 200, 'text/html; charset=utf-8', pageHtml());
    } else if (req.method === 'GET' && pathname.startsWith('/static/')) {
      serveStatic(res, pathname);
    } else if (req.method === 'GET' && pathname === '/api/sessions/') {
      state.listingUrls.push(req.url);
      answer('list', (rows = sessionRows()) => reply(res, 200, 'application/json', JSON.stringify(columnForm(rows))));
    } else if (req.method === 'GET' && pathname === '/api/sessions/chat-threads') {
      reply(res, 200, 'application/json', '[]');
    } else if (req.method === 'PATCH' && sessionPath) {
      let body = '';
      req.on('data', (chunk) => { body += chunk; });
      req.on('end', () => {
        state.patches.push({id: sessionPath[1], body: JSON.parse(body)});
        answer('patch', (status = state.lost ? 'lost' : 409) => {
          if (status === 'lost') {
            // Chrome may send the request again on a new connection; that one is dropped too.
            state.hold.patch = false;
            state.lost = true;
            req.socket.destroy();
          } else reply(res, status, 'application/json', JSON.stringify(status === 409 ? {detail: {blockers: BLOCKERS}} : {}));
        });
      });
    } else {
      reply(res, 404, 'text/plain; charset=utf-8', 'not found');
    }
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => resolve({server, state, base: `http://127.0.0.1:${server.address().port}`}));
  });
}

async function openPage(cdp) {
  const {targetId} = await cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  return page;
}

async function until(page, expression, what) {
  const deadline = Date.now() + 10000;
  while (!(await page.evaluate(expression))) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

async function saveScreenshot(page, name) {
  const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
  fs.mkdirSync(SHOTS_DIR, {recursive: true});
  fs.writeFileSync(path.join(SHOTS_DIR, name), Buffer.from(data, 'base64'));
}

// The dialog's layout: every block inside the dialog, no block over the one above it, and no block clipping its text
// vertically except the list, which scrolls. The page itself must not scroll sideways.
function assertDialogLayout(m, label) {
  const {dialog, viewport} = m;
  assert.equal(m.blocks.length, DIALOG_BLOCKS, `${label}: the dialog has ${m.blocks.length} blocks`);
  assert.ok(
    dialog.left >= 0 && dialog.right <= viewport.width && dialog.top >= 0 && dialog.bottom <= viewport.height,
    `${label}: the dialog leaves the viewport: ${JSON.stringify({dialog, viewport})}`,
  );
  assert.ok(
    viewport.pageScrollWidth <= viewport.width,
    `${label}: the page scrolls sideways (${viewport.pageScrollWidth} > ${viewport.width})`,
  );
  let above = -Infinity;
  for (const block of m.blocks) {
    assert.ok(
      block.rect.left >= dialog.left - 0.5 && block.rect.right <= dialog.right + 0.5,
      `${label}: block ${block.index} leaves the dialog sideways`,
    );
    assert.ok(block.rect.top >= above - 0.5, `${label}: block ${block.index} overlaps the block above it`);
    above = block.rect.bottom;
    if (block.index !== LIST_BLOCK) {
      assert.ok(
        block.scrollHeight <= block.clientHeight,
        `${label}: block ${block.index} clips its text (${block.scrollHeight} > ${block.clientHeight})`,
      );
    }
  }
}

// Each choice row is one line: its height is its line height plus its vertical padding, and its label is not clipped.
// The sheet's touch rule raises the phone row's padding to 12 px, so the same arithmetic gives
// the 44 px box there.
// The message names the computed flex-shrink and min-height, which decide how a flex item gives up height.
function assertRows(rows, label) {
  for (const row of rows) {
    const style = `flex-shrink ${row.flexShrink}, min-height ${row.minHeight}`;
    assert.ok(
      row.rect.height >= row.natural,
      `${label}: “${row.label}” is ${row.rect.height}px, under its natural ${row.natural}px (${style})`,
    );
    assert.ok(
      row.rect.height <= row.natural + 1,
      `${label}: “${row.label}” is ${row.rect.height}px, over its natural ${row.natural}px (${style})`,
    );
    assert.ok(
      row.scrollHeight <= row.clientHeight,
      `${label}: “${row.label}” clips its label (${row.scrollHeight} > ${row.clientHeight})`,
    );
  }
}

// An error line wraps when its text is long, so it is at least one line high; its text is not clipped.
function assertErrors(lines, label) {
  for (const line of lines) {
    assert.ok(
      line.rect.height >= line.line,
      `${label}: error line is ${line.rect.height}px, under one line (${line.line}px): “${line.label}”`,
    );
    assert.ok(
      line.scrollHeight <= line.clientHeight,
      `${label}: error line clips its text (${line.scrollHeight} > ${line.clientHeight}): “${line.label}”`,
    );
  }
}

// The header names the operation and, under it, the session that moves. A session name sets no bound, so the name's
// line is the one that elides: the operation's words print whole whatever the name's length.
function assertHeader(m, label) {
  const {heading, subject} = m.header;
  assert.ok(heading, `${label}: the header names the operation`);
  assert.ok(
    heading.scrollWidth <= heading.clientWidth + 1,
    `${label}: the operation's words are clipped (${heading.scrollWidth} > ${heading.clientWidth})`,
  );
  assert.ok(subject, `${label}: the header names the session that moves`);
  assert.ok(
    subject.label.includes(MOVED_NAME),
    `${label}: the header names ${JSON.stringify(MOVED_NAME)}, not ${JSON.stringify(subject.label)}`,
  );
}

function assertPicker(m, label) {
  assertDialogLayout(m, label);
  assertHeader(m, label);
  assertRows(m.rows, label);
  const list = m.blocks[LIST_BLOCK];
  assert.equal(list.overflowY, 'auto', `${label}: the choice list does not scroll`);
  assert.ok(
    list.scrollHeight > list.clientHeight,
    `${label}: the choice list does not overflow (${list.scrollHeight} <= ${list.clientHeight})`,
  );
}

async function checkViewport(page, base, viewport, state) {
  const label = viewport.name;
  await page.send('Emulation.setDeviceMetricsOverride', {
    width: viewport.width,
    height: viewport.height,
    deviceScaleFactor: 1,
    mobile: viewport.mobile,
  });
  // The phone viewport names a touch screen, so the sheet's (hover: none) rules apply there
  // as on a phone.
  await page.send('Emulation.setTouchEmulationEnabled', {enabled: viewport.mobile, maxTouchPoints: 5});
  await page.send('Page.navigate', {url: `${base}/picker`});
  await until(page, 'document.readyState === \'complete\' && typeof openSessionMovePicker === \'function\'', 'the page');

  await page.evaluate(`openSessionMovePicker(${JSON.stringify(MOVED_ID)})`);
  const open = await page.evaluate('pickerProbe.measure()');
  assert.equal(open.viewport.touch, viewport.mobile, `${label}: the viewport is ${viewport.mobile ? 'a touch screen' : 'a pointer'}`);
  // The moved session's row and its parent are out of the list; the list keeps the Top level row and every manager.
  assert.equal(open.rows.length, MANAGER_NAMES.length + 1, `${label}, open: the choice rows`);
  assertPicker(open, `${label}, open`);
  assert.equal(
    state.listingUrls.at(-1),
    '/api/sessions/?compact=move',
    `${label}, open: the picker reads the four-column form`,
  );
  await saveScreenshot(page, `${label}-open.png`);

  await page.evaluate('pickerProbe.choose(1)');
  await until(page, `pickerProbe.measure().errors.length === ${BLOCKERS.length}`, 'the refused move to list blockers');
  const refused = await page.evaluate('pickerProbe.measure()');
  assertPicker(refused, `${label}, refused`);
  assert.deepEqual(refused.errors.map((line) => line.label), BLOCKERS, `${label}, refused: the error lines`);
  assertErrors(refused.errors, `${label}, refused`);
  assert.deepEqual(state.patches.at(-1), {id: MOVED_ID, body: {task_parent_id: 'mgr-0'}});
  await saveScreenshot(page, `${label}-refused.png`);
}

test('the Move under picker keeps each row at its natural height and scrolls its list', {timeout: 120000}, async () => {
  const {server, state, base} = await startStubServer();
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'session-move-chrome-'));
  let chrome = null;
  try {
    // Headless Chrome reports no pointer at all; the desktop viewport names a mouse, and the mobile viewport's
    // touch emulation takes that back to (hover: none).
    chrome = await launchChrome(profileDir, null, ['--blink-settings=primaryHoverType=2,primaryPointerType=4']);
    const page = await openPage(chrome.cdp);
    for (const viewport of VIEWPORTS) {
      await checkViewport(page, base, viewport, state);
    }
  } finally {
    if (chrome) stopChrome(chrome);
    server.closeAllConnections();
    server.close();
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
});

// ---------------------------------------------------------------------------
// Before the server answers
// ---------------------------------------------------------------------------
const PAGE_PARENT_ID = 'mgr-1';
// The rows the sidebar painted: the moved session, its parent and three other managers. The list answer holds more.
const PAINTED_IDS = [MOVED_ID, CURRENT_PARENT_ID, 'mgr-0', PAGE_PARENT_ID, 'mgr-2'];

// What the page shows of the dialog, its notice and the moved session's place in the sidebar.
const SEEN_JS = `
(() => {
  const overlay = document.getElementById('session-move-overlay');
  const rows = overlay ? [...overlay.querySelector('.session-move-list').children] : [];
  const notice = document.getElementById('session-move-notice');
  const moved = document.getElementById('session-moved');
  return {
    open: !!overlay,
    labels: rows.map((row) => (row.firstElementChild || row).textContent),
    moving: rows.filter((row) => row.textContent.endsWith('Moving…')).map((row) => row.firstElementChild.textContent),
    off: rows.filter((row) => row.disabled).length,
    errors: overlay ? [...overlay.querySelector('[role="alert"], .text-red-300').children].map((l) => l.textContent) : [],
    notice: notice ? notice.textContent : '',
    movedUnder: moved?.closest('[data-tree-children]')?.dataset.treeChildren ?? null,
    movedShown: !!moved && moved.offsetParent !== null,
  };
})()
`;

// Waits for `check` of what the page shows, and fails as an assertion when it never holds.
async function see(page, check, what) {
  const deadline = Date.now() + 5000;
  let seen = await page.evaluate(SEEN_JS);
  while (!check(seen)) {
    if (Date.now() > deadline) assert.fail(`${what}: ${JSON.stringify(seen)}`);
    await new Promise((resolve) => setTimeout(resolve, 50));
    seen = await page.evaluate(SEEN_JS);
  }
  return seen;
}

const choiceExpression = (label) => `[...document.querySelectorAll('.session-move-list > button')]
  .find((button) => (button.firstElementChild || button).textContent === ${JSON.stringify(label)})`;

// A page whose sidebar painted PAINTED_IDS, with the Move under dialog opened on the moved session.
async function withOpenPicker(hold, run) {
  const {server, state, base} = await startStubServer();
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'session-move-chrome-'));
  let chrome = null;
  try {
    chrome = await launchChrome(profileDir, null, []);
    const page = await openPage(chrome.cdp);
    await page.send('Emulation.setDeviceMetricsOverride', {width: 1280, height: 800, deviceScaleFactor: 1, mobile: false});
    await page.send('Page.navigate', {url: `${base}/picker`});
    await until(page, 'document.readyState === \'complete\' && typeof openSessionMovePicker === \'function\'', 'the page');
    const painted = sessionRows().filter((row) => PAINTED_IDS.includes(row.id));
    await page.evaluate(`renderSessionList(${JSON.stringify(painted)}, 'all')`);
    Object.assign(state.hold, hold);
    await page.evaluate(`void openSessionMovePicker(${JSON.stringify(MOVED_ID)})`);
    await run(page, state);
  } finally {
    if (chrome) stopChrome(chrome);
    server.closeAllConnections();
    server.close();
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
}

async function held(state, key) {
  const deadline = Date.now() + 5000;
  while (!state.held[key]) {
    if (Date.now() > deadline) throw new Error(`no held ${key} request`);
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
  return state.held[key];
}

const PAGE_CHOICES = ['Top level', ...[0, 1, 2].map((index) => MANAGER_NAMES[index])];

async function pickRow(page, label) {
  await see(page, (seen) => seen.labels.includes(label), `the dialog offers ${label}`);
  // A real pick focuses the button it clicks.
  await page.evaluate(`(() => { const row = ${choiceExpression(label)}; row.focus(); row.click(); })()`);
}

test('the Move under dialog lists the page\'s choices before the list request answers', {timeout: 60000}, async () => {
  await withOpenPicker({list: true}, async (page, state) => {
    await held(state, 'list');
    await saveProofScreenshot(page);
    const before = await see(page, (seen) => seen.labels.length > 0, 'choices before the list answers');
    assert.deepEqual([...before.labels].sort(), [...PAGE_CHOICES].sort());

    // The reader searches and takes a row with the keyboard; the answer then adds one match and removes another.
    await page.evaluate(`(() => {
      const search = document.querySelector('#session-move-overlay input');
      search.value = 're';
      search.dispatchEvent(new Event('input'));
      ${choiceExpression(MANAGER_NAMES[2])}.focus();
    })()`);
    const answer = sessionRows().filter((row) => row.id !== 'mgr-1');
    (await held(state, 'list'))(answer);
    const after = await see(page, (seen) => seen.labels.includes(MANAGER_NAMES[5]), 'the answer adds a choice');
    assert.ok(!after.labels.includes(MANAGER_NAMES[1]), 'the answer removes a choice');
    assert.equal(await page.evaluate('document.querySelector(\'#session-move-overlay input\').value'), 're');
    assert.equal(await page.evaluate('document.activeElement.textContent'), MANAGER_NAMES[2], 'the focus stays');
  });
});

test('a list answer keeps the reader\'s scroll place', {timeout: 60000}, async () => {
  await withOpenPicker({list: true}, async (page, state) => {
    await held(state, 'list');
    await see(page, (seen) => seen.labels.length > 0, 'choices before the list answers');
    const place = `${choiceExpression(MANAGER_NAMES[2])}.getBoundingClientRect().top`;
    await page.evaluate(`(() => {
      const list = document.querySelector('.session-move-list');
      list.style.flex = 'none';
      list.style.height = list.style.minHeight = '60px';
      list.scrollTop = ${choiceExpression(MANAGER_NAMES[2])}.offsetTop - list.offsetTop;
    })()`);
    const before = await page.evaluate(place);
    // The answer drops a row above the reader's place and adds rows below it.
    (await held(state, 'list'))(sessionRows().filter((row) => row.id !== 'mgr-0'));
    await see(page, (seen) => seen.labels.includes(MANAGER_NAMES[5]), 'the answer adds a choice');
    assert.ok(Math.abs(await page.evaluate(place) - before) < 2, 'the row in view stays where it was');
  });
});

test('a pick marks its row before the PATCH answers, and success moves the sidebar row', {timeout: 60000}, async () => {
  await withOpenPicker({patch: true}, async (page, state) => {
    await pickRow(page, MANAGER_NAMES[0]);
    await held(state, 'patch');
    await saveProofScreenshot(page);
    const marked = await see(page, (seen) => seen.moving.length === 1, 'the picked row is marked');
    assert.deepEqual(marked.moving, [MANAGER_NAMES[0]]);
    assert.equal(marked.off, marked.labels.length - 1, 'the other rows are off');
    assert.equal(await page.evaluate('document.activeElement.getAttribute(\'aria-busy\')'), 'true');
    await page.evaluate(`${choiceExpression(MANAGER_NAMES[0])}.click()`);
    assert.equal(state.patches.length, 1, 'one pick sends one PATCH');

    (await held(state, 'patch'))(200);
    const done = await see(page, (seen) => !seen.open, 'the dialog closes');
    assert.equal(done.movedUnder, 'mgr-0', 'the sidebar row stands under its new parent');
    assert.ok(done.movedShown, 'the new parent is expanded');
  });
});

for (const [outcome, reason] of [[409, BLOCKERS[0]], ['lost', 'The connection was lost']]) {
  test(`a move that fails with ${outcome} frees the rows and says why`, {timeout: 60000}, async () => {
    await withOpenPicker({patch: true}, async (page, state) => {
      await pickRow(page, MANAGER_NAMES[0]);
      (await held(state, 'patch'))(outcome);
      const failed = await see(page, (seen) => seen.errors.length > 0, 'the dialog says why');
      assert.ok(failed.errors[0].startsWith(reason), failed.errors[0]);
      assert.deepEqual([failed.moving, failed.off], [[], 0]);
      assert.equal(failed.movedUnder, CURRENT_PARENT_ID, 'a refused move is not shown as done');
    });
  });
}

test('a move refused after its dialog closed is told on the page', {timeout: 60000}, async () => {
  await withOpenPicker({patch: true}, async (page, state) => {
    await pickRow(page, MANAGER_NAMES[0]);
    const send = await held(state, 'patch');
    await page.evaluate('document.querySelector(\'#session-move-overlay button[title="Close"]\').click()');
    send(409);
    await saveProofScreenshot(page);
    const told = await see(page, (seen) => seen.notice !== '', 'the page tells the refusal');
    assert.ok(told.notice.includes(MOVED_NAME) && told.notice.includes(BLOCKERS[1]), told.notice);
    assert.equal(told.movedUnder, CURRENT_PARENT_ID);
  });
});
