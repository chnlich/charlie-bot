// ---------------------------------------------------------------------------
// The trial talk's side column in a headless Chrome. The fixture serves the session page with the talk feature's
// page parts rendered in (chat_page.fixture.js's `parts`) and the dev/talk-page voice fakes; ?talk=1 opens the
// trial screen with the microphone off, and the test calls window.talkTrialSide.show with the look route's answer
// shapes directly, except in the talk test, where the page's own timer calls the faked look route.
//
// At each of the six window sizes the column is called with 0, 1, 3 and 7 entries in each list, the first entries
// carrying a long Chinese title and session name: nothing overlaps, clips or scrolls sideways, and the state, the
// End button and the talk's newest line stay in view; on a phone the column may show fewer handed entries, so that the
// first waiting item stays in view. During a talk the look route's answers draw the column, and ending the talk removes
// it. The clicks open their session or their link as specified, a
// javascript: link opens nothing, markup in a title shows as text, and show keeps the scroll and the focus while
// drawing nothing again for the same answer.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary, as the other browser suites.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {answerChatRequest, chatPageHtml, createChatStore} = require('./chat_page.fixture');
const {bootstrapPayload} = require('./session_context_stub');
const {renderJinja, until} = require('./session_page_fixture');
const {readPackageStatic} = require('./lib/static_sources');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const FAKE_VOICE = require('../../dev/talk-page/fake-voice.js');

const SESSION_ID = 'session-side';
const TRIAL_SESSION = 'session-trial';
const HANDED_SESSION = 'session-handed';
const SIZES = [
  {name: '1920x955', width: 1920, height: 955, touch: false},
  {name: '2560x955', width: 2560, height: 955, touch: false},
  {name: '3840x955', width: 3840, height: 955, touch: false},
  {name: '859x826', width: 859, height: 826, touch: true},
  {name: '954x730', width: 954, height: 730, touch: true},
  {name: '411x830', width: 411, height: 830, touch: true},
];

// The talk feature's three page parts rendered for the fixture, as talk_early_tap.integration.test.js does.
function renderTalkParts() {
  const json = (value) => JSON.stringify(value).replace(/</g, '\\u003c');
  const resolve = (name) => renderJinja(readPackageStatic('features', 'talk', name)
    .replace(/\{\{-?\s*talk_trial\(\)\s*\|\s*tojson\s*-?\}\}/g, () => json(TRIAL_SESSION)));
  return {
    tab_buttons: resolve('page_tab_buttons.html'),
    tab_panels: resolve('page_tab_panels.html'),
    scripts: resolve('page_scripts.html'),
  };
}

async function startServer({parts} = {}) {
  const store = createChatStore(SESSION_ID);
  const html = chatPageHtml(store, parts).replace('<div id="sidebar" style="display:none"></div>',
    '<div id="sidebar" style="display:none"><div id="session-list"></div></div>');
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    if (req.method === 'GET' && url.pathname === '/') {
      if (url.searchParams.get('session') !== store.sessionId) {
        res.writeHead(404, {'content-type': 'text/plain'});
        res.end('not found');
        return;
      }
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      res.end(html);
      return;
    }
    const bootstrap = url.pathname.match(/^\/api\/sessions\/([^/]+)\/bootstrap$/);
    if (bootstrap) {
      res.writeHead(200, {'Content-Type': 'application/json'});
      res.end(JSON.stringify(bootstrapPayload(bootstrap[1], 0, false)));
      return;
    }
    if (answerChatRequest(req, res, store)) return;
    res.writeHead(404, {'content-type': 'text/plain'});
    res.end('not found');
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const base = `http://127.0.0.1:${server.address().port}`;
  return {
    base,
    close: async () => {
      server.closeAllConnections();
      await new Promise((resolve) => server.close(resolve));
    },
  };
}

async function openPage(chrome, base, size, {url, sessions = []} = {}) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId: cdpSession} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(chrome.cdp, cdpSession, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Emulation.setDeviceMetricsOverride',
    {width: size.width, height: size.height, deviceScaleFactor: 1, mobile: size.touch || size.width < 500});
  if (size.touch) await page.send('Emulation.setTouchEmulationEnabled', {enabled: true, maxTouchPoints: 5});
  const seed = `if (location.href.startsWith('http')) {
    window.__fake.sessions = ${JSON.stringify(sessions)};
  }`;
  await page.send('Page.addScriptToEvaluateOnNewDocument', {source: FAKE_VOICE + seed});
  await page.send('Page.navigate', {url});
  return {page, targetId};
}

