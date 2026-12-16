// ---------------------------------------------------------------------------
// The Rendered Markdown window (the Render button on a markdown code block) when highlight.js loads after the window
// opens, in a headless Chrome on the chat page (chat_page.fixture.js). The fixture server holds the library's answer,
// so the library is still loading while the test opens the window.
//
// Checks:
// - a window opened before the library loads shows highlight tokens for its code block once the library is in;
// - a window closed before the library loads keeps its content when the library loads. The page's own code block
//   highlights in the same load, which shows the load ran;
// - the script that loads the library asks the browser for high fetch priority.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
// RENDER_WINDOW_RECORD names a JSON file the test writes its readings to when the run ends.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {answerChatRequest, createChatStore, openChatPage} = require('./chat_page.fixture');
const {until} = require('./session_page_fixture');
const {launchChrome, stopChrome} = require('./lib/browser_driver');

const viewportValue = process.env.RENDER_WINDOW_VIEWPORT || '1280,900,desktop';
const viewportMatch = /^(\d+),(\d+),(desktop|touch)$/.exec(viewportValue);
if (!viewportMatch) throw new Error(`invalid RENDER_WINDOW_VIEWPORT: ${viewportValue}`);
const viewport = {width: Number(viewportMatch[1]), height: Number(viewportMatch[2])};
const touchInput = viewportMatch[3] === 'touch';

const SESSION_ID = 'render-window-session';
const LIBRARY_PATH = '/static/vendor/highlight-11.9.0.min.js';
const FENCE = '```';
// One prose message: a js block the message list shows, and a markdown block whose Render button opens the window.
const NOTE = [
  'A note with code.',
  '',
  `${FENCE}js`,
  'const shown = 1;',
  FENCE,
  '',
  '````markdown',
  '# Rendered note',
  '',
  `${FENCE}js`,
  'const answer = 42;',
  FENCE,
  '````',
].join('\n');

const RENDER_BUTTON = '(Array.from(document.querySelectorAll(".copy-btn")).find((btn) => btn.textContent === "Render"))';
const WINDOW_OPEN = 'document.getElementById("text-modal-overlay").style.display === "flex"';
const WINDOW_CONTENT = 'document.getElementById("text-modal-content").innerHTML';
const LIBRARY_READY = 'typeof hljs !== "undefined" && typeof hljs.highlightAuto === "function"';
const WINDOW_KEYWORDS = 'document.querySelectorAll("#text-modal-content .hljs-keyword").length';
const PAGE_KEYWORDS = 'document.querySelectorAll("#messages .hljs-keyword").length';
const LIBRARY_SCRIPT = `(() => {
  const node = document.querySelector('script[src="${LIBRARY_PATH}"]');
  return node ? {src: node.getAttribute('src'), fetchPriority: node.fetchPriority} : null;
})()`;

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const readings = [];
let profileDir = null;
let chrome = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'render-window-chrome-'));
  const {INPUT_BROWSER_ARGS} = await import('../../dev/improve/ux-input-profile.mjs');
  chrome = await launchChrome(profileDir, `${viewport.width},${viewport.height}`, INPUT_BROWSER_ARGS);
});
after(() => {
  if (process.env.RENDER_WINDOW_RECORD) {
    fs.writeFileSync(process.env.RENDER_WINDOW_RECORD, `${JSON.stringify(readings, null, 2)}\n`);
  }
  if (chrome) stopChrome(chrome);
  if (profileDir) fs.rmSync(profileDir, {recursive: true, force: true});
});

// The session's history: the one assistant message NOTE.
function chatStore() {
  const store = createChatStore(SESSION_ID);
  store.messages.push({
    role: 'assistant', content: NOTE, request_id: null, event_index: 0, timestamp: null, input_mode: null,
    uploaded_files: null,
  });
  return store;
}

// Serves the chat page. The library's answer waits until release() is called, so the library is still loading while a
// test opens the window.
function startFixture(store) {
  const held = [];
  const library = {holding: true, requests: 0};
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    if (req.method === 'GET' && url.pathname === LIBRARY_PATH && library.holding) {
      library.requests += 1;
      held.push(() => {
        if (!answerChatRequest(req, res, store)) throw new Error(`no file answers ${LIBRARY_PATH}`);
      });
      return;
    }
    if (answerChatRequest(req, res, store)) return;
    res.writeHead(404, {'Content-Type': 'text/plain; charset=utf-8'});
    res.end('not found');
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      resolve({
        base: `http://127.0.0.1:${server.address().port}`,
        library,
        release() {
          library.holding = false;
          for (const answer of held.splice(0)) answer();
        },
        close: () => server.close(),
      });
    });
  });
}

// Polls the page until the expression holds or the bound passes. It returns the last reading, so a failing reading is
// recorded with its value instead of a timeout.
async function holds(page, expression, timeoutMs = 3000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (await page.evaluate(expression)) return true;
    await sleep(50);
  }
  return page.evaluate(expression);
}

