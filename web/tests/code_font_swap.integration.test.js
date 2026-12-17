// ---------------------------------------------------------------------------
// The code font on the chat page: styles.css draws Fira Code only under the class code-font-ready on the root element,
// and highlight-lazy.js sets the class. Headless Chrome runs the chat page (chat_page.fixture.js). The fixture server
// holds the highlight library's answer, and it counts the Fira Code files it serves.
//
// Checks:
// - a message with a code block: before the library runs, the class is absent, the code uses the mono fallback and no
//   Fira Code file is requested. Once the library has highlighted the block, the class is set and the file is requested.
// - a page with no code block: the class is set at page-current, and the library is never requested.
// - the code block's computed line height and box height are the same with the class and without it, and the class
//   changes the code's font, so the readings compare the two faces.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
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

const SESSION_ID = 'code-font-session';
const LIBRARY_PATH = '/static/vendor/highlight-11.9.0.min.js';
const FONT_PATH = /^\/static\/vendor\/fira-code-v27\/.+\.woff2$/;
const FENCE = '```';
const CODE_NOTE = ['A note with code.', '', `${FENCE}js`, 'const shown = 1;', FENCE].join('\n');
const PLAIN_NOTE = 'A reply with no code block.';

const CLASS_SET = 'document.documentElement.classList.contains("code-font-ready")';
const CLASS_REMOVE = 'document.documentElement.classList.remove("code-font-ready")';
const CLASS_ADD = 'document.documentElement.classList.add("code-font-ready")';
const PAGE_CURRENT = 'document.dispatchEvent(new CustomEvent("charliebot:page-current", {detail: {sessionId: '
  + `${JSON.stringify(SESSION_ID)}}}))`;
const HIGHLIGHTED = 'document.querySelectorAll("#messages .hljs-keyword").length > 0';
const CODE_FAMILY = 'getComputedStyle(document.querySelector("#messages .code-block pre code")).fontFamily';
const FIRA_LOADED = '[...document.fonts].some((face) => face.family === "Fira Code" && face.status === "loaded")';
const BLOCK_METRICS = `(() => {
  const block = document.querySelector("#messages .code-block");
  return {
    codeLineHeight: getComputedStyle(block.querySelector("pre code")).lineHeight,
    preLineHeight: getComputedStyle(block.querySelector("pre")).lineHeight,
    blockHeight: block.getBoundingClientRect().height,
  };
})()`;

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
let profileDir = null;
let chrome = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'code-font-chrome-'));
  const {INPUT_BROWSER_ARGS} = await import('../../dev/improve/ux-input-profile.mjs');
  chrome = await launchChrome(profileDir, '1280,900', INPUT_BROWSER_ARGS);
});
after(() => {
  if (chrome) stopChrome(chrome);
  if (profileDir) fs.rmSync(profileDir, {recursive: true, force: true});
});

// The session's history: one assistant message with the given content.
function chatStore(content) {
  const store = createChatStore(SESSION_ID);
  store.messages.push({
    role: 'assistant', content, request_id: null, event_index: 0, timestamp: null, input_mode: null,
    uploaded_files: null,
  });
  return store;
}

// Serves the chat page. With `holdLibrary`, the library's answer waits until release() is called. The server counts
// the Fira Code files it serves and the library requests it receives.
function startFixture(store, holdLibrary) {
  const held = [];
  const library = {holding: holdLibrary, requests: 0};
  const fontRequests = [];
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    if (req.method === 'GET' && url.pathname === LIBRARY_PATH) library.requests += 1;
    if (req.method === 'GET' && url.pathname === LIBRARY_PATH && library.holding) {
      held.push(() => {
        if (!answerChatRequest(req, res, store)) throw new Error(`no file answers ${LIBRARY_PATH}`);
      });
      return;
    }
    if (req.method === 'GET' && FONT_PATH.test(url.pathname)) fontRequests.push(url.pathname);
    if (answerChatRequest(req, res, store)) return;
    res.writeHead(404, {'Content-Type': 'text/plain; charset=utf-8'});
    res.end('not found');
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      resolve({
        base: `http://127.0.0.1:${server.address().port}`,
        library,
        fontRequests: () => fontRequests.length,
        release() {
          library.holding = false;
          for (const answer of held.splice(0)) answer();
        },
        close: () => server.close(),
      });
    });
  });
}