// One tap on the element's center: touch events on a touch size, the mouse press and release otherwise.
async function tapSelector(page, selector, touch) {
  const [x, y] = await page.evaluate(`(() => {
    const r = document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect();
    return [r.x + r.width / 2, r.y + r.height / 2];
  })()`);
  if (touch) {
    await page.send('Input.dispatchTouchEvent', {type: 'touchStart', touchPoints: [{x, y}]});
    await page.send('Input.dispatchTouchEvent', {type: 'touchEnd', touchPoints: []});
  } else {
    await page.send('Input.dispatchMouseEvent', {type: 'mousePressed', x, y, button: 'left', clickCount: 1});
    await page.send('Input.dispatchMouseEvent', {type: 'mouseReleased', x, y, button: 'left', clickCount: 1});
  }
}

const LONG_TITLE = '修复生产环境磁盘清理任务的长期运行会话报表汇总页面显示错误需要立即处理';
const LONG_NAME = '超长会话名称用于换行与截断显示效果验证的专用会话名称';
const LONG_TEXT = '请在屏幕上确认是否允许执行这个操作：它会删除超过三十天的临时构建产物并重启清理服务，操作不可撤回，请仔细确认后再继续。';

const handedItem = (i, extra = {}) => ({
  session_id: i === 0 ? HANDED_SESSION : `session-handed-${i}`,
  session_name: i === 0 ? LONG_NAME : `Perf loading run ${i}`,
  title: i === 0 ? LONG_TITLE : `Handed task ${i} summary`,
  done: i % 2 === 1,
  ...extra,
});
const waitingItem = (i, extra = {}) => ({
  item_id: `item-${i}`,
  session_id: `session-src-${i}`,
  session_name: i === 0 ? LONG_NAME : `Source session ${i}`,
  kind: 'approval',
  text: i === 0 ? LONG_TEXT : `Confirm step ${i} before the deploy continues`,
  link: `/host-auth/item-${i}`,
  ...extra,
});
const answer = (handed, waiting) => ({
  handed: Array.from({length: handed}, (_, i) => handedItem(i)),
  waiting: Array.from({length: waiting}, (_, i) => waitingItem(i)),
});
const show = (page, data) => page.evaluate(`window.talkTrialSide.show(${JSON.stringify(data)}); true`);

// The trial screen is up with its scripts loaded, and the log holds enough lines that it scrolls.
async function openTrialSide(chrome, base, size, sessions) {
  const {page, targetId} = await openPage(chrome, base, size,
    {url: `${base}/?session=${SESSION_ID}&talk=1`, sessions});
  try {
    await until(() => page.evaluate(`document.readyState === 'complete'
      && typeof window.talkTrialSide === 'object'
      && document.getElementById('talk-trial-side') !== null
      && !document.getElementById('tab-talk').classList.contains('hidden')`),
      'the trial screen with the side script', 60000);
    // The fonts can land after the tab shows: the layout the assertions read is the one with them.
    await page.evaluate(`document.fonts.ready.then(() => true)`);
    await page.evaluate(`(() => {
      const log = document.getElementById('talk-trial-log');
      for (let i = 0; i < 14; i++) {
        const item = document.createElement('li');
        item.className = (i % 2 ? 'by-talk' : 'by-you') + ' newest';
        const bubble = document.createElement('div');
        bubble.className = 'bubble';
        const who = document.createElement('span');
        who.className = 'who';
        who.textContent = i % 2 ? 'Talk' : 'You';
        const p = document.createElement('p');
        p.textContent = 'talk line ' + i + ' with enough text to wrap onto a second line of the bubble';
        bubble.append(who, p);
        item.append(bubble);
        log.append(item);
      }
      log.querySelectorAll('.newest').forEach((el, i, all) => { if (i < all.length - 1) el.classList.remove('newest'); });
      document.getElementById('talk-trial').classList.add('has-lines');
      log.scrollTop = log.scrollHeight;
      return true;
    })()`);
    return {page, targetId};
  } catch (error) {
    await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
    throw error;
  }
}

