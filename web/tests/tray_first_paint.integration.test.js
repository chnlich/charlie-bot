// ---------------------------------------------------------------------------
// The pending-triggers tray does not move the open list after the first paint. The page is the chat column of
// web/templates/index.html in a headless Chrome (chat_page.fixture.js). Its status poll and its pending-triggers list
// are served here, so the tray appears on the page's own schedule.
//
// Each case records the list in every painted frame that shows it: the rows' tops and bottoms, the list's top and
// bottom, whether the list is at its bottom, and whether the tray is shown. The first paint is the first frame with
// rows. The stable screen is the last frame, taken once the tray has rendered, or once the status poll has answered
// for a session with no trigger. The shift is the difference between the last row's tops at the first paint and at the
// stable screen.
//
// Cases, at each size in SIZES:
//  - (a) the first-screen path: the bootstrap carries the trigger the status poll names. The shift must stay within
//    SLACK_PX. This case guards the first screen.
//  - no trigger anywhere: the shift must stay within SLACK_PX. This case guards the look of a session without triggers.
//  - (b) the status-poll path: the bootstrap carries no trigger (an empty list, or no key) while the status poll names
//    one, so the tray appears after the paint with the list at its bottom. The shift must stay within SLACK_PX. Each
//    case is measured MEASUREMENTS times per size, and the largest shift counts.
//  - (c) the status-poll path with the reader scrolled up: the list is not at its bottom when the tray appears, so no
//    row moves. Each row shown in both the frame before the tray and the frame that shows the tray must keep its top.
//  - (d) the status-poll path with the reader at the top (scrollTop 0): the topmost row must stay whole inside the list
//    in every frame that shows the tray. The tray sits above the list, so the rows move down with the list.
//
// The page's socket is not served here. The open's catch-up waits for the socket's replay, and the status poll waits
// for the catch-up, so the test ends the replay after the first paint (as the socket does) and then runs the poll once
// (globalThis.pollSessionStatus, the same call the page's timer makes).
//
// The last case covers the list's other block above the rows, the older-messages sentinel: an open with new replies
// scrolls the "new since your last visit" divider to the list's top, and every painted frame must hold it there. The
// divider also stays there when the status poll names a trigger after the first paint and the tray appears. A reader who
// presses the jump button leaves the divider: the list then stays at its bottom through the tray and later redraws. A reader who
// sends a message without scrolling leaves it too: the list stays at its bottom, with the sent message in view, through
// the tray and a reply that arrives afterwards.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {acceptChatPost, answerChatRequest, createChatStore, STATIC_ASSET_VERSION} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {until} = require('./session_page_fixture');

const SIZES = [
  {name: '954x730 touch', width: 954, height: 730, touch: true},
  {name: '1920x955 desktop', width: 1920, height: 955, touch: false},
  {name: '411x830 touch', width: 411, height: 830, touch: true},
];
const SLACK_PX = 2;
// Each status-poll case is opened this many times per size; the largest shift counts.
const MEASUREMENTS = 2;
const SCROLL_UP_PX = 300;
const ROW_COUNT = 12;
const FRAMES_AFTER_TRAY = 5;
const WAIT_MS = 30000;
const SETTLE_MS = 500;
// The divider's place under the list's top, and the returning reader's stored read position.
const DIVIDER_TOP_PX = 12;
const RETURNING_LAST_SEEN = 2;
// Whether a frame paints before the list's next projection is a race, so the case opens the page several times.
const RETURNING_OPENS = 8;
const FILLER = 'lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod tempor incididunt ut labore';

// A pending trigger as GET /api/sessions/{id}/pending-triggers lists it.
function trigger(sessionId) {
  return {
    id: `${sessionId}-trigger`, session_id: sessionId, message: 'check the build',
    fire_at: '2026-12-18T12:00:00Z', created_at: '2026-12-17T00:00:00Z', status: 'pending', fired_at: null,
    watch_targets: [], fire_reason: null,
  };
}

