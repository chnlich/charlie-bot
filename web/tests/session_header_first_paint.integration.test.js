// ---------------------------------------------------------------------------
// The message list's top after first paint, at the widths where the session header splits into two rows
// (sidebar/session-header-row.js). The page paints with its usage cell (#usage-indicator) hidden. The reading arrives
// from /api/sessions/<id>/usage about a second later, and the cell then shows in the header.
//
// Each window opens the session's chat page and parks the usage request. The test releases it USAGE_DELAY_MS after
// first paint. From first paint the browser samples every animation frame for SAMPLE_MS: the top of #messages, the
// height of header[data-session-header], the rectangle of the header's title (.flex-1.min-w-0), and the rectangle of
// each direct child of the header. The test asserts that #messages keeps its top. A failure names the header child
// whose rectangle changed on the frame the list moved.
//
// The sidebar beside main is a stand-in at SIDEBAR_PX, as session_page_layout.integration.test.mjs sets it. The
// windows and their touch modes are dev/window-sizes.json's.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {acceptChatPost, answerChatRequest, createChatStore} = require('./chat_page.fixture');
const {launchChrome, stopChrome} = require('./lib/browser_driver');
const {bootstrapPayload} = require('./session_context_stub');
const {SESSION_ID, renderJinja, until} = require('./session_page_fixture');

const SIDEBAR_PX = 326;
const USAGE_DELAY_MS = 1000;
const SAMPLE_MS = 4000;
// A top or height change under this many px is subpixel layout, not a move.
const MOVE_TOLERANCE_PX = 0.5;
const TEST_TIMEOUT_MS = 120000;
const USAGE_PATH = `/api/sessions/${SESSION_ID}/usage`;
// A context reading. The header's usage cell shows whenever a reading exists.
const READING = {context_tokens: 124000, context_full: 200000, context_compact_at: 160000, total_cost_usd: 4.12};

// The windows the test measures: each one's size and input mode, as dev/window-sizes.json lists them.
const WINDOWS = [
  {width: 954, height: 730, touch: true},
  {width: 1920, height: 955, touch: false},
  {width: 3840, height: 955, touch: false},
];

// The body of /usage: the reading beside the session record and backend fields that pollActiveSessionView reads before
// it renders the reading.
function usageResponse() {
  const boot = bootstrapPayload(SESSION_ID, 0, false);
  return {
    session: boot.session,
    active_backend: boot.active_backend,
    switchable_backends: boot.switchable_backends,
    usage: READING,
  };
}
// The session render counter, installed before the page's scripts run, as chat_page.fixture.js installs it. It also
// lists the page's uncaught errors in window.pageErrors, which the test reads: an error at boot stops the boot's later
// steps, the usage poll among them.
const COUNT_SESSION_RENDERED = 'window.sessionRendered = 0;'
  + " document.addEventListener('charliebot:session-rendered', () => { window.sessionRendered += 1; });"
  + ' window.pageErrors = [];'
  + " window.addEventListener('error', (e) => window.pageErrors.push(`${e.message} at ${e.filename}:${e.lineno}`));"
  + " window.addEventListener('unhandledrejection', (e) => window.pageErrors.push(`rejection: ${e.reason}`));";
// Runs in the page. From the first animation frame, for SAMPLE_MS, it records the geometry the test asserts on. Each
// element is looked up per frame, so a re-render that replaces one is read as it stands.
const SAMPLER = `new Promise((resolve, reject) => {
  const box = (el) => {
    const r = el.getBoundingClientRect();
    return {top: r.top, bottom: r.bottom, left: r.left, right: r.right, width: r.width, height: r.height};
  };
  const nameOf = (el) => {
    const cls = el.getAttribute('class');
    return el.id ? '#' + el.id : el.tagName.toLowerCase() + (cls ? '.' + cls.trim().split(' ')[0] : '');
  };
  const samples = [];
  let started = null;
  const frame = (now) => {
    try {
      if (started === null) started = now;
      const header = document.querySelector('header[data-session-header]');
      samples.push({
        t: now - started,
        messagesTop: document.getElementById('messages').getBoundingClientRect().top,
        headerHeight: header.getBoundingClientRect().height,
        title: box(header.querySelector('.flex-1.min-w-0')),
        usageShown: !document.getElementById('usage-indicator').classList.contains('hidden'),
        children: Array.from(header.children).map((el) => ({name: nameOf(el), ...box(el)})),
      });
      if (now - started < ${SAMPLE_MS}) requestAnimationFrame(frame); else resolve(samples);
    } catch (err) {
      reject(err);
    }
  };
  requestAnimationFrame(frame);
})`;

