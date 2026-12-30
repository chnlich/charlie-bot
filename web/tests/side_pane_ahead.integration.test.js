// ---------------------------------------------------------------------------
// The side pane's card control and its load ahead of the first click, in a headless Chrome on the chat page of
// chat_page.fixture.js with the artifact cards: which windows read "Open beside" and request the pane's files, and
// that a page left open across a release switch still opens its first report beside the chat.
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {answerChatRequest, chatPageHtml, createChatStore} = require('./chat_page.fixture');
const {launchChrome, stopChrome} = require('./lib/browser_driver');
const {until} = require('./session_page_fixture');

const WEB_DIR = path.join(__dirname, '..');
const SESSION_ID = 'side-pane-ahead';
const PANE_FILES = ['/static/css/side-pane.css', '/static/js/side-pane.js'];
const PAGE_URL = `/?session=${SESSION_ID}`;
const SIDEBAR_PX = 596;

const STORE = createChatStore(SESSION_ID);
STORE.messages = [{id: 'm1', role: 'assistant', event_index: 0,
  content: `[report](/absolute_filepath/tmp/${SESSION_ID}/artifacts/report.html)`}];

// The card code runs before the first paint, so the message's link is a card from the start.
const CARD_SCRIPTS = `<link rel="stylesheet" href="/static/features/artifacts/artifacts.css">
<script src="/static/js/chat/file-links.js"></script>
<script>${fs.readFileSync(path.join(WEB_DIR, 'templates', 'artifacts', 'artifact-cards.js'), 'utf8')}</script>
<script src="/static/features/artifacts/artifact-link-family.js"></script>
<script src="/static/features/artifacts/artifact-cards.js"></script>`;

