// ---------------------------------------------------------------------------
// The compact session header at a session's first paint, in a headless Chrome at 954x730 (touch).
// The page is the chat page of chat_page.fixture.js, and the session is data/row_shift_11row.json with a listener: the
// listener pill stays in the collapsed details drawer while the page opens.
//
// Check: from the first frame that shows a row on, the list's top stays within SLACK_PX of its top in that frame, and
// the list-to-bottom gap (scrollHeight - clientHeight - scrollTop) stays within SLACK_PX in every frame.
//
// The desktop check: at each desktop size of dev/window-sizes.json the server sends the document as a slow link does,
// cut after each start tag from the header to the tab column, then up to that column, and last the rest, which
// carries the scripts that open the session. From the first frame with a tab on screen until the page has loaded, each
// tab keeps its top, and its left edge within TAB_SLACK_X_PX; a tap where the Talk tab first stood lands on it; a tap
// on Plans during the hold opens Plans once the page is ready; and a new running count moves no tab by
// TAB_SLACK_X_PX. It runs for a header that stays on one row and for one that wraps.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {answerChatRequest, chatPageHtml, createChatStore, STATIC_ASSET_VERSION} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {renderJinja, until} = require('./session_page_fixture');

const WEB_DIR = path.join(__dirname, '..');
const FIXTURE = JSON.parse(fs.readFileSync(path.join(__dirname, 'data', 'row_shift_11row.json'), 'utf8'));
const SESSION_ID = 'header-chain-11row';
const SAMPLE_MS = 4000;
// The bound on the list's top and on the list-to-bottom gap, in px.
const SLACK_PX = 2;
const FILLER = 'lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod tempor'.split(' ');
// The session's listener: the Slack channel whose pill the header shows beside its usage cell.
const LISTENER = {platform: 'slack', place: 'T1-C1', label: 'Slack #fixture-channel', scope: 'channel'};
// The live page's sidebar column (index.html's #sidebar at its default width), shown beside the chat column
// at this size.
const SIDEBAR_PX = 320;
// The session's name, as the live session's header shows it: the title takes two lines beside the pill.
const SESSION_NAME = 'Slack #fixture-channel 2026-12-10 0';

function storeForSession() {
  // The live sessions are manager sessions: they open in For you, whose window the header's late growth shifts.
  const store = createChatStore(SESSION_ID);
  store.profile = 'manager';
  store.messages = FIXTURE.rows.map((row, j) => {
    const words = Array.from({length: row.words}, (_, k) => FILLER[k % FILLER.length]);
    return {id: row.id, role: row.role, content: words.join(' '), event_index: j, timestamp: null,
      input_mode: null, uploaded_files: null};
  });
  return store;
}
const STORE = storeForSession();

