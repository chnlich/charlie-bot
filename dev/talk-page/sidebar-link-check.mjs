// ---------------------------------------------------------------------------
// The chat page's sidebar Talk link, in a headless Chrome, against a running CharlieBot server on a synthetic home.
// The link sits left of the Workspace-Threads-Later-Archive tab row. A tap on it is a link: it leaves the selected
// filter and the session list as they were, and it opens the talk page with ?from=sidebar, which starts by itself
// when the microphone is allowed and the parked test is confirmed. The talk page's voice endpoint, socket and
// microphone are the fakes of fake-voice.js, so no model call is made.
//
// Usage: TALK_ACCESS_KEY=<the server home's access key> [TALK_CHECK_SIZE=WxH] [TALK_CHECK_TOUCH=0|1] \
//   [CHARLIEBOT_TEST_CHROME_BIN=<chrome>] node dev/talk-page/sidebar-link-check.mjs <server-base-url> <out-dir>
// Exit 0 when every check passes. Results go to <out-dir>/sidebar-link-results-<W>x<H>.json; screenshots to <out-dir>.
// ---------------------------------------------------------------------------
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';

const require = createRequire(import.meta.url);
const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const {launchChrome, stopChrome} = require(path.join(repo, 'web/tests/lib/browser_driver.js'));
const {Page} = await import(path.join(repo, 'dev/poor-network/chrome.mjs'));
const FAKE = require('./fake-voice.js');

const [base, outDir] = process.argv.slice(2);
if (!base || !outDir) throw new Error('usage: sidebar-link-check.mjs <server-base-url> <out-dir>');
const ACCESS_KEY = process.env.TALK_ACCESS_KEY;
if (!ACCESS_KEY) throw new Error('TALK_ACCESS_KEY must hold the access key of the server home');
fs.mkdirSync(outDir, {recursive: true});

const [VIEW_W, VIEW_H] = (process.env.TALK_CHECK_SIZE || '411x830').split('x').map(Number);
const VIEW = {width: VIEW_W, height: VIEW_H};
const TOUCH = (process.env.TALK_CHECK_TOUCH ?? '1') === '1';
// A phone-width tab row is checked with the drawer open, the way a phone reader meets it.
const DRAWER = TOUCH && VIEW.width <= 768;
// The sidebar's width in px when a run sets it: the drag range's narrow end is 310 px.
const SIDEBAR_WIDTH = process.env.TALK_CHECK_SIDEBAR_WIDTH ? Number(process.env.TALK_CHECK_SIDEBAR_WIDTH) : null;
const checks = [];
const shots = [];
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const OLD = '2026-12-16T08:00:00.000Z';