// The column's and the talk's geometry as the page measures it.
const SIDE_LAYOUT = `(() => {
  const side = document.getElementById('talk-trial-side');
  const log = document.getElementById('talk-trial-log');
  const toggle = document.getElementById('talk-trial-toggle');
  const state = document.getElementById('talk-trial-state');
  const box = (el) => {
    if (!el) return null;
    const r = el.getBoundingClientRect();
    return {top: r.top, bottom: r.bottom, left: r.left, right: r.right, width: r.width, height: r.height};
  };
  const items = [...document.querySelectorAll('#talk-trial-side .trial-item:not([hidden])')].map(box);
  const firstNeeds = box(document.querySelector('#talk-trial-side .trial-needs'));
  const mores = [...document.querySelectorAll('#talk-trial-side .trial-more')].map((el) => ({...box(el), text: el.textContent}));
  const clamps = [...document.querySelectorAll('#talk-trial-side .trial-needs strong')].map((el) => ({
    height: el.clientHeight, fontSize: parseFloat(getComputedStyle(el).fontSize),
  }));
  let hOverflow = null;
  if (side && !side.hidden) {
    for (const el of side.querySelectorAll('.trial-side-title, .trial-item, .trial-item-text, .trial-pill, .trial-more')) {
      if (el.scrollWidth > el.clientWidth + 1) { hOverflow = el.className || el.tagName; break; }
    }
  }
  const lastLine = log.querySelector('li:last-of-type');
  return {
    hidden: side ? side.hidden : null,
    side: box(side), log: box(log), toggle: box(toggle), state: box(state),
    lastLine: box(lastLine), firstNeeds, items, mores, clamps, hOverflow,
    innerW: window.innerWidth, innerH: window.innerHeight,
    docScrollW: document.documentElement.scrollWidth,
  };
})()`;

function assertLayout(layout, {handed, waiting}, size) {
  const where = `${size.name} handed=${handed} waiting=${waiting}`;
  const empty = handed === 0 && waiting === 0;
  assert.equal(layout.hidden, empty, `${where}: column hidden only when both lists are empty`);
  if (empty) {
    assert.equal(layout.side.width, 0, `${where}: no column box`);
    return;
  }
  assert.ok(layout.side.width > 0 && layout.side.height > 0, `${where}: column has a box`);
  assert.equal(layout.hOverflow, null, `${where}: nothing inside the column is wider than its box`);
  assert.ok(layout.docScrollW <= layout.innerW + 1, `${where}: no sideways scroll (${layout.docScrollW} > ${layout.innerW})`);
  // A phone may show fewer handed entries than three, to keep the first waiting item in view.
  const handedShown = layout.items.length - Math.min(3, waiting);
  if (size.width > 768) assert.equal(handedShown, Math.min(3, handed), `${where}: newest three handed entries`);
  else assert.ok(handedShown >= 0 && handedShown <= Math.min(3, handed), `${where}: at most three handed entries`);
  if (size.width <= 768 && waiting > 0) {
    assert.ok(layout.firstNeeds.top >= layout.side.top - 1 && layout.firstNeeds.bottom <= layout.side.bottom + 1
      && layout.firstNeeds.bottom <= layout.innerH, `${where}: the first waiting item is in view`);
  }
  // The "+N more" lines: handed extras first, then waiting extras.
  const expected = [];
  if (handed > handedShown) expected.push(`+${handed - handedShown} more`);
  if (waiting > 3) expected.push(`+${waiting - 3} more`);
  assert.deepEqual(layout.mores.map((m) => m.text), expected, `${where}: the more lines`);
  // Items stack without overlap.
  const sorted = [...layout.items].sort((a, b) => a.top - b.top);
  for (let i = 1; i < sorted.length; i++) {
    assert.ok(sorted[i].top >= sorted[i - 1].bottom - 1, `${where}: item ${i} overlaps the one above`);
  }
  // The state, the End button and the talk's newest line stay in view without scrolling.
  for (const [name, box] of [['state', layout.state], ['End button', layout.toggle], ['newest line', layout.lastLine]]) {
    assert.ok(box && box.top >= -1 && box.bottom <= layout.innerH + 1,
      `${where}: ${name} stays in view (${JSON.stringify(box)} vs ${layout.innerH})`);
  }
  // The log itself shows the whole newest line: a log squeezed by the column would clip it inside the window.
  assert.ok(layout.lastLine.top >= layout.log.top - 1 && layout.lastLine.bottom <= layout.log.bottom + 1,
    `${where}: newest line inside the log (${JSON.stringify(layout.lastLine)} vs ${JSON.stringify(layout.log)})`);
  // A waiting item's text is cut to two lines.
  for (const clamp of layout.clamps) {
    assert.ok(clamp.height <= clamp.fontSize * 3.2,
      `${where}: waiting text clamps to two lines (${clamp.height} vs ${clamp.fontSize})`);
  }
}

