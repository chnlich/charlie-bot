// ---------------------------------------------------------------------------
// For you's fill of a short list, in a headless Chrome: a session whose last shown row lies far behind the open's page
// reaches it in a few history requests, and while history remains an empty list reports the reading alone, never a
// finding about the whole history.
//
// The page is web/templates/index.html's chat column served by chat_page.fixture.js; the history is served here, one
// message per event. When FOR_YOU_FILL_SHOTS_DIR names a directory, the two states are saved there at every size of
// dev/window-sizes.json as for-you-fill-<reading|row>-<width>x<height>.png for the landing's evidence.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {until} = require('./session_page_fixture');
const {answerChatRequest, chatPageHtml, createChatStore, openChatPage} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');

const WINDOW_SIZES = require('../../dev/window-sizes.json');
const TAIL = 40;
const FINDINGS = ['Nothing for you yet', 'No messages yet', 'No new replies since your last visit'];
// Records each finding the message list ever held, so one that shows for a moment counts too.
const WATCH_FINDINGS = `<script>
window.findings = [];
new MutationObserver((records) => {
  for (const record of records) {
    for (const node of record.addedNodes) {
      if (!document.getElementById('messages')?.contains(node)) continue;
      for (const text of ${JSON.stringify(FINDINGS)}) {
        if (node.textContent.includes(text)) window.findings.push(text);
      }
    }
  }
}).observe(document, {childList: true, subtree: true});
</script>`;

let profileDir = null;
let chrome = null;
let server = null;
let base = null;
// The history of the case under way: its events, the requests for older pages, and the request number the server holds.
let history = null;

function event(index, role, content) {
  return {role, content, id: `m${index}`, event_index: index, timestamp: '2026-12-27T13:20:00', input_mode: null,
    uploaded_files: null};
}

// `after` events of agent work follow the one row For you shows; a null `rowContent` leaves the history without any.
function startHistory(after, rowContent, holdRequest = null) {
  const events = [event(0, rowContent === null ? 'assistant' : 'web_reply', rowContent ?? 'step 0')];
  for (let i = 1; i <= after; i++) events.push(event(i, 'assistant', `step ${i}`));
  const held = {};
  held.released = new Promise((resolve) => { held.release = resolve; });
  history = {events, limits: [], holdRequest, held};
  return history;
}

async function answer(req, res) {
  const url = new URL(req.url, 'http://127.0.0.1');
  const sessionId = url.searchParams.get('session') ?? url.pathname.split('/')[3];
  const store = createChatStore(sessionId);
  store.profile = 'manager';
  const from = history.events.length - TAIL;
  store.messages = history.events.slice(from);
  // A returning reader with nothing new, so the nothing-new line is among the findings under test.
  store.returning = {lastSeenSeq: history.events.length - 1, newCount: 0};
  store.oldestOrdinal = from;
  if (url.pathname === '/') {
    res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
    res.end(chatPageHtml(store, {header_scripts: WATCH_FINDINGS}));
  } else if (url.pathname.endsWith('/events') && Number(url.searchParams.get('before')) <= history.events.length) {
    const cursor = Number(url.searchParams.get('before'));
    const limit = Number(url.searchParams.get('limit'));
    history.limits.push(limit);
    if (history.limits.length === history.holdRequest) await history.held.released;
    const start = Math.max(0, cursor - limit);
    res.writeHead(200, {'Content-Type': 'application/json'});
    res.end(JSON.stringify({messages: history.events.slice(start, cursor), has_more: start > 0, next_before: start}));
  } else if (!answerChatRequest(req, res, store)) {
    res.writeHead(404);
    res.end();
  }
}

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'for-you-fill-chrome-'));
  chrome = await launchChrome(profileDir, '1280,900', ['--mute-audio']);
  server = http.createServer(answer);
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  base = `http://127.0.0.1:${server.address().port}`;
});

after(async () => {
  if (chrome) await stopChrome(chrome);
  if (server) {
    server.closeAllConnections();
    server.close();
  }
  if (profileDir) fs.rmSync(profileDir, {recursive: true, force: true});
});

const listText = (page) => page.evaluate(`document.getElementById('messages').innerText`);

async function shot(page, state) {
  const dir = process.env.FOR_YOU_FILL_SHOTS_DIR;
  if (!dir) return;
  fs.mkdirSync(dir, {recursive: true});
  for (const size of WINDOW_SIZES) {
    await page.send('Emulation.setDeviceMetricsOverride',
      {width: size.width, height: size.height, deviceScaleFactor: 1, mobile: size.touch || size.width < 500});
    await page.send('Emulation.setTouchEmulationEnabled', {enabled: size.touch, maxTouchPoints: size.touch ? 5 : 1});
    const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
    fs.writeFileSync(path.join(dir, `for-you-fill-${state}-${size.width}x${size.height}.png`),
      Buffer.from(data, 'base64'));
  }
}

test('a row 3,000 events back shows after a few requests, with no finding on the way', async () => {
  const run = startHistory(3000, 'The nightly job is fixed; I will check its next run.', 3);
  const {page, targetId} = await openChatPage(chrome.cdp, base, 'far-row');
  try {
    await until(() => run.limits.length === 3, 'the third history request');
    await shot(page, 'reading');
    await saveProofScreenshot(page);
    const reading = await listText(page);
    for (const text of FINDINGS) assert.ok(!reading.includes(text), `the list reads "${text}" while it loads`);
    assert.ok(reading.includes('Loading older messages'), reading);
    run.held.release();
    await until(async () => (await listText(page)).includes('The nightly job is fixed'), 'the row to show', 60000);
    assert.ok(run.limits.length <= 8, `${run.limits.length} history requests: ${run.limits.join(' ')}`);
    assert.equal(run.limits[0], TAIL);
    // With the row on the page the nothing-new line is due below it; the two empty-list findings never showed.
    const early = await page.evaluate('window.findings');
    assert.deepEqual(early.filter((text) => text !== 'No new replies since your last visit'), []);
    await shot(page, 'row');
  } finally {
    run.held.release();
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
});

test('a history without any shown row ends with the button to Everything', async () => {
  const run = startHistory(3000, null, 3);
  const {page, targetId} = await openChatPage(chrome.cdp, base, 'no-row');
  try {
    await until(() => run.limits.length === 3, 'the third history request');
    assert.deepEqual(await page.evaluate('window.findings'), []);
    run.held.release();
    await until(() => page.evaluate(`Boolean(document.querySelector('#messages .for-you-empty-action'))`),
      'the button to Everything');
    assert.ok((await listText(page)).includes('Nothing for you yet'));
    assert.ok(!(await listText(page)).includes('Loading older messages'));
  } finally {
    run.held.release();
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
});