// A session's page and its server state. `bootstrapTriggers` is what the first paint carries (undefined: no key).
// `serverTriggers` is what the list and the status poll hold.
function storeFor(name, bootstrapTriggers, serverTriggers) {
  const store = createChatStore(`tray-first-paint-${name}`);
  // A row is identified by its message id, as the server's messages carry it: the rows' tops are compared by it.
  for (let i = 0; i < ROW_COUNT; i += 1) {
    acceptChatPost(store, {content: `Row ${i}: ${FILLER}`.repeat(2), request_id: `${name}-${i}`});
    store.messages[store.messages.length - 1].id = `${name}-${i}`;
  }
  store.bootstrapTriggers = bootstrapTriggers;
  store.serverTriggers = serverTriggers;
  store.statusAnswers = 0;
  return store;
}

const CASES = {
  bootstrapTrigger: storeFor('bootstrap-trigger', [trigger('tray-first-paint-bootstrap-trigger')],
    [trigger('tray-first-paint-bootstrap-trigger')]),
  noTrigger: storeFor('no-trigger', [], []),
  statusOnlyEmpty: storeFor('status-only-empty', [], [trigger('tray-first-paint-status-only-empty')]),
  statusOnlyAbsent: storeFor('status-only-absent', undefined, [trigger('tray-first-paint-status-only-absent')]),
};
// A returning reader's For you: the rows are web replies, enough of them past the stored position to overfill the list,
// and older pages remain.
const RETURNING = storeFor('returning', [], []);
RETURNING.profile = 'manager';
for (const message of RETURNING.messages) message.role = 'web_reply';
RETURNING.returning = {lastSeenSeq: RETURNING_LAST_SEEN, newCount: ROW_COUNT - RETURNING_LAST_SEEN - 1};
CASES.returning = RETURNING;
// The same returning reader, whose trigger only the status poll names, so the tray appears after the divider scroll.
const RETURNING_TRIGGER = storeFor('returning-trigger', [], [trigger('tray-first-paint-returning-trigger')]);
RETURNING_TRIGGER.profile = 'manager';
for (const message of RETURNING_TRIGGER.messages) message.role = 'web_reply';
RETURNING_TRIGGER.returning = RETURNING.returning;
CASES.returningTrigger = RETURNING_TRIGGER;
// The returning reader who sends at once. Each size has its own store, because a send adds to the history.
const SENDING = SIZES.map((size, index) => {
  const store = storeFor(`returning-send-${index}`, [], [trigger(`tray-first-paint-returning-send-${index}`)]);
  store.profile = 'manager';
  for (const message of store.messages) message.role = 'web_reply';
  store.returning = RETURNING.returning;
  CASES[`returningSend${index}`] = store;
  return store;
});
const SENT_TEXT = 'sent without scrolling';
const STORES = new Map(Object.values(CASES).map((store) => [store.sessionId, store]));
const POLL_CASES = [['an empty bootstrap list', CASES.statusOnlyEmpty],
  ['no bootstrap key', CASES.statusOnlyAbsent]];

// The status row the poll answers for a session, in the shape the sidebar reads.
function statusRow(store) {
  const count = store.serverTriggers.length;
  return {
    has_unread: false, has_running_tasks: false, has_waiting_items: false, has_pending_trigger: count > 0,
    pending_trigger_count: count, next_trigger_at: count > 0 ? store.serverTriggers[0].fire_at : null,
    starred: false, backend: 'claude-opus-4.6',
  };
}