// The chat_threads feature's page parts: the listener pill is drawn by its listener-ui.js, which the page loads from
// the feature's page scripts beside the modals they name. Each include resolves from web/templates, then from the
// feature's templates, as the server does.
const FEATURE_TEMPLATE_ROOTS = [
  path.join(WEB_DIR, 'templates'),
  path.join(WEB_DIR, 'features', 'chat_threads', 'templates'),
];
function includeTemplate(name) {
  const file = FEATURE_TEMPLATE_ROOTS.map((root) => path.join(root, name))
    .find((candidate) => fs.existsSync(candidate));
  if (!file) throw new Error(`template include not found: ${name}`);
  return fs.readFileSync(file, 'utf8');
}
function renderListenerParts(...names) {
  return names.map((name) => includeTemplate(name))
    .join('\n')
    .replace(/\{#[\s\S]*?-#\}/g, '')
    .replace(/\{% include '([^']+)' %\}/g, (_, name) => includeTemplate(name));
}
// The header pill's script loads ahead of the header, the rest of the listener's controls with the page parts.
// A checkout from before the header part (the base run of dev/web-bug-proof.mjs) loads the pill with the page parts.
const HEADER_PART = 'chat_threads/page_header_scripts.html';
const LISTENER_HEADER_PARTS = fs.existsSync(path.join(FEATURE_TEMPLATE_ROOTS[1], HEADER_PART))
  ? renderListenerParts(HEADER_PART) : '';
// The pill's stylesheet, which the page links from its head.
const LISTENER_STYLE = renderListenerParts('chat_threads/page_head.html');
const LISTENER_PAGE_PARTS = renderListenerParts('chat_threads/page_modals.html', 'chat_threads/page_scripts.html');

// The page's constants carry the session's bootstrap. Its session object takes the listener, which the header pill
// reads at the session-rendered event, and the bootstrap takes the usage the header's usage cell paints. A live
// session's header has these cells, and their widths wrap the header's controls onto a second row.
const BOOTSTRAP_MARK = 'const SESSION_BOOTSTRAP = {"session":{"id":';
// The concurrency badge is the last child of the header's controls group on the live page. The chat page fixture drops
// the partial's include, so the test adds the badge's markup: the partial up to its script, which would start the poll.
const BADGE_PARTIAL = fs.readFileSync(path.join(WEB_DIR, 'templates', 'partials', 'concurrency_badge.html'), 'utf8');
const BADGE_SCRIPT_MARK = '{% if concurrency_badge_markup_only %}';
assert.equal(BADGE_PARTIAL.split(BADGE_SCRIPT_MARK).length, 2, 'the badge partial has one script branch');
// The partial inlines the badge's stylesheet; the badge's width is the styled one.
const BADGE_STYLE_INCLUDE = "{% include 'css/concurrency-badge.css' %}";
assert.ok(BADGE_PARTIAL.includes(BADGE_STYLE_INCLUDE), 'the badge partial inlines its stylesheet');
const CONCURRENCY_BADGE = renderJinja(BADGE_PARTIAL.split(BADGE_SCRIPT_MARK)[0]
  .replace(BADGE_STYLE_INCLUDE, () => fs.readFileSync(
    path.join(WEB_DIR, 'static', 'css', 'concurrency-badge.css'), 'utf8')));
// The live page inlines its scripts in one document, so its boot runs without a network wait between them.
// The page's own scripts are inlined the same way: each one's source, from templates/js or static/js.
function inlinePageScripts(html) {
  return html.replace(/<script src="\/static\/js\/([^"]+)"><\/script>/g, (_, name) => {
    const file = [path.join(WEB_DIR, 'templates', 'js', name), path.join(WEB_DIR, 'static', 'js', name)]
      .find((candidate) => fs.existsSync(candidate));
    assert.ok(file, `page script ${name} is not under templates/js or static/js`);
    const source = fs.readFileSync(file, 'utf8');
    assert.ok(!source.includes('</script>'), `page script ${name} ends its own tag`);
    return `<script>${source}</script>`;
  });
}
// A session with two backends shows the backend switch, a select as wide as a live header's.
const SWITCHABLE_BACKENDS = ['claude-opus-4.6', 'claude-sonnet-4.6'];
const BOOTSTRAP_USAGE = {context_tokens: 286000, context_full: 433000, context_compact_at: 350000,
  total_cost_usd: 11.69};