const sessions = () => [
  {id: TRIAL_SESSION, name: 'Trial', unread: false, messages: []},
  {id: HANDED_SESSION, name: 'Perf loading', unread: false, messages: []},
];

let profileDir = null;
let chrome = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'talk-side-chrome-'));
  chrome = await launchChrome(profileDir, '1920,955');
});
after(() => {
  if (chrome) stopChrome(chrome);
  fs.rmSync(profileDir, {recursive: true, force: true});
});

for (const size of SIZES) {
  test(`the side column lays out at ${size.name} with 0, 1, 3 and 7 entries in each list`, async () => {
    const server = await startServer({parts: renderTalkParts()});
    let targetId = null;
    try {
      let page;
      ({page, targetId} = await openTrialSide(chrome, server.base, size, sessions()));
      for (const handed of [0, 1, 3, 7]) {
        for (const waiting of [0, 1, 3, 7]) {
          await show(page, answer(handed, waiting));
          const layout = await page.evaluate(SIDE_LAYOUT);
          assertLayout(layout, {handed, waiting}, size);
        }
      }
      // Every entry long, not only the newest: the tallest column there is.
      await show(page, {
        handed: Array.from({length: 7}, (_, i) => handedItem(i, {title: LONG_TITLE, session_name: LONG_NAME})),
        waiting: Array.from({length: 7}, (_, i) => waitingItem(i, {text: LONG_TEXT, session_name: LONG_NAME})),
      });
      assertLayout(await page.evaluate(SIDE_LAYOUT), {handed: 7, waiting: 7}, size);
      // The fullest state is the screenshot the reviewer compares with the approved picture.
      await show(page, answer(3, 3));
      await saveProofScreenshot(page);
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
      await server.close();
    }
  });
}

// The trial screen up and listening. The talk's own looks stay unanswered: the fake's answer is two empty lists, which
// would draw over what the test shows.
async function openListeningTrial(chrome, base, size, initial = sessions()) {
  const opened = await openTrialSide(chrome, base, size, initial);
  await opened.page.evaluate(`(() => {
    const faked = window.fetch;
    window.fetch = (path, init) => String(path).endsWith('/api/voice/talk/trial/look')
      ? new Promise(() => {}) : faked(path, init);
    return true;
  })()`);
  await tapSelector(opened.page, '#talk-trial-toggle', size.touch);
  await until(() => opened.page.evaluate(`document.getElementById('talk-trial')?.dataset.key === 'listening'`),
    'the trial talk to listen', 60000);
  return opened;
}