// The concurrency badge that index.html includes as the last child of .header-controls: its markup and its stylesheet.
// The partial's poller script is left out, since the badge's count is not measured. renderJinja strips includes, so the
// chat fixture's header has no badge, and session-header-row.js places it.
const BADGE_PARTIAL = fs.readFileSync(path.join(__dirname, '..', 'templates', 'partials', 'concurrency_badge.html'),
  'utf8');
const BADGE_MARKUP = renderJinja(
  BADGE_PARTIAL.slice(BADGE_PARTIAL.indexOf('<div class="cb-slot">'), BADGE_PARTIAL.indexOf('<style>')));
const BADGE_CSS = fs.readFileSync(path.join(__dirname, '..', 'static', 'css', 'concurrency-badge.css'), 'utf8');
// Runs before the page's scripts. The chat fixture leaves out the sidebar's session list, which
// sidebar/groups-render.js writes into, and the badge. A script that throws at boot stops the boot's later steps,
// the usage poll among them.
const COMPLETION_SCRIPT = `<script>
document.getElementById('sidebar').insertAdjacentHTML('beforeend', '<nav id="session-list"></nav>');
document.querySelector('.header-controls').insertAdjacentHTML('beforeend', ${JSON.stringify(BADGE_MARKUP)});
</script>`;

// The chat page as a session page runs it: main narrowed to the width the sidebar leaves it, in the markup so the first
// paint has it, and the parts the boot needs (the badge's stylesheet and COMPLETION_SCRIPT).
function completeChatPage(html, mainWidth) {
  const main = '<main class="flex-1 flex flex-col min-w-0">';
  const vendor = '<script src="/static/vendor/marked-';
  if (!html.includes(main) || !html.includes(vendor) || !html.includes('</head>')) {
    throw new Error('the chat page markup has no head, main column or vendor script');
  }
  return html
    .replace('</head>', () => `<style>${BADGE_CSS}</style>\n</head>`)
    .replace(main, () => `<main class="flex-1 flex flex-col min-w-0" style="flex: 0 0 ${mainWidth}px">`)
    .replace(vendor, () => `${COMPLETION_SCRIPT}\n${vendor}`);
}

// Serves the session's chat page and its files, parks each usage request in `held` for the test to release, and answers
// any other request with 404.
function startServer(store, mainWidth, held) {
  const server = http.createServer((req, res) => {
    const {pathname} = new URL(req.url, 'http://127.0.0.1');
    if (pathname === USAGE_PATH) {
      held.push(res);
      return;
    }
    const pageRes = {
      writeHead: (...args) => res.writeHead(...args),
      end: (body) => res.end(pathname === '/' ? completeChatPage(body, mainWidth) : body),
    };
    if (answerChatRequest(req, pageRes, store)) return;
    res.writeHead(404);
    res.end();
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => resolve({server, base: `http://127.0.0.1:${server.address().port}`}));
  });
}

// Opens the session's chat page in a new tab at the window's size. The tab's viewport is the window's, which
// openChatPage in chat_page.fixture.js does not allow for.
async function openSessionPage(cdp, base, {width, height, touch}) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Emulation.setDeviceMetricsOverride', {width, height, deviceScaleFactor: 1, mobile: touch});
  if (touch) await page.send('Emulation.setTouchEmulationEnabled', {enabled: true, maxTouchPoints: 5});
  await page.send('Page.addScriptToEvaluateOnNewDocument', {source: COUNT_SESSION_RENDERED});
  await page.send('Page.navigate', {url: `${base}/?session=${encodeURIComponent(SESSION_ID)}`});
  return {page, targetId};
}

// Opens one window's session page, waits for its first paint, and returns the samples taken over SAMPLE_MS from it. The
// usage reading is released USAGE_DELAY_MS after first paint, while the sampler runs.
async function sampleFirstPaint(cdp, size) {
  const store = createChatStore(SESSION_ID);
  acceptChatPost(store, {content: 'First message in the session', request_id: 'req-first'});
  acceptChatPost(store, {content: 'Second message in the session', request_id: 'req-second'});
  const held = [];
  const {server, base} = await startServer(store, size.width - SIDEBAR_PX, held);
  try {
    const {page, targetId} = await openSessionPage(cdp, base, size);
    try {
      await until(() => page.evaluate('window.sessionRendered >= 1'), 'the session page to render');
      assert.deepEqual(await page.evaluate('window.pageErrors'), [], 'the session page threw while it booted');
      await until(() => held.length > 0, 'the page to request the usage reading');
      const sampling = page.evaluate(SAMPLER);
      await new Promise((resolve) => setTimeout(resolve, USAGE_DELAY_MS));
      for (const res of held.splice(0)) {
        res.writeHead(200, {'Content-Type': 'application/json'});
        res.end(JSON.stringify(usageResponse()));
      }
      const samples = await sampling;
      assert.deepEqual(await page.evaluate('window.pageErrors'), [], 'the session page threw while it ran');
      return samples;
    } finally {
      await cdp.send('Target.closeTarget', {targetId});
    }
  } finally {
    server.closeAllConnections();
    server.close();
  }
}

