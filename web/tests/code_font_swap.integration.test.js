// ---------------------------------------------------------------------------
// The code font on the chat page: styles.css draws Fira Code only under the class code-font-ready on the root element,
// and highlight-lazy.js sets the class. Headless Chrome runs the chat page (chat_page.fixture.js). The fixture server
// holds or fails the highlight library's answer, and it counts the Fira Code files it serves.
//
// Checks:
// - a message with a code block: before the library runs, the class is absent, the code uses the mono fallback and no
//   Fira Code file is requested. Once the library has highlighted the block, the class is set and the file is
//   requested.
// - a library that fails to load: the class stays off, and the page keeps the fallback at page-current.
// - a page with no code block: the class is set at page-current, and the library is never requested. A turn row's meta
//   (.turn-row-meta) draws in the fallback and requests no Fira Code file before page-current, then in Fira Code.
// - the code containers keep their line boxes and block heights with the class and without it: every code container's
//   computed line height is a px length (not normal), and the chat bubble, the Rendered Markdown window's code block
//   and //   the paragraph holding inline code have the same height in both states.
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
const FOUR = '````';
const CODE_NOTE = ['A note with code.', '', `${FENCE}js`, 'const shown = 1;', FENCE].join('\n');
const PLAIN_NOTE = 'A reply with no code block.';
// Inline code, a code block, and a markdown block whose Render button opens a window with a code block of its own.
const ROW_NOTE = [
  'Inline `span` in a line.', '', `${FENCE}js`, 'const shown = 1;', FENCE, '', `${FOUR}markdown`, 'Doc.', '',
  `${FENCE}js`, 'const doc = 1;', FENCE, FOUR,
].join('\n');

const CLASS_SET = 'document.documentElement.classList.contains("code-font-ready")';
const CLASS_REMOVE = 'document.documentElement.classList.remove("code-font-ready")';
const CLASS_ADD = 'document.documentElement.classList.add("code-font-ready")';
const PAGE_CURRENT = 'document.dispatchEvent(new CustomEvent("charliebot:page-current", {detail: {sessionId: '
  + `${JSON.stringify(SESSION_ID)}}}))`;
const HIGHLIGHTED = 'document.querySelectorAll("#messages .hljs-keyword").length > 0';
const CODE_FAMILY = 'getComputedStyle(document.querySelector("#messages .code-block pre code")).fontFamily';
const FIRA_LOADED = '[...document.fonts].some((face) => face.family === "Fira Code" && face.status === "loaded")';
const PROBE_ROW = `(() => {
  const meta = document.createElement("span");
  meta.className = "turn-row-meta";
  meta.textContent = "3 steps \u00b7 12:00";
  meta.style.position = "fixed";
  meta.style.top = "0";
  document.body.appendChild(meta);
  return getComputedStyle(meta).fontFamily;
})()`;
const ROW_FAMILY = 'getComputedStyle(document.querySelector(".turn-row-meta")).fontFamily';
const OPEN_RENDER = 'document.querySelector("#messages .copy-btn[onclick=\\"renderMarkdown(this)\\"]").click()';
const WINDOW_HIGHLIGHTED = 'document.querySelector("#text-modal-content .code-block pre code") !== null'
  + ' && document.querySelector("#text-modal-content .hljs-keyword") !== null';
