// The side question pane in a headless Chrome: the quote taken from a selection, the draft it keeps, the refused and
// cache-miss states, the full-window form, and the page pane and this pane taking each other's place.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {readPackageStatic, readStatic} = require('./lib/static_sources');
const {until} = require('./session_page_fixture');

const WAIT_MS = 30000;
const ANSWERS = {
  hit: [200, {answer: 'Reading the **files**.', cost_usd: 0.08, cache_hit: true,
    usage: {cache_read: 192602, cache_write: 3400, input: 7, output: 90}}],
  miss: [200, {answer: 'Cold.', cost_usd: null, cache_hit: false,
    usage: {cache_read: 0, cache_write: 5000, input: 7, output: 9}}],
  unsplit: [200, {answer: 'Running.', cost_usd: null, cache_hit: null, usage: null}],
  cold: [409, {reason: 'cache_expired', detail: 'Its cache has expired.'}],
};

const script = (name, source) => `<script>/* ${name} */\n${source}\n</script>`;

function pageHtml({viewRow}) {
  const stubs = `
    let SESSION_ID = 'synthetic';
    globalThis.ACTIVE_BACKEND_ID = 'forkable';
    const getActiveSessionBackend = () => globalThis.ACTIVE_SESSION_BACKEND;
    const isPoolBackend = (id) => id === 'mixed';
    const SIDE_QUESTION_OPTIONS = ['forkable'];
    const cbIcon = () => '';
    const showToast = () => {};
    const renderProseMarkdown = (text) => '<p>' + text + '</p>';
    const postProcessRenderedMessages = () => {};
    const autoResize = () => {};
    const saveDraft = () => {};
    loadPageStyles = () => Promise.resolve();
    loadPageScripts = () => Promise.resolve();`;
  const errors = `globalThis.pageErrors = []; addEventListener('error', (event) => pageErrors.push(event.message));`;
  const row = '<div id="chat-view-toggle"><button data-chat-view-option="status">Status</button></div>';
  return '<!doctype html><meta charset="utf-8"><style>body{margin:0;display:flex;height:100vh}'
    + 'main{flex:1;min-width:0}.hidden{display:none}#resize-handle,#sidebar{width:0}</style>'
    + '<style>' + readPackageStatic('features', 'side_question', 'side-question.css') + '</style>'
    + '<div id="sidebar" style="width:0px"></div><div id="resize-handle"></div>'
    + '<main>' + (viewRow ? row : '')
    + '<div id="messages"><div class="prose-msg"><p>The cache expires after one hour.</p></div></div>'
    + '<textarea id="msg-input"></textarea></main>'
    + script('errors', errors)
    + script('artifact-link', readStatic('artifact-link.js'))
    + script('utils', readStatic('utils.js'))
    + script('stubs', stubs)
    + script('open', readPackageStatic('features', 'side_question', 'side-question-open.js'))
    + script('pane', readPackageStatic('features', 'side_question', 'side-question.js'))
    + script('side-pane-open', readStatic('side-pane-open.js'))
    + script('side-pane', readStatic('side-pane.js'))
    + script('release-update', readStatic('release-update.js'));
}

let server = null;
let chrome = null;
let profileDir = null;
let nextAnswer = 'hit';
const asked = [];
// A test that sets holdAnswer keeps the next answer back until it calls sendHeldAnswer.
let holdAnswer = false;
let sendHeldAnswer = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'side-question-'));
  // A mouse: the page pane opens only where a pointer hovers, which headless Chrome does not report by itself.
  chrome = await launchChrome(profileDir, '1920,955',
    ['--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4']);
  server = http.createServer((req, res) => {
    if (req.method === 'POST') {
      let body = '';
      req.on('data', (chunk) => { body += chunk; });
      req.on('end', () => {
        asked.push(JSON.parse(body));
        const [status, data] = ANSWERS[nextAnswer];
        const answer = () => {
          res.writeHead(status, {'Content-Type': 'application/json'});
          res.end(JSON.stringify(data));
        };
        if (holdAnswer) sendHeldAnswer = answer;
        else answer();
      });
      return;
    }
    res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
    res.end(pageHtml({viewRow: req.url !== '/welcome'}));
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
});

