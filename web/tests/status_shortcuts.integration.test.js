// ---------------------------------------------------------------------------
// The Status shortcut buttons (Explain and Rewrite on an own item, Consolidate on the list, Update on the Now line),
// clicked in a headless Chrome. The page loads the real sidebar/namespace.js, chat/status-panel.js,
// chat/status-shortcuts.js, reply_shortcuts.js, comment_post.js, view-requests.js and icons.js with a stubbed Chat
// namespace and fetch, the way the chat page loads them. The status read answers with a parent whose own item has no
// answer and whose one child holds an item. The request sentences are read from the page's shortcut table, so this
// file writes none of them.
//
// Checks:
// - the own item carries Explain then Rewrite; the child's item carries none; the list carries Consolidate and the
//   Now line Update;
// - a click shows its undo strip, and Undo before the window closes sends nothing;
// - a click that is not undone sends one message in the Status click format: the header, the reference line that names
//   the target, the label line and the request line. Item clicks name the item; Consolidate names the whole list;
//   Update names the status;
// - an item's sent mark is the server's `sent` field: the button is replaced by "<label> sent · <age>";
// - Consolidate and Update read "<label> sent" until the list or the Now they were sent with changes, and a reload
//   brings back the plain buttons;
// - an item that changes inside the window sends nothing and leaves "Not sent: the item changed before the send";
// - at each wide window (1920, 2560, 3840) the own item's row is as tall as without the buttons; at the touch windows
//   (859, 954, 411) the buttons take a row under the text, lined up with it, and every control receives the pointer
//   with no horizontal scroll;
// - the controls take their input mode's size: at a touch window (touch input, hover none) 28 px tall with 13 px text,
//   11 px of padding a side and 8 px apart, the approved touch demo's size; at a wide window the reviewed 20 px, 12 px,
//   6 px and 4 px. A window narrower than any listed size wraps the touch actions group inside the item;
// - the item text keeps 280 px of line width at every window size, in the plain, undo and sent states, with the longest
//   sent label and the widest exact age; the buttons keep one placement across those states, and each button is no
//   wider than its label plus its padding;
// - no take off button is drawn;
// - a status read that lands between a pointer's press and its release on Explain, Undo or the done box leaves the
//   click whole: the box checks or the strip shows, and Undo sends nothing. A touch tap across a layout-shifting read
//   reaches Explain and draws the read after; a touch that is cancelled or hits a disabled control after such a read
//   leaves the panel on the read state, with no click. A read during a right-button press shows at once. A window
//   blur or a hidden page during a press shows the read at once, and a press outside the panel holds nothing.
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
const {until} = require('./session_page_fixture');

const WEB_DIR = path.join(__dirname, '..');
const PARENT = 'parent-session';
const CHILD = 'child-session';
const SINCE = '2026-11-19T08:00:00Z';
// The item ids the server derives from each item's text, context and link.
const OWN_ID = 'b10818d6144c1e88';
const CHILD_ID = 'ea29d443a033f88a';
const REVISED_ID = '0123456789abcdef';
const PAGE_PATH = '/chat';
// The undo window is five seconds; the wait leaves room for the post.
const SEND_WAIT_MS = 9000;
const HEADER = '[Status · Waiting on you]';
// The window sizes of the Web UI Screenshots rule. A window of 769 px or more lays the Status column beside the sidebar,
// and the three widest keep the buttons at the line's end; the two touch widths below them draw them under the text.
const WINDOW_SIZES = require('../../dev/window-sizes.json');
const WIDE_WIDTHS = [1920, 2560, 3840];
const NARROW_WIDTHS = [859, 954];
const PHONE = {width: 411, height: 830};
// The item text keeps this line width in every state of an item at every window size.
const TEXT_FLOOR_PX = 280;
// The item text is longer than its line at every size, so its box is the line's width.
const LONG_TEXT = 'A waiting item whose text runs past one line at every window size. '.repeat(6);

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const DAY_MS = 24 * 60 * 60 * 1000;

// The status read's answer: the parent's own item, and its one child's item. A fresh copy per page, so a check may
// change the copy the page reads without touching another check.
function statusFixture({sent = null, ownText = 'Own decision', shownAgo = {days: 1, exact: true}} = {}) {
  // The server always writes shown_since, so the item shows its age; the link gives the item its Open link.
  const own = {
    text: ownText, context: 'Own context', link: '/chat', since: SINCE, item_id: OWN_ID, answered: false,
    shown_since: new Date(Date.now() - shownAgo.days * DAY_MS).toISOString(), since_exact: shownAgo.exact,
  };
  if (sent !== null) {
    own.sent = {label: sent.label, at: new Date(Date.now() - sent.minutesAgo * 60000 - 5000).toISOString()};
  }
  return {
    session_id: PARENT,
    own_task_state: 'open',
    web_status: {
      goal: null,
      now: 'Waiting for the review',
      remaining: [],
      waiting: [own],
      updated_at: '2026-11-19T08:05:00Z',
    },
    descendants: [{
      session_id: CHILD,
      name: 'Child',
      updated_at: '2026-11-19T08:05:00Z',
      waiting: [{text: 'Child decision', context: 'Child context', link: null, since: SINCE, item_id: CHILD_ID,
        answered: false}],
    }],
    children: [],
    derived_waiting: [],
    login_waiting: [],
  };
}

