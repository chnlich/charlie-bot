// ---------------------------------------------------------------------------
// The release update's click path on the session page, in a headless Chrome: the notice's Update now click keeps the
// old page usable while the new release's shell warms in the background, switches to the stored page when the warm
// lands, restores the button when the warm fails so the next click takes today's reload, and never opens a stored
// shell older than the version the page last received.
//
// The warm is the page's own warmReleaseShell, replaced by a gate the test settles, so the warm's timing is the
// test's to choose. The prologue's reload-state.js and release-reload.js are not in the fixture's script list (the
// fixture reads index.html and chat_scripts.html, and the prologue is a third partial), so the test evaluates them
// ahead of the page's scripts and reloads once, the order index.html loads them in. CHARLIEBOT_TEST_CHROME_BIN
// names the Chrome binary.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {until} = require('./session_page_fixture');
const {answerChatRequest, chatPageHtml, createChatStore, openChatPage} = require('./chat_page.fixture');
const {launchChrome, stopChrome} = require('./lib/browser_driver');

const PEER_VERSION = 'v2';
const NEWER_VERSION = 'v3';

let profileDir = null;
let chrome = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'release-update-chrome-'));
  chrome = await launchChrome(profileDir, '1280,900');
});

after(() => {
  if (chrome) stopChrome(chrome);
  if (profileDir) fs.rmSync(profileDir, {recursive: true, force: true});
});