// Answers the chat page with the listener in its bootstrap, the session read the listener's refresh makes, and the
// page's files through the chat page fixture.
function answer(req, res, {title = SESSION_NAME, listeners = [LISTENER]} = {}) {
  const url = new URL(req.url, 'http://127.0.0.1');
  if (url.pathname === `/api/sessions/${SESSION_ID}`) {
    res.writeHead(200, {'Content-Type': 'application/json'});
    res.end(JSON.stringify({id: SESSION_ID, name: title, listeners, archived: false,
      status: 'active'}));
    return;
  }
  let status = 200;
  let headers = {};
  const wrapped = {
    writeHead(code, h) {
      status = code;
      headers = h;
    },
    end(body) {
      const isPage = String(headers['Content-Type'] || '').startsWith('text/html');
      let out = body;
      if (isPage) {
        const text = String(body);
        assert.equal(text.split(BOOTSTRAP_MARK).length, 2, 'the page has one bootstrap');
        assert.equal(text.split('</body>').length, 2, 'the page has one body end');
        assert.equal(text.split('"switchable_backends":[]').length, 2, 'the bootstrap names no switchable backend');
        assert.equal(text.split(/<\/div>\s*<button id="header-details-toggle"/).length, 2,
          'the header details button follows the controls group');
        out = inlinePageScripts(text)
          // The live sidebar is shown at this width, so the chat column (and the header) is narrower than the window.
          .replace('<div id="sidebar" style="display:none"></div>', '')
          .replace('<div class="flex" style="height:var(--app-h,100dvh)">',
            `<div class="flex" style="height:var(--app-h,100dvh)"><div id="sidebar" style="width:${SIDEBAR_PX}px;`
            + 'flex-shrink:0"></div>')
          .replace('"switchable_backends":[]', `"switchable_backends":${JSON.stringify(SWITCHABLE_BACKENDS)}`)
          .replace(`"name":"Session ${SESSION_ID}"`, `"name":${JSON.stringify(SESSION_NAME)}`)
          .replace(/<\/div>(\s*<button id="header-details-toggle")/,
            (_, rest) => `${CONCURRENCY_BADGE}</div>${rest}`)
          .replace(BOOTSTRAP_MARK,
          `const SESSION_BOOTSTRAP = {"usage":${JSON.stringify(BOOTSTRAP_USAGE)},`
          + `"session":{"listener":${JSON.stringify(LISTENER)},"archived":false,"id":`)
          .replace('</body>', `${LISTENER_PAGE_PARTS}\n</body>`)
          .replace('<header data-session-header', () => `${LISTENER_STYLE}${LISTENER_HEADER_PARTS}\n<header data-session-header`);
      }
      res.writeHead(status, headers);
      res.end(out);
    },
  };
  if (!answerChatRequest(req, wrapped, STORE)) {
    res.writeHead(404);
    res.end();
  }
}

// Installed before the page's scripts run. From the first frame at which the page has #messages and the composer, each
// frame records the count of visible rows, the list's top and its list-to-bottom gap, for sampleMs. The function is
// serialized into the page, so it has no closure.
function recordHeaderPerFrame(sampleMs) {
  window.headerSamples = [];
  window.headerSamplingDone = false;
  window.headerSamplingError = null;
  let started = null;
  const frame = (now) => {
    try {
      const messages = document.getElementById('messages');
      if (messages === null || document.getElementById('input-area') === null) {
        requestAnimationFrame(frame);
        return;
      }
      if (started === null) started = now;
      const rows = Array.from(messages.querySelectorAll('[data-message-role]'))
        .filter((el) => el.getClientRects().length > 0).length;
      const header = document.querySelector('main > header[data-session-header]');
      window.headerSamples.push({
        rows,
        domRows: messages.querySelectorAll('[data-message-role]').length,
        scrollTop: messages.scrollTop,
        scrollHeight: messages.scrollHeight,
        engine: !!(globalThis.Chat && Chat.TurnEngine),
        readyState: document.readyState,
        listTop: messages.getBoundingClientRect().top,
        gap: messages.scrollHeight - messages.clientHeight - messages.scrollTop,
        headerHeight: header.getBoundingClientRect().height,
        pill: document.querySelector('#header-session-platform .listener-pill') !== null,
        innerWidth: window.innerWidth,
        children: Array.from(header.querySelectorAll(':scope > *, :scope > * > *')).map((c) => {
          const r = c.getBoundingClientRect();
          const hidden = getComputedStyle(c).display === 'none' ? 'X' : '';
          return `${c.id || c.className.toString().split(' ')[0]}:${Math.round(r.top)}+${Math.round(r.height)}`
            + `w${Math.round(r.width)}${hidden}`;
        }).join(' '),
      });
      if (now - started < sampleMs) {
        requestAnimationFrame(frame);
      } else {
        window.headerSamplingDone = true;
      }
    } catch (err) {
      window.headerSamplingError = String(err);
      window.headerSamplingDone = true;
    }
  };
  requestAnimationFrame(frame);
}