// The page: the real modules in the order the loader downloads them, with the platform and the status read stubbed.
function pageHtml({mobile, status}) {
  return `<!doctype html>
<html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Status shortcuts</title>
<link rel="stylesheet" href="/static/css/tailwind.css">
<link rel="stylesheet" href="/static/css/styles.css"></head><body>
<div class="flex" style="height:100vh">
  <aside id="sidebar" class="flex-shrink-0" style="width:320px"></aside>
  <div id="resize-handle" class="resize-handle"></div>
  <main class="flex min-w-0 flex-1 flex-col">
    <div id="status-panel" class="flex-1 min-h-0 min-w-0 overflow-y-auto bg-slate-900 p-4 text-xs space-y-1"></div>
  </main>
</div>
<script>${iconTableScript()}</script>
<script src="/static/js/icons.js"></script>
<script src="/static/js/comment_post.js"></script>
<script src="/static/js/view-requests.js"></script>
<script>
  window.__posts = [];
  // The status the read answers with. A check changes it to stand for the server's next state.
  let status = ${JSON.stringify(status)};
  window.platform = {onChange() {}, isMobile: ${mobile}};
  function relativeTime() { return 'now'; }
  window.Chat = {
    wire(fns) { window.__status = fns; Object.assign(window, fns); },
    ForYou: {isManagerSession: () => true},
    disclosureIcon: () => '',
  };
  window.fetch = async (url, options = {}) => {
    if (String(url).startsWith('/api/internal/web/status')) {
      return {ok: true, status: 200, json: async () => JSON.parse(JSON.stringify(status))};
    }
    if (String(url).startsWith('/api/chat/')) {
      window.__posts.push({url: String(url), body: JSON.parse(options.body)});
      return {ok: true, status: 202, json: async () => ({})};
    }
    return {ok: true, status: 200, json: async () => []};
  };
</script>
<script src="/static/js/sidebar/namespace.js"></script>
<script src="/static/js/chat/shared.js"></script>
<script src="/static/js/reply_shortcuts.js"></script>
<script src="/static/js/chat/status-shortcuts.js"></script>
<script src="/static/js/chat/status-panel.js"></script>
</body></html>`;
}

function serve(page) {
  const statics = {
    '/static/js/icons.js': path.join(WEB_DIR, 'static', 'js', 'icons.js'),
    '/static/js/comment_post.js': path.join(WEB_DIR, 'static', 'js', 'comment_post.js'),
    '/static/js/view-requests.js': path.join(WEB_DIR, 'static', 'js', 'view-requests.js'),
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

// Resolves once the status panel module has wired its open function.
async function openPage(cdp, url) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Page.navigate', {url});
  const wired = 'typeof window.__status === "object" && typeof window.__status.openSessionStatusPanel === "function"';
  await until(() => page.evaluate(wired), 'the status panel module to wire openSessionStatusPanel', 15000);
  return page;
}

// Waits until the status read has answered and the own item's checkbox is on the page.
async function waitForCheckbox(page) {
  const ready = 'document.querySelectorAll("[data-waiting-item] [data-done-check]").length === 1';
  await until(() => page.evaluate(ready), 'the own done checkbox', 15000);
}

// The window a check runs at unless it names one: a desktop window or a phone, each with its input mode. A window is a
// size of dev/window-sizes.json, so the input profile of dev/improve/ux-input-profile.mjs can apply it.
const DESKTOP_VIEWPORT = windowSize(1920);
const PHONE_VIEWPORT = windowSize(411);

// The input profile module of dev/improve: a desktop size's page reports a fine pointer that hovers, and a touch size's
// page reports touch with no hover, the answers the Status view's touch rules key on.
function inputProfile() {
  return import('../../dev/improve/ux-input-profile.mjs');
}

// Runs one check against the served Status view of the parent, then tears everything down, and returns the check's
// result. The check gets the page; the status it was served is the fixture (statusFixture). `mobile` is the platform
// stub's layout, and `viewport` the window the page is laid out at: a window size of dev/window-sizes.json, whose input
// profile is applied and checked before the panel opens.
async function withStatusPanel(check, {
  mobile = false, sent = null, ownText = 'Own decision', viewport = null, shownAgo = undefined,
} = {}) {
  const status = statusFixture({sent, ownText, shownAgo});
  const size = viewport || (mobile ? PHONE_VIEWPORT : DESKTOP_VIEWPORT);
  const {server, base} = await serve(pageHtml({mobile, status}));
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'status-shortcuts-chrome-'));
  const {applyInputProfile, checkInputProfile, INPUT_BROWSER_ARGS} = await inputProfile();
  let chrome = null;
  try {
    chrome = await launchChrome(profileDir, null, INPUT_BROWSER_ARGS);
    const page = await openPage(chrome.cdp, `${base}${PAGE_PATH}`);
    const send = (method, params) => page.send(method, params);
    await applyInputProfile(send, size);
    await checkInputProfile(send, size);
    await page.evaluate('window.__status.openSessionStatusPanel({id: ' + JSON.stringify(PARENT) + '})');
    await waitForCheckbox(page);
    return await check(page);
  } finally {
    if (chrome) stopChrome(chrome);
    server.closeAllConnections();
    server.close();
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
}

// The request sentence of one table row, read from the page's shortcut table.
function sentenceOf(page, kind, target) {
  const row = `REPLY_SHORTCUTS.find((candidate) => candidate.kind === ${JSON.stringify(kind)})`;
  return page.evaluate(`${row}[${JSON.stringify(target)}]`);
}

// The Status click message for one target, in the format the section 3 example shows. Only the reference and the
// labels are written here; the request sentence comes from the table.
function clickMessage(reference, label, sentence) {
  return [HEADER, '', `1. ▸ ${reference}`, `   ↳ ${label}`, `   ↳ ${sentence}`].join('\n');
}

// The button of one label inside a target's region of the page, as a page expression.
const buttonExpression = (region, label) => {
  const selector = region + ' [data-shortcut-label="' + label + '"]';
  return `document.querySelector(${JSON.stringify(selector)})`;
};