// Answers the status poll, the pending-triggers list and the message POST of the stores, then the chat page's own requests.
function answer(req, res) {
  const url = new URL(req.url, 'http://127.0.0.1');
  if (url.pathname === '/api/sessions/status') {
    const rows = {};
    for (const sid of (url.searchParams.get('ids') || '').split(',').filter(Boolean)) {
      const store = STORES.get(sid);
      if (store === undefined) continue;
      store.statusAnswers += 1;
      rows[sid] = statusRow(store);
    }
    res.writeHead(200, {'Content-Type': 'application/json'});
    res.end(JSON.stringify({rows}));
    return;
  }
  const posted = /^\/api\/chat\/([^/]+)\/message$/.exec(url.pathname);
  if (req.method === 'POST' && posted !== null && STORES.has(posted[1])) {
    let body = '';
    req.on('data', (chunk) => { body += chunk; });
    req.on('end', () => {
      acceptChatPost(STORES.get(posted[1]), JSON.parse(body));
      res.writeHead(200, {'Content-Type': 'application/json'});
      res.end('{}');
    });
    return;
  }
  const listed = /^\/api\/sessions\/([^/]+)\/pending-triggers$/.exec(url.pathname);
  if (listed !== null && STORES.has(listed[1])) {
    res.writeHead(200, {'Content-Type': 'application/json'});
    res.end(JSON.stringify(STORES.get(listed[1]).serverTriggers));
    return;
  }
  // The page checks each script's release header before it runs the script, so the static files carry the page's
  // release.
  const withRelease = {
    writeHead: (status, headers) => res.writeHead(status, {...headers, 'X-Asset-Version': STATIC_ASSET_VERSION}),
    end: (...args) => res.end(...args),
  };
  for (const store of STORES.values()) {
    if (answerChatRequest(req, withRelease, store)) return;
  }
  res.writeHead(404);
  res.end();
}

// Installed before the page's scripts run. Samples each frame that shows the list, with the rows' tops, whether the
// list is at its bottom and whether the tray is shown, until the test stops it.
function recordFirstPaint() {
  window.paintFrames = [];
  window.paintSamplingStopped = false;
  const afterPaint = (fn) => requestAnimationFrame(() => setTimeout(fn, 0));
  const frame = () => {
    const messages = document.getElementById('messages');
    if (messages !== null && document.getElementById('input-area') !== null) {
      const rows = Array.from(messages.querySelectorAll('[data-message-role]'))
        .filter((el) => el.getClientRects().length > 0)
        .map((el) => {
          const box = el.getBoundingClientRect();
          return {id: el.getAttribute('data-message-id'), top: box.top, bottom: box.bottom};
        });
      const tray = document.getElementById('pending-triggers-tray');
      const trayShown = tray !== null && !tray.classList.contains('hidden') && tray.childElementCount > 0;
      const atBottom = messages.scrollTop + messages.clientHeight >= messages.scrollHeight - 1;
      const listBox = messages.getBoundingClientRect();
      const divider = messages.querySelector('[data-new-since="divider"]');
      window.paintFrames.push({rows, trayShown, atBottom, scrollTop: messages.scrollTop,
        dividerTop: divider === null ? null : divider.getBoundingClientRect().top - listBox.top,
        listTop: listBox.top, listBottom: listBox.bottom});
    }
    if (!window.paintSamplingStopped) afterPaint(frame);
  };
  afterPaint(frame);
}

let server = null;
let base = null;
let chrome = null;
let profileDir = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tray-first-paint-'));
  chrome = await launchChrome(profileDir, '1280,900');
  server = http.createServer(answer);
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  base = `http://127.0.0.1:${server.address().port}`;
});

after(async () => {
  if (chrome !== null) await stopChrome(chrome);
  if (server !== null) {
    server.closeAllConnections();
    server.close();
  }
  if (profileDir !== null) fs.rmSync(profileDir, {recursive: true, force: true});
});

