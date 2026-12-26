// ---------------------------------------------------------------------------
// The Undo hold of the Status shortcut strips, clicked in a headless Chrome. A primary press on a strip's Undo inside
// its five-second window keeps that send from going out while the press is held. The page loads the real
// chat/status-shortcuts.js and chat/status-panel.js with a stubbed Chat namespace and fetch, the way the chat page
// loads them, so every strip is the page's own. Each check uses its own page and status read.
//
// Checks:
// - a press on Undo about 4 s into the window, held past the window's end and released on Undo, sends nothing, for each
//   of the four strips (Explain, Consolidate, Update and the done box), and the strip stays up under the held press;
// - a press held past the window's end and released off the control sends one message at once, for each strip;
// - a press released off the control inside the window sends one message at the window's end;
// - a touch cancel, a window blur and a hidden page each end a press held past the window's end with one message,
//   at once;
// - a quick click on Undo sends nothing; a press with no Undo sends one message at the window's end, which the test
//   measures from the first click;
// - a touch press held past the window's end and released on Undo sends nothing;
// - a pen press held past the window's end and released on Undo sends nothing.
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
const WINDOW_SIZES = require('../../dev/window-sizes.json');
const PARENT = 'parent-session';
const CHILD = 'child-session';
const SINCE = '2026-11-19T08:00:00Z';
const OWN_ID = 'b10818d6144c1e88';
const CHILD_ID = 'ea29d443a033f88a';
const PAGE_PATH = '/chat';
const DAY_MS = 24 * 60 * 60 * 1000;

// The window of chat/status-shortcuts.js (UNDO_MS), and the times the checks press and release at, measured from the
// click that opens the window: 4 s into it, and 6.5 s, past its end.
const WINDOW_MS = 5000;
const PRESS_AT_MS = 4000;
const HELD_PAST_END_MS = 6500;
const SETTLE_MS = 1000;
const PRIMARY = {button: 'left', clickCount: 1};

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
// Resolves at the wall-clock time `at`, or at once when it has passed.
const sleepUntil = (at) => sleep(Math.max(0, at - Date.now()));

const OWN_ITEM = '[data-waiting-item]';
const LIST = '[data-shortcut-target="list"]';
const NOW = '[data-status-row="now"]';
const ITEM_BUTTONS = `${OWN_ITEM} [data-shortcut-target="item"]`;
const DONE_BOX = '[data-done-check]';
const UNDO = '[data-undo-click]';
// A release here is off the Status panel and off every control of it.
const OFF_CONTROL = '#sidebar';

// The four strips that delay a send. Explain leads: it is the first strip the failing case checks.
const STRIPS = [
  {name: 'Explain (item)', button: `${ITEM_BUTTONS} [data-shortcut-label="Explain"]`},
  {name: 'Consolidate (list)', button: `${LIST} [data-shortcut-label="Consolidate"]`},
  {name: 'Update (status)', button: `${NOW} [data-shortcut-label="Update"]`},
  {name: 'done box', button: DONE_BOX},
];
const EXPLAIN = STRIPS[0].button;

const WINDOW_1920 = windowSize(1920);