function check(name, ok, detail = '') {
  checks.push({name, ok: Boolean(ok), detail});
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? ` (${detail})` : ''}`);
}

// A poll that lands while the tap's navigation replaces the document is read again on the next turn.
async function waitFor(page, expression, what, ms = 20000) {
  const deadline = Date.now() + ms;
  for (;;) {
    try {
      if (await page.evaluate(expression)) return;
    } catch (error) {
      if (!String(error.message).includes('navigated or closed')) throw error;
    }
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await sleep(100);
  }
}

async function shot(page, name) {
  const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
  const file = path.join(outDir, `${name}-${VIEW.width}x${VIEW.height}.png`);
  fs.writeFileSync(file, Buffer.from(data, 'base64'));
  shots.push(name);
}

async function clickSelector(page, selector) {
  const at = await page.evaluate(`(() => {
    const r = document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect();
    return {x: r.x + r.width / 2, y: r.y + r.height / 2};
  })()`);
  const press = {x: at.x, y: at.y, button: 'left', clickCount: 1};
  await page.send('Input.dispatchMouseEvent', {type: 'mouseMoved', x: at.x, y: at.y, button: 'none', buttons: 0});
  await page.send('Input.dispatchMouseEvent', {...press, type: 'mousePressed', buttons: 1});
  await page.send('Input.dispatchMouseEvent', {...press, type: 'mouseReleased', buttons: 0});
}

// The pill of the selected filter, by id ('' when none is selected).
const SELECTED_PILL = `(() => {
  const pill = [...document.querySelectorAll('#sidebar-filter-pills button')]
    .find((b) => b.classList.contains('bg-blue-600/20'));
  return pill ? pill.id : '';
})()`;

// The chat page has its tab row when the Talk link and the three or more pills are in the document.
const TAB_ROW_READY = `document.getElementById('sidebar-talk')
  && document.querySelectorAll('#sidebar-filter-pills button').length >= 3`;

// The talk page's seed: a chief picker with two sessions, as browser-check.mjs sets it. The fakes install on /talk
// only, so the chat page keeps its own WebSocket.
function talkSeed() {
  const sessions = [
    {id: 'chief-1', name: 'Chief', unread: false,
      messages: [{event_index: 1, role: 'user', content: 'Morning.', timestamp: OLD}]},
    {id: 'bench-1', name: 'Benchmark', unread: false,
      messages: [{event_index: 1, role: 'web_reply', content: 'Earlier run finished.', timestamp: OLD}]},
  ];
  return `if (location.pathname === '/talk') {
    ${FAKE}
    window.__fake.sessions = ${JSON.stringify(sessions)}; window.__fake.tokenFails = 0;
  }`;
}

const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'sidebar-link-check-'));
let chrome = null;
try {
  chrome = await launchChrome(profileDir, `${VIEW.width},${VIEW.height}`);
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(chrome.cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Network.setCookie', {name: 'charliebot_access_key', value: ACCESS_KEY, url: base});
  await page.send('Emulation.setDeviceMetricsOverride', {...VIEW, deviceScaleFactor: 1, mobile: TOUCH});
  await page.send('Emulation.setTouchEmulationEnabled', {enabled: TOUCH});
  await page.send('Page.addScriptToEvaluateOnNewDocument', {source: talkSeed()});
  // The page's fetch wrapper reads the key from localStorage (config.js); the cookie serves navigations only.
  await page.send('Page.navigate', {url: `${base}/`});
  await sleep(500);
  await page.evaluate(`localStorage.setItem('charliebot_access_key', ${JSON.stringify(ACCESS_KEY)}); true`);

  // The chat page: the link is the first item of the tab row, left of the pills, and it is a link.
  await page.send('Page.navigate', {url: `${base}/`});
  await waitFor(page, TAB_ROW_READY, 'the chat page tab row');
  if (SIDEBAR_WIDTH) await page.evaluate(`document.getElementById('sidebar').style.width = '${SIDEBAR_WIDTH}px'; true`);
  if (DRAWER) {
    await page.evaluate(`toggleMobileSidebar(); true`);
    await waitFor(page, `document.getElementById('sidebar').classList.contains('open')`, 'the drawer to open');
    await sleep(300);
  }
  const layout = await page.evaluate(`(() => {
    const row = document.getElementById('sidebar-tab-row').getBoundingClientRect();
    const talk = document.getElementById('sidebar-talk');
    const talkRect = talk.getBoundingClientRect();
    const word = talk.querySelector('.sidebar-talk-word');
    const pills = [...document.querySelectorAll('#sidebar-filter-pills button')].map((b) => b.getBoundingClientRect());
    const pillsTop = Math.min(...pills.map((r) => r.top));
    const pillsBottom = Math.max(...pills.map((r) => r.bottom));
    const pillsLeft = Math.min(...pills.map((r) => r.left));
    const pillsRight = Math.max(...pills.map((r) => r.right));
    const sidebarRect = document.getElementById('sidebar').getBoundingClientRect();
    const tabRow = document.getElementById('sidebar-tab-row');
    return {
      sidebarWidth: Math.round(sidebarRect.width),
      rowWidth: Math.round(row.width),
      rowOverflow: tabRow.scrollWidth - tabRow.clientWidth,
      talkWordShown: getComputedStyle(word).display !== 'none',
      talkTop: Math.round(talkRect.top), talkBottom: Math.round(talkRect.bottom),
      talkLeft: Math.round(talkRect.left), talkRight: Math.round(talkRect.right),
      talkHref: talk.getAttribute('href'), talkLabel: talk.getAttribute('aria-label'),
      talkIsLink: talk.tagName === 'A',
      talkInsidePills: document.getElementById('sidebar-filter-pills').contains(talk),
      talkBeforePills: talk.compareDocumentPosition(document.getElementById('sidebar-filter-pills'))
        === Node.DOCUMENT_POSITION_FOLLOWING,
      talkFirstPill: pills.length > 0 && talkRect.right <= pillsLeft,
      pillLabels: [...document.querySelectorAll('#sidebar-filter-pills button')].map((b) => b.textContent.trim()),
      pillsOneLine: pills.every((r) => Math.abs(r.top - pillsTop) < 2) && pillsBottom - pillsTop < 40,
      talkOneLine: Math.abs((talkRect.top + talkRect.bottom) / 2 - (pillsTop + pillsBottom) / 2) < 4,
      pillsRight: Math.round(pillsRight), pillsLeft: Math.round(pillsLeft),
      rowRight: Math.round(row.right),
      pillsSpan: Math.round(pillsRight - pillsLeft),
      talkFullWidth: (() => {
        const shown = word.style.display;
        word.style.display = 'inline';
        const width = talk.getBoundingClientRect().width;
        word.style.display = shown;
        return Math.round(width);
      })(),
      talkIconWidth: Math.round(talkRect.width),
      pillsFit: pillsRight <= row.right + 0.5,
      talkClear: talkRect.right <= pillsLeft,
    };
  })()`);
  console.log(JSON.stringify(layout));
  check('the Talk link is the first item of the tab row, outside the filter pills',
    layout.talkIsLink && layout.talkBeforePills && !layout.talkInsidePills && layout.talkFirstPill,
    `labels ${layout.pillLabels.join(', ')}`);
  check('the Talk link points at the talk page with the sidebar tap source', layout.talkHref === '/talk?from=sidebar',
    layout.talkHref);
  check('the Talk link has the accessible name Talk', layout.talkLabel === 'Talk', layout.talkLabel);
  check('the tab row stays on one line: pills and Talk share a line', layout.pillsOneLine && layout.talkOneLine,
    `talk ${layout.talkTop}-${layout.talkBottom}`);
  check('the tab row does not overflow its width', layout.rowOverflow <= 0, `overflow ${layout.rowOverflow}px`);
  check('the pills and the Talk link fit the row side by side', layout.pillsFit && layout.talkClear,
    `pills ${layout.pillsLeft}-${layout.pillsRight}, row right ${layout.rowRight}`);
  check('the Talk link stays inside the sidebar', layout.talkRight <= layout.sidebarWidth + 1 && layout.talkLeft >= 0,
    `${layout.talkLeft}-${layout.talkRight} of ${layout.sidebarWidth}`);
  await shot(page, DRAWER ? 'drawer' : 'sidebar');

  // A tap on the link is not a filter: the selected pill and the list stay as they were. The check holds the
  // navigation, so the chat page stays for the reading that follows.
  await clickSelector(page, '#filter-threads');
  await waitFor(page, `${SELECTED_PILL} === 'filter-threads'`, 'the Threads pill to select');
  const before = await page.evaluate(`({search: location.search, selected: ${SELECTED_PILL},
    listRows: document.getElementById('session-list').children.length})`);
  await page.evaluate(`(() => {
    window.__talkTaps = 0;
    document.getElementById('sidebar-talk').addEventListener('click', (event) => {
      window.__talkTaps += 1;
      event.preventDefault();
    }, {capture: true, once: true});
    return true;
  })()`);
  await clickSelector(page, '#sidebar-talk');
  await waitFor(page, `window.__talkTaps === 1`, 'the tap on the Talk link');
  const after = await page.evaluate(`({search: location.search, selected: ${SELECTED_PILL},
    listRows: document.getElementById('session-list').children.length})`);
  check('a tap on Talk leaves the selected filter as it was',
    after.selected === before.selected && after.selected === 'filter-threads',
    `${before.selected} -> ${after.selected}`);
  check('a tap on Talk changes no list or URL state',
    after.search === before.search && after.listRows === before.listRows,
    `search ${JSON.stringify(after.search)}, rows ${before.listRows} -> ${after.listRows}`);

  // The real tap: the browser follows the link to the talk page, which starts by itself when the microphone is
  // allowed and the parked test is confirmed.
  // A user who has started the talk before has its chief and the parked test stored; the tap then starts by itself.
  await page.evaluate(`localStorage.setItem('charliebot-talk-parked-confirmed', '1');
    localStorage.setItem('charliebot-talk-chief', 'chief-1'); true`);
  await page.send('Page.navigate', {url: `${base}/`});
  await waitFor(page, TAB_ROW_READY, 'the chat page again');
  if (DRAWER) {
    await page.evaluate(`toggleMobileSidebar(); true`);
    await waitFor(page, `document.getElementById('sidebar').classList.contains('open')`, 'the drawer to open again');
    await sleep(300);
  }
  await clickSelector(page, '#sidebar-talk');
  await waitFor(page, `location.pathname === '/talk' && location.search === '?from=sidebar'`,
    'the talk page after the tap');
  await waitFor(page, `window.__fake && window.__fake.socket !== null
    && window.__fake.sent.some((f) => f.event_type === 'interaction.connect')`,
    'the talk page to open its live socket');
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);
  await waitFor(page, `document.getElementById('talk-state').dataset.key === 'listening'`, 'the listening state');
  check('the talk page is ready to listen after the tap, with no model call', await page.evaluate(
    `document.getElementById('talk-state').dataset.key === 'listening' && window.__fake.tokens === 1`));
  await sleep(300);
  await shot(page, 'talk-ready');

  await page.send('Page.navigate', {url: 'about:blank'});
} finally {
  if (chrome) await stopChrome(chrome);
  fs.rmSync(profileDir, {recursive: true, force: true});
}
const failed = checks.filter((c) => !c.ok);
fs.writeFileSync(path.join(outDir, `sidebar-link-results-${VIEW.width}x${VIEW.height}.json`),
  JSON.stringify({base, view: VIEW, touch: TOUCH, drawer: DRAWER, shots, checks}, null, 2));
console.log(`${checks.length - failed.length} of ${checks.length} checks passed; screenshots: ${shots.join(', ')}`);
process.exit(failed.length ? 1 : 0);