let server = null;
let chrome = null;
let profileDir = null;
// What the server answers for the pane's files: the page's release, another release, or an error.
let paneAnswer = 'current';
let paneRequests = [];

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'side-pane-ahead-'));
  // A mouse: the pane opens only where a pointer hovers, which headless Chrome does not report by itself.
  chrome = await launchChrome(profileDir, '1920,955',
    ['--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4']);
  server = http.createServer((req, res) => {
    const {pathname} = new URL(req.url, 'http://127.0.0.1');
    if (req.url === PAGE_URL) {
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      res.end(chatPageHtml(STORE, {scripts: CARD_SCRIPTS}));
      return;
    }
    if (pathname.startsWith('/absolute_filepath/')) {
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      res.end('<!doctype html><title>Report</title><p>Report body.');
      return;
    }
    if (PANE_FILES.includes(pathname)) {
      paneRequests.push(pathname);
      if (paneAnswer === 'error') {
        res.writeHead(500);
        res.end();
        return;
      }
      if (paneAnswer === 'other-release') {
        const writeHead = res.writeHead.bind(res);
        res.writeHead = (status, headers) => writeHead(status, {...headers, 'X-Asset-Version': 'next-release'});
      }
    }
    if (!answerChatRequest(req, res, STORE)) {
      res.writeHead(404);
      res.end();
    }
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

async function withPage({width, touch = false}, run) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  try {
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await page.send('Emulation.setDeviceMetricsOverride', {width, height: 955, deviceScaleFactor: 1, mobile: touch});
    if (touch) await page.send('Emulation.setTouchEmulationEnabled', {enabled: true});
    await page.send('Page.addScriptToEvaluateOnNewDocument', {source: `
      localStorage.setItem('sidebar-width', '${SIDEBAR_PX}');
      window.opened = [];
      window.open = (url) => { window.opened.push(url); };
      window.mismatches = 0;
      document.addEventListener('charliebot:version-mismatch', () => { window.mismatches += 1; });`});
    paneRequests = [];
    await page.send('Page.navigate', {url: `http://127.0.0.1:${server.address().port}${PAGE_URL}`});
    await until(() => page.evaluate(`document.querySelector('[data-artifact-expand]') !== null`), 'the card');
    await run(page);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
}

const label = (page) => page.evaluate(`document.querySelector('[data-artifact-expand]').innerText`);
const clickCard = (page) => page.evaluate(`document.querySelector('[data-artifact-expand]').click()`);
const paneShown = () => `document.querySelector('#side-pane iframe') !== null`;

// Ends the open's catch-up, as the socket's replay does, and waits for the page to be idle after it.
async function becomeIdle(page) {
  await page.evaluate(`document.dispatchEvent(new CustomEvent('charliebot:client-socket-catchup',
    {detail: {eventTotal: ${STORE.messages.length}}}))`);
  await page.evaluate('new Promise((resolve) => requestIdleCallback(() => resolve()))');
}

async function filesArrive(page) {
  await until(() => page.evaluate(`typeof globalThis.showSidePane === 'function'`), 'the pane script');
}

for (const width of [1432, 1920, 2560]) {
  test(`at ${width} px the card reads Open beside and opens the pane`, async () => {
    paneAnswer = 'current';
    await withPage({width}, async (page) => {
      assert.equal(await label(page), 'Open beside');
      assert.deepEqual(paneRequests, [], 'the first paint requests no pane file');
      await clickCard(page);
      await until(() => page.evaluate(paneShown()), 'the pane');
      assert.deepEqual(await page.evaluate('window.opened'), []);
    });
  });
}

for (const size of [{width: 1200}, {width: 954, touch: true}, {width: 1920, touch: true}]) {
  test(`with no room (${size.width} px${size.touch ? ', touch' : ''}) the card reads Expand and no file loads`,
    async () => {
      paneAnswer = 'current';
      await withPage(size, async (page) => {
        await becomeIdle(page);
        assert.equal(await label(page), 'Expand');
        assert.deepEqual(paneRequests, []);
      });
    });
}

test('the label follows a window resize and the sidebar width, and room gained later loads the files', async () => {
  paneAnswer = 'current';
  await withPage({width: 1200}, async (page) => {
    await becomeIdle(page);
    const resize = (width) => page.send('Emulation.setDeviceMetricsOverride',
      {width, height: 955, deviceScaleFactor: 1, mobile: false});
    const reads = (text) => until(async () => await label(page) === text, `the label ${text}`);
    await resize(1920);
    await reads('Open beside');
    await filesArrive(page);
    await resize(1200);
    await reads('Expand');
    // 1300 px has room only beside a sidebar it can cover: 1306 px does not, 1320 px does.
    await resize(1306);
    await reads('Expand');
    await resize(1320);
    await reads('Open beside');
  });
});

test('a page left open across a release switch opens its first report beside the chat', async () => {
  paneAnswer = 'current';
  await withPage({width: 1920}, async (page) => {
    await becomeIdle(page);
    // On a page that loads nothing ahead, the click below is what fails.
    await filesArrive(page).catch(() => {});
    paneAnswer = 'other-release';
    await clickCard(page);
    await until(async () => await page.evaluate(`${paneShown()} || window.opened.length > 0`), 'the report');
    assert.deepEqual(await page.evaluate('window.opened'), []);
    assert.equal(await page.evaluate(paneShown()), true);
  });
});

for (const failure of ['error', 'other-release']) {
  test(`a load ahead that meets ${failure} shows nothing, and the click asks again`, async () => {
    paneAnswer = failure;
    await withPage({width: 1920}, async (page) => {
      await becomeIdle(page);
      await until(() => paneRequests.includes(PANE_FILES[1]), 'the load ahead');
      // The page has read the refusal once a later request of its own has answered.
      await page.evaluate(`fetch('${PANE_FILES[1]}?probe').then((response) => response.blob())`);
      assert.equal(await page.evaluate('window.mismatches'), 0);
      paneAnswer = 'current';
      await clickCard(page);
      await until(() => page.evaluate(paneShown()), 'the pane');
      assert.deepEqual(await page.evaluate('window.opened'), []);
    });
  });
}