// Every code container (a pre and a code element) in the chat and the window. The line height is read as the computed
// px length, so a unitless value and a fixed one both pass, and normal fails.
const ROW_METRICS = `(() => {
  const inline = document.querySelector("#messages .prose-msg p > code");
  const bubble = document.querySelector("#messages .prose-msg").parentElement;
  const docBlock = document.querySelector("#text-modal-content .code-block");
  return {
    lineHeights: [...document.querySelectorAll(".prose-msg pre, .prose-msg code")]
      .map((el) => ({tag: el.tagName, lineHeight: getComputedStyle(el).lineHeight})),
    bubbleHeight: bubble.getBoundingClientRect().height,
    docBlockHeight: docBlock.getBoundingClientRect().height,
    paragraphHeight: inline.parentElement.getBoundingClientRect().height,
    inlineCodeHeight: inline.getBoundingClientRect().height,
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

// Serves the chat page. With `holdLibrary`, the library's answer waits until release() is called. With `failLibrary`,
// the library's answer is a 500. The server counts the Fira Code files it serves and the library requests it receives.
function startFixture(store, {holdLibrary = false, failLibrary = false} = {}) {
  const held = [];
  const library = {holding: holdLibrary, requests: 0};
  const fontRequests = [];
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    if (req.method === 'GET' && url.pathname === LIBRARY_PATH) library.requests += 1;
    if (req.method === 'GET' && url.pathname === LIBRARY_PATH && failLibrary) {
      res.writeHead(500, {'Content-Type': 'text/plain; charset=utf-8'});
      res.end('library unavailable');
      return;
    }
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
  const fixture = await startFixture(chatStore(CODE_NOTE), {holdLibrary: true});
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
    assert.equal(before.fontRequests, 0,
      `a Fira Code file is requested before the highlight: ${JSON.stringify(before)}`);
    assert.doesNotMatch(before.family, /Fira Code/,
      `the code uses the code font before the highlight: ${before.family}`);
    fixture.release();
    await until(() => page.evaluate(HIGHLIGHTED), 'the highlight to show');
    assert.equal(await page.evaluate(CLASS_SET), true, 'the class is not set after the highlight has run');
    await until(() => fixture.fontRequests() > 0, 'the Fira Code file request');
    await until(() => page.evaluate(FIRA_LOADED), 'the Fira Code file to load');
    assert.match(await page.evaluate(CODE_FAMILY), /Fira Code/,
      'the code does not use the code font after the highlight');
  } finally {
    if (opened) await chrome.cdp.send('Target.closeTarget', {targetId: opened.targetId});
    fixture.close();
  }
});

test('a library that fails to load leaves the code font class off and the fallback font in place', async () => {
  const fixture = await startFixture(chatStore(CODE_NOTE), {failLibrary: true});
  let opened = null;
  try {
    opened = await openChatPage(chrome.cdp, fixture.base, SESSION_ID);
    const {page} = opened;
    await until(() => fixture.library.requests > 0, 'the page to request the highlight library');
    await sleep(300);
    await page.evaluate(PAGE_CURRENT);
    assert.equal(await page.evaluate(CLASS_SET), false, 'the class is set after the library failed to load');
    await sleep(300);
    assert.equal(fixture.fontRequests(), 0, 'a Fira Code file is requested after the library failed to load');
    assert.doesNotMatch(await page.evaluate(CODE_FAMILY), /Fira Code/, 'the code uses the code font with no library');
  } finally {
    if (opened) await chrome.cdp.send('Target.closeTarget', {targetId: opened.targetId});
    fixture.close();
  }
});

test('a page with no code block sets the code font class at page-current and never loads the library', async () => {
  const fixture = await startFixture(chatStore(PLAIN_NOTE), {holdLibrary: true});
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

test('a turn row meta draws in the fallback font and requests no Fira Code file before page-current', async () => {
  const fixture = await startFixture(chatStore(PLAIN_NOTE));
  let opened = null;
  try {
    opened = await openChatPage(chrome.cdp, fixture.base, SESSION_ID);
    const {page} = opened;
    const family = await page.evaluate(PROBE_ROW);
    await sleep(300);
    assert.equal(await page.evaluate(CLASS_SET), false, 'the class is set before the page is current');
    assert.doesNotMatch(family, /Fira Code/, `the turn row meta uses the code font before page-current: ${family}`);
    assert.equal(fixture.fontRequests(), 0, 'a Fira Code file is requested before page-current');
    await page.evaluate(PAGE_CURRENT);
    await until(() => page.evaluate(FIRA_LOADED), 'the Fira Code file to load');
    assert.match(await page.evaluate(ROW_FAMILY), /Fira Code/,
      'the turn row meta does not use the code font at page-current');
    assert.ok(fixture.fontRequests() > 0, 'the Fira Code file was not requested at page-current');
  } finally {
    if (opened) await chrome.cdp.send('Target.closeTarget', {targetId: opened.targetId});
    fixture.close();
  }
});

test('the code containers keep their line boxes and block heights with the class and without it', async () => {
  const fixture = await startFixture(chatStore(ROW_NOTE));
  let opened = null;
  try {
    opened = await openChatPage(chrome.cdp, fixture.base, SESSION_ID);
    const {page} = opened;
    await until(() => page.evaluate(HIGHLIGHTED), 'the highlight to show');
    await until(() => page.evaluate(FIRA_LOADED), 'the Fira Code file to load');
    await page.evaluate(OPEN_RENDER);
    await until(() => page.evaluate(WINDOW_HIGHLIGHTED), 'the Rendered Markdown window to show its code block');
    const withClass = await page.evaluate(ROW_METRICS);
    await page.evaluate(CLASS_REMOVE);
    const withoutClass = await page.evaluate(ROW_METRICS);
    await page.evaluate(CLASS_ADD);
    assert.ok(withClass.lineHeights.length > 0, 'the page shows no code container');
    for (const el of [...withClass.lineHeights, ...withoutClass.lineHeights]) {
      assert.match(el.lineHeight, /^\d+(\.\d+)?px$/, `a ${el.tag} line height is not a length: ${el.lineHeight}`);
    }
    const heights = (m) => ({
      bubble: m.bubbleHeight, docBlock: m.docBlockHeight, paragraph: m.paragraphHeight, inlineCode: m.inlineCodeHeight,
    });
    const detail = `with the class ${JSON.stringify(heights(withClass))}, ` +
      `without ${JSON.stringify(heights(withoutClass))}`;
    assert.equal(withoutClass.bubbleHeight, withClass.bubbleHeight,
      `the class changes the chat bubble height: ${detail}`);
    assert.equal(withoutClass.docBlockHeight, withClass.docBlockHeight,
      `the class changes the window code block height: ${detail}`);
    assert.equal(withoutClass.paragraphHeight, withClass.paragraphHeight,
      `the class changes the inline code line box: ${detail}`);
  } finally {
    if (opened) await chrome.cdp.send('Target.closeTarget', {targetId: opened.targetId});
    fixture.close();
  }
});