test('a handed row opens its session and ends the talk, a waiting row its link in a new tab', async () => {
  const size = SIZES[0];
  const server = await startServer({parts: renderTalkParts()});
  let page = null;
  let targetId = null;
  try {
    ({page, targetId} = await openListeningTrial(chrome, server.base, size));
    const tabIds = async () => (await chrome.cdp.send('Target.getTargets')).targetInfos
      .filter((t) => t.type === 'page').map((t) => t.targetId);
    const tabsBefore = await tabIds();
    const targetsBefore = tabsBefore.length;
    await show(page, {
      handed: [handedItem(0, {title: 'Deploy the <img src=x onerror="window.__pwned = 2"> fix'})],
      waiting: [waitingItem(0), waitingItem(1, {link: 'javascript:window.__pwned = 1'})],
    });
    await until(() => page.evaluate(`document.querySelectorAll('#talk-trial-side .trial-item').length === 3`), 'the rows');

    // Markup in a title is text, never HTML.
    assert.equal(await page.evaluate(`document.querySelector('#talk-trial-side img')`), null, 'no injected element');
    assert.equal(await page.evaluate(`document.querySelector('#talk-trial-side .trial-item').textContent.includes('<img')`), true,
      'the markup shows as text');

    // A javascript: link draws no href and opens nothing.
    const badLink = await page.evaluate(`(() => {
      const rows = [...document.querySelectorAll('#talk-trial-side .trial-needs')];
      return rows.map((row) => row.getAttribute('href'));
    })()`);
    assert.ok(badLink[0].endsWith('/host-auth/item-0'), `the http(s) link is an address: ${badLink[0]}`);
    assert.equal(badLink[1], null, 'the javascript: link draws no href');

    // The waiting row's link opens in a new tab; the current page stays.
    await page.evaluate(`document.querySelectorAll('#talk-trial-side .trial-needs')[0].scrollIntoView({block: 'nearest'}); true`);
    await tapSelector(page, '#talk-trial-side .trial-needs', size.touch);
    await until(async () => (await tabIds()).length > targetsBefore, 'the link to open a new tab', 15000);
    for (const id of await tabIds()) {
      if (!tabsBefore.includes(id)) await chrome.cdp.send('Target.closeTarget', {targetId: id}).catch(() => {});
    }
    // closeTarget answers before the tab is gone, and the counts below must not include it.
    await until(async () => (await tabIds()).length === targetsBefore, 'the opened tab to close', 15000);
    assert.equal(await page.evaluate('window.__pwned'), undefined, 'the javascript: link opened nothing');

    // A "+N more" line opens nothing.
    await show(page, {handed: [], waiting: Array.from({length: 7}, (_, i) => waitingItem(i))});
    await until(() => page.evaluate(`document.querySelector('#talk-trial-side .trial-more')?.textContent === '+4 more'`), 'the more line');
    assert.equal(await page.evaluate(`document.querySelector('#talk-trial-side .trial-more').tagName`), 'P');
    const before = (await tabIds()).length;
    await tapSelector(page, '#talk-trial-side .trial-more', size.touch);
    await new Promise((resolve) => setTimeout(resolve, 400));
    assert.equal((await tabIds()).length, before, 'the more line opens nothing');

    // The handed row opens its session through the sidebar's path, which ends the talk.
    await show(page, {handed: [handedItem(0)], waiting: []});
    await tapSelector(page, '#talk-trial-side .trial-item', size.touch);
    await until(() => page.evaluate(`SESSION_ID === '${HANDED_SESSION}'`), 'the handed session to open', 30000);
    await until(() => page.evaluate(`document.getElementById('tab-talk').classList.contains('hidden')
      && !document.getElementById('talk-trial').classList.contains('running')`), 'the talk to end', 30000);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
    const rest = (await chrome.cdp.send('Target.getTargets')).targetInfos.filter((t) => t.type === 'page');
    for (const t of rest) {
      if (t.targetId !== targetId) await chrome.cdp.send('Target.closeTarget', {targetId: t.targetId}).catch(() => {});
    }
    await server.close();
  }
});

test('show keeps the scroll and the focus and draws nothing again for the same answer', async () => {
  const size = SIZES[5];
  const server = await startServer({parts: renderTalkParts()});
  let targetId = null;
  try {
    let page;
    ({page, targetId} = await openTrialSide(chrome, server.base, size, sessions()));
    const data = answer(3, 3);
    await show(page, data);
    const scroll = await page.evaluate(`(() => {
      const side = document.getElementById('talk-trial-side');
      side.scrollTop = side.scrollHeight;
      // Focusing scrolls the row into view, so the position to keep is read after it.
      side.querySelector('.trial-item').focus();
      side.scrollTop = side.scrollHeight;
      const top = side.scrollTop;
      side.querySelector('.trial-item').dataset.mark = 'kept';
      return top;
    })()`);
    // The same answer draws nothing: the marked node is still the drawn one.
    await show(page, data);
    assert.equal(await page.evaluate(`document.querySelector('#talk-trial-side .trial-item').dataset.mark`), 'kept',
      'an identical answer redraws nothing');
    // A changed answer redraws but keeps the scroll and the focus on the same row.
    const changed = answer(3, 3);
    changed.handed[1].title = 'A changed handed title';
    await show(page, changed);
    const kept = await page.evaluate(`(() => {
      const side = document.getElementById('talk-trial-side');
      const active = document.activeElement;
      return {
        scrollTop: side.scrollTop,
        mark: document.querySelector('#talk-trial-side .trial-item').dataset.mark || null,
        key: active && active.dataset ? active.dataset.sideKey : null,
        tag: active && active.tagName,
      };
    })()`);
    assert.equal(kept.mark, null, 'a changed answer redraws');
    assert.equal(kept.scrollTop, scroll, 'the scroll position is kept');
    assert.equal(kept.key, 'handed:session-handed', 'the focus lands on the same row');
    assert.equal(kept.tag, 'A', 'the focused row is the link');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
    await server.close();
  }
});