function buttonState(page, region, label) {
  return page.evaluate(`(() => {
    const button = ${buttonExpression(region, label)};
    return button ? {text: button.textContent, disabled: button.disabled} : null;
  })()`);
}

function clickButton(page, region, label) {
  return page.evaluate(`${buttonExpression(region, label)}.click()`);
}

// Reloads the page and waits until its module is wired again. The marker is set on the old document, so the wait
// cannot take the old document's module for the new one.
async function reloadPage(page) {
  await page.evaluate('window.__beforeReload = true');
  await page.send('Page.reload');
  const reloaded = 'typeof window.__beforeReload === "undefined" && typeof window.__status === "object"'
    + ' && typeof window.__status.openSessionStatusPanel === "function"';
  await until(() => page.evaluate(reloaded), 'the reloaded status panel module', 15000);
}

const OWN_ITEM = '[data-waiting-item]';
const LIST = '[data-shortcut-target="list"]';
const NOW = '[data-status-row="now"]';
const ITEM_BUTTONS = `${OWN_ITEM} [data-shortcut-target="item"]`;
const ITEM_BUTTON_MARKS = `${ITEM_BUTTONS} [data-shortcut-label], ${ITEM_BUTTONS} [data-sent-mark]`;

// A local page's navigation answers well inside this bound; the keyring stall measured on host3 is about 25 s.
const PROMPT_NAVIGATE_MS = 5000;

// Fails when the test browser's first page request waits on the desktop keyring: the launch then leaves the navigation
// unanswered for about 25 s on each page load, and every page-opening test pays that wait.
test('a local page answers its navigation at once in the test browser', async () => {
  const {server, base} = await serve('<!doctype html><title>load</title>');
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'status-shortcuts-load-'));
  let chrome = null;
  try {
    chrome = await launchChrome(profileDir, null);
    const {Page} = await import('../../dev/poor-network/chrome.mjs');
    const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    const started = Date.now();
    await page.send('Page.navigate', {url: `${base}${PAGE_PATH}`});
    const elapsed = Date.now() - started;
    assert.ok(elapsed < PROMPT_NAVIGATE_MS,
      `Page.navigate to a local page took ${elapsed} ms, over ${PROMPT_NAVIGATE_MS} ms`);
  } finally {
    if (chrome) stopChrome(chrome);
    server.closeAllConnections();
    server.close();
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
});

test('Explain waits its undo window; Undo sends nothing; the send is one message in the section 3 format', async () => {
  await withStatusPanel(async (page) => {
    assert.deepEqual(await page.evaluate(`Array.from(document.querySelectorAll(${JSON.stringify(
      ITEM_BUTTONS + ' [data-shortcut-label]')})).map((b) => b.dataset.shortcutLabel)`), ['Explain', 'Rewrite'],
    'the own item carries Explain, then Rewrite');
    assert.equal(await page.evaluate(
      'document.querySelectorAll("[data-child-item] [data-shortcut-label]").length'), 0,
    'a child item carries no button');
    assert.equal(await page.evaluate('document.querySelectorAll("[data-shortcut-label=\\"take off\\"]").length'), 0,
      'no take off button is drawn');

    await clickButton(page, ITEM_BUTTONS, 'Explain');
    assert.equal(await page.evaluate(
      'document.querySelector("[data-undo-strip]").textContent.includes("Sending Explain: Own decision")'),
    true, 'the undo strip names the click and the item');
    assert.equal((await buttonState(page, ITEM_BUTTONS, 'Explain')).disabled, true,
      'the button is greyed while its click waits');
    await page.evaluate('document.querySelector("[data-undo-click]").click()');
    await sleep(SEND_WAIT_MS);
    assert.equal(await page.evaluate('window.__posts.length'), 0, 'Undo sends nothing');

    await clickButton(page, ITEM_BUTTONS, 'Explain');
    await sleep(SEND_WAIT_MS);
    const posts = await page.evaluate('window.__posts');
    assert.equal(posts.length, 1, 'one click that was not undone sends one message');
    assert.equal(posts[0].url, '/api/chat/' + PARENT + '/message', 'the message goes to the item owner');
    const sentence = await sentenceOf(page, 'explain', 'item');
    assert.equal(posts[0].body.content, clickMessage(
      `Waiting on you · session ${PARENT} · item ${OWN_ID} · since ${SINCE}`, 'Explain', sentence));
    assert.equal(posts[0].body.content.includes('Own decision'), false, 'the message quotes no item text');
    assert.equal(await page.evaluate('document.querySelectorAll("[data-undo-strip]").length'), 0,
      'the strip closes once the message is sent');
    assert.equal((await buttonState(page, ITEM_BUTTONS, 'Explain')).disabled, false,
      'the button is released once the send has settled');

    // The server now marks the item sent with the button's label and time: the mark replaces the button.
    await page.evaluate(`status.web_status.waiting[0].sent = {label: 'Explain', at: new Date().toISOString()};
      window.__status.refreshSessionStatusPanel()`);
    await sleep(200);
    assert.equal(await page.evaluate('document.querySelector("[data-sent-mark]").textContent'),
      'Explain sent · just now', 'the sent mark names the label and the age');
    assert.equal(await buttonState(page, ITEM_BUTTONS, 'Explain'), null, 'the sent label has no button');
    assert.notEqual(await buttonState(page, ITEM_BUTTONS, 'Rewrite'), null, 'the other label keeps its button');
    assert.equal(await page.evaluate('document.querySelector("[data-done-check]").checked'), false,
      'the item stays open: its checkbox stays unchecked');
    assert.equal(await page.evaluate('document.querySelectorAll("[data-waiting-item]").length'), 1,
      'the item stays listed');
  });
});