// Opens the store's chat page at one size, samples it until the stable screen, and returns the frames. With
// `scrolledUp`, the reader scrolls the list away from its bottom before the status poll names the trigger; with
// `atTop`, the reader scrolls the list to its top instead; with `jumped`, the reader presses the jump button; with
// `sent`, the reader sends a message without scrolling, and a reply arrives after the tray.
async function openFirstPaint(store, size, {scrolledUp = false, atTop = false, jumped = false, sent = false, proof = false} = {}) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  try {
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await page.send('Emulation.setDeviceMetricsOverride',
      {width: size.width, height: size.height, deviceScaleFactor: 1, mobile: size.touch});
    await page.send('Emulation.setTouchEmulationEnabled', {enabled: size.touch, maxTouchPoints: size.touch ? 5 : 1});
    await page.send('Page.addScriptToEvaluateOnNewDocument', {source: `(${recordFirstPaint.toString()})();`});
    store.statusAnswers = 0;
    await page.send('Page.navigate', {url: `${base}/?session=${encodeURIComponent(store.sessionId)}`});
    await until(() => page.evaluate('window.paintFrames.some((f) => f.rows.length > 0)'),
      'the first row to paint', WAIT_MS);
    await page.evaluate("document.dispatchEvent(new CustomEvent('charliebot:client-socket-catchup',"
      + ` {detail: {eventTotal: ${store.messages.length}}}))`);
    if (scrolledUp || atTop) {
      const target = atTop ? '0' : `list.scrollHeight - list.clientHeight - ${SCROLL_UP_PX}`;
      await page.evaluate(`new Promise((resolve) => setTimeout(resolve, ${SETTLE_MS}))`);
      await page.evaluate("(() => { const list = document.getElementById('messages');"
        + ` list.scrollTop = ${target}; })()`);
      await page.evaluate(`new Promise((resolve) => setTimeout(resolve, ${SETTLE_MS}))`);
    }
    if (jumped) {
      await page.evaluate(`new Promise((resolve) => setTimeout(resolve, ${SETTLE_MS}))`);
      await page.evaluate("document.getElementById('scroll-to-bottom').click()");
      await page.evaluate(`new Promise((resolve) => setTimeout(resolve, ${SETTLE_MS}))`);
    }
    if (sent) {
      await page.evaluate(`new Promise((resolve) => setTimeout(resolve, ${SETTLE_MS}))`);
      await page.evaluate(`document.getElementById('msg-input').value = '${SENT_TEXT}'; void sendMessage();`);
      await page.evaluate(`new Promise((resolve) => setTimeout(resolve, ${SETTLE_MS}))`);
    }
    await page.evaluate('globalThis.pollSessionStatus()');
    await until(() => store.statusAnswers >= 1, 'the status poll to answer', WAIT_MS);
    if (store.serverTriggers.length > 0) {
      await until(() => page.evaluate(`window.paintFrames.filter((f) => f.trayShown).length >= ${FRAMES_AFTER_TRAY}`),
        'the pending-triggers tray to show', WAIT_MS);
    } else {
      await page.evaluate(`new Promise((resolve) => setTimeout(resolve, ${SETTLE_MS}))`);
    }
    if (sent) {
      // A reply arriving through the socket, as websocket-handlers.js appends it.
      await page.evaluate("appendMessageObject({role: 'web_reply', content: 'the reply', id: 'late-reply',"
        + ` event_index: ${store.messages.length}}, SESSION_ID, false)`);
      await page.evaluate(`new Promise((resolve) => setTimeout(resolve, ${SETTLE_MS}))`);
    }
    await page.evaluate('window.paintSamplingStopped = true');
    if (proof) await saveProofScreenshot(page);
    return await page.evaluate('window.paintFrames');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
}

// The frame before the tray shows: the list as the tray found it.
function referenceFrame(frames) {
  const trayFrame = frames.findIndex((f) => f.trayShown);
  assert.ok(trayFrame > 0, 'the tray showed after a frame of the list');
  return frames[trayFrame - 1];
}

// The last row's top in the first paint and at the stable screen. The row is the list's last row at the stable screen.
function lastRowShift(frames) {
  const first = frames.find((f) => f.rows.length > 0);
  const stable = frames[frames.length - 1];
  const id = stable.rows[stable.rows.length - 1].id;
  const firstRow = first.rows.find((r) => r.id === id);
  const stableRow = stable.rows.find((r) => r.id === id);
  const firstTop = firstRow ? firstRow.top : null;
  const stableTop = stableRow ? stableRow.top : null;
  return {firstTop, stableTop, shift: firstTop === null ? null : Math.abs(firstTop - stableTop),
    trayFrame: frames.findIndex((f) => f.trayShown), frames: frames.length};
}