test('during a talk the look answers draw the column, a failed look keeps it, and ending the talk removes it',
  async () => {
    const size = SIZES[5];
    const server = await startServer({parts: renderTalkParts()});
    let targetId = null;
    try {
      let page;
      ({page, targetId} = await openTrialSide(chrome, server.base, size, sessions()));
      // The page's clock runs ahead on request, so the 15 s between looks pass at once.
      await page.evaluate(`(() => {
        const realNow = performance.now.bind(performance);
        window.__skew = 0;
        performance.now = () => realNow() + window.__skew;
        const faked = window.fetch;
        window.__look = {calls: 0, fail: false, data: ${JSON.stringify(answer(2, 1))}};
        window.fetch = async (path, init) => {
          if (!String(path).endsWith('/api/voice/talk/trial/look')) return faked(path, init);
          window.__look.calls += 1;
          if (window.__look.fail) return new Response('{"detail": "synthetic look failure"}', {status: 500});
          return new Response(JSON.stringify(window.__look.data), {status: 200});
        };
        return true;
      })()`);
      const rows = () => page.evaluate(`[...document.querySelectorAll('#talk-trial-side .trial-item strong')]
        .map((el) => el.textContent)`);
      const nextLook = async () => {
        const calls = await page.evaluate('window.__look.calls');
        await page.evaluate('window.__skew += 16000; true');
        await until(() => page.evaluate(`window.__look.calls > ${calls}`), 'the next look', 15000);
      };
      await tapSelector(page, '#talk-trial-toggle', size.touch);
      await until(async () => (await rows()).length === 3, 'the first answer to draw', 15000);

      await page.evaluate(`window.__look.data.handed[1].title = 'A later title'; true`);
      await nextLook();
      await until(async () => (await rows()).includes('A later title'), 'the changed answer to draw', 15000);

      await page.evaluate('window.__look.fail = true; true');
      await nextLook();
      await new Promise((resolve) => setTimeout(resolve, 500));
      assert.equal((await rows()).length, 3, 'a failed look keeps the column');

      await tapSelector(page, '#talk-trial-toggle', size.touch);
      await until(() => page.evaluate(`document.getElementById('talk-trial-side').hidden`), 'the column to go', 15000);
      assert.deepEqual(await rows(), []);
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
      await server.close();
    }
  });

test('a turn of the front that says it skips shows no line and plays nothing', async () => {
  const server = await startServer({parts: renderTalkParts()});
  let targetId = null;
  try {
    let page;
    ({page, targetId} = await openListeningTrial(chrome, server.base, SIZES[0]));
    const turn = (words) => page.evaluate(`(() => {
      const bytes = new Uint8Array(4800);
      window.__emit({serverContent: {modelTurn: {parts: [{inlineData: {data: btoa(String.fromCharCode(...bytes))}}]},
        outputTranscription: {text: ${JSON.stringify(words)}}}});
      window.__emit({serverContent: {turnComplete: true}});
      return true;
    })()`);
    const played = () => page.evaluate('window.__fake.playedAt.length');
    const talkLines = () => page.evaluate(
      `[...document.querySelectorAll('#talk-trial-log li.by-talk p')].map((p) => p.textContent)`);
    const before = {played: await played(), lines: await talkLines()};
    await turn('略过。');
    await turn('好，我这就去弄。');
    await until(async () => (await talkLines()).includes('好，我这就去弄。'), 'the answer to show', 15000);
    await frames(page);
    await saveProofScreenshot(page);
    assert.deepEqual(await talkLines(), [...before.lines, '好，我这就去弄。']);
    assert.equal(await played(), before.played + 1);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
    await server.close();
  }
});