test('a sent mark on an item shows its label and its age in place of the button', async () => {
  await withStatusPanel(async (page) => {
    assert.equal(await page.evaluate('document.querySelector("[data-sent-mark]").textContent'),
      'Rewrite sent · 2m ago', 'the server\'s sent field reads as its label and age');
    assert.equal(await buttonState(page, ITEM_BUTTONS, 'Rewrite'), null, 'the sent label has no button');
    assert.notEqual(await buttonState(page, ITEM_BUTTONS, 'Explain'), null, 'Explain keeps its button');
  }, {sent: {label: 'Rewrite', minutesAgo: 2}});
});

test('Consolidate names the whole list; its sent mark clears with the list; a reload restores it', async () => {
  await withStatusPanel(async (page) => {
    const sentence = await sentenceOf(page, 'consolidate', 'list');
    await clickButton(page, LIST, 'Consolidate');
    assert.equal(await page.evaluate(`(() => {
      const strip = document.querySelector('[data-undo-strip]');
      const first = document.querySelector(${JSON.stringify(OWN_ITEM)});
      return strip.textContent.includes('Sending Consolidate: all Waiting on you items')
        && Boolean(strip.compareDocumentPosition(first) & Node.DOCUMENT_POSITION_FOLLOWING);
    })()`), true, 'the strip names the list and sits above the first item');
    await sleep(SEND_WAIT_MS);
    const posts = await page.evaluate('window.__posts');
    assert.equal(posts.length, 1, 'one message goes out');
    assert.equal(posts[0].body.content, clickMessage(
      `Waiting on you · session ${PARENT} · whole list`, 'Consolidate', sentence));
    assert.deepEqual(await buttonState(page, LIST, 'Consolidate'), {text: 'Consolidate sent', disabled: true},
      'the list button reads "Consolidate sent" and is greyed');

    await page.evaluate('status.descendants[0].waiting = []; window.__status.refreshSessionStatusPanel()');
    await sleep(200);
    assert.deepEqual(await buttonState(page, LIST, 'Consolidate'), {text: 'Consolidate', disabled: false},
      'the mark clears once an item it was sent with has left the list');

    await clickButton(page, LIST, 'Consolidate');
    await sleep(SEND_WAIT_MS);
    assert.equal((await page.evaluate('window.__posts')).length, 2, 'a second click sends a second message');
    await reloadPage(page);
    await page.evaluate('window.__status.openSessionStatusPanel({id: ' + JSON.stringify(PARENT) + '})');
    await waitForCheckbox(page);
    assert.deepEqual(await buttonState(page, LIST, 'Consolidate'), {text: 'Consolidate', disabled: false},
      'a reload brings back the plain button');
  });
});

test('Update names the status; its sent mark clears when the Now changes', async () => {
  await withStatusPanel(async (page) => {
    const sentence = await sentenceOf(page, 'update', 'status');
    await clickButton(page, NOW, 'Update');
    assert.equal(await page.evaluate(
      'document.querySelector("[data-undo-strip]").textContent.includes("Sending Update: this session\'s Status")'),
    true, 'the strip names the status and sits under the Now line');
    await sleep(SEND_WAIT_MS);
    const posts = await page.evaluate('window.__posts');
    assert.equal(posts.length, 1, 'one message goes out');
    assert.equal(posts[0].body.content, clickMessage(`Status · session ${PARENT}`, 'Update', sentence));
    assert.deepEqual(await buttonState(page, NOW, 'Update'), {text: 'Update sent', disabled: true},
      'the Update button reads "Update sent" and is greyed');

    await page.evaluate('status.web_status.now = "New progress"; window.__status.refreshSessionStatusPanel()');
    await sleep(200);
    assert.deepEqual(await buttonState(page, NOW, 'Update'), {text: 'Update', disabled: false},
      'the mark clears once the Now has changed');
  });
});

test('an item that changes inside the undo window sends nothing and leaves a notice in the list', async () => {
  await withStatusPanel(async (page) => {
    await clickButton(page, ITEM_BUTTONS, 'Rewrite');
    await page.evaluate(`status.web_status.waiting[0].text = 'Own decision, revised';
      status.web_status.waiting[0].item_id = ${JSON.stringify(REVISED_ID)};
      window.__status.refreshSessionStatusPanel()`);
    await sleep(SEND_WAIT_MS);
    assert.equal(await page.evaluate('window.__posts.length'), 0, 'a changed item sends nothing');
    assert.equal(await page.evaluate(
      'Array.from(document.querySelectorAll("[data-shortcut-notice]")).map((n) => n.textContent).join("|")'),
    'Not sent: the item changed before the send', 'the notice names the reason');
  });
});

test('the item row keeps its height at each wide width, with or without its buttons', async () => {
  await withStatusPanel(async (page) => {
    for (const width of WIDE_WIDTHS) {
      await page.send('Emulation.setDeviceMetricsOverride', {width, height: 955, deviceScaleFactor: 1, mobile: false});
      const rowHeight = `document.querySelector(${JSON.stringify(OWN_ITEM)}).getBoundingClientRect().height`;
      const withButtons = await page.evaluate(rowHeight);
      const buttonsShown = await page.evaluate(
        `Array.from(document.querySelectorAll(${JSON.stringify(ITEM_BUTTONS + ' button')})).every((b) => `
        + 'getComputedStyle(b).display !== "none" && b.getBoundingClientRect().width > 0)');
      assert.equal(buttonsShown, true, `the buttons are drawn at ${width} wide`);
      // The item's buttons and sent mark go; its Open link stays, as it does on a line without buttons.
      await page.evaluate(`document.querySelectorAll(${JSON.stringify(ITEM_BUTTON_MARKS)})
        .forEach((el) => { el.style.display = 'none'; })`);
      const withoutButtons = await page.evaluate(rowHeight);
      await page.evaluate(`document.querySelectorAll(${JSON.stringify(ITEM_BUTTON_MARKS)})
        .forEach((el) => { el.style.display = ''; })`);
      assert.equal(withButtons, withoutButtons,
        `the row is ${withoutButtons}px without its buttons and ${withButtons}px with them at ${width} wide`);
    }
  });
});