async function openPage(chrome, base) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  try {
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await page.send('Emulation.setDeviceMetricsOverride',
      {width: FIXTURE.sizeOpen.width, height: FIXTURE.sizeOpen.height, deviceScaleFactor: 1,
        mobile: FIXTURE.sizeOpen.touch});
    await page.send('Emulation.setTouchEmulationEnabled', {enabled: true, maxTouchPoints: 5});
    await page.send('Page.addScriptToEvaluateOnNewDocument',
      {source: `(${recordHeaderPerFrame.toString()})(${SAMPLE_MS});`});
    await page.send('Page.navigate', {url: `${base}/?session=${encodeURIComponent(SESSION_ID)}`});
    await until(() => page.evaluate('window.headerSamples.some((s) => s.rows > 0)'), 'the first row to paint',
      SAMPLE_MS + 30000);
    await until(() => page.evaluate('window.headerSamplingDone === true'), 'the header sampling to finish',
      SAMPLE_MS + 30000);
    assert.equal(await page.evaluate('window.headerSamplingError'), null, 'the frame sampler ran');
    return await page.evaluate('window.headerSamples');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
}

// The frames from the first frame that shows a row on, each beyond SLACK_PX of the first-row frame's list top, or with
// a list-to-bottom gap beyond SLACK_PX.
function headerFailures(samples) {
  const first = samples.findIndex((s) => s.rows > 0);
  const ref = samples[first];
  const failures = [];
  for (let i = first; i < samples.length; i += 1) {
    const s = samples[i];
    if (Math.abs(s.listTop - ref.listTop) > SLACK_PX) {
      failures.push(`  frame ${i}: list top ${ref.listTop.toFixed(1)} -> ${s.listTop.toFixed(1)} px`);
    }
    if (Math.abs(s.gap) > SLACK_PX) {
      failures.push(`  frame ${i}: list-to-bottom gap ${s.gap.toFixed(1)} px`);
    }
  }
  return {first, failures};
}

let server = null;
let base = null;

before(async () => {
  server = http.createServer(answer);
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  base = `http://127.0.0.1:${server.address().port}`;
});

after(() => {
  server.closeAllConnections();
  server.close();
});

test('the header keeps the list top and the bottom gap within 2 px from the first-row frame on (954x730 touch)',
  async (t) => {
    const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'header-chain-'));
    const chrome = await launchChrome(profileDir, '1280,900');
    try {
      const samples = await openPage(chrome, base);
      const {first, failures} = headerFailures(samples);
      assert.ok(first >= 0, `no row was rendered in ${samples.length} frames`);
      const KEYS = ['rows', 'domRows', 'scrollTop', 'scrollHeight', 'engine', 'readyState', 'listTop', 'gap',
        'headerHeight', 'pill'];
      const changes = samples.map((s, i) => ({s, i}))
        .filter(({s, i}) => i === 0 || KEYS.some((k) => s[k] !== samples[i - 1][k]))
        .map(({s, i}) => `frame ${i}: rows ${s.rows} dom ${s.domRows} scrollTop ${s.scrollTop}`
          + ` scrollHeight ${s.scrollHeight} engine ${s.engine} ${s.readyState}`
          + ` listTop ${s.listTop.toFixed(1)} gap ${s.gap.toFixed(1)}`
          + ` header ${s.headerHeight.toFixed(1)} pill ${s.pill}`);
      t.diagnostic(`first row at frame ${first} of ${samples.length}; changes:\n  ${changes.join('\n  ')}\n`
        + `first-row frame children: ${samples[first].children}`);
      assert.equal(failures.length, 0,
        `after the first-row frame ${first} (list top ${samples[first].listTop.toFixed(1)} px):\n`
        + failures.join('\n'));
      assert.ok(samples.every((sample) => Math.abs(sample.headerHeight - 45) <= 1),
        'the compact header keeps one 44 px row from its first paint');
    } finally {
      await stopChrome(chrome);
      fs.rmSync(profileDir, {recursive: true, force: true});
    }
  });