test('on a phone three long entries in both lists keep the first waiting item, the newest line and End in view',
  async () => {
    const size = SIZES[5];
    const server = await startServer({parts: renderTalkParts()});
    let targetId = null;
    try {
      let page;
      // A talk under way, so the screen carries its whole footer.
      ({page, targetId} = await openListeningTrial(chrome, server.base, size));
      await page.evaluate(`(() => {
        const log = document.getElementById('talk-trial-log');
        log.scrollTop = log.scrollHeight;
        return true;
      })()`);
      await show(page, {
        handed: Array.from({length: 3}, (_, i) => handedItem(i, {title: LONG_TITLE, session_name: LONG_NAME})),
        waiting: Array.from({length: 3}, (_, i) => waitingItem(i, {text: LONG_TEXT, session_name: LONG_NAME})),
      });
      const layout = await page.evaluate(SIDE_LAYOUT);
      assertLayout(layout, {handed: 3, waiting: 3}, size);
      await saveProofScreenshot(page);
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
      await server.close();
    }
  });

// Two frames: the page has laid out, delivered its scroll events and its size observers.
const frames = (page) => page.evaluate(
  'new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve(true))))');
const LOG_POSITION = `(() => {
  const log = document.getElementById('talk-trial-log');
  return {top: log.scrollTop, fromEnd: log.scrollHeight - log.scrollTop - log.clientHeight};
})()`;
const turn = async (page, width, height) => {
  await page.send('Emulation.setDeviceMetricsOverride', {width, height, deviceScaleFactor: 1, mobile: true});
  await until(() => page.evaluate(`window.innerWidth === ${width}`), `the window at ${width}x${height}`, 15000);
  await frames(page);
};

test('a log at its newest line stays there when the styles land late and when the text grows', async () => {
  const size = SIZES[2];
  const server = await startServer({parts: renderTalkParts()});
  let targetId = null;
  try {
    let page;
    ({page, targetId} = await openTrialSide(chrome, server.base, size, sessions()));
    const styles = async (on) => {
      await page.evaluate(`document.querySelector('link[href*="talk-trial.css"]').disabled = ${!on}; true`);
      await frames(page);
    };
    const inView = async (what) => {
      await show(page, answer(0, 1));
      assertLayout(await page.evaluate(SIDE_LAYOUT), {handed: 0, waiting: 1}, size);
      assert.ok((await page.evaluate(LOG_POSITION)).fromEnd < 8, `the log is at its end ${what}`);
    };
    // Without its styles the log is no scroll box.
    await styles(false);
    await styles(true);
    await inView('after the styles land');
    await saveProofScreenshot(page);
    await page.evaluate(`document.getElementById('talk-trial-log').style.setProperty('--said', '44px'); true`);
    await frames(page);
    await inView('after the text grows');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
    await server.close();
  }
});

for (const reading of ['newest', 'older']) {
  test(`a turned phone keeps a log at its ${reading} lines there`, async () => {
    const size = SIZES[5];
    const server = await startServer({parts: renderTalkParts()});
    let targetId = null;
    try {
      let page;
      ({page, targetId} = await openListeningTrial(chrome, server.base, size));
      await page.evaluate(`(() => {
        const log = document.getElementById('talk-trial-log');
        log.scrollTop = ${reading === 'newest' ? 'log.scrollHeight' : '0'};
        return true;
      })()`);
      await frames(page);
      const check = async (what) => {
        const {top, fromEnd} = await page.evaluate(LOG_POSITION);
        if (reading === 'newest') assert.ok(fromEnd < 8, `${what}: the log is at its end (${fromEnd} px away)`);
        else assert.equal(top, 0, `${what}: the log stays where the reader put it`);
      };
      await turn(page, 830, 411);
      await saveProofScreenshot(page);
      await check('turned');
      await turn(page, size.width, size.height);
      await check('turned back');
      // A new line follows only a reader who is at the newest one.
      await page.evaluate(`(() => {
        const log = document.getElementById('talk-trial-log');
        window.talkTrialFollow.keep(() => log.append(log.lastElementChild.cloneNode(true)));
        return true;
      })()`);
      await check('after a new line');
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
      await server.close();
    }
  });
}

