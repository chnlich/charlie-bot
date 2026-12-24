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
const {
  acceptChatPost, answerChatRequest, chatPageHtml, createChatStore, openChatPage, sessionBootstrap,
} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');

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
async function listen(store = createChatStore('release-update-flow')) {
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
    // The first screen an in-page open asks for (openSession): the same bootstrap the page embeds.
    if (req.method === 'GET'
        && url.pathname === `/api/sessions/${encodeURIComponent(store.sessionId)}/bootstrap`) {
      res.writeHead(200, {'Content-Type': 'application/json'});
      res.end(JSON.stringify(sessionBootstrap(store)));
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

// The update state on the chat page is the reserved mark in the view-toggle row (release-notice.js), not the top
// strip: the mark's word is the element a preparing swap rewrites (release-update.js updateButtonLabel), and its
// data-update-label value is the word the restore writes back.
const NOTICE_BUTTON = `document.getElementById('release-update-mark')`;
const NOTICE_WORD = `(${NOTICE_BUTTON}).querySelector('[data-update-label]')`;
// The mark is ready again: enabled, its word back to "Update".
const NOTICE_READY = `(() => { const b = ${NOTICE_BUTTON}; return b !== null && !b.disabled`
  + ` && b.querySelector('[data-update-label]').textContent === 'Update'; })()`;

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
      return {disabled: button.disabled,
        label: button.querySelector('[data-update-label]').textContent, draft: input.value,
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
        return await page.evaluate(NOTICE_READY);
      } catch {
        return false;
      }
    }, 'the button to return to Update', 45000);
    const waitedMs = Date.now() - clickedAt;
    assert.ok(waitedMs >= 29000, `the button came back after ${waitedMs} ms, not the wait's limit`);
    assert.equal(await page.evaluate('window.__preNav === true'), true, 'no navigation while the warm is unanswered');

    // The download completes after the wait: the stored shell waits for a click and never opens by itself.
    await page.evaluate(`window.__warm.gates[${JSON.stringify(PEER_VERSION)}].resolve({stored: true, version: ${JSON.stringify(PEER_VERSION)}})`);
    await new Promise((resolve) => setTimeout(resolve, 300));
    assert.equal(await page.evaluate('window.__preNav === true'), true, 'the late warm does not switch by itself');
    assert.equal(await page.evaluate(NOTICE_READY), true, 'the button stays ready for a click');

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
    await untilPage(page, NOTICE_READY, 'the button to be restored');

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

// A scrollable For-you history: enough web-reply rows to overfill the list, opened at the new-since divider so the
// open itself lands mid-chat. The reader then scrolls off that place, as a reader catching up does.
function scrollableStore(sessionId) {
  const store = createChatStore(sessionId);
  store.profile = 'manager';
  for (let i = 0; i < 24; i += 1) {
    acceptChatPost(store, {content: `Row ${i}: ${'lorem ipsum dolor sit amet '.repeat(4)}`, request_id: `${sessionId}-${i}`});
    const message = store.messages[store.messages.length - 1];
    message.role = 'web_reply';
    message.id = `${sessionId}-${i}`;
  }
  store.returning = {lastSeenSeq: 12, newCount: 11};
  return store;
}

