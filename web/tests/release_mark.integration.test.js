// ---------------------------------------------------------------------------
// The update mark on the chat page, in a headless Chrome at every size in dev/window-sizes.json: showing the
// update notice, repeating it for a second new version, and hiding it move nothing the reader sees — the scroll
// offset, the list height, the input box position, the draft and the box of each visible text run are equal at
// each step.
//
// The page is web/templates/index.html's chat column served by chat_page.fixture.js with a scrollable history,
// so the measurements read the row the mark lives in and the conversation under it. When RELEASE_MARK_SHOTS_DIR
// names a directory, each size is also saved there twice — the row with the mark alone, and the row with the
// mark beside "Catching up" and a long "Model switched" line — as release-mark-<state>-<width>x<height>.png for
// the landing's evidence; the directory is not part of the repository.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {until} = require('./session_page_fixture');
const {
  acceptChatPost, answerChatRequest, createChatStore, openChatPage,
} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');

const WINDOW_SIZES = require('../../dev/window-sizes.json');
const SESSION_ID = 'release-mark-page';
const FILLER = 'lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod tempor incididunt';

let profileDir = null;
let chrome = null;
let server = null;
let base = null;
let store = null;

// A scrollable history in For you: enough web-reply rows to overfill the list at every size, opened at the
// new-since divider so the scroll offset is a real mid-chat position, not an empty box's constant.
function chatStore() {
  const created = createChatStore(SESSION_ID);
  created.profile = 'manager';
  for (let i = 0; i < 24; i += 1) {
    acceptChatPost(created, {content: `Row ${i}: ${FILLER} ${FILLER}`, request_id: `mark-${i}`});
    const message = created.messages[created.messages.length - 1];
    message.role = 'web_reply';
    message.id = `mark-${i}`;
  }
  created.returning = {lastSeenSeq: 12, newCount: 11};
  return created;
}

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'release-mark-chrome-'));
  chrome = await launchChrome(profileDir, '1280,900');
  store = chatStore();
  server = http.createServer((req, res) => {
    if (!answerChatRequest(req, res, store)) {
      res.writeHead(404);
      res.end();
    }
  });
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

// What the notice must not move, read in one evaluate: the list's scroll offset and height, the input area's
// top edge, the composer's draft, and the box of every visible text run in the document (each element's own
// text, one entry per line box). Values are rounded to 1/100 px so a stable layout compares equal.
const MEASURE = `(() => {
  const round = (n) => Math.round(n * 100) / 100;
  const texts = [];
  const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT);
  let node;
  while ((node = walker.nextNode())) {
    if (node.closest('script,style,svg')) continue;
    const own = [...node.childNodes].some((child) => child.nodeType === 3 && child.textContent.trim() !== '');
    if (!own) continue;
    for (const rect of node.getClientRects()) {
      texts.push([round(rect.top), round(rect.left), round(rect.width), round(rect.height)].join(','));
    }
  }
  const messages = document.getElementById('messages');
  const inputArea = document.getElementById('input-area');
  const input = document.getElementById('msg-input');
  const mark = document.getElementById('release-update-mark');
  return {
    scrollTop: messages.scrollTop,
    listHeight: round(messages.getBoundingClientRect().height),
    inputTop: round(inputArea.getBoundingClientRect().top),
    draft: input.value,
    markVisibility: mark ? getComputedStyle(mark).visibility : 'absent',
    texts,
  };
})()`;