// The chat page's fixture server plus the record of every request URL it saw, so a test reads which navigation the
// page took (?update=<version> for the stored shell, ?reloading=1 for today's reload). The served page carries the sidebar's
// session list the fixture's bare #sidebar div lacks: without it restoreSidebarFromUrl throws and initPage — the
// draft restore this suite asserts — never runs.
async function listen() {
  const store = createChatStore('release-update-flow');
  const requests = [];
  const server = http.createServer((req, res) => {
    requests.push(req.url);
    const url = new URL(req.url, 'http://127.0.0.1');
    if (req.method === 'GET' && url.pathname === '/'
        && url.searchParams.get('session') === store.sessionId) {
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      res.end(chatPageHtml(store).replace(
        '<div id="sidebar" style="display:none"></div>',
        '<div id="sidebar" style="display:none"><div id="session-list"></div></div>'));
      return;
    }
    if (!answerChatRequest(req, res, store)) {
      res.writeHead(404);
      res.end();
    }
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return {server, base: `http://127.0.0.1:${server.address().port}`, requests, store};
}

// The fixture page with the prologue's reload-state.js and release-reload.js evaluated before the page's own
// scripts, as index.html's prologue partial does: the fixture's script list does not carry the prologue, and
// release-update.js registers its click handler with release-reload.js at load. The scripts stay registered for
// every later document, so the switched page carries them too.
async function openUpdatePage(cdp, base, sessionId) {
  const {page, targetId} = await openChatPage(cdp, base, sessionId);
  for (const name of ['reload-state.js', 'release-reload.js']) {
    const source = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', name), 'utf8');
    await page.send('Page.addScriptToEvaluateOnNewDocument', {source});
  }
  await page.send('Page.addScriptToEvaluateOnNewDocument', {source: `
    window.__pageErrors = [];
    window.addEventListener('error', (event) => {
      window.__pageErrors.push(String(event.error && event.error.stack || event.message));
    });
    window.addEventListener('unhandledrejection', (event) => {
      window.__pageErrors.push('rejection: ' + String(event.reason && event.reason.stack || event.reason));
    });`});
  await page.send('Page.reload');
  await untilPage(page, 'window.sessionRendered >= 1', 'the reloaded page to render its session');
  return {page, targetId};
}

// Replaces the page's warm with a gate per reported version and marks the document, so a test sees the navigation
// the switch takes. Returns nothing; the gates live on window.__warm.
const GATE_WARM = `(() => {
  window.__warm = {calls: [], gates: {}};
  warmReleaseShell = (peer) => {
    window.__warm.calls.push(peer);
    return new Promise((resolve, reject) => {
      window.__warm.gates[peer] = {resolve, reject};
    });
  };
  window.__preNav = true;
})()`;

// The mismatch the socket's catch-up raises, then the notice it shows, in the order websocket.js raises them.
function raiseMismatch(peerVersion) {
  return `(() => {
    const detail = {cause: 'stale_asset', page_version: STATIC_ASSET_VERSION,
      peer_version: ${JSON.stringify(peerVersion)}, script_path: null};
    document.dispatchEvent(new CustomEvent('charliebot:version-mismatch', {detail}));
    showReleaseNotice('update', detail);
  })()`;
}

const NOTICE_BUTTON = `document.querySelector('#charliebot-release-notice button')`;

// Polls a page expression through the navigation window, where an evaluate can hit the old context.
async function untilPage(page, expression, what) {
  await until(async () => {
    try {
      return await page.evaluate(expression);
    } catch {
      return false;
    }
  }, what);
}

// Waits for the switch's navigation and the new document's session render, then samples the composer until the
// page's draft restore has had every chance to run. Returns the last sample, the draft the page's own draft key
// holds, and the query the server saw on the document request that carried the mark.
async function waitForSwitchedPage(page, requests) {
  await untilPage(page, 'window.__preNav === undefined', 'the stored-shell navigation');
  await untilPage(page, 'window.sessionRendered >= 1', 'the switched page to render its session');
  let state = null;
  for (let attempt = 0; attempt < 40; attempt += 1) {
    state = await page.evaluate(`(() => ({
      draft: document.getElementById('msg-input').value,
      stored: localStorage.getItem(DRAFT_KEY),
      ready: document.readyState,
      rendered: window.sessionRendered,
    }))()`);
    if (state.draft === state.stored && state.stored !== null) break;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  const marked = requests.filter((url) => url.startsWith('/?') && url.includes('update='));
  const errors = await page.evaluate('window.__pageErrors || []');
  return {...state, marked, errors};
}

test('a click before the warm lands keeps the page usable and switches when it lands, draft intact', async () => {
  const fixture = await listen();
  const {page, targetId} = await openUpdatePage(chrome.cdp, fixture.base, fixture.store.sessionId);
  try {
    await page.evaluate(GATE_WARM);
    await page.evaluate(raiseMismatch(PEER_VERSION));

    // The click while the warm runs: the button prepares, and the page stays usable.
    await page.evaluate(`${NOTICE_BUTTON}.click()`);
    // A reconnect or a session switch catches up again, which rebuilds the notice and its button.
    await page.evaluate(raiseMismatch(PEER_VERSION));
    const preparing =await page.evaluate(`(() => {
      const button = ${NOTICE_BUTTON};
      const input = document.getElementById('msg-input');
      input.value = 'draft typed while preparing';
      input.dispatchEvent(new Event('input', {bubbles: true}));
      return {disabled: button.disabled, label: button.textContent, draft: input.value,
        warmCalls: window.__warm.calls, navigated: window.__preNav === undefined};
    })()`);
    assert.equal(preparing.disabled, true, 'the button shows its preparing state');
    assert.equal(preparing.label, 'Preparing…');
    assert.equal(preparing.draft, 'draft typed while preparing', 'the old page still takes typing');
    assert.deepEqual(preparing.warmCalls, [PEER_VERSION], 'the mismatch warmed the peer shell once');
    assert.equal(preparing.navigated, false, 'no navigation before the shell is ready');

    // The warm lands: the page switches by itself, and the draft the click saved is back in the composer.
    await page.evaluate(`window.__warm.gates[${JSON.stringify(PEER_VERSION)}].resolve({stored: true, version: ${JSON.stringify(PEER_VERSION)}})`);
    const switched = await waitForSwitchedPage(page, fixture.requests);
    assert.equal(switched.draft, 'draft typed while preparing',
      `the draft survives the switch (stored: ${JSON.stringify(switched.stored)}, ready: ${switched.ready},`
      + ` rendered: ${switched.rendered}, errors: ${JSON.stringify(switched.errors)})`);
    assert.equal(switched.stored, 'draft typed while preparing', 'the page draft key holds the typed text');
    assert.equal(switched.marked.length, 1, 'the switch navigation carried the update mark');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
    fixture.server.close();
  }
});

test('a warm that never answers gives the button back at the wait limit; a late answer waits for a click', async () => {
  const fixture = await listen();
  const {page, targetId} = await openUpdatePage(chrome.cdp, fixture.base, fixture.store.sessionId);
  try {
    await page.evaluate(GATE_WARM);
    await page.evaluate(raiseMismatch(PEER_VERSION));
    const clickedAt = Date.now();
    await page.evaluate(`${NOTICE_BUTTON}.click()`);
    await untilPage(page, `${NOTICE_BUTTON}.disabled === true`, 'the preparing state');

    // The warm never answers: only the wait's limit restores the button, some 30 s after the click.
    await until(async () => {
      try {
        return await page.evaluate(`!${NOTICE_BUTTON}.disabled && ${NOTICE_BUTTON}.textContent === 'Update now'`);
      } catch {
        return false;
      }
    }, 'the button to return to Update now', 45000);
    const waitedMs = Date.now() - clickedAt;
    assert.ok(waitedMs >= 29000, `the button came back after ${waitedMs} ms, not the wait's limit`);
    assert.equal(await page.evaluate('window.__preNav === true'), true, 'no navigation while the warm is unanswered');

    // The download completes after the wait: the stored shell waits for a click and never opens by itself.
    await page.evaluate(`window.__warm.gates[${JSON.stringify(PEER_VERSION)}].resolve({stored: true, version: ${JSON.stringify(PEER_VERSION)}})`);
    await new Promise((resolve) => setTimeout(resolve, 300));
    assert.equal(await page.evaluate('window.__preNav === true'), true, 'the late warm does not switch by itself');
    assert.equal(await page.evaluate(`${NOTICE_BUTTON}.disabled`), false, 'the button stays Update now');

    await page.evaluate(`${NOTICE_BUTTON}.click()`);
    const switched = await waitForSwitchedPage(page, fixture.requests);
    assert.equal(switched.marked.length, 1, 'the click after the late warm opened the stored page');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
    fixture.server.close();
  }
});

test('a failed warm restores the button and the next click takes today reload path', async () => {
  const fixture = await listen();
  const {page, targetId} = await openUpdatePage(chrome.cdp, fixture.base, fixture.store.sessionId);
  try {
    await page.evaluate(GATE_WARM);
    await page.evaluate(raiseMismatch(PEER_VERSION));
    await page.evaluate(`${NOTICE_BUTTON}.click()`);
    await untilPage(page, `${NOTICE_BUTTON}.disabled === true`, 'the preparing state');

    await page.evaluate(`window.__warm.gates[${JSON.stringify(PEER_VERSION)}].reject(new Error('the download failed'))`);
    await untilPage(page, `${NOTICE_BUTTON}.disabled === false && ${NOTICE_BUTTON}.textContent === 'Update now'`,
      'the button to be restored');

    const before = fixture.requests.length;
    await page.evaluate(`${NOTICE_BUTTON}.click()`);
    await untilPage(page, 'window.__preNav === undefined', 'the reload navigation');
    await untilPage(page, 'window.sessionRendered >= 1', 'the reloaded page to render');
    const reloads = fixture.requests.slice(before).filter((url) => url.includes('reloading=1'));
    assert.equal(reloads.length, 1, 'the click after the failure reloads past the stored shell');
    assert.equal(fixture.requests.filter((url) => url.includes('update=')).length, 0,
      'the failed warm never navigated to the stored page');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
    fixture.server.close();
  }
});

test('a stored shell older than the version last received never opens in its place', async () => {
  const fixture = await listen();
  const {page, targetId} = await openUpdatePage(chrome.cdp, fixture.base, fixture.store.sessionId);
  try {
    await page.evaluate(GATE_WARM);
    // The server reports v2, then v3 before either warm lands: the switch must follow v3.
    await page.evaluate(raiseMismatch(PEER_VERSION));
    await page.evaluate(raiseMismatch(NEWER_VERSION));
    await page.evaluate(`${NOTICE_BUTTON}.click()`);
    await untilPage(page, `${NOTICE_BUTTON}.disabled === true`, 'the preparing state');

    const navigationsBefore = fixture.requests.filter((url) => url.startsWith('/?')).length;
    await page.evaluate(`window.__warm.gates[${JSON.stringify(PEER_VERSION)}].resolve({stored: true, version: ${JSON.stringify(PEER_VERSION)}})`);
    await new Promise((resolve) => setTimeout(resolve, 200));
    assert.equal(await page.evaluate('window.__preNav === true'), true, 'the v2 shell does not open for a v3 server');
    assert.equal(fixture.requests.filter((url) => url.startsWith('/?')).length, navigationsBefore,
      'no document navigation ran for the older stored shell');
    assert.equal(await page.evaluate(`${NOTICE_BUTTON}.disabled`), true,
      'the button still prepares the newer version');
    assert.deepEqual(await page.evaluate('window.__warm.calls'), [PEER_VERSION, NEWER_VERSION],
      'each reported version warmed its own shell');

    await page.evaluate(`window.__warm.gates[${JSON.stringify(NEWER_VERSION)}].resolve({stored: true, version: ${JSON.stringify(NEWER_VERSION)}})`);
    const switched = await waitForSwitchedPage(page, fixture.requests);
    assert.equal(switched.marked.length, 1, 'the switch followed the newer received version');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
    fixture.server.close();
  }
});