const DESKTOP_SIZES = JSON.parse(fs.readFileSync(path.join(WEB_DIR, '..', 'dev', 'window-sizes.json'), 'utf8'))
  .filter((size) => !size.touch);
const TAB_SLACK_X_PX = 10;
const TAB_IDS = ['btn-chat-plans', 'btn-talk', 'btn-terminal', 'btn-chat'];
// The tabs the feature packages add ahead of Chat, without the scripts that open them.
const TAB_BUTTONS = ['artifacts', 'talk', 'terminal'].map((name) => renderJinja(fs.readFileSync(
  path.join(WEB_DIR, 'features', name, 'templates', name, 'page_tab_buttons.html'), 'utf8')
  .replace(/<script>[\s\S]*?<\/script>/g, ''))).join('\n');
// The openers the script tail defines.
const OPENERS = '<script>window.opened = []; function openPlansTab() { window.opened.push("plans"); }'
  + ' function talkTabTap() {} function openTerminalTab() {}</script>';
// One row: a short name and no listener, or, at 1920 px and wider, the listener pill and a name longer than the
// line, which ellipsizes, also beside a backend name too wide for the line. Two rows: that pill and name in a
// narrower window.
const LONG_TITLE = 'A session whose name is longer than the header line '.repeat(8);
const DESKTOP_CASES = [
  {name: 'one row', title: 'Talk', listeners: [], rows: 1, sizes: DESKTOP_SIZES},
  {name: 'long title', title: LONG_TITLE, listeners: [LISTENER], rows: 1, sizes: DESKTOP_SIZES},
  {name: 'long title and backend name', title: LONG_TITLE, listeners: [LISTENER], rows: 1,
    backends: ['claude-sonnet-4.6-on-the-second-subscription-account-at-high-reasoning-effort', 'claude-opus-4.6'],
    sizes: DESKTOP_SIZES.filter((size) => size.width === 1920)},
  {name: 'wrapped', title: LONG_TITLE, listeners: [LISTENER], rows: 2, sizes: [{width: 1536, height: 900}]},
];

// The desktop page of one case, in the chunks the server sends: up to the header, then up to each start tag between
// the header and the tab column, then up to that column, then the rest.
function desktopPage({title, listeners, backends = SWITCHABLE_BACKENDS}) {
  const html = chatPageHtml(STORE, {tab_buttons: TAB_BUTTONS, header_scripts: LISTENER_STYLE + LISTENER_HEADER_PARTS,
    scripts: LISTENER_PAGE_PARTS + OPENERS});
  const out = inlinePageScripts(html)
    .replace('<div id="sidebar" style="display:none"></div>', '')
    .replace('<div class="flex" style="height:var(--app-h,100dvh)">',
      () => `<div class="flex" style="height:var(--app-h,100dvh)"><div id="sidebar" style="width:${SIDEBAR_PX}px;`
      + 'flex-shrink:0"></div>')
    .replace('"switchable_backends":[]', () => `"switchable_backends":${JSON.stringify(backends)}`)
    .replace(/const SESSION_NAME = "[^"]*";/, () => `const SESSION_NAME = ${JSON.stringify(title)};`)
    .replace('"name":"Chat page under test"', () => `"name":${JSON.stringify(title)}`)
    .replace(/<\/div>(\s*<button id="header-details-toggle")/, (_, rest) => `${CONCURRENCY_BADGE}</div>${rest}`)
    .replace(BOOTSTRAP_MARK, () => `const SESSION_BOOTSTRAP = {"usage":${JSON.stringify(BOOTSTRAP_USAGE)},`
      + `"session":{"listeners":${JSON.stringify(listeners)},"archived":false,"id":`);
  const start = out.indexOf('<header data-session-header');
  const column = out.indexOf('<div class="flex-1 flex min-h-0">');
  assert.ok(start > 0 && column > start, 'the page has a header and a tab column');
  const cuts = [start];
  // A comment is no element, and a script's or style's text holds no tag: the cut inside one falls after its start.
  const token = /<!--[\s\S]*?-->|(<(script|style)\b[^>]*>)[\s\S]*?<\/\2>|<[a-z][^>]*>/g;
  token.lastIndex = start;
  for (let found = token.exec(out); found && found.index < column; found = token.exec(out)) {
    if (!found[0].startsWith('<!--')) cuts.push(found.index + (found[1] ?? found[0]).length);
  }
  cuts.push(column, out.length);
  return cuts.map((end, i) => out.slice(i ? cuts[i - 1] : 0, end));
}