test('the answer to what he asked is told before the older news that was waiting', async () => {
  const server = await startServer({parts: renderTalkParts()});
  let targetId = null;
  try {
    let page;
    const initial = sessions();
    initial[0].messages.push({role: 'assistant', event_index: 1, content: 'TELL: 旧快递已退回。', answer: 'TELL: 旧快递已退回。',
      timestamp: new Date(Date.now() - 6 * 86400000).toISOString()});
    ({page, targetId} = await openListeningTrial(chrome, server.base, SIZES[0], initial));
    // The page's first read is over before anything arrives, so nothing counts as told by an earlier talk.
    await new Promise((resolve) => setTimeout(resolve, 2500));
    // He says something, and the front answers.
    await page.evaluate('window.__fake.micGain.value = 0.5; true');
    await new Promise((resolve) => setTimeout(resolve, 1000));
    await page.evaluate('window.__fake.micGain.value = 0; true');
    await until(() => page.evaluate(`document.querySelector('#talk-trial-log').textContent.includes('answer1')`),
      'his line to be answered', 20000);
    await page.evaluate(`(() => {
      // The fake front answers a result inside send(); the real service answers after the page has noted the handover.
      const socket = window.__fake.socket;
      const send = socket.send.bind(socket);
      socket.send = (data) => setTimeout(() => send(data), 100);
      const session = window.__fake.sessions.find((s) => s.id === '${TRIAL_SESSION}');
      const add = (message) => session.messages.push({...message, event_index: session.messages.length + 1});
      add({role: 'agent_message', content: 'Waiting on the user: a parcel'});
      add({role: 'assistant', content: 'TELL: 快递到了，在前台。', answer: 'TELL: 快递到了，在前台。', timestamp: 'news'});
      add({role: 'separator'});
      add({role: 'user', input_mode: 'talk', content: 'User: 绿植浇了吗', request_id: 'line'});
      add({role: 'assistant', content: 'TELL: 绿植已经浇过了。', answer: 'TELL: 绿植已经浇过了。', timestamp: 'answer'});
      add({role: 'separator'});
      return true;
    })()`);
    const told = () => page.evaluate(`[...document.querySelectorAll('#talk-trial-log li.by-talk p')]
      .map((p) => p.textContent).filter((text) => /快递|绿植/.test(text))`);
    await until(async () => (await told()).join('').match(/快递到了/) && (await told()).join('').match(/绿植/),
      'both texts to be told', 60000);
    await saveProofScreenshot(page);
    assert.deepEqual(await told(), ['绿植已经浇过了。', '快递到了，在前台。']);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
    await server.close();
  }
});

test('an answer that becomes ready before a noise is still told after the reply', async () => {
  const server = await startServer({parts: renderTalkParts()});
  let targetId = null;
  try {
    let page;
    ({page, targetId} = await openListeningTrial(chrome, server.base, SIZES[0]));
    const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
    // The page's first read is over before anything arrives, so nothing counts as told by an earlier talk.
    await pause(2500);
    // The reply comes late enough for the answer and the noise to fall before it.
    await page.evaluate(`(() => {
      const socket = window.__fake.socket;
      const send = socket.send.bind(socket);
      socket.send = (data) => JSON.parse(data).realtimeInput?.text ? setTimeout(() => send(data), 100) : send(data);
      window.__fake.front.delayMs = 6000;
      window.__fake.micGain.value = 0.5;
      return true;
    })()`);
    await pause(1000);
    await page.evaluate('window.__fake.micGain.value = 0; true');
    const lines = () => page.evaluate(
      `[...document.querySelectorAll('#talk-trial-log li p')].map((p) => p.textContent.trim())`);
    await until(async () => (await lines()).includes('part1'), 'the words to be transcribed', 15000);
    await page.evaluate(`(() => {
      const session = window.__fake.sessions.find((s) => s.id === '${TRIAL_SESSION}');
      const add = (message) => session.messages.push({...message, event_index: session.messages.length + 1});
      add({role: 'user', input_mode: 'talk', content: 'User: 绿植浇了吗', request_id: 'line'});
      add({role: 'assistant', content: 'TELL: 绿植已经浇过了。', answer: 'TELL: 绿植已经浇过了。', timestamp: 'answer'});
      add({role: 'separator'});
      return true;
    })()`);
    await pause(1500);
    await page.evaluate('window.__noise(300); true');
    await until(async () => (await lines()).includes('绿植已经浇过了。'), 'the answer to be told', 30000);
    await frames(page);
    await saveProofScreenshot(page);
    const all = await lines();
    assert.ok(all.indexOf('answer1') < all.indexOf('绿植已经浇过了。'), `told after the reply: ${all}`);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
    await server.close();
  }
});
