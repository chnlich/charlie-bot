// ---------------------------------------------------------------------------
// The session header's split row at a session's first paint, in a headless Chrome at a phone size (954x730, touch).
// The page is the chat page of chat_page.fixture.js, and the session is data/row_shift_11row.json with a listener: the
// header's listener pill joins the second row beside the usage cell, so the header grows from one row to two after the
// first frame that shows a row.
//
// Check: from the first frame that shows a row on, the list's top stays within SLACK_PX of its top in that frame, and
// the list-to-bottom gap (scrollHeight - clientHeight - scrollTop) stays within SLACK_PX in every frame.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {answerChatRequest, createChatStore, STATIC_ASSET_VERSION} = require('./chat_page.fixture');
const {launchChrome, stopChrome} = require('./lib/browser_driver');
const {renderJinja, until} = require('./session_page_fixture');

const WEB_DIR = path.join(__dirname, '..');
const FIXTURE = JSON.parse(fs.readFileSync(path.join(__dirname, 'data', 'row_shift_11row.json'), 'utf8'));
const SESSION_ID = 'header-chain-11row';
const SAMPLE_MS = 4000;
// The bound on the list's top and on the list-to-bottom gap, in px.
const SLACK_PX = 2;
const FILLER = 'lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod tempor'.split(' ');
// The session's listener: the Slack channel whose pill the header shows beside its usage cell.
const LISTENER = {platform: 'slack', label: 'Slack #fixture-channel', scope: 'channel'};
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
const LISTENER_PAGE_PARTS = ['chat_threads/page_modals.html', 'chat_threads/page_scripts.html']
  .map((name) => includeTemplate(name))
  .join('\n')
  .replace(/\{#[\s\S]*?-#\}/g, '')
  .replace(/\{% include '([^']+)' %\}/g, (_, name) => includeTemplate(name));

// The page's constants carry the session's bootstrap. Its session object takes the listener, which the header pill
// reads at the session-rendered event, and the bootstrap takes the usage the header's usage cell paints. A live
// session's header has these cells, and their widths wrap the header's controls onto a second row.
const BOOTSTRAP_MARK = 'const SESSION_BOOTSTRAP = {"session":{"id":';
// The concurrency badge is the last child of the header's controls group on the live page. The chat page fixture drops
// the partial's include, so the test adds the badge's markup: the partial up to its script, which would start the poll.
const BADGE_PARTIAL = fs.readFileSync(path.join(WEB_DIR, 'templates', 'partials', 'concurrency_badge.html'), 'utf8');
const BADGE_SCRIPT_MARK = '{% if concurrency_badge_markup_only %}';
assert.equal(BADGE_PARTIAL.split(BADGE_SCRIPT_MARK).length, 2, 'the badge partial has one script branch');
const CONCURRENCY_BADGE = renderJinja(BADGE_PARTIAL.split(BADGE_SCRIPT_MARK)[0]);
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
function answer(req, res) {
  const url = new URL(req.url, 'http://127.0.0.1');
  if (url.pathname === `/api/sessions/${SESSION_ID}`) {
    res.writeHead(200, {'Content-Type': 'application/json'});
    res.end(JSON.stringify({id: SESSION_ID, name: SESSION_NAME, listener: LISTENER, archived: false,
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
        assert.equal(text.split(/<\/div>\s*<\/header>/).length, 2, 'the header ends in its controls group');
        out = inlinePageScripts(text)
          // The live sidebar is shown at this width, so the chat column (and the header) is narrower than the window.
          .replace('<div id="sidebar" style="display:none"></div>', '')
          .replace('<div class="flex" style="height:var(--app-h,100dvh)">',
            `<div class="flex" style="height:var(--app-h,100dvh)"><div id="sidebar" style="width:${SIDEBAR_PX}px;`
            + 'flex-shrink:0"></div>')
          .replace('"switchable_backends":[]', `"switchable_backends":${JSON.stringify(SWITCHABLE_BACKENDS)}`)
          .replace(`"name":"Session ${SESSION_ID}"`, `"name":${JSON.stringify(SESSION_NAME)}`)
          .replace(/<\/div>(\s*<\/header>)/, (_, rest) => `${CONCURRENCY_BADGE}</div>${rest}`)
          .replace(BOOTSTRAP_MARK,
          `const SESSION_BOOTSTRAP = {"usage":${JSON.stringify(BOOTSTRAP_USAGE)},`
          + `"session":{"listener":${JSON.stringify(LISTENER)},"archived":false,"id":`)
          .replace('</body>', `${LISTENER_PAGE_PARTS}\n</body>`);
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
        split: header.classList.contains('header-row-split'),
        splitVar: getComputedStyle(document.documentElement).getPropertyValue('--split-header-row').trim(),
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
        'headerHeight', 'pill', 'split'];
      const changes = samples.map((s, i) => ({s, i}))
        .filter(({s, i}) => i === 0 || KEYS.some((k) => s[k] !== samples[i - 1][k]))
        .map(({s, i}) => `frame ${i}: rows ${s.rows} dom ${s.domRows} scrollTop ${s.scrollTop}`
          + ` scrollHeight ${s.scrollHeight} engine ${s.engine} ${s.readyState}`
          + ` listTop ${s.listTop.toFixed(1)} gap ${s.gap.toFixed(1)}`
          + ` header ${s.headerHeight.toFixed(1)} pill ${s.pill} split ${s.split} var ${s.splitVar}`);
      t.diagnostic(`first row at frame ${first} of ${samples.length}; changes:\n  ${changes.join('\n  ')}\n`
        + `first-row frame children: ${samples[first].children}`);
      assert.equal(failures.length, 0,
        `after the first-row frame ${first} (list top ${samples[first].listTop.toFixed(1)} px):\n`
        + failures.join('\n'));
    } finally {
      await stopChrome(chrome);
      fs.rmSync(profileDir, {recursive: true, force: true});
    }
  });