test('on a phone the buttons take a row under the text, lined up with it, and every control is hit', async () => {
  await withStatusPanel(async (page) => {
    await page.send('Emulation.setDeviceMetricsOverride',
      {width: PHONE.width, height: PHONE.height, deviceScaleFactor: 1, mobile: true});
    const layout = await page.evaluate(`(() => {
      const item = document.querySelector(${JSON.stringify(OWN_ITEM)});
      const text = item.querySelector('.min-w-0').getBoundingClientRect();
      const box = document.querySelector(${JSON.stringify(ITEM_BUTTONS)}).getBoundingClientRect();
      const first = document.querySelector(${JSON.stringify(ITEM_BUTTONS + ' [data-shortcut-label]')})
        .getBoundingClientRect();
      const controls = Array.from(document.querySelectorAll(${JSON.stringify(
        '[data-shortcut-target] button, [data-sent-mark]')}));
      const hits = controls.map((el) => {
        const r = el.getBoundingClientRect();
        const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
        return Boolean(hit) && (hit === el || el.contains(hit));
      });
      return {
        boxBelowText: box.top >= text.bottom - 1,
        firstLeft: first.left,
        textLeft: text.left,
        scrollWide: document.documentElement.scrollWidth > window.innerWidth,
        hits,
      };
    })()`);
    assert.equal(layout.boxBelowText, true, 'the buttons sit under the item text');
    assert.ok(Math.abs(layout.firstLeft - layout.textLeft) <= 1,
      `the first button starts ${layout.firstLeft - layout.textLeft}px from the text's left edge`);
    assert.equal(layout.scrollWide, false, 'the Status view does not scroll sideways');
    assert.ok(layout.hits.length >= 2 && layout.hits.every(Boolean), 'every shortcut control receives the pointer');
  }, {mobile: true});
});

// The window a size of dev/window-sizes.json names.
function windowSize(width) {
  const size = WINDOW_SIZES.find((entry) => entry.width === width);
  if (!size) throw new Error(`no window size ${width} wide in dev/window-sizes.json`);
  return size;
}

// The own item's line as the page lays it out: the text's line width, whether the actions sit under the text, the centre
// of the text's first line, and each action's offset from the text's left edge, its top from the line's top and its
// centre (its buttons, sent mark and Open link, in order).
// Each control also carries its box width, its label's text width and the padding and border around the label, so a
// check can compare the box with the label it holds.
function itemLayout(page) {
  return page.evaluate(`(() => {
    const line = document.querySelector(${JSON.stringify(OWN_ITEM)} + ' .status-item-line');
    const text = line.querySelector('.status-item-text').getBoundingClientRect();
    const actions = line.querySelector('.status-item-actions');
    const lineTop = line.getBoundingClientRect().top;
    return {
      column: document.querySelector('.status-waiting-column').getBoundingClientRect().width,
      textWidth: text.width,
      ageWidth: line.querySelector('[data-waiting-age]').getBoundingClientRect().width,
      firstLineCentreDy: text.top + parseFloat(getComputedStyle(line.querySelector('.status-item-text')).lineHeight) / 2
        - lineTop,
      below: actions.getBoundingClientRect().top >= text.bottom - 1,
      actionsHeight: actions.getBoundingClientRect().height,
      controls: Array.from(actions.children, (el) => {
        const r = el.getBoundingClientRect();
        const cs = getComputedStyle(el);
        const label = document.createRange();
        label.selectNodeContents(el);
        const boxRect = actions.getBoundingClientRect();
        const before = el.previousElementSibling;
        return {
          label: el.textContent,
          width: r.width,
          height: r.height,
          fontSize: cs.fontSize,
          side: parseFloat(cs.paddingLeft),
          sideRight: parseFloat(cs.paddingRight),
          labelWidth: label.getBoundingClientRect().width,
          padBorder: parseFloat(cs.paddingLeft) + parseFloat(cs.paddingRight)
            + parseFloat(cs.borderLeftWidth) + parseFloat(cs.borderRightWidth),
          gapBefore: before ? r.left - before.getBoundingClientRect().right : null,
          inBox: r.left >= boxRect.left - 0.5 && r.right <= boxRect.right + 0.5,
          shortcut: el.matches('[data-shortcut-label], [data-sent-mark]'),
          dx: r.left - text.left,
          dy: r.top - lineTop,
          centreDy: r.top + r.height / 2 - lineTop,
        };
      }),
    };
  })()`);
}

// The layout of the own item at a window size, in the sent state when `sent` is set, with the age `shownAgo` gives.
function layoutAt(size, sent, shownAgo = undefined) {
  return withStatusPanel(itemLayout, {mobile: size.width <= 768, viewport: size, sent, ownText: LONG_TEXT, shownAgo});
}

test('at the touch windows the buttons and Open take a row under the text, lined up with it, and the text keeps 280 px',
  async () => {
    for (const width of NARROW_WIDTHS) {
      const layout = await layoutAt(windowSize(width), null);
      assert.ok(layout.textWidth >= TEXT_FLOOR_PX, `${width} wide: the text is ${layout.textWidth}px wide`);
      assert.equal(layout.below, true, `${width} wide: the buttons sit under the text`);
      const first = layout.controls[0];
      assert.ok(Math.abs(first.dx) <= 1, `${width} wide: the first button starts ${first.dx}px from the text`);
      assert.ok(first.dy > 0, `${width} wide: the buttons take a row of their own`);
    }
  });

