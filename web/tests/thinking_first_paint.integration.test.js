// A mid-turn session (THINKING_SINCE set, as the page writes it) paints its first rows with the Thinking bar already in
// place and the list at its bottom. The bar takes its height from the list, so a bar shown after the list's mount moves
// every row. A worker session's first paint likewise holds its summary card filled: a card filled later moves every row
// below it. A card module that never answers holds the rows for no more than a second, and one that answers after the
// rows leaves a pinned list at its bottom. The page is the chat column of web/templates/index.html in a headless Chrome (chat_page.fixture.js).
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {acceptChatPost, answerChatRequest, chatPageHtml, createChatStore,
  STATIC_ASSET_VERSION} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {until} = require('./session_page_fixture');

const SIZE = {width: 954, height: 730};
const WAIT_MS = 30000;

const store = createChatStore('thinking-first-paint');
for (let i = 0; i < 12; i += 1) {
  acceptChatPost(store, {content: `Row ${i}: ${'lorem ipsum dolor sit amet '.repeat(8)}`, request_id: `row-${i}`});
}

// Records the first painted frame that has rows: whether the bar shows and whether the list is at its bottom.
function recordFirstPaint() {
  const frame = () => {
    const messages = document.getElementById('messages');
    if (messages !== null && messages.querySelector('[data-message-role]') !== null) {
      window.firstPaint = {
        thinkingShown: document.getElementById('thinking').getClientRects().length > 0,
        atBottom: messages.scrollTop + messages.clientHeight >= messages.scrollHeight - 1,
      };
      return;
    }
    requestAnimationFrame(() => setTimeout(frame, 0));
  };
  requestAnimationFrame(() => setTimeout(frame, 0));
}

// A worker session with one message. Each worker case sets how late its card module answers; null never answers.
const workerStore = createChatStore('worker-card-first-paint');
workerStore.profile = 'worker';
workerStore.workerSummary = {task_state: 'open', runs: [], links: {},
  closing: {work: {text: 'Done.'}, review: null}};
for (let i = 0; i < 12; i += 1) {
  acceptChatPost(workerStore, {content: `Task ${i}: ${'lorem ipsum dolor sit amet '.repeat(8)}`, request_id: `task-${i}`});
}
let cardModuleDelayMs = null;

// Records the first painted frame that has rows: the card's text, the first row's top and the time since the document
// was parsed.
function recordFirstWorkerRows() {
  const frame = () => {
    const row = document.querySelector('#messages [data-message-role]');
    if (row !== null) {
      window.firstRows = {
        card: document.querySelector('#messages .worker-summary')?.textContent ?? '',
        top: row.getBoundingClientRect().top,
        waitedMs: performance.now() - performance.getEntriesByType('navigation')[0].domContentLoadedEventStart,
      };
      return;
    }
    requestAnimationFrame(() => setTimeout(frame, 0));
  };
  requestAnimationFrame(() => setTimeout(frame, 0));
}

// Holds the page's 500 ms wait for the card module, so the module's answer ends the wait however slow the machine is.
function holdCardWait() {
  const pageSetTimeout = window.setTimeout.bind(window);
  window.heldCardWaits = 0;
  window.setTimeout = (callback, ms, ...args) => {
    if (ms !== 500) return pageSetTimeout(callback, ms, ...args);
    window.heldCardWaits += 1;
    return 0;
  };
}

let server = null;
let chrome = null;
let profileDir = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'thinking-first-paint-'));
  chrome = await launchChrome(profileDir, '1280,900');
  server = http.createServer(async (req, res) => {
    if (req.url.includes('/worker-summary.js')) {
      if (cardModuleDelayMs === null) return;
      await new Promise((resolve) => setTimeout(resolve, cardModuleDelayMs));
    }
    const url = new URL(req.url, 'http://127.0.0.1');
    if (url.pathname === '/' && url.searchParams.get('session') === store.sessionId) {
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      res.end(chatPageHtml(store).replace('let THINKING_SINCE = null;',
        "let THINKING_SINCE = '2026-12-24T00:00:00Z';"));
      return;
    }
    // The page checks each script's release header before it runs the script.
    const withRelease = {
      writeHead: (status, headers) => res.writeHead(status, {...headers, 'X-Asset-Version': STATIC_ASSET_VERSION}),
      end: (...args) => res.end(...args),
    };
    if (answerChatRequest(req, withRelease, workerStore)) return;
    if (answerChatRequest(req, withRelease, store)) return;
    res.writeHead(404);
    res.end();
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
});