// Installed before the page's scripts run: every frame records where each tab on screen stands.
function recordTabsPerFrame(ids) {
  window.tabSamples = [];
  const frame = () => {
    const tabs = {};
    for (const id of ids) {
      const tab = document.getElementById(id);
      const box = tab?.checkVisibility({visibilityProperty: true}) ? tab.getBoundingClientRect() : null;
      if (box?.width) tabs[id] = {x: box.x, y: box.y, w: box.width, h: box.height};
    }
    if (Object.keys(tabs).length) window.tabSamples.push(tabs);
    requestAnimationFrame(frame);
  };
  requestAnimationFrame(frame);
}

async function click(page, box) {
  const [x, y] = [box.x + box.w / 2, box.y + box.h / 2];
  for (const type of ['mousePressed', 'mouseReleased']) {
    await page.send('Input.dispatchMouseEvent', {type, x, y, button: 'left', clickCount: 1});
  }
}

for (const scenario of DESKTOP_CASES) {
  for (const size of scenario.sizes) {
    test(`the tabs stay put through the load: ${scenario.name}, ${size.width}x${size.height}`, async () => {
      const [head, ...chunks] = desktopPage(scenario);
      const rest = chunks.pop();
      let stream;
      const held = http.createServer((req, res) => {
        if (new URL(req.url, 'http://127.0.0.1').pathname === '/') {
          res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
          res.write(head);
          stream = res;
          return;
        }
        answer(req, res);
      });
      await new Promise((resolve) => held.listen(0, '127.0.0.1', resolve));
      const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'header-tabs-'));
      const chrome = await launchChrome(profileDir, `${size.width},${size.height}`);
      try {
        const {Page} = await import('../../dev/poor-network/chrome.mjs');
        const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
        const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
        const page = new Page(chrome.cdp, sessionId, targetId);
        await page.send('Page.enable');
        await page.send('Runtime.enable');
        await page.send('Emulation.setDeviceMetricsOverride',
          {width: size.width, height: size.height, deviceScaleFactor: 1, mobile: false});
        await page.send('Page.addScriptToEvaluateOnNewDocument',
          {source: `(${recordTabsPerFrame.toString()})(${JSON.stringify(TAB_IDS)});`});
        await page.send('Page.navigate',
          {url: `http://127.0.0.1:${held.address().port}/?session=${SESSION_ID}`});
        // Two frames after each chunk's elements are in the document, the sampler has seen that cut.
        const elements = () => page.evaluate('document.getElementsByTagName("*").length');
        const twoFrames = () => page.evaluate('new Promise((done) => requestAnimationFrame('
          + '() => requestAnimationFrame(() => done())))');
        await until(() => page.evaluate('window.tabSamples !== undefined && !!document.querySelector("main")'),
          'the held document to open its main column');
        for (const [i, chunk] of chunks.entries()) {
          // The proof takes one picture per run, at the cut between the tabs and the running count.
          if (chunk.endsWith('<div class="cb-slot">') && scenario.rows === 1 && size === DESKTOP_SIZES[0]) {
            await saveProofScreenshot(page);
          }
          const count = await elements();
          stream.write(chunk);
          // The last chunk only closes the elements before the tab column.
          if (/<[a-z]/.test(chunk)) await until(async () => await elements() > count, `the elements of chunk ${i}: ${chunk.slice(-80)}`);
          await twoFrames();
        }
        await until(() => page.evaluate('window.tabSamples.length > 0'), 'the tabs to show with the header painted');
        const first = await page.evaluate('window.tabSamples[0]');
        assert.deepEqual(Object.keys(first).sort(), [...TAB_IDS].sort(), 'every tab shows at the first paint');
        await click(page, first['btn-chat-plans']);
        stream.end(rest);
        await until(() => page.evaluate('document.readyState === "complete"'), 'the page to load', 30000);
        // Every header value has landed once the pill's refresh and two more frames have run.
        await page.evaluate('new Promise((done) => setTimeout(done, 500))');
        await page.evaluate('window.tapped = []; addEventListener("click",'
          + ' (event) => window.tapped.push(event.target.id), true)');
        await click(page, first['btn-talk']);
        const samples = await page.evaluate('window.tabSamples');
        assert.equal(await page.evaluate(
          'document.querySelector("main > header").getBoundingClientRect().height > 60'), scenario.rows === 2,
        `the loaded header has ${scenario.rows} row(s)`);
        const moved = [];
        for (const tabs of samples) {
          for (const id of TAB_IDS) {
            const dx = tabs[id].x - first[id].x;
            const dy = tabs[id].y - first[id].y;
            if (Math.abs(dy) > 0.5 || Math.abs(dx) > TAB_SLACK_X_PX) moved.push(`${id} moved ${dx}, ${dy} px`);
          }
        }
        assert.deepEqual([...new Set(moved)], [], 'no tab moves from the first paint on');
        assert.deepEqual(await page.evaluate('window.tapped'), ['btn-talk'], 'a tap on the first place opens Talk');
        assert.deepEqual(await page.evaluate('window.opened'), ['plans'], 'the early Plans tap opens Plans once');
        const lefts = [];
        for (const count of [0, 27, 999]) {
          lefts.push(await page.evaluate(`document.getElementById("concurrency-count").firstChild.nodeValue = "${count}";`
            + ` ${JSON.stringify(TAB_IDS)}.map((id) => document.getElementById(id).getBoundingClientRect().x)`));
        }
        for (const [i, id] of TAB_IDS.entries()) {
          const xs = lefts.map((row) => row[i]);
          assert.ok(Math.max(...xs) - Math.min(...xs) < TAB_SLACK_X_PX, `${id} stands at ${xs} for 0, 27 and 999`);
        }
      } finally {
        await stopChrome(chrome);
        fs.rmSync(profileDir, {recursive: true, force: true});
        held.closeAllConnections();
        held.close();
      }
    });
  }
}