test('a click on the mark keeps the unsent draft and the mid-chat scroll through the switch', async () => {
  const store = scrollableStore('release-update-keep');
  const fixture = await listen(store);
  const {page, targetId} = await openUpdatePage(chrome.cdp, fixture.base, store.sessionId);
  try {
    await page.evaluate(GATE_WARM);
    // The reader holds a mid-chat scroll — off the open's divider — and unsent text in the composer. The place is
    // read as the engine's reading anchor: the message straddling the list's top edge and its offset.
    const held = await page.evaluate(`(() => {
      const messages = document.getElementById('messages');
      messages.scrollTop = Math.round((messages.scrollHeight - messages.clientHeight) * 0.35);
      messages.dispatchEvent(new Event('scroll'));
      const input = document.getElementById('msg-input');
      input.value = 'unsent draft across the update';
      input.dispatchEvent(new Event('input', {bubbles: true}));
      const engine = Chat.activeTurnEngineFor(messages);
      return {scrollTop: messages.scrollTop, anchor: engine.captureReadingAnchor(), draft: input.value};
    })()`);
    assert.ok(held.scrollTop > 0 && held.anchor !== null, 'the reader is scrolled into the chat, not at its top');

    await page.evaluate(raiseMismatch(PEER_VERSION));
    await page.evaluate(`${NOTICE_BUTTON}.click()`);
    await untilPage(page, `${NOTICE_BUTTON}.disabled === true`, 'the preparing state');
    await page.evaluate(`window.__warm.gates[${JSON.stringify(PEER_VERSION)}].resolve({stored: true, version: ${JSON.stringify(PEER_VERSION)}})`);
    const switched = await waitForSwitchedPage(page, fixture.requests);
    assert.equal(switched.marked.length, 1, 'the click switched to the stored page');
    // The restored place lands over the mount's projections: wait for the anchored message to reach the top edge.
    await untilPage(page, `(() => { const a = Chat.activeTurnEngineFor(document.getElementById('messages'))`
      + `.captureReadingAnchor(); return a !== null && a.id === ${JSON.stringify(held.anchor.id)}; })()`,
      'the reading place to restore');

    const after = await page.evaluate(`(() => {
      const messages = document.getElementById('messages');
      const engine = Chat.activeTurnEngineFor(messages);
      return {scrollTop: messages.scrollTop, anchor: engine.captureReadingAnchor(),
        draft: document.getElementById('msg-input').value};
    })()`);
    assert.equal(after.draft, held.draft,
      `the unsent draft survives the switch (stored: ${JSON.stringify(switched.stored)})`);
    assert.equal(after.anchor && after.anchor.id, held.anchor.id,
      `the same message holds the list's top edge (was ${held.anchor && held.anchor.id}, now ${after.anchor && after.anchor.id})`);
    assert.ok(Math.abs(after.anchor.offset - held.anchor.offset) <= 2,
      `the anchored message keeps its offset (was ${held.anchor.offset}, now ${after.anchor.offset})`);
    assert.ok(Math.abs(after.scrollTop - held.scrollTop) <= 4,
      `the mid-chat scroll survives the switch (was ${held.scrollTop}, now ${after.scrollTop})`);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
    fixture.server.close();
  }
});