after(async () => {
  if (chrome !== null) await stopChrome(chrome);
  if (server !== null) {
    server.closeAllConnections();
    server.close();
  }
  if (profileDir !== null) fs.rmSync(profileDir, {recursive: true, force: true});
});

async function withPage(size, run, path = '/') {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  try {
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await page.send('Emulation.setDeviceMetricsOverride', {...size, deviceScaleFactor: 1, mobile: false});
    await page.send('Page.navigate', {url: `http://127.0.0.1:${server.address().port}${path}`});
    await until(() => page.evaluate('typeof globalThis.showSidePane === "function"'), 'the page scripts', WAIT_MS);
    await run(page);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
}

const PANE = `document.getElementById('side-question')`;

async function ask(page, question) {
  await page.evaluate(`(() => { const input = ${PANE}.querySelector('textarea');
    input.value = ${JSON.stringify(question)}; ${PANE}.querySelector('form').requestSubmit(); })()`);
  await until(() => page.evaluate(`${PANE}.querySelector('.sq-working') === null`), 'the answer', WAIT_MS);
}

test('a page without the view row loads with no error and no Ask aside button', async () => {
  await withPage({width: 1920, height: 955}, async (page) => {
    await saveProofScreenshot(page);
    assert.deepEqual(await page.evaluate('pageErrors'), []);
    assert.equal(await page.evaluate(`document.getElementById('ask-aside')`), null);
  }, '/welcome');
});

test('both Ask aside buttons follow the current member of a mixed pool', async () => {
  await withPage({width: 1920, height: 955}, async (page) => {
    const buttons = (member) => page.evaluate(`(() => {
      globalThis.ACTIVE_SESSION_BACKEND = 'mixed';
      globalThis.ACTIVE_BACKEND_ID = 'mixed';
      globalThis.ACTIVE_POOL_MEMBER = ${JSON.stringify(member)};
      syncAskAside();
      return ['ask-aside', 'ask-aside-selection'].map(id => document.getElementById(id).offsetWidth > 0);
    })()`);
    // The row button stays for a manager session; the label says it cannot be used.
    const first = await buttons(null);
    await saveProofScreenshot(page);
    assert.deepEqual(first, [true, false]);
    await page.evaluate("getSelection().selectAllChildren(document.querySelector('.prose-msg'))");
    assert.deepEqual(await buttons('forkable'), [true, true]);
    assert.deepEqual(await buttons('other'), [true, false]);
    // A model that cannot fork leaves the button in place, disabled, with the reason as visible text.
    const row = () => page.evaluate(`(({disabled, textContent}) => [disabled, textContent])(
      document.getElementById('ask-aside'))`);
    const [disabled, text] = await row();
    assert.equal(disabled, true);
    assert.match(text, /not on this model/);
    assert.deepEqual(await buttons('forkable'), [true, true]);
    assert.deepEqual(await row(), [false, 'Ask aside']);
    assert.deepEqual(await buttons(null), [true, false]);
  });
});

test('a selection becomes the quote, and the answer joins the draft without sending', async () => {
  await withPage({width: 1920, height: 955}, async (page) => {
    nextAnswer = 'hit';
    await page.evaluate(`(() => {
      document.getElementById('msg-input').value = 'my draft';
      const text = document.querySelector('.prose-msg p').firstChild;
      const range = document.createRange();
      range.setStart(text, 4);
      range.setEnd(text, 9);
      getSelection().removeAllRanges();
      getSelection().addRange(range);
    })()`);
    await until(() => page.evaluate(`!document.getElementById('ask-aside-selection').classList.contains('hidden')`),
      'the selection button', WAIT_MS);
    await page.evaluate(`document.getElementById('ask-aside-selection').click()`);
    await until(() => page.evaluate(`${PANE} !== null`), 'the pane', WAIT_MS);
    assert.equal(await page.evaluate(`${PANE}.classList.contains('full')`), false);
    holdAnswer = true;
    const answered = ask(page, 'why?');
    await until(() => sendHeldAnswer !== null, 'the question at the server', WAIT_MS);
    assert.equal(await page.evaluate('composerUpdateWouldLoseState()'), true, 'a waiting question holds the switch');
    holdAnswer = false;
    sendHeldAnswer();
    await answered;
    assert.equal(await page.evaluate('composerUpdateWouldLoseState()'), false);
    assert.equal(asked.at(-1).quote, 'cache');
    assert.match(await page.evaluate(`${PANE}.querySelector('.sq-usage span').textContent`),
      /192,602 from cache · 3,407 new · \$0\.08 · \d+ s/);
    await saveProofScreenshot(page);

    await page.evaluate(`${PANE}.querySelector('.sq-usage button').click()`);
    assert.equal(await page.evaluate(`document.getElementById('msg-input').value`),
      'my draft\n\n> cache\n\nQ: why?\n\nA: Reading the **files**.');
    assert.equal(await page.evaluate(`document.activeElement.id`), 'msg-input');
    assert.equal(asked.length, 1);
  });
});

test('a refusal offers the question, and a cache miss is marked', async () => {
  await withPage({width: 1920, height: 955}, async (page) => {
    await page.evaluate(`document.getElementById('ask-aside').click()`);
    await until(() => page.evaluate(`${PANE} !== null`), 'the pane', WAIT_MS);
    nextAnswer = 'cold';
    await ask(page, 'status?');
    assert.equal(await page.evaluate(`${PANE}.querySelector('.sq-notice p').textContent`), 'Its cache has expired.');
    // A refused question stays in the pane's box, and no question bubble claims it was asked.
    assert.equal(await page.evaluate(`${PANE}.querySelector('textarea').value`), 'status?');
    assert.equal(await page.evaluate(`${PANE}.querySelector('.sq-question')`), null);
    await page.evaluate(`${PANE}.querySelector('.sq-notice button').click()`);
    assert.equal(await page.evaluate(`document.getElementById('msg-input').value`), 'Q: status?');
    nextAnswer = 'miss';
    await ask(page, 'again?');
    assert.equal(await page.evaluate(`${PANE}.querySelector('.sq-usage span').classList.contains('sq-miss')`), true);
    assert.deepEqual(asked.at(-1).earlier, []);
    // Tokens that could not be separated show no number and no cost.
    nextAnswer = 'unsplit';
    await ask(page, 'and now?');
    const last = `[...${PANE}.querySelectorAll('.sq-usage span')].at(-1)`;
    assert.doesNotMatch(await page.evaluate(`${last}.textContent`), /\d|\$/);
    assert.equal(await page.evaluate(`${last}.classList.contains('sq-miss')`), false);
  });
});

test('a narrow window gives the pane the whole window, and leaving for the message box keeps the question in flight',
  async () => {
    await withPage({width: 954, height: 730}, async (page) => {
      await page.evaluate(`document.getElementById('ask-aside').click()`);
      await until(() => page.evaluate(`${PANE} !== null`), 'the pane', WAIT_MS);
      assert.equal(await page.evaluate(`${PANE}.getBoundingClientRect().width`), 954);
      nextAnswer = 'hit';
      await ask(page, 'first?');
      holdAnswer = true;
      sendHeldAnswer = null;
      const second = ask(page, 'second?');
      await until(() => sendHeldAnswer !== null, 'the question at the server', WAIT_MS);
      await page.evaluate(`${PANE}.querySelector('.sq-usage button').click()`);
      assert.equal(await page.evaluate(`${PANE}.offsetWidth`), 0, 'the message box is uncovered');
      holdAnswer = false;
      sendHeldAnswer();
      await second;
      await page.evaluate(`document.getElementById('ask-aside').click()`);
      await until(() => page.evaluate(`${PANE}.offsetWidth === 954`), 'the pane again', WAIT_MS);
      assert.equal(await page.evaluate(`${PANE}.querySelectorAll('.sq-usage').length`), 2);
    });
  });

test('the page pane and this pane take each other\'s place', async () => {
  await withPage({width: 1920, height: 955}, async (page) => {
    const open = async () => {
      await page.evaluate(`document.getElementById('ask-aside').click()`);
      await until(() => page.evaluate(`${PANE} !== null`), 'the pane', WAIT_MS);
    };
    await open();
    await page.evaluate(`showSidePane(SidePane.sidePaneTarget('/absolute_filepath/s/artifacts/a.html'), SESSION_ID)`);
    assert.equal(await page.evaluate(`${PANE} === null && document.getElementById('side-pane') !== null`), true);
    await open();
    assert.equal(await page.evaluate(`document.getElementById('side-pane') === null`), true);
  });
});