test('at the wide windows the buttons sit at the line\'s end, after the age, and the text keeps 280 px', async () => {
  for (const width of WIDE_WIDTHS) {
    const layout = await layoutAt(windowSize(width), null);
    assert.ok(layout.textWidth >= TEXT_FLOOR_PX, `${width} wide: the text is ${layout.textWidth}px wide`);
    assert.equal(layout.below, false, `${width} wide: the buttons sit beside the text`);
    assert.ok(Math.abs(layout.controls[0].centreDy - layout.firstLineCentreDy) <= 1,
      `${width} wide: the buttons are centred at ${layout.controls[0].centreDy}px and the text's first line at ` +
      `${layout.firstLineCentreDy}px`);
  }
});

// The widest age and the longest sent label the layout rule is measured with. The server writes an exact start for
// every item, so the age is the widest exact one; the sent label's age is the longest "<n>d ago" the page draws.
const WIDEST_AGE = {days: 999, exact: true};
const LONGEST_SENT_MINUTES = 999 * 24 * 60;

// One test per window size: each size opens about three pages, and one test over all six runs past the per-test limit.
for (const size of WINDOW_SIZES) {
  test(`the layout rule holds at ${size.width}x${size.height}: the text keeps 280 px, the placement is the same in the `
    + 'plain, undo and sent states, and each button is no wider than its label', async () => {
    const label = `${size.width}x${size.height}`;
    // The plain and undo states come from one page: the Explain click opens its strip, which sits under the line.
    const [plain, undo] = await withStatusPanel(async (page) => {
      const before = await itemLayout(page);
      await clickButton(page, ITEM_BUTTONS, 'Explain');
      await waitForSelector(page, '[data-undo-strip]');
      return [before, await itemLayout(page)];
    }, {mobile: size.width <= 768, viewport: size, ownText: LONG_TEXT, shownAgo: WIDEST_AGE});
    for (const sentLabel of ['Explain', 'Rewrite']) {
      const sent = await layoutAt(size, {label: sentLabel, minutesAgo: LONGEST_SENT_MINUTES}, WIDEST_AGE);
      const mark = `${sentLabel} sent · 999d ago`;
      assert.equal(sent.controls.find((control) => control.label === mark)?.label, mark,
        `${label} ${sentLabel} sent: the mark reads "${mark}"`);
      for (const [state, layout] of [['plain', plain], ['undo', undo], [`${sentLabel} sent`, sent]]) {
        assert.ok(layout.textWidth >= TEXT_FLOOR_PX,
          `${label} ${state}: the text is ${layout.textWidth}px wide in a ${layout.column}px column`);
        for (const control of layout.controls) {
          assert.ok(control.width <= control.labelWidth + control.padBorder + 0.5,
            `${label} ${state}: "${control.label.trim()}" is ${control.width}px wide for a ${control.labelWidth}px label ` +
            `with ${control.padBorder}px of padding and border`);
        }
      }
      assert.equal(undo.below, plain.below, `${label} undo: the actions keep the plain state's placement`);
      assert.equal(sent.below, plain.below, `${label} ${sentLabel} sent: the actions keep the plain state's placement`);
      for (const [state, layout] of [['undo', undo], [`${sentLabel} sent`, sent]]) {
        assert.equal(layout.controls.length, plain.controls.length, `${label} ${state}: the same controls`);
        plain.controls.forEach((control, index) => {
          const moved = layout.controls[index];
          assert.ok(Math.abs(moved.dy - control.dy) <= 1,
            `${label} ${state}: ${control.label.trim()} stays on its row at ${control.dy}px, and moved to ${moved.dy}px`);
        });
      }
    }
  });
}

// The shortcut controls' sizes. The approved touch demo draws each one 28 px tall with 13 px text, 11 px of padding
// each side and 8 px to its neighbour; a desktop window keeps the reviewed look: 20 px tall, 12 px text, 6 px of
// padding each side and 4 px to its neighbour.
const TOUCH_CONTROL = {height: 28, fontSize: '13px', side: 11, gap: 8};
const DESKTOP_CONTROL = {height: 20, fontSize: '12px', side: 6, gap: 4};

for (const size of WINDOW_SIZES) {
  test(`the shortcut controls take the ${size.touch ? 'touch' : 'desktop'} size at ${size.width}x${size.height}, `
    + 'and stay in their box', async () => {
    const want = size.touch ? TOUCH_CONTROL : DESKTOP_CONTROL;
    const label = `${size.width}x${size.height}`;
    for (const sent of [null, {label: 'Explain', minutesAgo: LONGEST_SENT_MINUTES}]) {
      const state = sent ? 'Explain sent' : 'plain';
      const layout = await layoutAt(size, sent, WIDEST_AGE);
      assert.ok(layout.controls.filter((control) => control.shortcut).length >= 2,
        `${label} ${state}: the item carries its shortcut controls`);
      layout.controls.forEach((control, index) => {
        const name = control.label.trim();
        assert.ok(control.inBox, `${label} ${state}: "${name}" stays in the actions box`);
        if (!control.shortcut) return;
        assert.ok(Math.abs(control.height - want.height) <= 0.5,
          `${label} ${state}: "${name}" is ${control.height}px tall, want ${want.height}px`);
        assert.equal(control.fontSize, want.fontSize, `${label} ${state}: "${name}" text size`);
        const sides = [control.side, control.sideRight];
        assert.ok(sides.every((side) => Math.abs(side - want.side) <= 0.5),
          `${label} ${state}: "${name}" has ${sides.join(' and ')}px of padding, want ${want.side}px a side`);
        const prev = layout.controls[index - 1];
        if (prev && prev.shortcut) {
          assert.ok(Math.abs(control.gapBefore - want.gap) <= 0.5,
            `${label} ${state}: "${name}" is ${control.gapBefore}px from its neighbour, want ${want.gap}px`);
        }
      });
    }
  });
}