// The stored place belongs to the first open after the update and its repaints alone. A reader who then leaves the
// session — the welcome view's state — and opens the same session again in the page gets the position that open
// chooses, not the place the update stored.
test('the stored place serves the first open and its repaints only; a later open keeps its own position', async () => {
  const store = scrollableStore('release-update-reopen');
  const fixture = await listen(store);
  const {page, targetId} = await openUpdatePage(chrome.cdp, fixture.base, store.sessionId);
  const placeOf = `(() => { const m = document.getElementById('messages');`
    + ` const e = Chat.activeTurnEngineFor(m);`
    + ` return {scrollTop: m.scrollTop, anchor: e ? e.captureReadingAnchor() : null}; })()`;
  try {
    // The position this session's open chooses on its own: the new-since divider the returning store opens at.
    await untilPage(page,
      `Chat.activeTurnEngineFor(document.getElementById('messages')) !== null`,
      'the first open to mount its engine');
    await new Promise((resolve) => setTimeout(resolve, 300));
    const ordinary = await page.evaluate(placeOf);
    assert.ok(ordinary.anchor !== null, 'the ordinary open has a reading anchor');

    await page.evaluate(GATE_WARM);
    const held = await page.evaluate(`(() => {
      const messages = document.getElementById('messages');
      messages.scrollTop = Math.round((messages.scrollHeight - messages.clientHeight) * 0.35);
      messages.dispatchEvent(new Event('scroll'));
      const engine = Chat.activeTurnEngineFor(messages);
      return {scrollTop: messages.scrollTop, anchor: engine.captureReadingAnchor()};
    })()`);
    assert.ok(held.scrollTop > 0 && held.anchor !== null, 'the reader is scrolled into the chat, not at its top');

    await page.evaluate(raiseMismatch(PEER_VERSION));
    await page.evaluate(`${NOTICE_BUTTON}.click()`);
    await untilPage(page, `${NOTICE_BUTTON}.disabled === true`, 'the preparing state');
    await page.evaluate(`window.__warm.gates[${JSON.stringify(PEER_VERSION)}].resolve({stored: true, version: ${JSON.stringify(PEER_VERSION)}})`);
    await waitForSwitchedPage(page, fixture.requests);
    await untilPage(page, `(() => { const a = Chat.activeTurnEngineFor(document.getElementById('messages'))`
      + `.captureReadingAnchor(); return a !== null && a.id === ${JSON.stringify(held.anchor.id)}; })()`,
      'the first open to restore the reading place');

    // A repaint of the first open — the first-screen refetch and the render retry paint through the same call —
    // keeps the place.
    await page.evaluate(`renderSessionView(SESSION_BOOTSTRAP, {opened: true})`);
    await new Promise((resolve) => setTimeout(resolve, 300));
    const repainted = await page.evaluate(placeOf);
    assert.equal(repainted.anchor && repainted.anchor.id, held.anchor.id,
      'the repaint kept the stored place');
    assert.ok(Math.abs(repainted.scrollTop - held.scrollTop) <= 4,
      `the repaint kept the scroll (was ${held.scrollTop}, now ${repainted.scrollTop})`);

    // The session closed with no other session opened — the state the welcome view leaves — and the same session
    // opens again inside the page. The page's own in-place opens (the talk and shell entries) call openSession
    // with a null previous session exactly so; a welcome-view row pick is a full navigation instead, which cannot
    // reapply page memory.
    await page.evaluate(`SESSION_ID = null`);
    await page.evaluate(`openSession(${JSON.stringify(store.sessionId)}, null, true)`);
    await untilPage(page,
      `Chat.activeTurnEngineFor(document.getElementById('messages')) !== null`,
      'the second open to mount its engine');
    await new Promise((resolve) => setTimeout(resolve, 300));
    const reopened = await page.evaluate(placeOf);
    await saveProofScreenshot(page);
    assert.equal(reopened.anchor && reopened.anchor.id, ordinary.anchor && ordinary.anchor.id,
      `the later open took its own position (was ${ordinary.anchor && ordinary.anchor.id},`
      + ` now ${reopened.anchor && reopened.anchor.id})`);
    assert.ok(Math.abs(reopened.scrollTop - ordinary.scrollTop) <= 4,
      `the later open kept the ordinary scroll (was ${ordinary.scrollTop}, now ${reopened.scrollTop})`);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
    fixture.server.close();
  }
});

// Switches to the stored page on a mark click, the warm landing at once.
async function switchThroughMark(page, requests) {
  await page.evaluate(raiseMismatch(PEER_VERSION));
  await page.evaluate(`${NOTICE_BUTTON}.click()`);
  await untilPage(page, `${NOTICE_BUTTON}.disabled === true`, 'the preparing state');
  await page.evaluate(`window.__warm.gates[${JSON.stringify(PEER_VERSION)}].resolve({stored: true, version: ${JSON.stringify(PEER_VERSION)}})`);
  return waitForSwitchedPage(page, requests);
}