test('the code font waits for the highlight library, then loads with the highlighted code', async () => {
  const fixture = await startFixture(chatStore(CODE_NOTE), true);
  let opened = null;
  try {
    opened = await openChatPage(chrome.cdp, fixture.base, SESSION_ID);
    const {page} = opened;
    await until(() => fixture.library.requests > 0, 'the page to request the highlight library');
    await sleep(300);
    const before = {
      classSet: await page.evaluate(CLASS_SET),
      fontRequests: fixture.fontRequests(),
      family: await page.evaluate(CODE_FAMILY),
    };
    assert.equal(before.classSet, false, `the class is set before the highlight runs: ${JSON.stringify(before)}`);
    assert.equal(before.fontRequests, 0, `a Fira Code file is requested before the highlight: ${JSON.stringify(before)}`);
    assert.doesNotMatch(before.family, /Fira Code/, `the code uses the code font before the highlight: ${before.family}`);
    fixture.release();
    await until(() => page.evaluate(HIGHLIGHTED), 'the highlight to show');
    assert.equal(await page.evaluate(CLASS_SET), true, 'the class is not set after the highlight has run');
    await until(() => fixture.fontRequests() > 0, 'the Fira Code file request');
    await until(() => page.evaluate(FIRA_LOADED), 'the Fira Code file to load');
    assert.match(await page.evaluate(CODE_FAMILY), /Fira Code/, 'the code does not use the code font after the highlight');
  } finally {
    if (opened) await chrome.cdp.send('Target.closeTarget', {targetId: opened.targetId});
    fixture.close();
  }
});

test('a page with no code block sets the code font class at page-current and never loads the library', async () => {
  const fixture = await startFixture(chatStore(PLAIN_NOTE), true);
  let opened = null;
  try {
    opened = await openChatPage(chrome.cdp, fixture.base, SESSION_ID);
    const {page} = opened;
    assert.equal(await page.evaluate(CLASS_SET), false, 'the class is set before the page is current');
    // The page's catch-up ends with this event (last-state.js finishCatchUp). The fixture has no socket, so the test
    // dispatches it.
    await page.evaluate(PAGE_CURRENT);
    assert.equal(await page.evaluate(CLASS_SET), true, 'the class is not set at page-current');
    assert.equal(fixture.library.requests, 0, 'a page with no code block requested the highlight library');
  } finally {
    if (opened) await chrome.cdp.send('Target.closeTarget', {targetId: opened.targetId});
    fixture.close();
  }
});

test('the code block keeps its line height and box height with the class and without it', async () => {
  const fixture = await startFixture(chatStore(CODE_NOTE), false);
  let opened = null;
  try {
    opened = await openChatPage(chrome.cdp, fixture.base, SESSION_ID);
    const {page} = opened;
    await until(() => page.evaluate(HIGHLIGHTED), 'the highlight to show');
    await until(() => page.evaluate(FIRA_LOADED), 'the Fira Code file to load');
    const withClass = {family: await page.evaluate(CODE_FAMILY), ...(await page.evaluate(BLOCK_METRICS))};
    await page.evaluate(CLASS_REMOVE);
    const withoutClass = {family: await page.evaluate(CODE_FAMILY), ...(await page.evaluate(BLOCK_METRICS))};
    await page.evaluate(CLASS_ADD);
    assert.notEqual(withoutClass.family, withClass.family, 'the class does not change the code font');
    assert.equal(withoutClass.codeLineHeight, withClass.codeLineHeight, 'the class changes the code line height');
    assert.equal(withoutClass.preLineHeight, withClass.preLineHeight, 'the class changes the block line height');
    assert.equal(withoutClass.blockHeight, withClass.blockHeight, 'the class changes the code block height');
  } finally {
    if (opened) await chrome.cdp.send('Target.closeTarget', {targetId: opened.targetId});
    fixture.close();
  }
});