// The status read's answer: the parent's own item, and its one child's item.
function statusFixture() {
  return {
    session_id: PARENT,
    own_task_state: 'open',
    web_status: {
      goal: null,
      now: 'Waiting for the review',
      remaining: [],
      waiting: [{
        text: 'Own decision', context: 'Own context', link: '/chat', since: SINCE, item_id: OWN_ID, answered: false,
        shown_since: new Date(Date.now() - DAY_MS).toISOString(), since_exact: true,
      }],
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
// Each message post records the page time it was sent at, and the first click records the page time it opened a window.
function pageHtml(status) {
  return `<!doctype html>
<html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Status undo hold</title>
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
<script src="/static/js/chat/pending-send.js"></script>
<script src="/static/js/comment_post.js"></script>
<script src="/static/js/view-requests.js"></script>
<script src="/static/js/artifact-link.js"></script>
<script src="/static/js/utils.js"></script>
<script>
  window.__posts = [];
  let status = ${JSON.stringify(status)};
  window.platform = {onChange() {}, isMobile: false};
  function relativeTime() { return 'now'; }
  document.addEventListener('click', () => {
    if (window.__clickAt === undefined) window.__clickAt = performance.now();
  }, true);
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
      window.__posts.push({url: String(url), body: JSON.parse(options.body), at: performance.now()});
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

function windowSize(width) {
  const size = WINDOW_SIZES.find((entry) => entry.width === width);
  if (!size) throw new Error(`no window size ${width} wide in dev/window-sizes.json`);
  return size;
}

// Runs one check against the served Status view of the parent, then tears everything down.
async function withStatusPanel(check) {
  const {server, base} = await serve(pageHtml(statusFixture()));
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'status-undo-hold-chrome-'));
  const {applyInputProfile, checkInputProfile, INPUT_BROWSER_ARGS} =
    await import('../../dev/improve/ux-input-profile.mjs');
  let chrome = null;
  try {
    chrome = await launchChrome(profileDir, null, INPUT_BROWSER_ARGS);
    const page = await openPage(chrome.cdp, `${base}${PAGE_PATH}`);
    const send = (method, params) => page.send(method, params);
    await applyInputProfile(send, WINDOW_1920);
    await checkInputProfile(send, WINDOW_1920);
    await page.evaluate('window.__status.openSessionStatusPanel({id: ' + JSON.stringify(PARENT) + '})');
    await until(() => page.evaluate('document.querySelectorAll("[data-waiting-item] [data-done-check]").length === 1'),
      'the own done checkbox', 15000);
    return await check(page);
  } finally {
    if (chrome) stopChrome(chrome);
    server.closeAllConnections();
    server.close();
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
}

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

// A press and its release on one control, with no wait between them.
async function realClick(page, selector) {
  const point = await centreOf(page, selector);
  await mouseAt(page, 'mouseMoved', point);
  await mouseAt(page, 'mousePressed', point, PRIMARY);
  await mouseAt(page, 'mouseReleased', point, PRIMARY);
}

// Presses the primary button on a control and holds it. Returns the press point, for the release.
async function holdMouseOn(page, selector, extra = PRIMARY) {
  const point = await centreOf(page, selector);
  await mouseAt(page, 'mouseMoved', point);
  await mouseAt(page, 'mousePressed', point, extra);
  return point;
}

// Moves a held primary button to a point, so its release lands there.
function dragTo(page, point) {
  return mouseAt(page, 'mouseMoved', point, {button: 'left', buttons: 1});
}

function touchOn(page, selector) {
  return centreOf(page, selector).then((point) => page.send('Input.dispatchTouchEvent',
    {type: 'touchStart', touchPoints: [{x: point.x, y: point.y}]}));
}

function touchEnd(page) {
  return page.send('Input.dispatchTouchEvent', {type: 'touchEnd', touchPoints: []});
}

function touchCancel(page) {
  return page.send('Input.dispatchTouchEvent', {type: 'touchCancel', touchPoints: []});
}

const postCount = (page) => page.evaluate('window.__posts.length');
const stripCount = (page) => page.evaluate('document.querySelectorAll("[data-undo-strip]").length');

// Waits until one message has gone out, and checks that it is the only one after the settle time.
async function expectOneMessageAtOnce(page, what) {
  await until(() => page.evaluate('window.__posts.length === 1'), what, SETTLE_MS);
  await sleep(SETTLE_MS);
  assert.equal(await postCount(page), 1, `${what}: exactly one message`);
}

// The page-time delay from the first click to the one message, in ms.
function sendDelay(page) {
  return page.evaluate('window.__posts[0].at - window.__clickAt');
}

// A press on Undo about 4 s into the window, held past the window's end and released on Undo sends nothing: the failing
// case. It runs for each strip, since each strip has its own send.
for (const strip of STRIPS) {
  test(`${strip.name}: a press on Undo about 4 s into the window, held past the window's end and released on Undo, `
    + 'sends nothing', async () => {
    await withStatusPanel(async (page) => {
      const t0 = Date.now();
      await realClick(page, strip.button);
      await sleepUntil(t0 + PRESS_AT_MS);
      const point = await holdMouseOn(page, UNDO);
      await sleepUntil(t0 + HELD_PAST_END_MS);
      assert.equal(await postCount(page), 0, 'no message goes out while Undo is held past the window\'s end');
      assert.equal(await stripCount(page), 1, 'the strip stays up under the held press');
      await mouseAt(page, 'mouseReleased', point, PRIMARY);
      await sleep(SETTLE_MS);
      assert.equal(await postCount(page), 0, 'the release on Undo sends nothing');
      assert.equal(await stripCount(page), 0, 'the release on Undo removes the strip');
    });
  });
}

// A press held past the window's end and released off the control sends the message at once, not at a later time.
for (const strip of STRIPS) {
  test(`${strip.name}: a press on Undo held past the window's end and released off the control sends one message `
    + 'at once', async () => {
    await withStatusPanel(async (page) => {
      const t0 = Date.now();
      await realClick(page, strip.button);
      await sleepUntil(t0 + PRESS_AT_MS);
      await holdMouseOn(page, UNDO);
      await sleepUntil(t0 + HELD_PAST_END_MS - 500);
      assert.equal(await postCount(page), 0, 'no message goes out while Undo is held past the window\'s end');
      const off = await centreOf(page, OFF_CONTROL);
      await dragTo(page, off);
      await mouseAt(page, 'mouseReleased', off, PRIMARY);
      await expectOneMessageAtOnce(page, 'the release off the control');
    });
  });
}

// A press released off the control inside the window sends at the window's end, the time the window had.
test('Explain: a press on Undo released off the control inside the window sends one message at the window\'s end',
  async (t) => {
    await withStatusPanel(async (page) => {
      const t0 = Date.now();
      await realClick(page, EXPLAIN);
      await sleepUntil(t0 + 2000);
      await holdMouseOn(page, UNDO);
      await sleepUntil(t0 + 3000);
      const off = await centreOf(page, OFF_CONTROL);
      await dragTo(page, off);
      await mouseAt(page, 'mouseReleased', off, PRIMARY);
      await sleepUntil(t0 + 4500);
      assert.equal(await postCount(page), 0, 'the release inside the window sends nothing before the window\'s end');
      await until(() => page.evaluate('window.__posts.length === 1'), 'the message at the window\'s end', 2000);
      const delay = await sendDelay(page);
      t.diagnostic(`release off the control inside the window: message ${delay.toFixed(0)} ms after the click`);
      assert.ok(delay >= WINDOW_MS - 10 && delay < WINDOW_MS + 500,
        `the message went ${delay.toFixed(0)} ms after the click, not at the window's end`);
    });
  });

// A touch press held past the window's end ends with a pointer cancel, which no release reaches the page for: the
// message goes out at once.
test('Explain: a touch press on Undo held past the window\'s end and cancelled sends one message at once', async () => {
  await withStatusPanel(async (page) => {
    const t0 = Date.now();
    await realClick(page, EXPLAIN);
    await sleepUntil(t0 + PRESS_AT_MS);
    await touchOn(page, UNDO);
    await sleepUntil(t0 + HELD_PAST_END_MS);
    assert.equal(await postCount(page), 0, 'no message goes out while the touch holds Undo past the window\'s end');
    await touchCancel(page);
    await expectOneMessageAtOnce(page, 'the touch cancel');
  });
});

// A window blur ends the press with no release, so the message goes out at once.
test('Explain: a window blur during a press on Undo held past the window\'s end sends one message at once',
  async () => {
  await withStatusPanel(async (page) => {
    const t0 = Date.now();
    await realClick(page, EXPLAIN);
    await sleepUntil(t0 + PRESS_AT_MS);
    const point = await holdMouseOn(page, UNDO);
    await sleepUntil(t0 + HELD_PAST_END_MS);
    assert.equal(await postCount(page), 0, 'no message goes out while Undo is held past the window\'s end');
    await page.evaluate('window.dispatchEvent(new Event("blur"))');
    await expectOneMessageAtOnce(page, 'the window blur');
    await mouseAt(page, 'mouseReleased', point, PRIMARY);
  });
});

// A hidden page ends the press with no release, so the message goes out at once.
test('Explain: a hidden page during a press on Undo held past the window\'s end sends one message at once',
  async () => {
  await withStatusPanel(async (page) => {
    const t0 = Date.now();
    await realClick(page, EXPLAIN);
    await sleepUntil(t0 + PRESS_AT_MS);
    const point = await holdMouseOn(page, UNDO);
    await sleepUntil(t0 + HELD_PAST_END_MS);
    assert.equal(await postCount(page), 0, 'no message goes out while Undo is held past the window\'s end');
    await page.evaluate('Object.defineProperty(document, "hidden", {configurable: true, get: () => true});'
      + ' document.dispatchEvent(new Event("visibilitychange"))');
    await expectOneMessageAtOnce(page, 'the hidden page');
    await mouseAt(page, 'mouseReleased', point, PRIMARY);
  });
});

test('Explain: a quick click on Undo sends nothing, before the window\'s end or after it', async () => {
  await withStatusPanel(async (page) => {
    const t0 = Date.now();
    await realClick(page, EXPLAIN);
    await sleepUntil(t0 + 1000);
    await realClick(page, UNDO);
    await sleepUntil(t0 + HELD_PAST_END_MS);
    assert.equal(await postCount(page), 0, 'a quick click on Undo sends nothing');
    assert.equal(await stripCount(page), 0, 'the strip closes with the click');
  });
});

// The send time without Undo: the message goes out at the window's end, measured from the first click.
test('Explain: a click with no Undo sends one message at the window\'s end', async (t) => {
  await withStatusPanel(async (page) => {
    await realClick(page, EXPLAIN);
    await until(() => page.evaluate('window.__posts.length === 1'), 'the message at the window\'s end',
      WINDOW_MS + SETTLE_MS);
    const delay = await sendDelay(page);
    t.diagnostic(`send delay without Undo: ${delay.toFixed(0)} ms after the click`);
    assert.ok(delay >= WINDOW_MS - 10 && delay < WINDOW_MS + 500,
      `the message went ${delay.toFixed(0)} ms after the click, not at the window's end`);
    await sleep(SETTLE_MS);
    assert.equal(await postCount(page), 1, 'one click that was not undone sends one message');
  });
});

test('Explain: a touch press on Undo held past the window\'s end and released on Undo sends nothing', async () => {
  await withStatusPanel(async (page) => {
    const t0 = Date.now();
    await realClick(page, EXPLAIN);
    await sleepUntil(t0 + PRESS_AT_MS);
    await touchOn(page, UNDO);
    await sleepUntil(t0 + HELD_PAST_END_MS);
    assert.equal(await postCount(page), 0, 'no message goes out while the touch holds Undo past the window\'s end');
    await touchEnd(page);
    await sleep(SETTLE_MS);
    assert.equal(await postCount(page), 0, 'the touch release on Undo sends nothing');
    assert.equal(await stripCount(page), 0, 'the touch release on Undo removes the strip');
  });
});

test('Explain: a pen press on Undo held past the window\'s end and released on Undo sends nothing', async () => {
  await withStatusPanel(async (page) => {
    const PEN = {...PRIMARY, pointerType: 'pen'};
    const t0 = Date.now();
    await realClick(page, EXPLAIN);
    await sleepUntil(t0 + PRESS_AT_MS);
    await page.evaluate('document.addEventListener("pointerdown", (e) => { window.__pointerType = e.pointerType; },'
      + ' true)');
    const point = await holdMouseOn(page, UNDO, PEN);
    assert.equal(await page.evaluate('window.__pointerType'), 'pen', 'the press reaches the page as a pen press');
    await sleepUntil(t0 + HELD_PAST_END_MS);
    assert.equal(await postCount(page), 0, 'no message goes out while the pen holds Undo past the window\'s end');
    await mouseAt(page, 'mouseReleased', point, PEN);
    await sleep(SETTLE_MS);
    assert.equal(await postCount(page), 0, 'the pen release on Undo sends nothing');
    assert.equal(await stripCount(page), 0, 'the pen release on Undo removes the strip');
  });
});