test('a window narrower than any listed size wraps the touch actions group inside the item, and no control leaves it',
  async () => {
    await withStatusPanel(async (page) => {
      await page.send('Emulation.setDeviceMetricsOverride',
        {width: 300, height: 830, deviceScaleFactor: 1, mobile: true});
      const layout = await itemLayout(page);
      assert.ok(layout.actionsHeight > TOUCH_CONTROL.height + 1,
        `300 wide: the actions group is ${layout.actionsHeight}px tall, so it wraps onto a second row`);
      assert.ok(layout.controls.every((control) => control.inBox), '300 wide: every control stays in the actions box');
    }, {viewport: PHONE_VIEWPORT, sent: {label: 'Explain', minutesAgo: LONGEST_SENT_MINUTES}, ownText: LONG_TEXT,
      shownAgo: WIDEST_AGE});
  });

// Waits until the page holds the selector, or throws after the timeout.
async function waitForSelector(page, selector, timeoutMs = 5000) {
  const present = `document.querySelector(${JSON.stringify(selector)}) !== null`;
  await until(() => page.evaluate(present), selector, timeoutMs);
}

// A press and its release that straddle a status read. The clicks go in through the browser's input path, so the page
// sees the pointer events and the click a person's press and release make.
const EXPLAIN_BUTTON = `${ITEM_BUTTONS} [data-shortcut-label="Explain"]`;
const UNDO_CLICK = '[data-undo-click]';
const DONE_BOX = '[data-done-check]';
const PRIMARY_BUTTON = {button: 'left', clickCount: 1};

// The centre of a control's box in the page's CSS pixels: the point a pointer presses or releases on.
function centreOf(page, selector) {
  return page.evaluate(`(() => {
    const r = document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect();
    return {x: r.left + r.width / 2, y: r.top + r.height / 2};
  })()`);
}

function mouseAt(page, type, point, extra = {}) {
  return page.send('Input.dispatchMouseEvent', {type, x: point.x, y: point.y, ...extra});
}

// A press and its release on one control, with no read between them.
async function realClick(page, selector) {
  const point = await centreOf(page, selector);
  await mouseAt(page, 'mouseMoved', point);
  await mouseAt(page, 'mousePressed', point, PRIMARY_BUTTON);
  await mouseAt(page, 'mouseReleased', point, PRIMARY_BUTTON);
}

// A status read that changes the Now line. It resolves once the panel has applied the read.
function rereadWithNewNow(page) {
  const read = 'window.__status.refreshSessionStatusPanel().then(() => true)';
  return page.evaluate(`status.web_status.now = "New progress"; ${read}`);
}

function stripCount(page) {
  return page.evaluate('document.querySelectorAll("[data-undo-strip]").length');
}

function nowShows(page, text) {
  return page.evaluate(`document.querySelector(${JSON.stringify(NOW)}).textContent.includes(${JSON.stringify(text)})`);
}

test('a status read between the press and the release of Explain: the click shows one undo strip, and the read follows',
  async () => {
    await withStatusPanel(async (page) => {
      const point = await centreOf(page, EXPLAIN_BUTTON);
      await mouseAt(page, 'mouseMoved', point);
      await mouseAt(page, 'mousePressed', point, PRIMARY_BUTTON);
      await rereadWithNewNow(page);
      await mouseAt(page, 'mouseReleased', point, PRIMARY_BUTTON);
      await sleep(300);
      assert.equal(await stripCount(page), 1, 'the click that straddles a read shows one undo strip');
      assert.equal(await page.evaluate(
        'document.querySelector("[data-undo-strip]").textContent.includes("Sending Explain: Own decision")'),
      true, 'the strip names the Explain click');
      assert.equal(await nowShows(page, 'New progress'), true, 'the read is drawn once the pointer is released');
    });
  });

test('a status read between the press and the release of Undo: the release cancels the send', async () => {
  await withStatusPanel(async (page) => {
    await realClick(page, EXPLAIN_BUTTON);
    await sleep(500);
    const point = await centreOf(page, UNDO_CLICK);
    await mouseAt(page, 'mouseMoved', point);
    await mouseAt(page, 'mousePressed', point, PRIMARY_BUTTON);
    await rereadWithNewNow(page);
    await mouseAt(page, 'mouseReleased', point, PRIMARY_BUTTON);
    await sleep(300);
    assert.equal(await stripCount(page), 0, 'Undo removes its strip');
    await sleep(SEND_WAIT_MS - 300);
    assert.equal(await page.evaluate('window.__posts.length'), 0, 'Undo sends nothing');
  });
});

test('a status read between the press and the release of the done box: the box checks and one undo strip follows',
  async () => {
    await withStatusPanel(async (page) => {
      const point = await centreOf(page, DONE_BOX);
      await mouseAt(page, 'mouseMoved', point);
      await mouseAt(page, 'mousePressed', point, PRIMARY_BUTTON);
      await rereadWithNewNow(page);
      await mouseAt(page, 'mouseReleased', point, PRIMARY_BUTTON);
      await sleep(300);
      assert.equal(await page.evaluate(`document.querySelector(${JSON.stringify(DONE_BOX)}).checked`), true,
        'the done box checks');
      assert.equal(await stripCount(page), 1, 'one undo strip follows the release');
      assert.equal(await page.evaluate(
        'document.querySelector("[data-undo-strip]").textContent.includes("Sending: Own decision")'),
      true, 'the strip names the done click');
    });
  });