// The first frame whose #messages top differs from the first frame's by more than the tolerance (-1 when none does),
// and the number of frame-to-frame changes above the tolerance.
function messageMoves(samples) {
  const top0 = samples[0].messagesTop;
  const firstMoved = samples.findIndex((s) => Math.abs(s.messagesTop - top0) > MOVE_TOLERANCE_PX);
  let moves = 0;
  for (let i = 1; i < samples.length; i += 1) {
    if (Math.abs(samples[i].messagesTop - samples[i - 1].messagesTop) > MOVE_TOLERANCE_PX) moves += 1;
  }
  return {firstMoved, moves};
}

const rectText = (r) => `{top ${r.top.toFixed(1)}, bottom ${r.bottom.toFixed(1)}, left ${r.left.toFixed(1)}, `
  + `right ${r.right.toFixed(1)}, height ${r.height.toFixed(1)}}`;

// The header's direct children whose rectangle differs between two frames, read by position. Each carries its rectangle
// before and after, and null before when the frame before had no child at that position.
function changedChildren(before, after) {
  return after.flatMap((child, i) => {
    const prior = before[i];
    const same = prior && prior.name === child.name
      && Math.abs(prior.top - child.top) <= MOVE_TOLERANCE_PX
      && Math.abs(prior.height - child.height) <= MOVE_TOLERANCE_PX;
    return same ? [] : [{name: child.name, before: prior ?? null, after: child}];
  });
}

// Fails when #messages moved after first paint. The failure names the header child that grew on the frame the list
// moved, the first such child in document order, and lists every header child that changed on that frame.
function assertMessagesStill(label, samples) {
  const {firstMoved, moves} = messageMoves(samples);
  if (firstMoved < 0) return;
  const before = samples[firstMoved - 1];
  const at = samples[firstMoved];
  const changes = changedChildren(before.children, at.children);
  const grown = changes.filter((c) => c.before && c.after.height - c.before.height > MOVE_TOLERANCE_PX);
  const culprit = grown[0] ?? changes[0] ?? null;
  const lines = changes.map((c) => `  ${c.name}: ${c.before ? rectText(c.before) : 'none'} -> ${rectText(c.after)}`);
  assert.fail([
    `#messages moved after first paint at ${label}: top ${before.messagesTop.toFixed(1)} -> `
      + `${at.messagesTop.toFixed(1)} px at frame ${firstMoved} (${at.t.toFixed(0)} ms after first paint).`,
    `Frame-to-frame moves over ${samples.length} frames: ${moves}.`,
    `Element that moved it: ${culprit ? culprit.name : 'none (no direct header child changed its rectangle)'}.`,
    `Header height ${before.headerHeight.toFixed(1)} -> ${at.headerHeight.toFixed(1)} px.`,
    `Usage cell shown: ${before.usageShown} before frame ${firstMoved}, ${at.usageShown} at it.`,
    `Title (.flex-1.min-w-0) before frame ${firstMoved}: ${rectText(before.title)}`,
    `Title at frame ${firstMoved}: ${rectText(at.title)}`,
    `Header children that changed on frame ${firstMoved}:`,
    ...lines,
  ].join('\n'));
}

let chrome = null;
let profileDir = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'session-header-first-paint-'));
  chrome = await launchChrome(profileDir, '1280,900');
});

after(async () => {
  if (chrome) await stopChrome(chrome);
  if (profileDir) fs.rmSync(profileDir, {recursive: true, force: true});
});

for (const size of WINDOWS) {
  const label = `${size.width}x${size.height}${size.touch ? ' (touch)' : ''}`;
  test(`the message list keeps its top after first paint at ${label}`, {timeout: TEST_TIMEOUT_MS}, async (t) => {
    const samples = await sampleFirstPaint(chrome.cdp, size);
    const first = samples[0];
    const last = samples[samples.length - 1];
    assert.equal(first.usageShown, false, `the usage cell is shown at first paint at ${label}`);
    assert.equal(last.usageShown, true, `the usage reading did not show the usage cell at ${label}`);
    const {firstMoved, moves} = messageMoves(samples);
    t.diagnostic(`${label}: ${samples.length} frames; #messages top ${first.messagesTop.toFixed(1)} -> `
      + `${last.messagesTop.toFixed(1)} px; header height ${first.headerHeight.toFixed(1)} -> `
      + `${last.headerHeight.toFixed(1)} px; frame-to-frame moves ${moves}; first moved frame `
      + `${firstMoved < 0 ? 'none' : firstMoved}`);
    assertMessagesStill(label, samples);
  });
}