test('a reader mid-chat in Everything comes back to Everything at the same message', async () => {
  const store = scrollableStore('release-update-everything');
  // Rows For you hides, so a place taken in Everything exists in Everything alone.
  store.messages.forEach((message, i) => { if (i % 4 !== 0) message.role = 'assistant'; });
  const fixture = await listen(store);
  const {page, targetId} = await openUpdatePage(chrome.cdp, fixture.base, store.sessionId);
  try {
    await page.evaluate(GATE_WARM);
    await page.evaluate(`setChatView('everything')`);
    await untilPage(page, `Chat.activeTurnEngineFor(document.getElementById('messages')).captureReadingAnchor() !== null`,
      'the Everything list to draw');
    const held = await page.evaluate(`(() => {
      const messages = document.getElementById('messages');
      messages.scrollTop = Math.round((messages.scrollHeight - messages.clientHeight) * 0.35);
      messages.dispatchEvent(new Event('scroll'));
      const engine = Chat.activeTurnEngineFor(messages);
      return {view: engine.view, anchor: engine.captureReadingAnchor()};
    })()`);
    assert.equal(held.view, 'everything');
    assert.ok(held.anchor !== null);

    await switchThroughMark(page, fixture.requests);
    await untilPage(page, `(() => { const e = Chat.activeTurnEngineFor(document.getElementById('messages'));`
      + ` const a = e.captureReadingAnchor(); return e.view === 'everything' && a !== null`
      + ` && a.id === ${JSON.stringify(held.anchor.id)}; })()`, 'the Everything view and its place to restore');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
    fixture.server.close();
  }
});

test('a place on a message the new page did not load leaves the open its own position', async () => {
  const store = scrollableStore('release-update-unloaded');
  const fixture = await listen(store);
  const {page, targetId} = await openUpdatePage(chrome.cdp, fixture.base, store.sessionId);
  const topEdge = `(() => { const m = document.getElementById('messages');`
    + ` return {scrollTop: m.scrollTop, id: Chat.activeTurnEngineFor(m).captureReadingAnchor()?.id ?? null}; })()`;
  try {
    const own = await page.evaluate(topEdge);
    await page.evaluate(`sessionStorage.setItem('charliebot-release-scroll-place', JSON.stringify({
      sessionId: ${JSON.stringify(store.sessionId)}, view: 'foryou', at: Date.now(),
      place: {pinned: false, readingAnchor: {kind: 'message', id: 'older-page-row', offset: 0}},
    }))`);
    await page.evaluate('window.__preNav = true');
    await page.send('Page.reload');
    await untilPage(page, 'window.__preNav === undefined && window.sessionRendered >= 1', 'the reload');
    await new Promise((resolve) => setTimeout(resolve, 300));
    assert.deepEqual(await page.evaluate(topEdge), own);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
    fixture.server.close();
  }
});

test('a switch from the Status view, where the list has no layout, records no place', async () => {
  const store = scrollableStore('release-update-status');
  const fixture = await listen(store);
  const {page, targetId} = await openUpdatePage(chrome.cdp, fixture.base, store.sessionId);
  try {
    await page.evaluate(`setChatView('status')`);
    assert.equal(await page.evaluate(`(() => { recordReleaseScrollPlace();
      return sessionStorage.getItem('charliebot-release-scroll-place'); })()`), null);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
    fixture.server.close();
  }
});

test('an update the mark offers moves to the strip when the welcome view replaces the chat column', async () => {
  const fixture = await listen();
  const {page, targetId} = await openUpdatePage(chrome.cdp, fixture.base, 'release-update-flow');
  try {
    await page.evaluate(GATE_WARM);
    await page.evaluate(raiseMismatch(PEER_VERSION));
    await page.evaluate(`(() => {
      document.body.insertAdjacentHTML('beforeend', '<template id="welcome-view"><p>Welcome</p></template>');
      history.pushState(null, '', '/');
      window.dispatchEvent(new PopStateEvent('popstate'));
    })()`);
    assert.equal(await page.evaluate(`document.getElementById('release-update-mark')`), null);
    assert.equal(await page.evaluate(`document.getElementById('charliebot-release-notice')?.dataset.kind ?? null`),
      'update');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
    fixture.server.close();
  }
});
