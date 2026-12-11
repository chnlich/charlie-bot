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
// - at each desktop-layout width the own item's row is as tall as without the buttons; on a phone the buttons take a
//   row under the text, lined up with it, and every control receives the pointer with no horizontal scroll;
// - no take off button is drawn.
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
const DESKTOP_WIDTHS = [1920, 2560, 3840, 859, 954];
const PHONE = {width: 411, height: 830};

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// The status read's answer: the parent's own item, and its one child's item. A fresh copy per page, so a check may
// change the copy the page reads without touching another check.
function statusFixture({sentRewriteMinutesAgo = null} = {}) {
  const own = {
    text: 'Own decision', context: 'Own context', link: null, since: SINCE, item_id: OWN_ID, answered: false,
  };
  if (sentRewriteMinutesAgo !== null) {
    own.sent = {label: 'Rewrite', at: new Date(Date.now() - sentRewriteMinutesAgo * 60000 - 5000).toISOString()};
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
<html><head><meta charset="utf-8"><title>Status shortcuts</title>
<link rel="stylesheet" href="/static/css/tailwind.css"></head><body>
<div id="status-panel"></div>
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

// Waits until the status read has answered and the own item's checkbox is on the page.
async function waitForCheckbox(page) {
  const deadline = Date.now() + 15000;
  const ready = 'document.querySelectorAll("[data-waiting-item] [data-done-check]").length === 1';
  while (!(await page.evaluate(ready))) {
    if (Date.now() > deadline) throw new Error('timed out waiting for the own done checkbox');
    await sleep(50);
  }
}

// Runs one check against the served Status view of the parent, then tears everything down. The check gets the page
// and the status fixture it was served, so it can change the status the page reads.
async function withStatusPanel(check, {mobile = false, sentRewriteMinutesAgo = null} = {}) {
  const status = statusFixture({sentRewriteMinutesAgo});
  const {server, base} = await serve(pageHtml({mobile, status}));
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'status-shortcuts-chrome-'));
  let chrome = null;
  try {
    chrome = await launchChrome(profileDir, null);
    const page = await openPage(chrome.cdp, `${base}${PAGE_PATH}`);
    await page.evaluate('window.__status.openSessionStatusPanel({id: ' + JSON.stringify(PARENT) + '})');
    await waitForCheckbox(page);
    await check(page);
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
  const deadline = Date.now() + 15000;
  const reloaded = 'typeof window.__beforeReload === "undefined" && typeof window.__status === "object"'
    + ' && typeof window.__status.openSessionStatusPanel === "function"';
  while (!(await page.evaluate(reloaded))) {
    if (Date.now() > deadline) throw new Error('timed out waiting for the reloaded status panel module');
    await sleep(50);
  }
}

const OWN_ITEM = '[data-waiting-item]';
const LIST = '[data-shortcut-target="list"]';
const NOW = '[data-status-row="now"]';
const ITEM_BUTTONS = `${OWN_ITEM} [data-shortcut-target="item"]`;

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
  }, {sentRewriteMinutesAgo: 2});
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

test('the item row keeps its height at each desktop width, with or without its buttons', async () => {
  await withStatusPanel(async (page) => {
    for (const width of DESKTOP_WIDTHS) {
      await page.send('Emulation.setDeviceMetricsOverride', {width, height: 955, deviceScaleFactor: 1, mobile: false});
      const rowHeight = `document.querySelector(${JSON.stringify(OWN_ITEM)}).getBoundingClientRect().height`;
      const withButtons = await page.evaluate(rowHeight);
      const buttonsShown = await page.evaluate(
        `Array.from(document.querySelectorAll(${JSON.stringify(ITEM_BUTTONS + ' button')})).every((b) => `
        + 'getComputedStyle(b).display !== "none" && b.getBoundingClientRect().width > 0)');
      assert.equal(buttonsShown, true, `the buttons are drawn at ${width} wide`);
      await page.evaluate(`document.querySelectorAll(${JSON.stringify(ITEM_BUTTONS)})
        .forEach((box) => { box.style.display = 'none'; })`);
      const withoutButtons = await page.evaluate(rowHeight);
      await page.evaluate(`document.querySelectorAll(${JSON.stringify(ITEM_BUTTONS)})
        .forEach((box) => { box.style.display = ''; })`);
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