// Waits for the page's layout to settle after a viewport change: the session render has run and two reads of the
// scroll offset agree.
async function settlePage(page) {
  await until(() => page.evaluate('window.sessionRendered >= 1'), 'the session to render', 30000);
  let last = null;
  for (let attempt = 0; attempt < 40; attempt += 1) {
    const top = await page.evaluate(`document.getElementById('messages').scrollTop`);
    if (top === last) return;
    last = top;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

// Opens the chat page at one window size in its input mode, waits for the render and the layout to settle.
async function openSizedPage(size) {
  const {page, targetId} = await openChatPage(chrome.cdp, base, SESSION_ID);
  await page.send('Emulation.setDeviceMetricsOverride',
    {width: size.width, height: size.height, deviceScaleFactor: 1, mobile: size.touch || size.width < 500});
  await page.send('Emulation.setTouchEmulationEnabled', {enabled: size.touch, maxTouchPoints: size.touch ? 5 : 1});
  await settlePage(page);
  return {page, targetId};
}

// Types the draft the way a reader does, so the composer holds unsent text through the whole sequence.
async function typeDraft(page) {
  await page.evaluate(`(() => {
    const input = document.getElementById('msg-input');
    input.value = 'unsent draft the notice must not touch';
    input.dispatchEvent(new Event('input', {bubbles: true}));
  })()`);
  await new Promise((resolve) => setTimeout(resolve, 400));
}

// The crowded row's state: the catch-up chip and a long model-switch line beside the mark, set through the page's
// own model-switch entry so its fit logic runs as it does for a real switch.
const CROWDED = `(() => {
  document.getElementById('catch-up-line').classList.remove('hidden');
  Chat.setModelSwitch({
    configured_model: 'claude-opus-4-6-thinking-20251101',
    served_models: ['gpt-5.3-codex-spark-20251215'],
    timestamp: '2026-12-24T14:02:00Z',
    subagent: false,
    reason: 'the request asked for a larger context window than the pool member allows',
  });
})()`;

async function shot(page, size, state) {
  const dir = process.env.RELEASE_MARK_SHOTS_DIR;
  if (!dir) return;
  fs.mkdirSync(dir, {recursive: true});
  const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
  fs.writeFileSync(path.join(dir, `release-mark-${state}-${size.width}x${size.height}.png`),
    Buffer.from(data, 'base64'));
}

for (const size of WINDOW_SIZES) {
  test(`the update mark moves nothing at ${size.width}x${size.height} (${size.touch ? 'touch' : 'desktop'})`, async () => {
    const {page, targetId} = await openSizedPage(size);
    try {
      await typeDraft(page);
      const before = await page.evaluate(MEASURE);
      assert.ok(before.scrollTop > 0, 'the open lands mid-chat at the new-since divider');
      assert.ok(before.texts.length > 0, 'the page holds text to measure');

      await page.evaluate(`showReleaseNotice('update', {peer_version: 'v2', script_path: null})`);
      const shown = await page.evaluate(MEASURE);
      await saveProofScreenshot(page);
      assert.deepEqual({...shown, markVisibility: null}, {...before, markVisibility: null},
        'showing the mark moved nothing the reader sees');
      assert.equal(before.markVisibility, 'hidden', 'the mark keeps its place while unused');
      assert.equal(shown.markVisibility, 'visible', 'the update notice shows the mark');
      // The alone picture: this fixture's open keeps a catch-up pending forever (no socket completes it), so the
      // hint is hidden for the capture only — the mark alone is a state the row really reaches.
      await page.evaluate(`document.getElementById('catch-up-line').classList.add('hidden')`);
      await shot(page, size, 'alone');
      await page.evaluate(`document.getElementById('catch-up-line').classList.remove('hidden')`);

      // A second new version repeats the notice: it refreshes the click's context and moves nothing either.
      await page.evaluate(`showReleaseNotice('update', {peer_version: 'v3', script_path: null})`);
      const repeated = await page.evaluate(MEASURE);
      assert.equal(repeated.markVisibility, 'visible');
      assert.deepEqual({...repeated, markVisibility: null}, {...before, markVisibility: null},
        'repeating the notice moved nothing the reader sees');

      // The crowded row: the mark beside "Catching up" and a long "Model switched" line still moves nothing.
      await page.evaluate(CROWDED);
      const crowded = await page.evaluate(MEASURE);
      assert.notDeepEqual(crowded.texts, before.texts,
        'the crowded state itself changes the row, so its own baseline is recorded');
      await shot(page, size, 'crowded');
      await page.evaluate(`hideReleaseUpdateMark()`);
      const crowdedHidden = await page.evaluate(MEASURE);
      assert.equal(crowdedHidden.markVisibility, 'hidden');
      assert.deepEqual({...crowdedHidden, markVisibility: null}, {...crowded, markVisibility: null},
        'hiding the mark in the crowded row moved nothing the reader sees');

      // Back to the plain row: the model-switch line clears, the catch-up hint keeps the state the open gave it,
      // and show then hide returns the page to exactly what it measured before the notice.
      await page.evaluate(`Chat.setModelSwitch(null)`);
      await page.evaluate(`showReleaseNotice('update', {peer_version: 'v4', script_path: null})`);
      await page.evaluate(`hideReleaseUpdateMark()`);
      const restored = await page.evaluate(MEASURE);
      assert.equal(restored.markVisibility, 'hidden');
      assert.deepEqual({...restored, markVisibility: null}, {...before, markVisibility: null},
        'show then hide returned the page to its exact prior state');
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId});
    }
  });
}