// The largest move of any row shown in both the reference frame and the frame, and the rows compared.
function largestRowMove(reference, frame) {
  const tops = new Map(frame.rows.map((r) => [r.id, r.top]));
  let moved = 0;
  let compared = 0;
  for (const row of reference.rows) {
    if (!tops.has(row.id)) continue;
    compared += 1;
    moved = Math.max(moved, Math.abs(row.top - tops.get(row.id)));
  }
  return {moved, compared};
}

// The rows that move when the tray appears: the frame that first shows the tray against the frame before it.
function rowsMovedWhileTrayShows(frames) {
  const trayFrame = frames.findIndex((f) => f.trayShown);
  const reference = referenceFrame(frames);
  const atTray = largestRowMove(reference, frames[trayFrame]);
  const atStable = largestRowMove(reference, frames[frames.length - 1]);
  return {moved: atTray.moved, compared: atTray.compared, movedByStable: atStable.moved,
    referenceAtBottom: reference.atBottom, scrollTopBefore: reference.scrollTop,
    scrollTopAtTray: frames[trayFrame].scrollTop, scrollTopStable: frames[frames.length - 1].scrollTop,
    trayFrame, frames: frames.length};
}

function reportLine(name, size, result) {
  return `${name} at ${size.name}: first paint row top ${result.firstTop} -> stable ${result.stableTop}, `
    + `shift ${result.shift === null ? 'not measured' : result.shift.toFixed(1)} px `
    + `(${result.frames} frames, tray shown from frame ${result.trayFrame})`;
}

for (const size of SIZES) {
  test(`first-screen path: a session whose first paint carries its pending trigger keeps its last row in place `
    + `(${size.name})`,
    async (t) => {
      const result = lastRowShift(await openFirstPaint(CASES.bootstrapTrigger, size));
      t.diagnostic(reportLine('bootstrap trigger', size, result));
      assert.notEqual(result.firstTop, null, 'the last row is in the first paint');
      assert.ok(result.shift <= SLACK_PX, `the last row moved more than ${SLACK_PX} px: ${result.shift} px`);
    });

  test(`a session with no pending trigger keeps its last row in place (${size.name})`, async (t) => {
    const result = lastRowShift(await openFirstPaint(CASES.noTrigger, size));
    t.diagnostic(reportLine('no trigger', size, result));
    assert.notEqual(result.firstTop, null, 'the last row is in the first paint');
    assert.ok(result.shift <= SLACK_PX, `the last row moved more than ${SLACK_PX} px: ${result.shift} px`);
  });

  for (const [name, store] of POLL_CASES) {
    test(`status-poll path: a first paint with ${name} and a trigger the status poll names keeps its last row in place `
      + `(${size.name})`,
      async (t) => {
        const shifts = [];
        for (let run = 1; run <= MEASUREMENTS; run += 1) {
          const frames = await openFirstPaint(store, size);
          const result = lastRowShift(frames);
          t.diagnostic(reportLine(`status-only trigger (${name}), measurement ${run}`, size, result));
          assert.notEqual(result.firstTop, null, 'the last row is in the first paint');
          assert.equal(referenceFrame(frames).atBottom, true, 'the list was at its bottom when the tray appeared');
          shifts.push(result.shift);
        }
        const largest = Math.max(...shifts);
        t.diagnostic(`status-only trigger (${name}) at ${size.name}: largest of ${MEASUREMENTS} shifts `
          + `${largest.toFixed(1)} px`);
        assert.ok(largest <= SLACK_PX, `the last row moved more than ${SLACK_PX} px: ${largest} px`);
      });
  }

  test(`status-poll path with the reader scrolled up: no row moves when the tray appears (${size.name})`,
    async (t) => {
      const moves = [];
      for (let run = 1; run <= MEASUREMENTS; run += 1) {
        const result = rowsMovedWhileTrayShows(await openFirstPaint(CASES.statusOnlyEmpty, size, {scrolledUp: true}));
        t.diagnostic(`reader scrolled up at ${size.name}, measurement ${run}: ${result.compared} rows shown in both `
          + 'the frame before the tray and the tray frame; largest move at the tray frame '
          + `${result.moved.toFixed(1)} px, over the whole run ${result.movedByStable.toFixed(1)} px; `
          + `scrollTop ${result.scrollTopBefore} before, `
          + `${result.scrollTopAtTray} at the tray frame, ${result.scrollTopStable} at the stable screen `
          + `(${result.frames} frames, tray shown from frame ${result.trayFrame})`);
        assert.equal(result.referenceAtBottom, false, 'the list was scrolled up when the tray appeared');
        assert.ok(result.compared > 0, 'some rows show in both frames');
        moves.push(result.moved);
      }
      const largest = Math.max(...moves);
      assert.equal(largest, 0, `a row moved ${largest} px while the reader was scrolled up`);
    });

  test(`status-poll path with the reader at the top: the topmost row stays whole in view when the tray appears `
    + `(${size.name})`,
    async (t) => {
      const frames = await openFirstPaint(CASES.statusOnlyEmpty, size, {atTop: true});
      const reference = referenceFrame(frames);
      const top = reference.rows[0];
      t.diagnostic(`reader at the top at ${size.name}: scrollTop ${reference.scrollTop} before the tray, topmost row `
        + `${top.top}-${top.bottom} in the list ${reference.listTop}-${reference.listBottom}`);
      assert.equal(reference.scrollTop, 0, 'the list was at its top when the tray appeared');
      assert.equal(reference.atBottom, false, 'the list was not at its bottom');
      for (const frame of frames.filter((f) => f.trayShown)) {
        const row = frame.rows[0];
        assert.ok(row.top >= frame.listTop && row.bottom <= frame.listBottom,
          `the topmost row lies at ${row.top}-${row.bottom}, outside the list ${frame.listTop}-${frame.listBottom}`);
      }
    });
}