// A title and a thread listener's place name that cannot both show whole beside the header's other controls.
const CROWDED = {
  title: '1234: 并行排查修复 example-research 仓库里的缺陷并补齐回归测试',
  listeners: [{platform: 'slack', place: 'T1-C2', scope: 'thread',
    label: 'Slack #mpdm-alpha--bravo--charlie--delta--echo-1 thread 1700000000.000100'},
    {platform: 'slack', place: 'T1-C3', scope: 'channel', label: 'Slack #updates'}],
  backends: ['claude-sonnet-4.6-on-the-second-subscription-account-at-high-reasoning-effort', 'claude-opus-4.6'],
};

// The widths of the title and of the pill's parts, and the header items that overlap or leave the header.
function measureHeader() {
  const header = document.querySelector('main > header');
  const cut = (el) => el.scrollWidth - el.clientWidth;
  const pill = header.querySelector('.listener-pill');
  const pillBox = pill.getBoundingClientRect();
  const parts = [...pill.children];
  const items = [...header.querySelectorAll(':scope > *')].filter((el) => el.getClientRects().length)
    .map((el) => ({id: el.id || el.className, box: el.getBoundingClientRect()}));
  const right = header.getBoundingClientRect().right;
  const clashes = items.filter(({box}) => box.right > right + 0.5).map(({id}) => `${id} leaves the header`);
  for (const [i, a] of items.entries()) {
    for (const b of items.slice(i + 1)) {
      if (a.box.left < b.box.right - 0.5 && b.box.left < a.box.right - 0.5
          && a.box.top < b.box.bottom - 0.5 && b.box.top < a.box.bottom - 0.5) clashes.push(`${a.id} on ${b.id}`);
    }
  }
  return {
    more: pill.querySelector('.lp-more')?.textContent,
    titleCut: cut(document.getElementById('header-session-name')),
    labelCut: cut(pill.querySelector('.lp-label')),
    chromeCut: parts.filter((el) => !el.classList.contains('lp-label'))
      .filter((el) => el.getBoundingClientRect().right > pillBox.right + 0.5 || cut(el) > 0)
      .map((el) => el.getAttribute('class')),
    clashes,
  };
}