// Opens the chat page and waits until its Render button exists and the page has asked for the library.
async function openChatWithLibraryPending(fixture) {
  const opened = await openChatPage(chrome.cdp, fixture.base, SESSION_ID);
  await opened.page.send('Emulation.setDeviceMetricsOverride', {
    width: viewport.width,
    height: viewport.height,
    deviceScaleFactor: 1,
    mobile: touchInput,
  });
  if (touchInput) {
    await opened.page.send('Emulation.setTouchEmulationEnabled', {enabled: true, maxTouchPoints: 5});
  }
  const inputProfile = await opened.page.evaluate(`({
    hover: matchMedia('(hover: hover)').matches,
    fine: matchMedia('(pointer: fine)').matches,
    coarse: matchMedia('(pointer: coarse)').matches,
  })`);
  assert.deepEqual(inputProfile, {
    hover: !touchInput,
    fine: !touchInput,
    coarse: touchInput,
  }, 'the page uses the requested input mode');
  await until(() => opened.page.evaluate(`!!${RENDER_BUTTON}`), 'the Render button');
  await until(() => fixture.library.requests > 0, 'the page to request the highlight library');
  return opened;
}

async function captureWindow(page) {
  if (!process.env.RENDER_WINDOW_SCREENSHOT) return;
  const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
  fs.mkdirSync(path.dirname(process.env.RENDER_WINDOW_SCREENSHOT), {recursive: true});
  fs.writeFileSync(process.env.RENDER_WINDOW_SCREENSHOT, Buffer.from(data, 'base64'));
}

async function closeTab(opened) {
  if (opened) await chrome.cdp.send('Target.closeTarget', {targetId: opened.targetId});
}

test('a window opened before the library loads shows its code highlighted once the library loads', async () => {
  const fixture = await startFixture(chatStore());
  let opened = null;
  try {
    opened = await openChatWithLibraryPending(fixture);
    const {page} = opened;
    await page.evaluate(`${RENDER_BUTTON}.click()`);
    await until(() => page.evaluate(WINDOW_OPEN), 'the Rendered Markdown window to open');
    const libraryReadyAtOpen = await page.evaluate(LIBRARY_READY);
    fixture.release();
    const highlighted = await holds(page, `${WINDOW_KEYWORDS} > 0`);
    const reading = {
      case: 'window opened before the library loads',
      library_ready_at_open: libraryReadyAtOpen,
      window_keywords: await page.evaluate(WINDOW_KEYWORDS),
      page_keywords: await page.evaluate(PAGE_KEYWORDS),
    };
    readings.push(reading);
    await captureWindow(page);
    assert.equal(libraryReadyAtOpen, false, 'the library is still held when the window opens');
    assert.ok(highlighted, `the window shows no highlight tokens: ${JSON.stringify(reading)}`);
  } finally {
    await closeTab(opened);
    fixture.close();
  }
});

test('a window closed before the library loads keeps its content when the library loads', async () => {
  const fixture = await startFixture(chatStore());
  let opened = null;
  try {
    opened = await openChatWithLibraryPending(fixture);
    const {page} = opened;
    await page.evaluate(`${RENDER_BUTTON}.click()`);
    await until(() => page.evaluate(WINDOW_OPEN), 'the Rendered Markdown window to open');
    await page.evaluate('closeTextModal()');
    const shown = await page.evaluate(WINDOW_CONTENT);
    fixture.release();
    const pageHighlighted = await holds(page, `${PAGE_KEYWORDS} > 0`);
    await sleep(300);
    const reading = {
      case: 'window closed before the library loads',
      window_open: await page.evaluate(WINDOW_OPEN),
      content_unchanged: (await page.evaluate(WINDOW_CONTENT)) === shown,
      window_keywords: await page.evaluate(WINDOW_KEYWORDS),
      page_keywords: await page.evaluate(PAGE_KEYWORDS),
    };
    readings.push(reading);
    assert.ok(pageHighlighted, `the page's own code block did not highlight: ${JSON.stringify(reading)}`);
    assert.equal(reading.window_open, false, 'the window stays closed');
    assert.equal(reading.content_unchanged, true, 'the late load changed the closed window');
  } finally {
    await closeTab(opened);
    fixture.close();
  }
});

test('the script that loads the library asks the browser for high fetch priority', async () => {
  const fixture = await startFixture(chatStore());
  let opened = null;
  try {
    opened = await openChatWithLibraryPending(fixture);
    const script = await opened.page.evaluate(LIBRARY_SCRIPT);
    readings.push({case: 'library script fetch priority', script});
    assert.ok(script, 'the page appended no script for the highlight library');
    assert.equal(script.src, LIBRARY_PATH, 'the script names the highlight library');
    assert.equal(script.fetchPriority, 'high', 'the library script does not ask for high fetch priority');
  } finally {
    await closeTab(opened);
    fixture.close();
  }
});