test(`an open with new replies paints its divider at the list's top from the first frame (${SIZES[0].name})`,
  async (t) => {
    const off = [];
    for (let open = 1; open <= RETURNING_OPENS; open += 1) {
      const frames = (await openFirstPaint(CASES.returning, SIZES[0])).filter((f) => f.rows.length > 0);
      t.diagnostic(`open ${open}: divider under the list's top in the first frames: `
        + frames.slice(0, 3).map((f) => f.dividerTop).join(', '));
      off.push(...frames.filter((f) => f.dividerTop === null || Math.abs(f.dividerTop - DIVIDER_TOP_PX) > SLACK_PX)
        .map((f) => `open ${open}: ${f.dividerTop} px`));
    }
    assert.equal(off.length, 0, `the divider is painted off ${DIVIDER_TOP_PX} px under the list's top: ${off.join('; ')}`);
  });

for (const size of SIZES) {
  test(`an open with new replies keeps its divider at the list's top when the tray appears (${size.name})`,
    async () => {
      const frames = await openFirstPaint(CASES.returningTrigger, size, {proof: true});
      const after = frames[frames.length - 1];
      assert.equal(after.trayShown, true, 'the tray showed');
      assert.ok(after.dividerTop !== null && Math.abs(after.dividerTop - DIVIDER_TOP_PX) <= SLACK_PX,
        `the divider lies ${after.dividerTop} px under the list's top, not ${DIVIDER_TOP_PX} px`);
    });
}

for (const size of SIZES) {
  test(`the jump button on an open with new replies leaves the list at its bottom (${size.name})`, async () => {
    const frames = await openFirstPaint(CASES.returningTrigger, size, {jumped: true, proof: true});
    const after = frames[frames.length - 1];
    assert.equal(after.trayShown, true, 'the tray showed');
    assert.equal(after.atBottom, true,
      `the list is off its bottom, its divider ${after.dividerTop} px under the list's top`);
  });
}

SIZES.forEach((size, index) => {
  test(`sending on an open with new replies leaves the list at its bottom (${size.name})`, async () => {
    const frames = await openFirstPaint(SENDING[index], size, {sent: true, proof: true});
    const after = frames[frames.length - 1];
    assert.equal(after.trayShown, true, 'the tray showed');
    assert.equal(after.atBottom, true,
      `the list is off its bottom, its divider ${after.dividerTop} px under the list's top`);
  });
});