test('a crowded header cuts the listener\'s place name before the session title', async () => {
  const html = desktopPage(CROWDED).join('');
  const crowded = http.createServer((req, res) => {
    if (new URL(req.url, 'http://127.0.0.1').pathname !== '/') return answer(req, res, CROWDED);
    res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
    res.end(html);
  });
  await new Promise((resolve) => crowded.listen(0, '127.0.0.1', resolve));
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'header-crowded-'));
  const chrome = await launchChrome(profileDir, '1920,955');
  try {
    const {Page} = await import('../../dev/poor-network/chrome.mjs');
    const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    const measured = {};
    for (const {width, height} of DESKTOP_SIZES) {
      await page.send('Emulation.setDeviceMetricsOverride', {width, height, deviceScaleFactor: 1, mobile: false});
      await page.send('Page.navigate', {url: `http://127.0.0.1:${crowded.address().port}/?session=${SESSION_ID}`});
      await until(() => page.evaluate('document.readyState === "complete" && innerWidth === ' + width
        + ' && !!document.querySelector("#header-session-platform .listener-pill")'), 'the pill to show');
      measured[width] = await page.evaluate(`(${measureHeader.toString()})()`);
      if (width === 1920) await saveProofScreenshot(page);
    }
    for (const [width, {titleCut, chromeCut, clashes}] of Object.entries(measured)) {
      assert.equal(titleCut, 0, `the title shows whole at ${width}: ${JSON.stringify(measured)}`);
      assert.deepEqual(chromeCut, [], `the pill keeps all but the name whole at ${width}`);
      assert.deepEqual(clashes, [], `no header item overlaps another at ${width}`);
    }
    assert.equal(measured[1920].more, '+1');
    assert.equal(measured[2560].labelCut, 0, 'the place name fits at 2560');
    assert.ok(measured[1920].labelCut > 0, `the place name gives way at 1920: ${JSON.stringify(measured)}`);
    assert.equal(measured[3840].labelCut, 0, 'the place name shows whole where there is room');
  } finally {
    await stopChrome(chrome);
    fs.rmSync(profileDir, {recursive: true, force: true});
    crowded.closeAllConnections();
    crowded.close();
  }
});

test('a header whose paint script fails still shows its tabs', async () => {
  const chunks = desktopPage(DESKTOP_CASES[0]);
  const html = chunks.join('').replace('paintPageHeader();\n', () => 'throw new Error("paint failed");\n');
  assert.ok(html.includes('paint failed'), 'the page has the paint call');
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'header-fail-'));
  const chrome = await launchChrome(profileDir, '1920,955');
  const failing = http.createServer((req, res) => {
    if (new URL(req.url, 'http://127.0.0.1').pathname !== '/') return answer(req, res);
    res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
    res.end(html);
  });
  try {
    await new Promise((resolve) => failing.listen(0, '127.0.0.1', resolve));
    const {Page} = await import('../../dev/poor-network/chrome.mjs');
    const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await page.send('Page.navigate', {url: `http://127.0.0.1:${failing.address().port}/?session=${SESSION_ID}`});
    await until(() => page.evaluate('document.getElementById("btn-talk")?.checkVisibility({visibilityProperty: true})'),
      'the Talk tab to show');
  } finally {
    await stopChrome(chrome);
    fs.rmSync(profileDir, {recursive: true, force: true});
    failing.closeAllConnections();
    failing.close();
  }
});