after(async () => {
  if (chrome !== null) await stopChrome(chrome);
  if (server !== null) {
    server.closeAllConnections();
    server.close();
  }
  if (profileDir !== null) fs.rmSync(profileDir, {recursive: true, force: true});
});

test('a mid-turn session paints its first rows with the Thinking bar and the list at its bottom', async () => {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  try {
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await page.send('Emulation.setDeviceMetricsOverride', {...SIZE, deviceScaleFactor: 1, mobile: true});
    await page.send('Page.addScriptToEvaluateOnNewDocument', {source: `(${recordFirstPaint.toString()})();`});
    await page.send('Page.navigate',
      {url: `http://127.0.0.1:${server.address().port}/?session=${store.sessionId}`});
    await until(() => page.evaluate('window.firstPaint !== undefined'), 'the first row to paint', WAIT_MS);
    await saveProofScreenshot(page);
    assert.deepEqual(await page.evaluate('window.firstPaint'), {thinkingShown: true, atBottom: true});
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
});

// Opens the worker session with an empty HTTP cache, so each case's card module request reaches the server.
// Each of pageScripts runs in the page before the document's own scripts.
async function openWorkerSession(run, pageScripts = []) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  try {
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await page.send('Network.enable');
    await page.send('Network.setCacheDisabled', {cacheDisabled: true});
    await page.send('Emulation.setDeviceMetricsOverride', {...SIZE, deviceScaleFactor: 1, mobile: true});
    for (const script of [recordFirstWorkerRows, ...pageScripts]) {
      await page.send('Page.addScriptToEvaluateOnNewDocument', {source: `(${script.toString()})();`});
    }
    await page.send('Page.navigate',
      {url: `http://127.0.0.1:${server.address().port}/?session=${workerStore.sessionId}`});
    await until(() => page.evaluate('window.firstRows !== undefined'), 'the first row to paint', WAIT_MS);
    await run(page, await page.evaluate('window.firstRows'));
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
}

test('a worker session whose card module takes 200 ms paints once, with the card filled', async () => {
  cardModuleDelayMs = 200;
  await openWorkerSession(async (page, firstRows) => {
    assert.match(firstRows.card, /Done\./);
    // A wait of another length was not held, and the result would again depend on the machine's speed.
    assert.equal(await page.evaluate('window.heldCardWaits'), 1);
    await new Promise((resolve) => setTimeout(resolve, 1000));
    const top = await page.evaluate(
      "document.querySelector('#messages [data-message-role]').getBoundingClientRect().top");
    assert.equal(top, firstRows.top);
  }, [holdCardWait]);
});

test('a worker session whose card module never answers paints its messages within a second', async () => {
  cardModuleDelayMs = null;
  await openWorkerSession(async (page, firstRows) => {
    assert.ok(firstRows.waitedMs < 1000, `the first row took ${firstRows.waitedMs} ms`);
    await saveProofScreenshot(page);
  });
});

test('a card that lands after the messages leaves the list at its bottom', async () => {
  cardModuleDelayMs = 1500;
  await openWorkerSession(async (page, firstRows) => {
    assert.doesNotMatch(firstRows.card, /Done\./);
    await until(() => page.evaluate("/Done/.test(document.querySelector('#messages .worker-summary')?.textContent)"),
      'the card to fill', WAIT_MS);
    assert.ok(await page.evaluate(
      "(() => { const m = document.getElementById('messages'); return m.scrollHeight - m.scrollTop - m.clientHeight <= 1; })()"));
  });
});