test('a status read between a touch press on Explain and its cancel: the panel shows the read, and no click goes out',
  async () => {
    await withStatusPanel(async (page) => {
      const point = await centreOf(page, EXPLAIN_BUTTON);
      await page.send('Input.dispatchTouchEvent', {type: 'touchStart', touchPoints: [{x: point.x, y: point.y}]});
      await rereadWithNewNow(page);
      await page.send('Input.dispatchTouchEvent', {type: 'touchCancel', touchPoints: []});
      await sleep(300);
      assert.equal(await nowShows(page, 'New progress'), true, 'the panel shows the read once the touch is cancelled');
      assert.equal(await stripCount(page), 0, 'a cancelled touch starts no click');
    });
  });

test('a status read during a right-button press on Explain shows at once, and its release starts no click', async () => {
  await withStatusPanel(async (page) => {
    const point = await centreOf(page, EXPLAIN_BUTTON);
    const RIGHT_BUTTON = {button: 'right', clickCount: 1};
    await mouseAt(page, 'mouseMoved', point);
    await mouseAt(page, 'mousePressed', point, RIGHT_BUTTON);
    await rereadWithNewNow(page);
    await sleep(300);
    assert.equal(await nowShows(page, 'New progress'), true, 'a right-button press holds no redraw');
    await mouseAt(page, 'mouseReleased', point, RIGHT_BUTTON);
    await sleep(300);
    assert.equal(await stripCount(page), 0, 'a right-button press starts no click');
  });
});

// A press whose release may never reach the page: the window loses focus, or the page becomes hidden. The hold ends
// with the event, so the read is drawn without a release. The events are dispatched by the page, since the test cannot
// take focus from the browser window.
test('a window blur during a press on Explain ends the hold: the read is drawn, and no click goes out', async () => {
  await withStatusPanel(async (page) => {
    const point = await centreOf(page, EXPLAIN_BUTTON);
    await mouseAt(page, 'mouseMoved', point);
    await mouseAt(page, 'mousePressed', point, PRIMARY_BUTTON);
    await rereadWithNewNow(page);
    await page.evaluate('window.dispatchEvent(new Event("blur"))');
    await sleep(300);
    assert.equal(await nowShows(page, 'New progress'), true, 'the blur ends the hold, so the read is drawn');
    assert.equal(await stripCount(page), 0, 'no click goes out');
  });
});

test('a hidden page during a press on Explain ends the hold: the read is drawn, and no click goes out', async () => {
  await withStatusPanel(async (page) => {
    const point = await centreOf(page, EXPLAIN_BUTTON);
    await mouseAt(page, 'mouseMoved', point);
    await mouseAt(page, 'mousePressed', point, PRIMARY_BUTTON);
    await rereadWithNewNow(page);
    await page.evaluate('Object.defineProperty(document, "hidden", {configurable: true, get: () => true});'
      + ' document.dispatchEvent(new Event("visibilitychange"))');
    await sleep(300);
    assert.equal(await nowShows(page, 'New progress'), true, 'the hidden page ends the hold, so the read is drawn');
    assert.equal(await stripCount(page), 0, 'no click goes out');
  });
});

// A press that starts outside the panel, on the empty sidebar, holds no redraw.
test('a status read during a press outside the panel shows at once', async () => {
  await withStatusPanel(async (page) => {
    const point = await centreOf(page, '#sidebar');
    await mouseAt(page, 'mouseMoved', point);
    await mouseAt(page, 'mousePressed', point, PRIMARY_BUTTON);
    await rereadWithNewNow(page);
    await sleep(300);
    assert.equal(await nowShows(page, 'New progress'), true, 'a press outside the panel holds no redraw');
    await mouseAt(page, 'mouseReleased', point, PRIMARY_BUTTON);
  });
});

test('a layout-shifting status read during a touch tap on Explain keeps the click and draws the read after',
  async () => {
    await withStatusPanel(async (page) => {
      const point = await centreOf(page, EXPLAIN_BUTTON);
      await page.send('Input.dispatchTouchEvent', {type: 'touchStart', touchPoints: [{x: point.x, y: point.y}]});
      await page.evaluate(`status.web_status.now = ${JSON.stringify('New progress ' + 'word '.repeat(30))};`
        + ' window.__status.refreshSessionStatusPanel().then(() => true)');
      await page.send('Input.dispatchTouchEvent', {type: 'touchEnd', touchPoints: []});
      await sleep(300);
      assert.equal(await stripCount(page), 1, 'the touch tap that straddles a shifting read shows one undo strip');
      assert.equal(await page.evaluate(
        'document.querySelector("[data-undo-strip]").textContent.includes("Sending Explain: Own decision")'),
      true, 'the strip names the Explain click');
      assert.equal(await nowShows(page, 'New progress'), true, 'the shifting read is drawn after the tap');
    }, {mobile: true, viewport: PHONE_VIEWPORT});
  });

test('a touch tap on a disabled control across a status read still draws the read once the click wait ends',
  async () => {
    await withStatusPanel(async (page) => {
      await realClick(page, EXPLAIN_BUTTON);
      await sleep(200);
      const point = await centreOf(page, EXPLAIN_BUTTON);
      await page.send('Input.dispatchTouchEvent', {type: 'touchStart', touchPoints: [{x: point.x, y: point.y}]});
      await rereadWithNewNow(page);
      await page.send('Input.dispatchTouchEvent', {type: 'touchEnd', touchPoints: []});
      await sleep(450);
      assert.equal(await nowShows(page, 'New progress'), true,
        'the read is drawn even when the disabled control does not click');
    }, {mobile: true, viewport: PHONE_VIEWPORT});
  });
