// ---------------------------------------------------------------------------
// The comment box's Ask now on an artifact page, in a headless Chrome against a stub of the two page-ask routes. One
// page load serves the tests, which run in order: a question that outlives its closed box and ends in an answer with
// its lookups; a failure, an empty question and a second question; a server that forgot the question, and a reload.
// Later tests run two questions on one passage at once.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. CHARLIEBOT_ASK_SHOTS names a directory: the last test
// then saves each state of the box and the marks there at every size of dev/window-sizes.json.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {iconTableScript, ARTIFACT_COMMENTS_PARTS} = require('./lib/static_sources');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');

const WEB_DIR = path.join(__dirname, '..');
const SHOTS_DIR = process.env.CHARLIEBOT_ASK_SHOTS;
const PAGE_PATH = '/sessions/owner-session/artifacts/recipes.html';
const ASK_PATH = '/api/artifacts/page-ask';
const SOURCE_PATH = '/absolute_filepath/srv/recipes/amounts.yaml';
const SOURCE_LINES = Array.from({length: 200}, (_, i) => `cup_${i + 1}: ${'spoon '.repeat(i % 9 === 0 ? 30 : 1)}`);
// The page the file server builds for `?view=lines`, from the template that it includes.
const LINES_TEMPLATE = path.join(WEB_DIR, '..', 'rust', 'crates', 'features', 'files', 'src', 'lines_page.html');
// An HTML page of sources, one sentence to a screenful and more apart.
const NOTES_PATH = '/absolute_filepath/srv/recipes/notes.html';
const NOTES = ['Whisk the batter until smooth.', 'Sift the flour, then add the sugar.',
  'Use a self-raising flour for scones.', '蛋糕出炉以后，要放在架子上晾凉。'];
const NEXT_VERSION_PATH = '/sessions/owner-session/artifacts/recipes_v2.html';
// A page whose name gets option buttons.
const FORK_PATH = '/sessions/owner-session/artifacts/waiting_bread.html';
const PASSAGE = '食谱站的面包页和蛋糕页共用一个用量格式化函数。比如半杯牛奶，编辑只要填入数字和单位，两个页面都会显示成「½ 杯牛奶」。';
const ANSWER = '林小麦在 2025-04-03 给面包页加了这个函数（[提交 8ad47cf]'
  + '(https://code.example.org/flour/recipes/commit/8ad47cf)）。她把蛋糕页也接上后，周青梨对照两页的配料表，'
  + '确认半杯牛奶的写法一致，才在 04-09 把这条分支合进主分支'
  + '（[PR #47](https://code.example.org/flour/recipes/pull/47)）。'
  + '<img src=x onerror="window.__ran=1"><script>window.__ran=1</script> ![pixel][r]\n\n[r]: /pixel.png';
const FILE = {text: 'reading amounts.js', href: '/absolute_filepath/srv/recipes/lib/amounts.js'};
const SHORT_LOOKUPS = [FILE, {text: 'reading the history of amounts.js'}];
const LONG_LOOKUPS = [...SHORT_LOOKUPS, {text: 'searching the code'}, {text: 'reading the session’s messages'},
  {text: 'linear BAKE-482'}, {text: 'reading chocolate_cake_ingredients.js'}];

// The stub's answers: what a read of a question returns, the ids it knows, and the questions it was asked.
// `reads` answers one id apart from `read`, and `refusal` refuses the next question as a full server does.
const stub = {read: null, reads: {}, forgotten: new Set(), asked: [], broken: null, records: [], open: [], refusal: null,
  sent: [], reply: {status: 'accepted'}, down: null, edit: (html) => html};
let server = null;
let base = null;
let chrome = null;
let page = null;
let profileDir = null;

function pageHtml() {
  const scripts = ['/static/js/icons.js', '/static/js/chat/pending-send.js', '/static/js/comment_post.js',
    '/static/js/reply_shortcuts.js', '/static/features/artifacts/fork-counts.js',
    ...ARTIFACT_COMMENTS_PARTS.map((name) => `/static/features/artifacts/${name}`)];
  return '<!DOCTYPE html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width">'
    + '<style>body{font:16px/1.7 sans-serif;margin:0 auto;max-width:720px;padding:16px}</style></head><body>'
    + '<h2>食谱里的用量</h2><p>这页介绍食谱站怎样把配料表里的小数换成常见的分数。</p>'
    + `<p id="passage">${PASSAGE}</p><p>下一步是让饼干页也用这个函数。</p>`
    + '<script>window.__cbcServerSessionId="owner-session";</script>'
    + `<script>${iconTableScript()}</script>`
    + scripts.map((src) => `<script src="${src}"></script>`).join('') + '</body></html>';
}

function serve() {
  const html = pageHtml();
  const send = (res, status, type, body) => {
    res.writeHead(status, {'Content-Type': type});
    res.end(body);
  };
  const json = (res, status, body) => send(res, status, 'application/json', JSON.stringify(body));
  server = http.createServer((req, res) => {
    const pathname = new URL(req.url, 'http://127.0.0.1').pathname;
    if (req.method === 'POST' && pathname === ASK_PATH) {
      let body = '';
      req.on('data', (chunk) => { body += chunk; });
      req.on('end', () => {
        if (stub.refusal) {
          const detail = stub.refusal;
          stub.refusal = null;
          return json(res, 429, {detail});
        }
        stub.quote = JSON.parse(body).quote;
        stub.earlier = JSON.parse(body).earlier;
        stub.asked.push(JSON.parse(body).question);
        json(res, 200, {id: `q${stub.asked.length}`});
      });
      return;
    }
    if (pathname === ASK_PATH) return json(res, 200, {records: stub.records, open: stub.open});
    if (pathname === SOURCE_PATH) {
      if (!req.url.endsWith('?view=lines')) return send(res, 200, 'text/plain', SOURCE_LINES.join('\n'));
      const lines = SOURCE_LINES.map((line, i) => `<div id="L${i + 1}">${line}</div>`).join('');
      return send(res, 200, 'text/html; charset=utf-8', fs.readFileSync(LINES_TEMPLATE, 'utf8')
        .replaceAll('{{name}}', 'amounts.yaml').replace('{{href}}', SOURCE_PATH).replace('{{lines}}', lines));
    }
    if (pathname === NOTES_PATH) {
      const filler = '<p>spoon</p>'.repeat(80);
      return send(res, 200, 'text/html; charset=utf-8', '<!DOCTYPE html><html><head><meta charset="utf-8">'
        + '<meta name="viewport" content="width=device-width"></head><body>'
        + NOTES.map((note, i) => `${filler}<p id="note${i}">${note}</p>`).join('') + filler + '</body></html>');
    }
    if (req.method === 'POST' && pathname.endsWith('/message')) {
      let body = '';
      req.on('data', (chunk) => { body += chunk; });
      req.on('end', () => {
        stub.sent.push(JSON.parse(body).content);
        json(res, 202, stub.reply);
      });
      return;
    }
    if (pathname.startsWith(`${ASK_PATH}/`)) {
      // A server out of reach: `refused` drops the connection, `silent` never replies, as a lost network does.
      if (stub.down === 'refused') return req.socket.destroy();
      if (stub.down === 'silent') return;
      const id = pathname.split('/').pop();
      if (stub.forgotten.has(id)) return json(res, 404, {detail: 'no such question'});
      return json(res, 200, stub.reads[id] ?? stub.read);
    }
    if ([PAGE_PATH, NEXT_VERSION_PATH, FORK_PATH].includes(pathname)) {
      return send(res, 200, 'text/html; charset=utf-8', stub.edit(html));
    }
    if (pathname === '/api/artifacts/page-answers') return json(res, 200, {answers: {}});
    if (pathname.startsWith('/api/sessions/')) return json(res, 200, {name: 'Owner session'});
    if (stub.broken && pathname.endsWith(stub.broken)) {
      stub.broken = null;
      return send(res, 503, 'text/plain', 'unavailable');
    }
    const feature = pathname.match(/^\/static\/features\/artifacts\/([\w.-]+)$/);
    const file = feature ? path.join(WEB_DIR, 'features', 'artifacts', 'static', feature[1])
      : path.join(WEB_DIR, pathname.replace(/\.\./g, ''));
    if (fs.existsSync(file) && fs.statSync(file).isFile()) {
      res.setHeader('Cache-Control', 'max-age=600');
      return send(res, 200, 'text/javascript; charset=utf-8', fs.readFileSync(file));
    }
    return send(res, 404, 'text/plain', 'not found');
  });
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve()));
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function waitFor(expression, what, limit = 3000) {
  const deadline = Date.now() + limit;
  while (!(await page.evaluate(expression))) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await sleep(2);
  }
}

const text = (selector) => `(document.querySelector(${JSON.stringify(selector)}) || {}).textContent || ''`;
const NOTE = text('.__cbc-answer-note');
const ERROR = text('.__cbc-popover .__cbc-error');
const MARK = '(document.querySelector(".__cbc-ask-mark") || {dataset: {}}).dataset.label || ""';
const OPEN = 'window.__cbcArtifactParts.openPopover(document.getElementById("passage"))';
const FIELD = 'document.querySelector(".__cbc-popover textarea")';
const FIELD_VALUE = `${FIELD}.value`;
const click = (label) => `[...document.querySelectorAll(".__cbc-popover button")]`
  + `.find((button) => button.textContent === ${JSON.stringify(label)}).click()`;
const ask = (question) => `(() => { document.querySelector(".__cbc-popover textarea").value = `
  + `${JSON.stringify(question)}; ${click('Ask now')}; })()`;

async function load(pagePath = PAGE_PATH) {
  await page.send('Page.navigate', {url: `${base}${pagePath}`});
  await waitFor('!!window.__cbcArtifactParts?.makeAskButton && !!document.querySelector(".__cbc-tray")', 'the page',
    10000);
}

async function resize({width, height, touch}) {
  await page.send('Emulation.setDeviceMetricsOverride', {width, height, deviceScaleFactor: 1, mobile: false});
  await page.send('Emulation.setTouchEmulationEnabled', {enabled: touch, maxTouchPoints: 1});
}

before(async () => {
  await serve();
  base = `http://127.0.0.1:${server.address().port}`;
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'artifact-ask-chrome-'));
  const {INPUT_BROWSER_ARGS} = await import('../../dev/improve/ux-input-profile.mjs');
  chrome = await launchChrome(profileDir, '1280,900', INPUT_BROWSER_ARGS);
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  page = new Page(chrome.cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  // The page reads a working question once a second; the tests do not wait that long.
  await page.send('Page.addScriptToEvaluateOnNewDocument', {source: '(() => { const real = window.setTimeout;'
    + ' window.setTimeout = (run, ms, ...rest) => real(run, ms === 1000 ? 5 : ms, ...rest); })()'});
  await resize({width: 1280, height: 900, touch: false});
  await load();
});
after(() => {
  if (chrome) stopChrome(chrome);
  server.closeAllConnections();
  server.close();
  fs.rmSync(profileDir, {recursive: true, force: true});
});

test('a question outlives its closed box and ends in an answer that lists its lookups', async () => {
  stub.read = {state: 'working', seconds: 9, step: 'reading the history of amounts.js'};
  await page.evaluate(OPEN);
  await page.evaluate(ask('谁写了这个函数？'));
  await waitFor(`(${NOTE}).includes("reading") || (${ERROR}) !== ""`, 'the present step', 500).catch(() => {});
  await saveProofScreenshot(page);
  assert.equal(await page.evaluate(FIELD_VALUE), '');
  assert.equal(await page.evaluate(NOTE), 'Looking it up, 9 s · reading the history of amounts.js');

  await page.evaluate(`${FIELD}.value = "单位呢？"; ${FIELD}.dispatchEvent(new Event("input"))`);
  await page.evaluate(click('Close'));
  assert.equal(await page.evaluate(MARK), 'Looking it up');
  stub.read = {state: 'done', seconds: 16, answer: ANSWER, lookups: LONG_LOOKUPS};
  await waitFor(`(${MARK}) === "Answer ready"`, 'the ready mark');
  await page.evaluate('document.querySelector("#passage > .__cbc-ask-mark").click()');
  await waitFor(`(${text('.__cbc-answer')}).includes("林小麦")`, 'the answer');
  assert.equal(await page.evaluate('document.querySelector(".__cbc-popover textarea").value'), '单位呢？');
  assert.equal(await page.evaluate(MARK), '');
  assert.equal(await page.evaluate('!!window.__ran || !!document.querySelector(".__cbc-answer img, '
    + '.__cbc-answer script")'), false, 'the answer\'s HTML stays text');
  const shown = () => page.evaluate('document.querySelector(".__cbc-answer-note").innerText');
  assert.match(await shown(), /6 lookups/);
  await page.evaluate('document.querySelector(".__cbc-more").click()');
  assert.match(await shown(), /chocolate_cake_ingredients\.js/);
  assert.equal(await page.evaluate('document.querySelector(".__cbc-answer-note a").pathname'), FILE.href);
  stub.read = {state: 'done', seconds: 3, answer: '单位沿用编辑填的写法。', lookups: []};
  await page.evaluate(ask('单位怎么处理？'));
  await waitFor('document.querySelectorAll(".__cbc-answer").length === 2', 'both answers');
  assert.deepEqual(stub.earlier, [{question: '谁写了这个函数？', answer: ANSWER}]);
  assert.equal(await page.evaluate(FIELD_VALUE), '');
});

test('retry preserves unsent text across passages and reload', async () => {
  stub.read = {state: 'failed', seconds: 300, error: 'it ran for 5 minutes without finishing'};
  await page.evaluate(ask(''));
  assert.equal(await page.evaluate(ERROR), 'Type a question, then Ask now.');
  await page.evaluate(ask('面粉也能用吗？'));
  await waitFor('!!document.querySelector(".__cbc-failure")', 'failure');
  const field = 'document.querySelector(".__cbc-popover textarea")';
  await page.evaluate(`${field}.value = "糖呢？"; ${field}.dispatchEvent(new Event("input"))`);
  await page.evaluate(ask(''));
  await page.evaluate(`${field}.value = "糖呢？"; ${field}.dispatchEvent(new Event("input"))`);
  assert.equal(await page.evaluate(ERROR), '', 'typing takes the empty-question line away');
  stub.read = {state: 'done', seconds: 3, answer: '可以，面粉也按同样的规则显示。', lookups: []};
  await page.evaluate(click('Retry'));
  await waitFor('document.querySelectorAll(".__cbc-answer").length === 3', 'retry');
  assert.equal(stub.asked.at(-1), '面粉也能用吗？');
  const escape = composing => `${field}.dispatchEvent(new KeyboardEvent("keydown",
    {key:"Escape", bubbles:true, isComposing:${composing}}))`;
  await page.evaluate(escape(true));
  assert.equal(await page.evaluate(`${field}.value`), '糖呢？');
  await page.evaluate('window.__cbcArtifactParts.openPopover(document.querySelector("#passage + p"))');
  assert.equal(await page.evaluate(`${field}.value`), '');
  await page.evaluate(OPEN);
  assert.equal(await page.evaluate(`${field}.value`), '糖呢？');
  await page.evaluate(escape(false));
  assert.equal(await page.evaluate(`!!${field}`), false);
  await load();
  await page.evaluate(OPEN);
  assert.equal(await page.evaluate(`${field}.value`), '糖呢？');
  await page.evaluate(click('Add'));
  await page.evaluate(OPEN);
  assert.equal(await page.evaluate(`${field}.value`), '');
  await page.evaluate(click('Close'));
});

test('unsent text on a passage with no question survives a reload', async () => {
  const other = 'window.__cbcArtifactParts.openPopover(document.querySelector("#passage + p"))';
  const field = 'document.querySelector(".__cbc-popover textarea")';
  await page.evaluate(other);
  await page.evaluate(`${field}.value = "饼干页何时"; ${field}.dispatchEvent(new Event("input"))`);
  await load();
  await page.evaluate(other);
  assert.equal(await page.evaluate(`${field}.value`), '饼干页何时');
  await page.evaluate(`${field}.value = ""; ${field}.dispatchEvent(new Event("input"))`);
  await page.evaluate(click('Cancel'));
});

test('a forgotten question is asked once more, and a reload keeps the answer', async () => {
  const before_ = stub.asked.length;
  stub.forgotten.add(`q${before_ + 1}`);
  stub.read = {state: 'done', seconds: 5, answer: '面包页先用上了。', lookups: SHORT_LOOKUPS};
  await page.evaluate(OPEN);
  await page.evaluate(ask('哪页先用上了？'));
  await page.evaluate(click('Close'));
  await waitFor(`(${MARK}) === "Answer ready"`, 'the answer after the second ask');
  assert.deepEqual(stub.asked.slice(before_), ['哪页先用上了？', '哪页先用上了？']);
  await load();
  assert.equal(await page.evaluate(MARK), 'Answer ready');
});

test('an older tab restores one answer without exposing lookup commands', async () => {
  await page.evaluate(`(() => {
    const key = Object.keys(sessionStorage).find(key => key.startsWith("cbc-ask:"));
    const [entry] = JSON.parse(sessionStorage[key]);
    delete entry.history;
    entry.lookups = [{text:"search “milk-fraction” in recipes"}, {text:"session dialog --session cake-demo"}];
    sessionStorage[key] = JSON.stringify([entry]);
  })()`);
  await load();
  await page.evaluate(OPEN);
  await waitFor('!!document.querySelector(".__cbc-more")', 'saved answer');
  await page.evaluate('document.querySelector(".__cbc-more").click()');
  assert.doesNotMatch(await page.evaluate(NOTE), /milk-fraction|cake-demo/);
  assert.equal(await page.evaluate('document.querySelectorAll(".__cbc-answer").length'), 1);
});

test('kept answers join the tab\'s conversation once, and a forgotten question takes its kept answer', async () => {
  await page.evaluate('sessionStorage.clear()');
  const record = (question, answered_at) => ({page: 'artifacts/recipes.html', quote: PASSAGE, context: '食谱里的用量',
    occurrence: 0, question, answer: `${question}的回答`, seconds: 3, lookups: [], answered_at});
  const shown = () => page.evaluate('[...document.querySelectorAll(".__cbc-question")].map((q) => q.textContent)');
  const first = record('谁写的？', '2025-04-03T12:00:00Z');
  stub.records = [first];
  await load();
  await waitFor(`(${MARK}) === "Answer ready"`, 'the mark of a kept answer');
  await page.evaluate(OPEN);
  await waitFor(`(${NOTE}) !== ""`, 'the kept answer');
  assert.equal(await page.evaluate(NOTE), '3 s · 0 lookups · Apr 3, 2025');

  const second = record('单位呢？', new Date().toISOString());
  const {question, answer, seconds, lookups, answered_at} = second;
  stub.read = {state: 'done', question, answer, seconds, lookups, answered_at};
  await page.evaluate(ask(question));
  await waitFor('document.querySelectorAll(".__cbc-answer").length === 2', 'the follow-up');
  assert.deepEqual(stub.earlier, [{question: first.question, answer: first.answer}]);
  stub.records = [first, second];
  await load();
  await sleep(200);
  await page.evaluate(OPEN);
  assert.deepEqual(await shown(), [first.question, second.question]);

  // The server forgot the running question after it kept the answer: the page shows that answer and asks no more.
  const count = stub.asked.length;
  stub.forgotten.add(`q${count + 1}`);
  stub.records = [first, second, record('糖呢？', new Date(Date.now() + 1000).toISOString())];
  await page.evaluate(ask('糖呢？'));
  await waitFor('document.querySelectorAll(".__cbc-answer").length === 3', 'the kept answer of a forgotten question');
  assert.deepEqual(await shown(), [first.question, second.question, '糖呢？']);
  assert.equal(stub.asked.length, count + 1);

  // A repeated question lost in a restart still needs an answer of its own.
  stub.forgotten.add(`q${count + 2}`);
  stub.read = {state: 'done', seconds: 1, answer: '另有一种换算方法。', lookups: []};
  await page.evaluate(ask(second.question));
  await waitFor('document.querySelectorAll(".__cbc-answer").length === 4', 'the repeated question');
  assert.deepEqual(stub.asked.slice(count + 1), [second.question, second.question]);
  stub.records = [];
  await page.evaluate('sessionStorage.clear()');
  await load();
});

test('a short side rail still scrolls to its buttons beside a conversation', async () => {
  await resize({width: 1440, height: 700, touch: false});
  await page.evaluate('sessionStorage.clear()');
  await load();
  for (let i = 0; i < 6; i += 1) {
    await page.evaluate(OPEN);
    await page.evaluate(`document.querySelector(".__cbc-popover textarea").value = "补充配料示例 ${i}"`);
    await page.evaluate(click('Add'));
  }
  stub.read = {state: 'done', seconds: 3, answer: '单位沿用配料表里的写法。'.repeat(60), lookups: []};
  await page.evaluate(OPEN);
  await page.evaluate(ask('单位怎么处理？'));
  await waitFor('!!document.querySelector(".__cbc-answer")', 'the answer');
  // The box leaves no column for the pending cards, so the tray takes their list.
  await waitFor('!!document.querySelector(".__cbc-tray .__cbc-tray-item")', 'the list in the tray');
  assert.deepEqual(await page.evaluate(`(() => {
    const rect = (selector) => document.querySelector(selector).getBoundingClientRect();
    const box = rect(".__cbc-popover");
    const boxShown = box.left >= 0 && box.right <= innerWidth && box.top >= 0 && box.bottom <= innerHeight;
    const dock = document.querySelector(".__cbc-dock");
    dock.scrollTop = dock.scrollHeight;
    const fitsRail = box.left >= rect("#passage").right && box.width <= 440;
    return {fitsRail, boxShown, lastButtonsShown: rect(".__cbc-shortcuts").bottom <= innerHeight};
  })()`), {fitsRail: true, boxShown: true, lastButtonsShown: true});
  await page.evaluate('sessionStorage.clear()');
  await resize({width: 1280, height: 900, touch: false});
  await load();
});

// A centred column in a body as wide as the window's free part. `extra` follows the column.
const columnPage = (extra) => `(() => {
  document.body.style.cssText = 'max-width:none;margin:0;padding:16px';
  for (const node of [...document.body.children]) {
    if (node.matches('h2,p')) node.style.cssText = 'max-width:1000px;margin-left:auto;margin-right:auto';
  }
  document.body.insertAdjacentHTML('afterbegin', ${JSON.stringify(extra)});
})()`;
// The box's width, and whether it stays right of the element `selector` names.
const room = (selector) => `(() => {
  const box = document.querySelector('.__cbc-popover').getBoundingClientRect();
  const other = document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect();
  return {width: Math.round(box.width), clear: box.left >= other.right};
})()`;

test('the conversation box takes the body space that draws nothing, and gives it back', async () => {
  await resize({width: 1920, height: 955, touch: false});
  stub.read = {state: 'done', seconds: 3, answer: '单位沿用编辑填的写法。', lookups: []};
  const open = async (extra) => {
    await page.evaluate('sessionStorage.clear()');
    await load();
    await page.evaluate(columnPage(extra));
    await page.evaluate(OPEN);
    await page.evaluate(ask('单位怎么处理？'));
    await waitFor('!!document.querySelector(".__cbc-answer")', 'the answer');
    await sleep(200);
  };
  await open('');
  await saveProofScreenshot(page);
  assert.deepEqual(await page.evaluate(room('#passage')), {width: 440, clear: true});
  await open('<div style="height:3000px"></div>');
  assert.deepEqual(await page.evaluate(room('#passage')), {width: 440, clear: true});
  // The page's scrollbar stands at the window's edge, right of the box.
  assert.equal(await page.evaluate('document.body.getBoundingClientRect().right === innerWidth && '
    + 'document.querySelector(".__cbc-popover").getBoundingClientRect().right <= document.body.clientWidth'), true);
  await open('<style>#wide::after{content:"Last update"}</style><div id="wide" style="text-align:right"></div>');
  assert.equal((await page.evaluate(room('#wide'))).clear, true);

  // A wide table far below the window, and one inside a closed fold.
  const table = '<table id="wide" style="width:100%"><tr><td>用量</td></tr></table>';
  await open(`<div style="position:absolute;top:3000px;left:16px;width:1524px">${table}</div>`);
  assert.equal((await page.evaluate(room('#wide'))).clear, true);
  await open(`<details><summary>配料</summary>${table}</details>`);
  assert.equal((await page.evaluate(room('#passage'))).width, 440);
  await page.evaluate('document.querySelector("details").open = true');
  await waitFor(`(${room('#wide')}).clear`, 'the box to give way to the opened fold');

  // Right-aligned text, and a wide block that scrolls.
  await open('<p id="wide" style="text-align:right">更新于周二</p>');
  assert.equal((await page.evaluate(room('#wide'))).clear, true);
  await open('<pre id="wide" style="overflow:auto">' + 'flour '.repeat(600) + '</pre>');
  assert.equal((await page.evaluate(room('#wide'))).clear, true);
});

// Where each line of the page's text stands: for every block of text, its left edge and its number of lines.
const TEXT_LAYOUT = `[...document.body.querySelectorAll('h2,p,td')].filter((el) => !el.closest('.__cbc-ui'))
  .map((el) => {
    const range = document.createRange();
    const tops = new Set();
    let left = Infinity;
    const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      if (node.parentElement.closest('.__cbc-ui')) continue;
      range.selectNodeContents(node);
      for (const rect of range.getClientRects()) {
        tops.add(Math.round(rect.top + document.body.scrollTop));
        left = Math.min(left, rect.left);
      }
    }
    return {left, lines: tops.size};
  })`;

test('no text of the page moves or rewraps while a conversation opens, grows and closes', async () => {
  await resize({width: 1920, height: 955, touch: false});
  const table = '<table style="width:100%"><tr><td>' + '面粉和牛奶的用量按配料表里的写法显示。'.repeat(3)
    + '</td><td>杯</td></tr></table>';
  const columns = {centred: 'max-width:1000px;margin:1em auto', left: 'max-width:900px', share: 'width:62%'};
  let pictured = false;
  for (const [kind, css] of Object.entries(columns)) {
    for (const height of [0, 3000]) {
      const what = `${kind} column, ${height ? 'scrolling' : 'short'} page`;
      await page.evaluate('sessionStorage.clear()');
      await load();
      await page.evaluate(`(() => {
        document.body.style.cssText = 'max-width:none;margin:0;padding:16px';
        document.body.insertAdjacentHTML('afterbegin', ${JSON.stringify(table)}
          + '<div style="height:${height}px"></div>');
        for (const node of document.body.querySelectorAll(':scope > h2, :scope > p, :scope > table')) {
          node.style.cssText = ${JSON.stringify(css)};
        }
        // The layer places the restyled body again.
        window.dispatchEvent(new Event('resize'));
      })()`);
      await sleep(200);
      const before_ = await page.evaluate(TEXT_LAYOUT);
      const same = async (when) => {
        await sleep(200);
        const now = await page.evaluate(TEXT_LAYOUT);
        // The proof takes one picture: of the first state that moved, else of the recorded case.
        const recorded = kind === 'centred' && height && when === 'with a long answer';
        if (!pictured && (recorded || JSON.stringify(now) !== JSON.stringify(before_))) {
          pictured = true;
          await saveProofScreenshot(page);
        }
        assert.deepEqual(now, before_, `${what}, ${when}`);
      };
      stub.read = {state: 'working', seconds: 2, step: 'reading amounts.js'};
      await page.evaluate(OPEN);
      await page.evaluate(ask('单位怎么处理？'));
      await same('with the question out');
      stub.read = {state: 'done', seconds: 3, answer: '单位沿用配料表里的写法。\n\n'.repeat(40), lookups: []};
      await waitFor('!!document.querySelector(".__cbc-answer")', 'the answer');
      await same('with a long answer');
      assert.equal((await page.evaluate(room('#passage'))).width, 440, what);
      await page.evaluate(click('Close'));
      assert.equal(await page.evaluate(MARK), 'Answer ready');
      await same('after closing');
    }
  }
  // A mark in the line scrolls with its passage.
  const short = 'document.querySelector("h2")';
  await page.evaluate(`window.__cbcArtifactParts.openPopover(${short})`);
  await page.evaluate(ask('用量怎么写？'));
  await page.evaluate(click('Close'));
  await waitFor(`!!${short}.querySelector(".__cbc-ask-mark")`, 'the mark beside the heading');
  await sleep(100);
  const gap = `${short}.querySelector(".__cbc-ask-mark>span").getBoundingClientRect().top`
    + ` - ${short}.getBoundingClientRect().top`;
  const held = await page.evaluate(gap);
  await page.evaluate('document.body.scrollTop = 150');
  assert.equal(await page.evaluate('document.body.scrollTop'), 150);
  assert.equal(await page.evaluate(gap), held);
  await page.evaluate('document.body.scrollTop = 0');
  // A mark in a table cell takes no room in its line either.
  const cell = 'document.querySelector("td")';
  await page.evaluate(`${cell}.style.textAlign = "right"`);
  const closed = await page.evaluate(TEXT_LAYOUT);
  await page.evaluate(`window.__cbcArtifactParts.openPopover(${cell})`);
  await page.evaluate(ask('杯是多少毫升？'));
  await page.evaluate(click('Close'));
  const button = `${cell}.querySelector(".__cbc-ask-mark")`;
  await waitFor(`!!${button}`, 'the mark beside the full cell');
  await sleep(200);
  assert.ok(await page.evaluate(`${button}.firstChild.getBoundingClientRect().left >=
    document.querySelector("table").getBoundingClientRect().right`));
  assert.deepEqual(await page.evaluate(TEXT_LAYOUT), closed);
  await page.evaluate(`${button}.click()`);
  assert.equal(await page.evaluate(text('.__cbc-question')), '杯是多少毫升？');
  await page.evaluate('sessionStorage.clear()');
  await resize({width: 1280, height: 900, touch: false});
  await load();
});

// A made-up page whose passages leave no room, some room or much room for a mark on their last line.
const FULL = '把烤盘放在中层，上下火一百八十度，烤到表面金黄再取出晾凉。';
const MARKED = ['#narrow', '#full', '#brief', '#left', '#right', '#item'];
// A passage whose last line has no room for a mark in any font: its text is a block on the line, nearly as wide.
const filled = (words) => `<span style="display:inline-block;width:calc(100% - 20px)">${words}</span>`;
const MARKS_PAGE = '<table style="table-layout:fixed;width:100%;border-collapse:collapse;font:14px/1.4 sans-serif"'
  + ' border="1"><col style="width:12em"><col style="width:12em"><col>'
  + `<tr><td id="narrow">${filled('高筋面粉过筛两次再加水和匀然后盖上湿布醒一刻')}</td><td></td><td>${FULL}</td></tr>`
  + '<tr><td id="left">黄油软化</td><td id="right">鸡蛋取出</td><td></td></tr></table>'
  + `<p id="full">${filled(FULL.repeat(8))}</p><p id="brief">出炉后撒糖粉。</p><ul><li id="item">${FULL.repeat(6)}</li></ul>`;

// Each chip's box with its passage's, and what the chip crosses: lines of text, other chips, cards and buttons.
const CHIPS = `(() => {
  const box = (rect) => ({left: rect.left, right: rect.right, top: rect.top, bottom: rect.bottom});
  const crosses = (a, b) => a.left < b.right - 0.5 && a.right > b.left + 0.5 && a.top < b.bottom - 0.5
    && a.bottom > b.top + 0.5;
  const drawn = [];
  const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
  const range = document.createRange();
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    if (node.parentElement.closest('.__cbc-ui,script,style') || !node.textContent.trim()) continue;
    range.selectNodeContents(node);
    drawn.push(...[...range.getClientRects()].map((rect) => ({what: node.textContent.slice(0, 12), ...box(rect)})));
  }
  for (const node of document.querySelectorAll('.__cbc-dock button,.__cbc-popover,.__cbc-gutter>*,.__cbc-tray')) {
    const rect = node.getBoundingClientRect();
    if (rect.width && rect.height) drawn.push({what: node.className, ...box(rect)});
  }
  // A mark outside its passage, such as one in the rail, has no passage to be level with.
  const chips = [...document.querySelectorAll('.__cbc-ask-mark>span')].map((chip) => ({
    id: chip.closest('[id]')?.id || 'no passage', ...box(chip.getBoundingClientRect()),
    passage: box((chip.closest('[id]') || chip).getBoundingClientRect()),
    fixed: getComputedStyle(chip).position === 'fixed'}));
  // How far a chip on its line stands from the middle of the text that ends before it.
  for (const chip of chips.filter((chip) => !chip.fixed)) {
    const middle = (chip.top + chip.bottom) / 2;
    const lines = drawn.filter((line) => line.right <= chip.left && line.top < middle && line.bottom > middle)
      .map((line) => Math.abs((line.top + line.bottom) / 2 - middle));
    chip.offLine = lines.length ? Math.min(...lines) : null;
  }
  return chips.map((chip) => ({...chip, crossed: [
    ...drawn.filter((other) => crosses(chip, other)).map((other) => other.what),
    ...chips.filter((other) => other.id !== chip.id && crosses(chip, other)).map((other) => other.id)]}));
})()`;

async function askOn(selector) {
  await page.evaluate(`window.__cbcArtifactParts.openPopover(document.querySelector("${selector}"))`);
  await page.evaluate(ask('要多久？'));
  await page.evaluate(click('Close'));
}

// Waits until each of `ids` has its mark and every mark says its answer is in.
async function waitForAnswers(ids) {
  await waitFor(`(() => {
    const marks = [...document.querySelectorAll('.__cbc-ask-mark')];
    return marks.length === ${ids.length} && marks.every((mark) => mark.dataset.label === 'Answer ready');
  })()`, 'the answers', 10000);
  await sleep(200);
}

// A chip right of its passage is level with it: its middle is within the passage's height, or within two chips of it.
function assertChips(chips, ids, what) {
  assert.deepEqual(chips.map((chip) => `#${chip.id}`).sort(), [...ids].sort(), what);
  for (const chip of chips) {
    assert.deepEqual(chip.crossed, [], `${what}: the mark of #${chip.id} crosses something`);
    if (!chip.fixed) assert.ok(chip.offLine !== null && chip.offLine <= 1, `${what}: #${chip.id} off its line`);
    // The recorded case leaves its line; a short last line keeps its mark.
    if (chip.id === 'narrow' || (chip.id === 'full' && what.includes('centred'))) assert.equal(chip.fixed, true, `${what}: #${chip.id}`);
    if (['brief', 'left', 'right'].includes(chip.id)) assert.equal(chip.fixed, false, `${what}: #${chip.id}`);
    const middle = (chip.top + chip.bottom) / 2;
    assert.ok(middle >= chip.passage.top - 44 && middle <= chip.passage.bottom + 44,
      `${what}: the mark of #${chip.id} is level with its passage: ${JSON.stringify(chip)}`);
  }
}

test('each mark stands beside its passage and covers nothing', async () => {
  stub.read = {state: 'done', seconds: 3, answer: '大约二十分钟。', lookups: []};
  const columns = {centred: 'max-width:1000px;margin:0 auto', wide: 'max-width:none;margin:0'};
  for (const width of [1920, 1360, 1500, 2560, 3840]) {
    for (const [kind, css] of Object.entries(columns)) {
      const what = `${width} px, ${kind} column`;
      await resize({width, height: width === 1360 ? 768 : width === 1500 ? 900 : 955, touch: false});
      await page.evaluate('sessionStorage.clear()');
      await load();
      await page.evaluate(`(() => {
        document.body.style.cssText = ${JSON.stringify(`${css};padding:16px`)};
        document.body.querySelectorAll(":scope > h2, :scope > p").forEach((node) => node.remove());
        document.body.insertAdjacentHTML("afterbegin", ${JSON.stringify(MARKS_PAGE + '<div style="height:1200px"></div>')});
        window.dispatchEvent(new Event('resize'));
      })()`);
      await sleep(100);
      for (const selector of MARKED) await askOn(selector);
      await sleep(100);
      const chips = await page.evaluate(CHIPS);
      // The recorded case: a narrow cell and a paragraph whose last line is full, in a column with blank space.
      if (width === 1920 && kind === 'centred') await saveProofScreenshot(page);
      assertChips(chips, MARKED, what);
      await page.evaluate('document.body.scrollTop = 40');
      await sleep(100);
      assertChips(await page.evaluate(CHIPS), MARKED, `${what}, scrolled`);
    }
  }
  // A waiting comment and an open box stand in the marks' way.
  for (const width of [1360, 1920]) {
    await resize({width, height: 955, touch: false});
    await page.evaluate('window.__cbcArtifactParts.openPopover(document.querySelector("#brief"))');
    await page.evaluate(`(() => { document.querySelector(".__cbc-popover textarea").value = "加一句"; ${
      click('Add')}; })()`);
    await page.evaluate('window.__cbcArtifactParts.openPopover(document.querySelector("#item"))');
    await sleep(100);
    for (const chip of await page.evaluate(CHIPS)) {
      assert.deepEqual(chip.crossed, [], `${width} px with a card and a box: the mark of #${chip.id}`);
    }
    await page.evaluate(click('Close'));
  }
  // The pointer or the keyboard on a mark outlines its passage.
  const outlined = 'getComputedStyle(document.querySelector("#full")).outlineStyle === "solid"';
  const mark = 'document.querySelector("#full > .__cbc-ask-mark")';
  await page.evaluate(mark + '.focus()');
  assert.equal(await page.evaluate(outlined), true);
  await page.evaluate(mark + '.dispatchEvent(new MouseEvent("mouseleave"))');
  assert.equal(await page.evaluate(outlined), true);
  await page.evaluate(mark + '.blur()');
  assert.equal(await page.evaluate(outlined), false);
  await resize({width: 954, height: 730, touch: true});
  await page.evaluate(mark + '.focus()');
  assert.equal(await page.evaluate(outlined), false);
  await page.evaluate('sessionStorage.clear()');
  await resize({width: 1280, height: 900, touch: false});
  await load();
});

// A made-up page for a narrow window: a narrow cell, a table that scrolls sideways with a cell in its last column, a
// paragraph, a list item and a heading. The box each word stands in keeps the text's width the same in any font.
const word = (ch) => `<span style="display:inline-block">${ch}</span>`;
const words = (text) => [...text].map(word).join('');
const NARROW_PAGE = '<h3 id="head">火候与时间</h3>'
  + '<table style="border-collapse:collapse;width:100%;font:14px/1.5 sans-serif" border="1">'
  + `<tr><td id="cell" style="width:5em;padding:8px">${words('高筋面粉过筛两次')}</td>`
  + '<td style="padding:8px">加水和匀</td></tr></table>'
  + '<div id="scroller" style="overflow-x:auto"><table style="border-collapse:collapse;font:14px/1.5 sans-serif"'
  + ` border="1"><tr>${'<td style="padding:8px;white-space:nowrap">烤到金黄</td>'.repeat(8)}`
  + '<td id="last" style="padding:8px;white-space:nowrap">晾凉</td></tr></table></div>'
  + `<p id="full">${words(FULL.repeat(4))}</p><ul><li id="item">${words(FULL.repeat(2))}</li></ul>`;
const NARROW_MARKED = ['head', 'cell', 'last', 'full', 'item'];

// A line whose text reaches both edges in any font.
const fullLine = '<span style="display:inline-block;width:100%;text-align-last:justify">和面醒发整形烘烤</span>';
// Passages with a full first line, each with a short or a full last line.
const LINE_PAGE = `<h3 id="head-short">${fullLine}${words('完')}</h3><h3 id="head-full">${fullLine}</h3>`
  + `<p id="p-short">${fullLine}${words('完')}</p><p id="p-full">${fullLine}</p>`
  + `<ul><li id="li-short">${fullLine}${words('完')}</li><li id="li-full">${fullLine}</li></ul>`;
const LINE_MARKED = ['head-short', 'head-full', 'p-short', 'p-full', 'li-short', 'li-full'];

// Puts `html` at the top of a freshly loaded page whose body has `padding` px at its sides.
async function loadNarrow(html, padding) {
  await page.evaluate('sessionStorage.clear()');
  await load();
  await page.evaluate(`(() => {
    document.body.style.cssText = 'max-width:none;margin:0;padding:16px ${padding}px';
    document.body.querySelectorAll(':scope > h2, :scope > p').forEach((node) => node.remove());
    document.body.insertAdjacentHTML('afterbegin', ${JSON.stringify(html)});
    window.dispatchEvent(new Event('resize'));
  })()`);
  await sleep(200);
}

const TEXT_PLACES = `[...document.body.querySelectorAll('td,p,h3,li')].map((node) => {
  const box = node.getBoundingClientRect();
  return [box.x + (node.closest('#scroller')?.scrollLeft || 0), box.y + document.body.scrollTop, box.width, box.height].map(Math.round).join();
})`;

// Each icon's box, what it crosses, and whether all of it shows.
const ICONS = `(() => {
  const crosses = (a, b) => a.left < b.right - 0.5 && a.right > b.left + 0.5 && a.top < b.bottom - 0.5
    && a.bottom > b.top + 0.5;
  const lines = [];
  const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
  const range = document.createRange();
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    if (node.parentElement.closest('.__cbc-ui,script,style') || !node.textContent.trim()) continue;
    range.selectNodeContents(node);
    lines.push(...range.getClientRects());
  }
  const icons = [...document.querySelectorAll('.__cbc-ask-mark')];
  return icons.map((icon) => {
    const box = icon.getBoundingClientRect();
    const passage = icon.parentElement;
    const x = (box.left + box.right) / 2;
    const y = (box.top + box.bottom) / 2;
    return {id: passage.id, width: box.width, label: icon.dataset.label,
      crossed: lines.filter((line) => crosses(box, line)).length,
      others: icons.filter((other) => other !== icon && crosses(box, other.getBoundingClientRect())).length,
      // Clipped parts of an icon, and parts under something else, do not take a tap.
      shown: [[0, 0], [-7, 0], [7, 0], [0, -7], [0, 7]].every(([dx, dy]) =>
        icon.contains(document.elementFromPoint(x + dx, y + dy)))};
  });
})()`;

test('in a narrow window the mark is a small icon that moves and covers no text', async () => {
  stub.read = {state: 'done', seconds: 3, answer: '大约二十分钟。', lookups: []};
  for (const [width, height, padding] of [[411, 830, 16], [859, 826, 16], [411, 830, 2], [1100, 800, 16]]) {
    const what = `${width} px, ${padding} px margin`;
    await resize({width, height, touch: true});
    await loadNarrow(NARROW_PAGE, padding);
    const before = await page.evaluate(TEXT_PLACES);
    for (const id of NARROW_MARKED) await askOn(`#${id}`);
    await waitForAnswers(NARROW_MARKED);
    await page.evaluate('document.querySelector("#scroller").scrollLeft = 1e4');
    await sleep(200);
    if (what === '411 px, 16 px margin') await saveProofScreenshot(page);
    assert.deepEqual(await page.evaluate(TEXT_PLACES), before, `${what}: text moved`);
    assert.equal(await page.evaluate('document.body.scrollWidth - document.body.clientWidth'), 0, what);
    const icons = await page.evaluate(ICONS);
    assert.deepEqual(icons.map((icon) => icon.id).sort(), [...NARROW_MARKED].sort(), what);
    for (const icon of icons) {
      assert.deepEqual({width: icon.width, label: icon.label, crossed: icon.crossed, others: icon.others,
        shown: icon.shown},
      {width: 18, label: 'Answer ready', crossed: 0, others: 0, shown: true}, `${what}: #${icon.id}`);
    }
  }
  await page.evaluate('sessionStorage.clear()');
  await resize({width: 1280, height: 900, touch: false});
  await load();
});

test('on a phone with almost no side margin an icon takes room only where the last line is full', async () => {
  stub.read = {state: 'done', seconds: 3, answer: '大约二十分钟。', lookups: []};
  const heights = `${JSON.stringify(LINE_MARKED)}.map((id) => document.getElementById(id).offsetHeight)`;
  await resize({width: 411, height: 830, touch: true});
  for (const padding of [2, 8, 10]) {
    await loadNarrow(LINE_PAGE, padding);
    assert.equal(await page.evaluate('innerWidth - document.getElementById("p-full").getBoundingClientRect().right'),
      padding);
    assert.equal(await page.evaluate('matchMedia("(hover: none)").matches'), true);
    const before = await page.evaluate(heights);
    for (const id of LINE_MARKED) await askOn(`#${id}`);
    await waitForAnswers(LINE_MARKED);
    const after = await page.evaluate(heights);
    assert.deepEqual(LINE_MARKED.filter((id, i) => after[i] !== before[i]),
      LINE_MARKED.filter((id) => id.endsWith('-full')), `${padding} px: passages that grew`);
    for (const icon of await page.evaluate(ICONS)) {
      assert.deepEqual({crossed: icon.crossed, others: icon.others, shown: icon.shown},
        {crossed: 0, others: 0, shown: true}, `${padding} px: #${icon.id}`);
    }
  }
  await page.evaluate('sessionStorage.clear()');
  await resize({width: 1280, height: 900, touch: false});
  await load();
});

test('the mark of a cell in a table that scrolls sideways stays in sight', async () => {
  stub.read = {state: 'done', seconds: 3, answer: '大约二十分钟。', lookups: []};
  await resize({width: 1920, height: 955, touch: false});
  await page.evaluate('sessionStorage.clear()');
  await load();
  await page.evaluate(`(() => {
    const cells = '<td style="white-space:nowrap">烤到表面金黄再取出晾凉</td>'.repeat(16);
    document.body.insertAdjacentHTML('afterbegin', '<div id="scroller" style="overflow-x:auto">'
      + '<table border="1"><tr><td id="first" style="white-space:nowrap">面粉</td>' + cells + '</tr></table></div>');
    window.dispatchEvent(new Event('resize'));
  })()`);
  await sleep(100);
  await askOn('#first');
  await sleep(100);
  const chip = await page.evaluate(`(() => {
    const box = document.querySelector('#first .__cbc-ask-mark>span').getBoundingClientRect();
    const frame = document.querySelector('#scroller').getBoundingClientRect();
    return {left: box.left, right: box.right, frame: frame.right, window: innerWidth,
      off: Math.abs(box.top + box.bottom - frame.top - frame.bottom) / 2};
  })()`);
  assert.ok(chip.left >= chip.frame && chip.right <= chip.window && chip.off < 30, JSON.stringify(chip));
  await page.evaluate('sessionStorage.clear()');
  await resize({width: 1280, height: 900, touch: false});
  await load();
});

test('an answer read near its end keeps its line when the box is placed again', async () => {
  await resize({width: 1920, height: 955, touch: false});
  await page.evaluate('sessionStorage.clear()');
  await load();
  for (let i = 0; i < 2; i += 1) {
    await page.evaluate(OPEN);
    await page.evaluate(`document.querySelector(".__cbc-popover textarea").value = "补充配料示例 ${i}"`);
    await page.evaluate(click('Add'));
  }
  stub.read = {state: 'done', seconds: 3, answer: '单位沿用配料表里的写法。\n\n'.repeat(80), lookups: []};
  await page.evaluate(OPEN);
  await page.evaluate(ask('单位怎么处理？'));
  await waitFor('!!document.querySelector(".__cbc-answer")', 'the answer');
  await sleep(200);
  const top = 'document.querySelector(".__cbc-thread").scrollTop';
  await page.evaluate('(() => { const t = document.querySelector(".__cbc-thread");'
    + ' t.scrollTop = t.scrollHeight - t.clientHeight - 20; })()');
  await sleep(100);
  const reached = await page.evaluate(top);
  await page.evaluate('document.querySelector(".__cbc-tray-remove").click()');
  await sleep(200);
  await saveProofScreenshot(page);
  assert.equal(await page.evaluate(top), reached);
  await page.evaluate('document.querySelector(".__cbc-popover textarea").style.height = "120px"');
  await sleep(200);
  assert.equal(await page.evaluate(top), reached);
  await resize({width: 1920, height: 800, touch: false});
  await sleep(300);
  assert.equal(await page.evaluate(top), reached);
  await page.evaluate('sessionStorage.clear()');
  await resize({width: 1280, height: 900, touch: false});
  await load();
});

test('a finding so far shows above the line, and the draft, focus and scroll stay through it and the answer', async () => {
  await resize({width: 1280, height: 900, touch: false});
  await page.evaluate('sessionStorage.clear()');
  await load();
  const field = 'document.querySelector(".__cbc-popover textarea")';
  const thread = 'document.querySelector(".__cbc-thread")';
  const found = text('.__cbc-answer');
  const held = () => page.evaluate(`[${field}.value, document.activeElement === ${field}, ${thread}.scrollTop]`);
  const finding = (words) => ({state: 'working', seconds: 22, step: 'searching the code', so_far: words});
  stub.read = finding('默认是关的；再看实际的配置。\n\n'.repeat(40));
  await page.evaluate(OPEN);
  await page.evaluate(ask('现在开了吗？'));
  await waitFor(`(${found}).includes("默认是关的")`, 'the finding');
  assert.equal(await page.evaluate(NOTE), 'So far, still checking, 22 s · searching the code');
  // The finding is taller than the thread, and the line stays in sight below it.
  assert.equal(await page.evaluate(`(() => {
    const line = ${thread}.lastChild.lastChild.getBoundingClientRect();
    const box = ${thread}.getBoundingClientRect();
    return ${thread}.scrollHeight > ${thread}.clientHeight && line.top >= box.top && line.bottom <= box.bottom + 1;
  })()`), true);
  await saveProofScreenshot(page);
  await page.evaluate(`${field}.value = "那单位呢"; ${field}.dispatchEvent(new Event("input"));`
    + ` ${field}.focus(); ${thread}.scrollTop = 120`);

  stub.read = finding('配置里打开了它。\n\n'.repeat(40));
  await waitFor(`(${found}).includes("配置里打开了它")`, 'the newer finding');
  assert.deepEqual(await held(), ['那单位呢', true, 120]);

  // A reload reads the text again: the tab does not keep it.
  assert.equal(await page.evaluate('JSON.stringify(sessionStorage).includes("配置里打开了它")'), false);
  await load();
  await page.evaluate(OPEN);
  await waitFor(`(${found}).includes("配置里打开了它")`, 'the finding after a reload');

  // A later member of the pool starts over: its reply has no text yet.
  stub.read = {state: 'working', seconds: 30, step: null};
  await waitFor(`(${NOTE}) === "Looking it up, 30 s"`, 'the line with no finding');
  assert.equal(await page.evaluate('document.querySelectorAll(".__cbc-answer").length'), 0);
  stub.read = finding('配置里打开了它。\n\n'.repeat(40));
  await waitFor(`(${found}).includes("配置里打开了它")`, 'the finding again');
  await sleep(100);
  await page.evaluate(`${field}.focus(); ${thread}.scrollTop = 120`);
  stub.read = {state: 'done', seconds: 70, answer: '现在这版没有打开。\n\n'.repeat(40), lookups: []};
  await waitFor(`(${found}).includes("现在这版没有打开")`, 'the final answer');
  assert.deepEqual(await held(), ['那单位呢', true, 120]);
  assert.equal(await page.evaluate('document.querySelectorAll(".__cbc-answer").length'), 1);
  assert.match(await page.evaluate(NOTE), /^70 s/);
  await page.evaluate('sessionStorage.clear()');
  await load();
});

// A second run of the renderer files would show the answer's own HTML as markup.
test('a failed renderer load keeps the whole answer as text', async () => {
  await page.send('Network.enable');
  await page.send('Network.setCacheDisabled', {cacheDisabled: true});
  await page.evaluate('sessionStorage.clear()');
  await load();
  stub.broken = 'highlight-11.9.0.min.js';
  stub.read = {state: 'done', seconds: 3, answer: ANSWER, lookups: []};
  await page.evaluate(OPEN);
  await page.evaluate(ask('谁合并了分支？'));
  await waitFor(`(${ERROR}) !== "" || !!document.querySelector(".__cbc-plain-note")`, 'the failed load');
  await saveProofScreenshot(page);
  await page.send('Network.setCacheDisabled', {cacheDisabled: false});
  assert.equal(await page.evaluate(text('.__cbc-answer')), ANSWER);
  assert.equal(await page.evaluate('!!window.__ran || !!document.querySelector(".__cbc-answer *")'), false);
  assert.match(await page.evaluate(text('.__cbc-plain-note')), /plain text/i);
  assert.doesNotMatch(await page.evaluate(text('.__cbc-popover')), /No answer/);
});

test('a missing disclosure icon leaves formatted text and working lookups', async () => {
  await freshPage([]);
  await page.evaluate('delete window.CB_ICON_TABLE.disclosure');
  stub.read = {...done(ANSWER), lookups: LONG_LOOKUPS};
  await page.evaluate(OPEN);
  await page.evaluate(ask('谁合并了分支？'));
  await waitFor(`(${ERROR}) !== "" || !!document.querySelector(".__cbc-answer a")`, 'formatted answer');
  await saveProofScreenshot(page);
  assert.match(await page.evaluate(text('.__cbc-answer a')), /8ad47cf/);
  assert.match(await page.evaluate(NOTE), /^3 s · 6 lookups/);
  assert.equal(await page.evaluate('!!document.querySelector(".__cbc-more svg")'), false);
  await page.evaluate('document.querySelector(".__cbc-more").click()');
  assert.ok(await page.evaluate('document.querySelector(".__cbc-answer-note a").offsetHeight > 0'));
});

// The thread as the reader sees it: each question with what stands under it.
const TURNS = '[...document.querySelectorAll(".__cbc-turn")].map((turn) => [turn.firstChild.textContent, '
  + '(turn.querySelector(".__cbc-answer, .__cbc-failure, .__cbc-progress") || {textContent: ""}).textContent.trim()])';
const done = (answer) => ({state: 'done', seconds: 3, answer, lookups: []});
const working = (step) => ({state: 'working', seconds: 9, step});
const ASK_BUTTON = '[...document.querySelectorAll(".__cbc-popover button")].find((b) => b.textContent === "Ask now")';

test('a second question starts while the first runs, and each takes its own answer', async () => {
  await page.evaluate('sessionStorage.clear()');
  await load();
  const count = stub.asked.length;
  const [first, second] = [`q${count + 1}`, `q${count + 2}`];
  stub.reads = {[first]: working('searching the code'), [second]: working(null)};
  const field = 'document.querySelector(".__cbc-popover textarea")';
  await page.evaluate(OPEN);
  await page.evaluate(ask('饼干页用这个函数了吗？'));
  await page.evaluate(`${field}.value = "我是问饼干页现在这一版"; ${field}.dispatchEvent(new Event("input"))`);
  await saveProofScreenshot(page);
  assert.equal(await page.evaluate(`${ASK_BUTTON}.disabled`), false);
  await page.evaluate(`(() => { const button = ${ASK_BUTTON}; button.click(); button.click(); })()`);
  await waitFor(`(${TURNS}).every((turn) => turn[1].startsWith("Looking it up"))`, 'both progress lines');
  // A line shows before its question reaches the server.
  for (const end = Date.now() + 3000; stub.asked.length < count + 2 && Date.now() < end;) await sleep(2);
  assert.deepEqual(stub.asked.slice(count), ['饼干页用这个函数了吗？', '我是问饼干页现在这一版']);
  assert.deepEqual(stub.earlier.map((turn) => turn.question), ['饼干页用这个函数了吗？']);
  assert.match(stub.earlier[0].answer, /No answer yet/);

  await page.evaluate(`${field}.value = "草稿"; ${field}.dispatchEvent(new Event("input"))`);
  stub.reads[second] = done('第二个的回答');
  await waitFor(`(${TURNS})[1][1] === "第二个的回答"`, 'the second answer');
  assert.equal(await page.evaluate(`document.activeElement === ${field} && ${field}.value`), '草稿');
  await page.evaluate(click('Close'));
  assert.equal(await page.evaluate(MARK), 'Looking it up');

  // A reload while two run brings both back, and an answer that the kept records bring in first appears once.
  await page.evaluate(OPEN);
  stub.reads[`q${count + 3}`] = working(null);
  await page.evaluate(ask('第三个问题'));
  await waitFor(`(${TURNS}).length === 3`, 'the third question');
  // A reload before the tab has the id would ask the question a second time, under another id.
  await waitFor(`Object.values(sessionStorage).some((kept) => kept.includes('"id":"q${count + 3}"'))`,
    'the third id');
  const answered_at = new Date().toISOString();
  stub.records = [{quote: PASSAGE, context: '食谱里的用量', occurrence: 0, question: '饼干页用这个函数了吗？',
    answer: '第一个的回答', seconds: 3, lookups: [], answered_at}];
  await load();
  await page.evaluate(OPEN);
  await sleep(200);
  assert.equal((await page.evaluate(TURNS)).length, 3, "the kept answer has no extra row before polling finishes");
  stub.reads[first] = {...done('第一个的回答'), answered_at};
  stub.reads[`q${count + 3}`] = done('第三个的回答');
  await waitFor(`(${TURNS}).every((turn) => turn[1].endsWith("的回答"))`, 'every answer after a reload');
  const all = [['饼干页用这个函数了吗？', '第一个的回答'], ['我是问饼干页现在这一版', '第二个的回答'], ['第三个问题', '第三个的回答']];
  assert.deepEqual(await page.evaluate(TURNS), all);
  await load();
  await page.evaluate(OPEN);
  await waitFor('document.querySelectorAll(".__cbc-answer").length === 3', 'the answers after a second reload');
  assert.deepEqual(await page.evaluate(TURNS), all);
  Object.assign(stub, {records: [], reads: {}});
  await page.evaluate('sessionStorage.clear()');
  await load();
});

test('an answer that the kept records date before its question still appears once', async () => {
  stub.read = working(null);
  const id = `q${stub.asked.length + 1}`;
  await page.evaluate(OPEN);
  await page.evaluate(ask('丁？'));
  await waitFor(`Object.values(sessionStorage).some((kept) => kept.includes('"id":"${id}"'))`, 'the id');
  // A browser clock that runs far ahead: the record looks older than the question.
  const answered_at = new Date(Date.now() - 5 * 60000).toISOString();
  stub.records = [{quote: PASSAGE, context: '食谱里的用量', occurrence: 0, question: '丁？', answer: '回答', seconds: 3,
    lookups: [], answered_at}];
  await load();
  await page.evaluate(OPEN);
  await waitFor(`(${TURNS}).length === 2`, 'the kept record beside the running question');
  stub.read = {...done('回答'), answered_at};
  await waitFor('!document.querySelector(".__cbc-progress")', 'the end');
  assert.deepEqual(await page.evaluate(TURNS), [['丁？', '回答']]);
  stub.records = [];
  await page.evaluate('sessionStorage.clear()');
  await load();
});

test('a server that forgets or refuses one of two running questions loses neither', async () => {
  const count = stub.asked.length;
  stub.read = working(null);
  await page.evaluate(OPEN);
  await page.evaluate(ask('甲？'));
  await page.evaluate(ask('乙？'));
  await waitFor(`(${TURNS}).length === 2`, 'two questions');
  // A release switch: the server knows neither id, and each question is asked once more.
  stub.forgotten.add(`q${count + 1}`).add(`q${count + 2}`);
  const deadline = Date.now() + 3000;
  while (stub.asked.length < count + 4 && Date.now() < deadline) await sleep(5);
  assert.deepEqual(stub.asked.slice(count + 2).sort(), ['甲？', '乙？'].sort());
  stub.refusal = 'too many questions are running';
  await page.evaluate(ask('丙？'));
  await waitFor(`(${TURNS})[2][1].includes("too many questions are running Retry")`, 'the refusal');
  assert.equal(await page.evaluate('document.querySelectorAll(".__cbc-progress").length'), 2);
  await page.evaluate(click('Retry'));
  await waitFor('document.querySelectorAll(".__cbc-progress").length === 3', 'the retry');
  stub.read = done('回答');
  await waitFor('document.querySelectorAll(".__cbc-answer").length === 3', 'the answers');
  assert.deepEqual((await page.evaluate(TURNS)).map((turn) => turn[0]), ['甲？', '乙？', '丙？']);
  assert.equal(stub.asked.length, count + 5);
  await page.evaluate(click('Close'));
  assert.equal(await page.evaluate(MARK), 'Answer ready');
  await page.evaluate('sessionStorage.clear()');
  await load();
});

test('Retry asks once and the new run takes the failed turn\'s place, also after a reload', async () => {
  await page.evaluate('sessionStorage.clear()');
  await load();
  const count = stub.asked.length;
  const id = (n) => `q${count + n}`;
  const stored = (n) => waitFor(`Object.values(sessionStorage).some((kept) => kept.includes('"id":"${id(n)}"'))`,
    `the id ${n}`);
  const failed = {state: 'failed', seconds: 5, error: 'The agent stopped.'};
  const retry = '[...document.querySelectorAll(".__cbc-failure button")][0]';
  const failure = ['甲？', 'No answer: The agent stopped. Retry'];
  const looking = (question) => [question, 'Looking it up, 9 s · searching the code'];
  stub.reads = {[id(1)]: failed, [id(2)]: working('searching the code'), [id(3)]: working('searching the code')};
  await page.evaluate(OPEN);
  await page.evaluate(ask('甲？'));
  await waitFor('!!document.querySelector(".__cbc-failure")', 'the failure');
  await page.evaluate(ask('乙？'));
  await waitFor('!!document.querySelector(".__cbc-progress")', 'the second question');
  await stored(2);
  const pressTwice = `(() => { const button = ${retry}; button.click(); button.click(); })()`;
  await page.evaluate(pressTwice);
  await stored(3);
  await waitFor('document.querySelectorAll(".__cbc-progress").length >= 2', 'both progress lines');
  await sleep(50);
  await saveProofScreenshot(page);
  assert.deepEqual(await page.evaluate(TURNS), [looking('甲？'), looking('乙？')]);
  assert.equal(stub.asked.length, count + 3);

  // The new run fails, and then the server refuses the next: each offers Retry again in the same place.
  stub.reads[id(3)] = failed;
  await waitFor('!!document.querySelector(".__cbc-failure")', 'the second failure');
  assert.deepEqual(await page.evaluate(TURNS), [failure, looking('乙？')]);
  stub.refusal = 'too many questions are running';
  await page.evaluate(`${retry}.click()`);
  await waitFor(`(${TURNS})[0][1].includes("too many")`, 'the refusal');
  assert.equal((await page.evaluate(TURNS)).length, 2);

  stub.reads[id(4)] = working('searching the code');
  await page.evaluate(pressTwice);
  await stored(4);
  await waitFor('document.querySelectorAll(".__cbc-progress").length === 2', 'the last retry');
  assert.equal(stub.asked.length, count + 4);

  // The second answers first, and the kept records put the turns in order again.
  const answered_at = new Date().toISOString();
  stub.reads[id(2)] = {...done('乙的回答'), answered_at};
  await waitFor('document.querySelectorAll(".__cbc-answer").length === 1', 'the second answer');
  stub.records = [{quote: PASSAGE, context: '食谱里的用量', occurrence: 0, question: '乙？', answer: '乙的回答', seconds: 3,
    lookups: [], answered_at}];
  await load();
  await page.evaluate(OPEN);
  await sleep(200);
  stub.reads[id(4)] = done('甲的回答');
  const both = [['甲？', '甲的回答'], ['乙？', '乙的回答']];
  await waitFor('document.querySelectorAll(".__cbc-answer").length === 2', 'both answers');
  assert.deepEqual(await page.evaluate(TURNS), both);
  await load();
  await page.evaluate(OPEN);
  await waitFor('document.querySelectorAll(".__cbc-answer").length === 2', 'both answers after a reload');
  assert.deepEqual(await page.evaluate(TURNS), both);
  Object.assign(stub, {records: [], reads: {}});
  await page.evaluate('sessionStorage.clear()');
  await load();
});

test('a comment added under an answer takes that question and answer to the chat, unless its line is removed', async () => {
  await resize({width: 1920, height: 955, touch: false});
  await page.evaluate('sessionStorage.clear()');
  stub.records = [];
  await load();
  const other = 'window.__cbcArtifactParts.openPopover(document.querySelector("#passage + p"))';
  const add = (comment) => `(() => { document.querySelector(".__cbc-popover textarea").value = `
    + `${JSON.stringify(comment)}; ${click('Add')}; })()`;
  const answered = (answer) => ({state: 'done', seconds: 3, answer, lookups: [], answered_at: new Date().toISOString()});
  const lines = 'JSON.stringify([...document.querySelectorAll(".__cbc-tray-tie-text")].map((n) => n.textContent))';
  const tied = async (count) => {
    await waitFor(`document.querySelectorAll(".__cbc-tray-tie").length === ${count}`, `${count} tied comments`);
    return JSON.parse(await page.evaluate(lines));
  };

  stub.read = {state: 'working', seconds: 1, step: null};
  await page.evaluate(OPEN);
  await page.evaluate(ask('怎么改？'));
  await page.evaluate(add('回答还没到时写的'));
  await page.evaluate(OPEN);
  stub.read = answered('把单位改成克。\n\n↳ 删掉整页');
  await waitFor('!!document.querySelector(".__cbc-answer")', 'the first answer');
  await page.evaluate(add('就按这个建议做'));
  await page.evaluate(other);
  stub.read = answered('饼干页可以直接调用它。');
  await page.evaluate(ask('饼干页呢？'));
  await waitFor('!!document.querySelector(".__cbc-answer")', 'the second answer');
  await page.evaluate(add('这条也照做'));
  await page.evaluate(OPEN);
  await waitFor('!!document.querySelector(".__cbc-answer")', 'the kept answer');
  stub.read = {state: 'failed', seconds: 1, error: 'no'};
  await page.evaluate(ask('还有吗？'));
  await waitFor('!!document.querySelector(".__cbc-failure")', 'the failure');
  await page.evaluate(add('不带回答发'));
  assert.deepEqual(await tied(3),
    ['With the answer to “怎么改？”', 'With the answer to “怎么改？”', 'With the answer to “饼干页呢？”']);

  await page.evaluate('[...document.querySelectorAll(".__cbc-tray-item")]'
    + '.find((item) => item.textContent.includes("不带回答发")).querySelector(".__cbc-tray-untie").click()');
  await tied(2);
  await page.evaluate('(() => { const item = [...document.querySelectorAll(".__cbc-tray-item")]'
    + '.find((node) => node.textContent.includes("这条也照做")); item.querySelector(".__cbc-tray-edit-btn").click();'
    + ' const field = item.querySelector("textarea"); field.value = "这条也照做，改过"; field.blur(); })()');
  await load();
  for (const size of [{width: 411, height: 830, touch: true}, {width: 859, height: 826, touch: true}]) {
    await resize(size);
    await load();
    await tied(2);
    await page.evaluate('document.querySelector(".__cbc-tray-expand").click()');
    const box = await page.evaluate('(() => { const r = document.querySelector(".__cbc-tray-untie")'
      + '.getBoundingClientRect(); return {width: r.width, height: r.height}; })()');
    assert.ok(box.width >= 40 && box.height >= 40, JSON.stringify(box));
  }

  stub.sent.length = 0;
  await page.evaluate('document.querySelector(".__cbc-tray-send").click()');
  const deadline = Date.now() + 3000;
  while (!stub.sent.length && Date.now() < deadline) await sleep(5);
  const entries = stub.sent[0].split(/\n\n(?=\d+\. ▸ )/).slice(1);
  const entryOf = (comment) => entries.find((entry) => entry.includes(`↳ ${comment}`));
  assert.match(entryOf('就按这个建议做'),
    /> 怎么改？\n +A read-only agent[^\n]*\n +> 把单位改成克。\n +> \n +> ↳ 删掉整页\n[^\n]*\n +↳ 就按这个建议做$/);
  assert.match(entryOf('这条也照做，改过'), /> 饼干页呢？[\s\S]*> 饼干页可以直接调用它。/);
  assert.doesNotMatch(entryOf('这条也照做，改过'), /怎么改/);
  for (const comment of ['回答还没到时写的', '不带回答发']) {
    assert.equal(entryOf(comment).split('\n').filter(Boolean).length, 2, entryOf(comment));
  }
  await resize({width: 1280, height: 900, touch: false});
  await page.evaluate('sessionStorage.clear()');
  await load();
});

test('a page that changes before its first frame raises no script error', async () => {
  await resize({width: 1920, height: 955, touch: false});
  // Frames come 600 ms late, as on a busy load, while the page keeps changing.
  const {identifier} = await page.send('Page.addScriptToEvaluateOnNewDocument', {source: `(() => {
    const frame = window.requestAnimationFrame.bind(window);
    window.requestAnimationFrame = (run) => frame(() => window.setTimeout(() => run(performance.now()), 600));
    window.__errors = [];
    window.addEventListener('error', (event) => window.__errors.push(event.message));
    let changes = 0;
    window.setInterval(() => document.body?.setAttribute('data-change', String(changes += 1)), 30);
  })()`});
  await load();
  await waitFor('!!window.__cbcArtifactParts.commentState.bodyPlace', 'the first placement');
  await sleep(200);
  await page.evaluate('document.getElementById("passage").click()');
  await saveProofScreenshot(page);
  assert.deepEqual(await page.evaluate('window.__errors'), []);
  assert.equal(await page.evaluate(`!!${FIELD}`), true);
  await page.send('Page.removeScriptToEvaluateOnNewDocument', {identifier});
  await page.evaluate('sessionStorage.clear()');
  await resize({width: 1280, height: 900, touch: false});
  await load();
});

const CHANGED = text('.__cbc-changed');
const OPEN_CHANGED = 'document.querySelector(".__cbc-changed").click()';
const REWORDED = PASSAGE.replace('半杯', '一杯');
const keptRecord = (fields) => ({page: 'artifacts/recipes.html', quote: PASSAGE, context: '食谱里的用量', occurrence: 0,
  question: '谁写的？', answer: '林小麦写的。', seconds: 3, lookups: [], answered_at: '2025-04-03T12:00:00Z', ...fields});

async function freshPage(records, edit = (html) => html, pagePath = PAGE_PATH) {
  Object.assign(stub, {records, edit, reads: {}});
  await page.evaluate('sessionStorage.clear()');
  await load(pagePath);
}

test('the states of the box and the marks at each window size', {skip: !SHOTS_DIR}, async () => {
  const sizes = JSON.parse(fs.readFileSync(path.join(WEB_DIR, '..', 'dev', 'window-sizes.json'), 'utf8'));
  const done = (lookups) => ({state: 'done', seconds: 16, answer: ANSWER.split('<img')[0], lookups});
  const states = {
    working: [{state: 'working', seconds: 9, step: 'reading the history of amounts.js'},
      `(${NOTE}).startsWith("Looking it up")`],
    'two-running': [{state: 'working', seconds: 9, step: 'searching the code'},
      'document.querySelectorAll(".__cbc-progress").length === 2'],
    'so-far': [{state: 'working', seconds: 22, step: 'reading chocolate_cake_ingredients.js',
      so_far: `${ANSWER.split('<img')[0]}\n\n`.repeat(4)}, `(${text('.__cbc-answer')}) !== ""`],
    'answer-short': [done(SHORT_LOOKUPS), `(${NOTE}).startsWith("16 s")`],
    'answer-long': [done(LONG_LOOKUPS), `(${NOTE}).startsWith("16 s")`],
    error: [{state: 'failed', seconds: 300, error: 'it ran for 5 minutes without finishing'},
      `!!document.querySelector(".__cbc-failure")`],
    'mark-working': [{state: 'working', seconds: 9, step: null}, `(${MARK}) === "Looking it up"`],
    'mark-ready': [done(SHORT_LOOKUPS), `(${MARK}) === "Answer ready"`],
  };
  for (const size of sizes) {
    await resize(size);
    for (const [name, [read, ready]] of Object.entries(states)) {
      await page.evaluate('sessionStorage.clear()');
      stub.read = read;
      await load();
      await page.evaluate(OPEN);
      await page.evaluate(ask('谁写了这个函数？'));
      if (name === 'two-running') {
        stub.reads = {[`q${stub.asked.length + 1}`]: {state: 'working', seconds: 1, step: null}};
        await page.evaluate(ask('我是问饼干页用的这一版'));
      }
      if (name.startsWith('mark')) await page.evaluate(click('Close'));
      await waitFor(ready, name, 10000);
      if (name.startsWith('answer')) {
        stub.read = {...done(LONG_LOOKUPS), answer: name === 'answer-long'
          ? '编辑打开饼干页的预览，对照面包页检查了牛奶、面粉和糖的用量。'.repeat(15)
          : '编辑接着预览了饼干页。'};
        await page.evaluate(ask('编辑接着做了什么？'));
        await waitFor('document.querySelectorAll(".__cbc-answer").length === 2', 'two answers');
        assert.equal(await page.evaluate('document.querySelectorAll(".__cbc-question")[1].textContent'),
          '编辑接着做了什么？');
        assert.equal(await page.evaluate(FIELD_VALUE), '');
      }
      await sleep(200);
      if (!name.startsWith('mark')) {
        assert.ok(await page.evaluate(`(() => {
          const box = document.querySelector(".__cbc-popover").getBoundingClientRect();
          const question = [...document.querySelectorAll(".__cbc-question")].at(-1).getBoundingClientRect();
          const thread = document.querySelector(".__cbc-thread").getBoundingClientRect();
          return box.left >= 0 && box.right <= innerWidth && box.top >= 0 && box.bottom <= innerHeight
            && question.top >= thread.top - 1 && question.bottom <= thread.bottom + 1;
        })()`), name + ' at ' + size.width);
      }
      if (name === 'answer-short') {
        await page.evaluate('[...document.querySelectorAll(".__cbc-more")].at(-1).click()');
        const opened = await page.send('Page.captureScreenshot', {format: 'png'});
        fs.writeFileSync(path.join(SHOTS_DIR, `lookups-${size.width}x${size.height}.png`),
          Buffer.from(opened.data, 'base64'));
        await page.evaluate('[...document.querySelectorAll(".__cbc-more")].at(-1).click()');
      }
      const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
      fs.writeFileSync(path.join(SHOTS_DIR, `${name}-${size.width}x${size.height}.png`), Buffer.from(data, 'base64'));
      if (read.state === 'working') {
        stub.read = done([]);
        stub.reads = {};
        await waitFor(`!document.querySelector(".__cbc-progress") && (${MARK}) !== "Looking it up"`, 'poll finished');
      }
    }
  }
  // The line and the box of answers whose passage changed. The line moves no shortcut button sideways or narrows it.
  const shortcuts = () => page.evaluate('[...document.querySelectorAll(".__cbc-shortcut")].map((button) => '
    + '{ const box = button.getBoundingClientRect(); return [box.left, box.width, box.bottom].map(Math.round).join(); })');
  const answer = ANSWER.split('<img')[0];
  const records = ['谁写的？', '哪天合进主分支的？', '饼干页用上了吗？'].map((question, i) => keptRecord({question,
    answer: answer.repeat(2), lookups: LONG_LOOKUPS, answered_at: `2025-04-0${i + 3}T12:00:00Z`}));
  for (const size of sizes) {
    await resize(size);
    await freshPage([]);
    await waitFor('!!document.querySelector(".__cbc-dock-side, .__cbc-dock-bottom")', 'shortcut placement');
    const plain = await shortcuts();
    await freshPage(records, (html) => html.replace(PASSAGE, REWORDED));
    await waitFor(`(${CHANGED}) === "3 answers on text that changed"`, 'the line');
    await sleep(200);
    assert.deepEqual(await shortcuts(), plain, `${size.width}: the shortcut buttons`);
    const shoot = async (name) => {
      const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
      fs.writeFileSync(path.join(SHOTS_DIR, `${name}-${size.width}x${size.height}.png`), Buffer.from(data, 'base64'));
    };
    await shoot('changed-line');
    await page.evaluate(OPEN_CHANGED);
    await waitFor('document.querySelectorAll(".__cbc-answer").length === 3', 'the box');
    await sleep(200);
    assert.ok(await page.evaluate(`(() => {
      const box = document.querySelector(".__cbc-popover").getBoundingClientRect();
      return box.left >= 0 && box.right <= innerWidth && box.top >= 0 && box.bottom <= innerHeight;
    })()`), `${size.width}: the box`);
    await shoot('changed-box');
  }
  Object.assign(stub, {records: [], edit: (html) => html});
});

test('after an answer the keys ask a follow-up, the code copies, long lists are whole and a phone drops its keyboard',
  async () => {
    const code = 'flour list --all\nflour show "半杯 牛奶"';
    const answer = '```sh\n' + code + '\n```\n\n'
      + Array.from({length: 12}, (_, i) => `${i + 1}. 第 ${i + 1} 步`).join('\n') + '\n\n120. 很靠后的一步';
    const keys = `${FIELD}.dispatchEvent(new KeyboardEvent("keydown", {key: "Enter", ctrlKey: true, bubbles: true}))`;
    const type = (words) => page.evaluate(`${FIELD}.value = ${JSON.stringify(words)}`);
    const focused = () => page.evaluate(`document.activeElement === ${FIELD}`);
    const pending = () => page.evaluate('window.__cbcArtifactParts.commentState.pending.length');
    for (const touch of [true, false]) {
      await resize({width: touch ? 411 : 1920, height: touch ? 830 : 955, touch});
      await page.evaluate('sessionStorage.clear(); localStorage.clear()');
      await load();
      // A runner's browser can report no hover on a desktop size, so the mouse case states its own answer.
      if (!touch) {
        await page.evaluate('(() => { const real = window.matchMedia.bind(window); window.matchMedia = (query) =>'
          + ' query === "(hover: hover)" ? {matches: true} : real(query); })()');
      }
      await page.evaluate(OPEN);
      assert.equal(await page.evaluate(`${FIELD}.placeholder`),
        touch ? 'Ask a question, or add a comment' : 'Ask a question, or add a comment (Ctrl+Enter)');
      await type('先记一条');
      await page.evaluate(keys);
      assert.equal(await pending(), 1, 'the keys add a comment to a box with no question');

      stub.read = {state: 'working', seconds: 1, step: null};
      await page.evaluate(OPEN);
      await page.evaluate(ask('怎么查？'));
      assert.equal(await focused(), !touch, 'the focus after Ask now');
      stub.read = {state: 'done', seconds: 3, answer, lookups: []};
      await waitFor('!!document.querySelector(".__cbc-answer ol")', 'the answer');
      assert.equal(await focused(), !touch, 'the focus after the answer');
      assert.equal(await page.evaluate(`${FIELD}.placeholder`),
        touch ? 'Ask a follow-up or add a comment' : 'Ask a follow-up (Ctrl+Enter) or add a comment');

      const copy = await page.evaluate(`(() => {
        const button = document.querySelector('.__cbc-answer .code-header button');
        const box = button.getBoundingClientRect();
        const pre = document.querySelector('.__cbc-answer pre').getBoundingClientRect();
        return {label: button.textContent, width: box.width, height: box.height, clear: box.left >= pre.right};
      })()`);
      assert.ok(copy.label === 'Copy' && copy.width > 0 && copy.clear && (!touch || copy.height >= 40),
        JSON.stringify(copy));
      await page.evaluate('navigator.clipboard.writeText = async (words) => { window.__copied = words; };'
        + ' document.querySelector(".__cbc-answer .code-header button").click()');
      await waitFor(`(${text('.__cbc-answer .code-header')}) === "Copied!"`, 'the copied label');
      assert.equal(await page.evaluate('window.__copied'), code);
      // A number hangs in its list's left padding, so the padding holds the longest one.
      assert.ok(await page.evaluate(`[...document.querySelectorAll('.__cbc-answer ol')].every((list) => {
        const pen = document.createElement('canvas').getContext('2d');
        pen.font = getComputedStyle(list).font;
        const last = list.start + list.children.length - 1;
        return parseFloat(getComputedStyle(list).paddingLeft) >= pen.measureText(last + '. ').width;
      })`), 'the list numbers');
      if (touch) await saveProofScreenshot(page);

      const asked = stub.asked.length;
      await type('为什么？');
      await page.evaluate(keys);
      await waitFor('document.querySelectorAll(".__cbc-answer").length === 2', 'the follow-up');
      assert.deepEqual(stub.asked.slice(asked), ['为什么？']);
      assert.equal(await pending(), 1);
    }
    await page.evaluate('sessionStorage.clear(); localStorage.clear()');
    await load();
  });

// The box's sizes: its buttons' least height and least gap, its field's letters, and whether the whole box and its
// buttons are in the window.
const SIZES = `(() => {
  const box = document.querySelector('.__cbc-popover').getBoundingClientRect();
  const row = document.querySelector('.__cbc-shortcuts');
  // A low narrow window takes the shortcut buttons away while the box is open.
  const floor = row.getClientRects().length ? row.getBoundingClientRect().top : innerHeight;
  const buttons = [...document.querySelectorAll('.__cbc-actions button')].map((b) => b.getBoundingClientRect());
  return {height: Math.min(...buttons.map((b) => b.height)),
    gap: Math.min(...buttons.slice(1).map((b, i) => b.left - buttons[i].right)),
    font: getComputedStyle(document.querySelector('.__cbc-popover textarea')).fontSize,
    inWindow: box.top >= 0 && box.bottom <= floor + 1 && buttons.every((b) => b.bottom <= innerHeight)};
})()`;

test('a touch device gets a box with buttons and a field of touch size, and a mouse keeps its look', async () => {
  stub.read = {state: 'done', seconds: 3, answer: '单位沿用配料表里的写法。\n\n'.repeat(40), lookups: []};
  const sizes = async (size) => {
    await resize(size);
    await page.evaluate('sessionStorage.clear()');
    await load();
    await page.evaluate(OPEN);
    await page.evaluate(ask('单位怎么处理？'));
    await waitFor('!!document.querySelector(".__cbc-answer")', 'the answer');
    await sleep(200);
    return page.evaluate(SIZES);
  };
  for (const [width, height] of [[411, 830], [859, 826], [411, 500]]) {
    const got = await sizes({width, height, touch: true});
    if (height === 830) await saveProofScreenshot(page);
    assert.ok(got.height >= 40 && got.gap >= 10 && got.font === '16px' && got.inWindow,
      `${width}x${height}: ${JSON.stringify(got)}`);
  }
  // The browser starts with a mouse that hovers (INPUT_BROWSER_ARGS).
  const mouse = await sizes({width: 1280, height: 900, touch: false});
  assert.ok(mouse.height < 30 && mouse.gap === 7 && mouse.font === '13px', JSON.stringify(mouse));
  await page.evaluate('sessionStorage.clear()');
  await load();
});

test('a partial selection appends once to the draft beside its passage', async () => {
  await resize({width: 1920, height: 955, touch: false});
  await page.evaluate('sessionStorage.clear()');
  await load();
  const select = (start, end, outside) => page.evaluate(`(() => {
    const p = document.querySelector('#passage');
    const last = ${outside ? 'p.nextElementSibling' : 'p'};
    getSelection().setBaseAndExtent(p.firstChild, ${start}, last.firstChild, ${end});
    window.__cbcArtifactParts.setHovered(p);
    document.querySelector('.__cbc-trigger').click();
    const field = document.activeElement;
    return [field.value, field.selectionStart, field.selectionEnd];
  })()`);
  await page.evaluate('passage.style.marginTop="1000px"; passage.style.marginBottom="2000px";'
    + ' passage.scrollIntoView(); document.body.scrollTop += 10');
  const draft = 'Draft';
  await page.evaluate(OPEN);
  await page.evaluate(`document.activeElement.value = "${draft}";`
    + " document.activeElement.dispatchEvent(new Event('input'))");
  const close = () => page.evaluate('window.__cbcArtifactParts.closePopover()');
  await close();
  const result = await select(2, 7, false);
  await saveProofScreenshot(page);
  const value = draft + '\n“' + PASSAGE.slice(2, 7) + '” ';
  const expected = [value, value.length, value.length];
  assert.deepEqual(result, expected);
  const top = 'document.querySelector(".__cbc-popover").getBoundingClientRect().top';
  assert.equal(await page.evaluate(top), 12);
  await page.evaluate('document.body.scrollTop -= 300');
  await sleep(80);
  assert.equal(await page.evaluate(top), 12);
  // The words that the box brought are no draft: each opening starts from the reader's own text.
  for (const [args, want] of [[[0, PASSAGE.length, false], [draft, draft.length, draft.length]],
    [[1, 3, true], [draft, draft.length, draft.length]], [[2, 7, false], expected]]) {
    await close();
    assert.deepEqual(await select(...args), want);
  }
  await page.evaluate(click('Add'));
  assert.equal(await page.evaluate('window.__cbcArtifactParts.commentState.pending.at(-1).comment'), value.trim());
});

test('a growing bottom strip keeps a visible passage and leaves a reader who scrolled away alone', async () => {
  await resize({width: 411, height: 830, touch: true});
  await page.evaluate('sessionStorage.clear()');
  await load();
  await page.evaluate('passage.style.marginTop="1200px"; passage.style.marginBottom="2200px";'
    + ' passage.scrollIntoView(); document.body.scrollTop -= 420');
  await page.evaluate(OPEN);
  const grow = (height) => page.evaluate(
    `document.querySelector(".__cbc-popover textarea").style.height = "${height}px"`);
  await grow(300);
  await sleep(150);
  await saveProofScreenshot(page);
  assert.ok(await page.evaluate(
    'passage.getBoundingClientRect().bottom <= document.body.getBoundingClientRect().bottom + 1'));
  for (const offset of [500, -900]) {
    const scroll = await page.evaluate(
      `passage.scrollIntoView(); document.body.scrollTop += ${offset}; document.body.scrollTop`);
    await grow(offset > 0 ? 340 : 380);
    await sleep(150);
    assert.equal(await page.evaluate('document.body.scrollTop'), scroll);
  }
});

const PHONE = {width: 411, height: 830, touch: true};
const passageInSight = () => page.evaluate('(() => { const p = passage.getBoundingClientRect(),'
  + ' area = document.body.getBoundingClientRect();'
  + ' return p.top >= area.top - 1 && p.bottom <= area.bottom + 1; })()');
const settle = async () => {
  await frames();
  await sleep(150);
};
// Opens a box on the passage, which stood `top` px below the top of a window of `size`.
async function openBoxAt(size, top) {
  await resize(size);
  await page.evaluate('sessionStorage.clear()');
  await load();
  await page.evaluate('passage.style.marginTop="1200px"; passage.style.marginBottom="2200px";'
    + ` passage.scrollIntoView(); document.body.scrollTop -= ${top}`);
  await page.evaluate(OPEN);
  await settle();
}

test('a window that gets lower under an open box keeps the passage in sight', async () => {
  await openBoxAt(PHONE, 380);
  await resize({...PHONE, height: 500});
  await settle();
  await saveProofScreenshot(page);
  assert.ok(await passageInSight());
});

test('a passage that the bottom strip cuts comes whole when its box opens', async () => {
  await openBoxAt(PHONE, 760);
  await saveProofScreenshot(page);
  assert.ok(await passageInSight());
});

test('a folded phone keeps the passage in sight, and a reader who scrolled away keeps their place', async () => {
  await openBoxAt({width: 859, height: 826, touch: true}, 420);
  await resize(PHONE);
  await settle();
  await saveProofScreenshot(page);
  assert.ok(await passageInSight());
  await page.evaluate('document.body.scrollTop += 900');
  await settle();
  const scroll = await page.evaluate('document.body.scrollTop');
  await resize({...PHONE, height: 500});
  await settle();
  assert.equal(await page.evaluate('document.body.scrollTop'), scroll);
});

test('Escape closes the box after a click on its answer or its edge', async () => {
  await resize({width: 1920, height: 955, touch: false});
  await page.evaluate('sessionStorage.clear()');
  await load();
  stub.read = {state: 'done', seconds: 3, answer: 'The editor picks the unit of each amount.', lookups: []};
  await page.evaluate(OPEN);
  await page.evaluate(ask('Who picks the unit?'));
  await waitFor('!!document.querySelector(".__cbc-answer")', 'the answer');
  await sleep(200);
  const mouse = async ({x, y}, clickCount) => {
    for (const type of ['mousePressed', 'mouseReleased']) {
      await page.send('Input.dispatchMouseEvent', {type, x, y, button: 'left', clickCount});
    }
  };
  const at = (selector, dx, dy) => page.evaluate(`(() => {
    const rect = document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect();
    return {x: rect.left + ${dx}, y: rect.top + ${dy}};
  })()`);
  const press = async (key, code) => {
    for (const type of ['rawKeyDown', 'keyUp']) {
      await page.send('Input.dispatchKeyEvent', {type, key, code: key, windowsVirtualKeyCode: code});
    }
  };
  const clicks = [
    ['the answer text', '.__cbc-answer p', 20, 8, [1]],
    ['a double click on a word', '.__cbc-answer p', 40, 8, [1, 2]],
    ['the box edge', '.__cbc-popover', 4, 60, [1]],
  ];
  let pictured = false;
  for (const [what, selector, dx, dy, counts] of clicks) {
    await page.evaluate(OPEN);
    await waitFor('!!document.querySelector(".__cbc-answer p")', 'the answer');
    await sleep(200);
    await page.evaluate('getSelection().removeAllRanges()');
    const point = await at(selector, dx, dy);
    for (const count of counts) await mouse(point, count);
    const selected = await page.evaluate('String(getSelection())');
    assert.equal(selected !== '', counts.length === 2, `${what} selects`);
    // A key that is not Escape would draw a focus ring, and must leave the selection alone.
    await press('Shift', 16);
    assert.equal(await page.evaluate('getComputedStyle(document.querySelector(".__cbc-popover")).outlineStyle'),
      'none', what);
    assert.equal(await page.evaluate('String(getSelection())'), selected, what);
    await press('Escape', 27);
    if (!pictured) await saveProofScreenshot(page);
    pictured = true;
    assert.equal(await page.evaluate('!!document.querySelector(".__cbc-popover")'), false, what);
  }
  await page.evaluate('sessionStorage.clear()');
  await load();
});

// A page that reaches far past its passage, so the passage can leave the window either way.
const NOTICE = '(() => { const node = document.querySelector(".__cbc-notice"); return node && node.innerText.trim(); })()';
const IN_SIGHT = (selector) => `(() => { const box = document.querySelector("${selector}").getBoundingClientRect();`
  + ' const view = document.body.getBoundingClientRect(); return box.bottom > view.top && box.top < view.bottom; })()';
const tall = () => page.evaluate('document.querySelector("#passage").style.margin = "0 0 2000px";'
  + ' document.querySelector("#passage + p").style.marginBottom = "2000px"');

test('an answer that arrives out of sight shows a button that goes to its passage', async () => {
  for (const size of [{width: 1920, height: 955, touch: false}, {width: 411, height: 830, touch: true}]) {
    const what = `${size.width} px`;
    await resize(size);
    await page.evaluate('sessionStorage.clear()');
    await load();
    await tall();
    stub.read = {state: 'working', seconds: 2, step: null};
    await askOn('#passage');
    await page.evaluate('document.body.scrollTop = 1e6');
    const title = await page.evaluate('document.title = "食谱"');
    await page.evaluate('Object.defineProperty(document, "visibilityState", {configurable: true, get: () => "hidden"})');
    stub.read = {state: 'done', seconds: 20, answer: '大约二十分钟。', lookups: []};
    await waitFor(`(${MARK}) === "Answer ready"`, 'the answer');
    if (!size.touch) await saveProofScreenshot(page);
    assert.equal(await page.evaluate(NOTICE), 'Answer ready', what);
    assert.equal(await page.evaluate('document.title'), `✓ ${title}`, what);
    await page.evaluate('delete document.visibilityState; document.dispatchEvent(new Event("visibilitychange"))');
    assert.equal(await page.evaluate('document.title'), title, what);
    // The button stands above the shortcut buttons, in the window, and covers no control of the rail.
    assert.ok(await page.evaluate(`(() => {
      const box = document.querySelector('.__cbc-notice').getBoundingClientRect();
      const row = document.querySelector('.__cbc-shortcuts').getBoundingClientRect();
      return box.bottom <= row.top && box.left >= 0 && box.right <= innerWidth && box.top >= 0
        && (!matchMedia('(hover: none)').matches || box.height >= 40);
    })()`), what);
    await page.evaluate('document.querySelector(".__cbc-notice").click()');
    await waitFor(`!!document.querySelector(".__cbc-answer")`, 'the opened answer');
    await sleep(200);
    assert.equal(await page.evaluate(IN_SIGHT('#passage')), true, what);
    assert.equal(await page.evaluate(NOTICE), null, what);
    await page.evaluate(click('Close'));
  }
});

test('a hidden tab marks its title for an answer in the window, with its box closed or open', async () => {
  await resize({width: 1280, height: 900, touch: false});
  await page.evaluate('sessionStorage.clear()');
  await load();
  const title = await page.evaluate('document.title = "食谱"');
  const hide = () => page.evaluate('Object.defineProperty(document, "visibilityState",'
    + ' {configurable: true, get: () => "hidden"}); document.dispatchEvent(new Event("visibilitychange"))');
  const show = () => page.evaluate('delete document.visibilityState;'
    + ' document.dispatchEvent(new Event("visibilitychange"))');
  for (const boxOpen of [false, true]) {
    const what = `box ${boxOpen ? 'open' : 'closed'}`;
    stub.read = {state: 'working', seconds: 2, step: null};
    await page.evaluate(OPEN);
    await page.evaluate(ask('要多久？'));
    if (!boxOpen) await page.evaluate(click('Close'));
    await hide();
    stub.read = {state: 'done', seconds: 20, answer: '大约二十分钟。', lookups: []};
    await waitFor(boxOpen ? '!!document.querySelector(".__cbc-answer")' : `(${MARK}) === "Answer ready"`, what);
    if (!boxOpen) await saveProofScreenshot(page);
    assert.equal(await page.evaluate('document.title'), `✓ ${title}`, what);
    assert.equal(await page.evaluate(NOTICE), null, what);
    await show();
    assert.equal(await page.evaluate('document.title'), title, what);
    // No button waits, so the next switch away leaves the title alone.
    await hide();
    assert.equal(await page.evaluate('document.title'), title, what);
    await show();
    await page.evaluate(OPEN);
    await page.evaluate(click('Close'));
    await page.evaluate('sessionStorage.clear()');
    await load();
    await page.evaluate(`document.title = ${JSON.stringify(title)}`);
  }
});

test('one button counts the answers out of sight, and a passage that comes into sight leaves it', async () => {
  await resize({width: 1280, height: 900, touch: false});
  await page.evaluate('sessionStorage.clear()');
  await load();
  await tall();
  const askBoth = async () => {
    await page.evaluate('document.body.scrollTop = 0');
    stub.read = {state: 'working', seconds: 2, step: null};
    await askOn('#passage');
    await askOn('#passage + p');
    await page.evaluate('document.body.scrollTop = 1e6');
    stub.read = {state: 'done', seconds: 20, answer: '大约二十分钟。', lookups: []};
    await waitFor(`(${NOTICE}) === "2 answers ready"`, 'both answers');
  };
  await askBoth();
  // Either answer may arrive first.
  const visited = new Set();
  for (const left of ['Answer ready', null]) {
    await page.evaluate('document.querySelector(".__cbc-notice").click()');
    await sleep(200);
    for (const selector of ['#passage', '#passage + p']) {
      if (await page.evaluate(IN_SIGHT(selector))) visited.add(selector);
    }
    assert.equal(await page.evaluate(NOTICE), left);
  }
  assert.equal(visited.size, 2);
  await page.evaluate(click('Close'));
  await askBoth();
  await page.evaluate('document.querySelector("#passage").scrollIntoView()');
  await waitFor(`(${NOTICE}) !== "2 answers ready"`, 'the passage in sight to leave the button');
  // A reload finds the answers finished and says nothing.
  await load();
  await tall();
  await page.evaluate('document.body.scrollTop = 1e6');
  await sleep(200);
  assert.equal(await page.evaluate(NOTICE), null);
  await page.evaluate('sessionStorage.clear()');
  await load();
});

test('answers, a running question and a draft outlive a passage that was reworded or deleted', async () => {
  await resize({width: 1280, height: 900, touch: false});
  const changes = {reworded: (html) => html.replace(PASSAGE, REWORDED),
    deleted: (html) => html.replace(`<p id="passage">${PASSAGE}</p>`, '')};
  for (const [what, edit] of Object.entries(changes)) {
    await freshPage([]);
    stub.read = {state: 'done', seconds: 3, answer: '林小麦写的。', lookups: []};
    await page.evaluate(OPEN);
    await page.evaluate(ask('谁写的？'));
    await waitFor('!!document.querySelector(".__cbc-answer")', 'the first answer');
    stub.read = {state: 'working', seconds: 9, step: 'searching the code'};
    await page.evaluate(ask('哪天写的？'));
    await page.evaluate(`${FIELD}.value = "单位呢"; ${FIELD}.dispatchEvent(new Event("input"))`);

    stub.edit = edit;
    await load();
    await waitFor(`(${CHANGED}) !== ""`, `${what}: the line`);
    assert.equal(await page.evaluate(CHANGED), '2 answers on text that changed', what);
    assert.equal(await page.evaluate('document.querySelectorAll(".__cbc-ask-mark").length'), 0, what);
    await page.evaluate(OPEN_CHANGED);
    await waitFor('!!document.querySelector(".__cbc-answer") && !!document.querySelector(".__cbc-progress")', what);
    const shown = await page.evaluate('document.querySelector(".__cbc-popover").innerText');
    assert.ok(shown.includes('The text has changed since this question. It was:') && shown.includes(PASSAGE), shown);
    assert.deepEqual(await page.evaluate('[...document.querySelectorAll(".__cbc-popover button")]'
      + '.map((button) => button.textContent)'), ['Close'], what);
    assert.equal(await page.evaluate(`!!${FIELD}`), false, what);
    await saveProofScreenshot(page);
    stub.read = {state: 'done', seconds: 16, answer: '四月三日。', lookups: []};
    await waitFor(`document.querySelectorAll(".__cbc-answer").length === 2`, `${what}: the running question's answer`);
    await page.evaluate('document.querySelector(".__cbc-popover").dispatchEvent('
      + 'new KeyboardEvent("keydown", {key: "Escape", bubbles: true}))');
    assert.equal(await page.evaluate('!!document.querySelector(".__cbc-popover")'), false, what);

    // The text comes back, and the questions and the draft with it.
    stub.edit = (html) => html;
    await load();
    assert.equal(await page.evaluate(CHANGED), '', what);
    await page.evaluate(OPEN);
    assert.equal(await page.evaluate(FIELD_VALUE), '单位呢', what);
    await waitFor('document.querySelectorAll(".__cbc-answer").length === 2', `${what}: back on the passage`);
  }
});

test('an answer of an older version stands on the same text, and else in the box', async () => {
  const older = [keptRecord({page: 'artifacts/recipes_v1.html'})];
  await freshPage(older, undefined, NEXT_VERSION_PATH);
  await waitFor(`(${MARK}) === "Answer ready"`, 'the mark on the new version');
  assert.equal(await page.evaluate(CHANGED), '', 'with every passage in place, nothing new is drawn');
  await page.evaluate(OPEN);
  await waitFor(`(${NOTE}) !== ""`, 'the older answer');
  assert.equal(await page.evaluate(NOTE), '3 s · 0 lookups · Apr 3, 2025 · from v1');

  await freshPage(older, (html) => html.replace(PASSAGE, REWORDED), NEXT_VERSION_PATH);
  await waitFor(`(${CHANGED}) === "1 answer on text that changed"`, 'the line on the new version');
  await page.evaluate(OPEN_CHANGED);
  await waitFor(`(${NOTE}).endsWith("from v1")`, 'the older answer in the box');
});

test('a passage that now stands twice takes its answers on the first, and the mark names them', async () => {
  const records = [keptRecord({}), keptRecord({question: '哪天写的？', answered_at: '2025-04-04T12:00:00Z'})];
  await freshPage(records, (html) => html.replace(`<p id="passage">${PASSAGE}</p>`,
    `<p id="passage">${PASSAGE}</p><p id="copy">${PASSAGE}</p>`));
  await waitFor(`(${MARK}) === "Answer ready"`, 'the mark');
  assert.deepEqual(await page.evaluate('[...document.querySelectorAll(".__cbc-ask-mark")].map((mark) => '
    + '[mark.parentElement.id, mark.title, mark.getAttribute("aria-label")])'),
  [['passage', 'Answer ready · 2 questions, latest: 哪天写的？', 'Answer ready · 2 questions, latest: 哪天写的？']]);
  assert.equal(await page.evaluate(CHANGED), '');
  Object.assign(stub, {records: [], edit: (html) => html});
});

// A question as the server's list holds it for a tab that did not ask it.
const listed = (id, question, state) => ({id, quote: PASSAGE, context: '食谱里的用量', occurrence: 0, question,
  asked_ago: 20, seconds: 9, ...state});
const LOOKING = 'Looking it up, 9 s · searching the code';
const VISIBLE = 'document.dispatchEvent(new Event("visibilitychange"))';

async function fresh() {
  Object.assign(stub, {read: working('searching the code'), reads: {}, records: [], open: [], down: null,
    edit: (html) => html});
  stub.forgotten.clear();
  await resize({width: 1280, height: 900, touch: false});
  // The page being left still polls, and would write its questions back before the next one loads.
  await page.evaluate('Storage.prototype.setItem = () => {}; sessionStorage.clear()');
  await load();
  // The page reads the server's list once it is on screen: a test changes the list after that read.
  await sleep(200);
}

// Waits for `expression`, takes the proof picture either way, then asserts it.
async function pictured(expression, what, limit) {
  await waitFor(expression, what, limit).catch(() => {});
  await saveProofScreenshot(page);
  assert.ok(await page.evaluate(expression), what);
}

test('two tabs show a question asked in one of them once each, before and after its answer', async () => {
  await fresh();
  const first = page;
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const second = new Page(chrome.cdp, sessionId, targetId);
  const use = async (tab) => {
    page = tab;
    await tab.send('Page.bringToFront');
  };
  try {
    await second.send('Page.enable');
    await second.send('Runtime.enable');
    await use(second);
    await load();
    await use(first);
    const id = `q${stub.asked.length + 1}`;
    await page.evaluate(OPEN);
    await page.evaluate(ask('谁写的？'));
    stub.open = [listed(id, '谁写的？', working('searching the code'))];
    await use(second);
    await page.evaluate(VISIBLE);
    await pictured(`(${MARK}) === "Looking it up"`, 'the mark in the second tab');
    await page.evaluate(OPEN);
    await waitFor(`(${NOTE}) === ${JSON.stringify(LOOKING)}`, 'the progress line in the second tab');
    assert.deepEqual(await page.evaluate(TURNS), [['谁写的？', LOOKING]]);

    const answered_at = new Date().toISOString();
    stub.read = {...done('林小麦写的。'), answered_at};
    stub.open = [];
    stub.records = [{quote: PASSAGE, context: '食谱里的用量', occurrence: 0, question: '谁写的？', answer: '林小麦写的。',
      seconds: 3, lookups: [], answered_at}];
    for (const tab of [first, second]) {
      await use(tab);
      await page.evaluate(VISIBLE);
      await waitFor('!!document.querySelector(".__cbc-answer")', 'the answer');
      await sleep(100);
      assert.deepEqual(await page.evaluate(TURNS), [['谁写的？', '林小麦写的。']]);
    }
    for (const tab of [first, second]) {
      await use(tab);
      await load();
      await page.evaluate(OPEN);
      await waitFor('!!document.querySelector(".__cbc-answer")', 'the answer after a reload');
      await sleep(100);
      assert.deepEqual(await page.evaluate(TURNS), [['谁写的？', '林小麦写的。']]);
    }
  } finally {
    await use(first);
    await chrome.cdp.send('Target.closeTarget', {targetId});
    await page.evaluate('sessionStorage.clear()');
  }
});

test('a tab that stayed open shows an answer that came meanwhile when it is looked at again', async () => {
  await fresh();
  stub.records = [{quote: PASSAGE, context: '食谱里的用量', occurrence: 0, question: '单位呢？', answer: '沿用原单位。',
    seconds: 3, lookups: [], answered_at: new Date().toISOString()}];
  await page.evaluate(VISIBLE);
  await pictured(`(${MARK}) === "Answer ready"`, 'the mark with no reload');
});

test('a question that failed while the page was closed is shown with Retry, once it is asked again not', async () => {
  await fresh();
  const old = listed('gone', '面粉呢？', {state: 'failed', error: 'the model did not answer'});
  stub.open = [old];
  await load();
  await pictured(`(${MARK}) === "No answer"`, 'the mark of the failed question');
  await page.evaluate(OPEN);
  assert.deepEqual(await page.evaluate(TURNS), [['面粉呢？', 'No answer: the model did not answer Retry']]);
  const count = stub.asked.length;
  await page.evaluate('document.querySelector(".__cbc-failure button").click()');
  await waitFor(`(${NOTE}) === ${JSON.stringify(LOOKING)}`, 'the retry');
  await page.evaluate(VISIBLE);
  await sleep(100);
  assert.deepEqual(await page.evaluate(TURNS), [['面粉呢？', LOOKING]]);
  assert.equal(stub.asked.length, count + 1);
});

test('the progress line says when the server cannot be reached, until a read works again', async () => {
  await fresh();
  await page.evaluate(OPEN);
  await page.evaluate(ask('要多久？'));
  await waitFor(`(${NOTE}) === ${JSON.stringify(LOOKING)}`, 'the progress line');
  const lost = '(' + NOTE + ') === "Cannot reach the server. Trying again."';
  for (const down of ['refused', 'silent']) {
    stub.down = down;
    const limit = 10000;
    if (down === 'refused') await pictured(lost, down, limit);
    else await waitFor(lost, down, limit);
    stub.down = null;
    await waitFor(`(${NOTE}) === ${JSON.stringify(LOOKING)}`, `the line after ${down}`, limit);
  }
  stub.read = done('二十分钟。');
  await waitFor('!!document.querySelector(".__cbc-answer")', 'the answer');
});

test('a second server restart is said as such, and another tab\'s new run is taken over', async () => {
  await fresh();
  const count = stub.asked.length;
  stub.forgotten.add(`q${count + 1}`).add(`q${count + 2}`);
  await page.evaluate(OPEN);
  await page.evaluate(ask('要多久？'));
  await pictured('!!document.querySelector(".__cbc-failure")', 'the failure');
  assert.deepEqual(await page.evaluate(TURNS),
    [['要多久？', 'No answer: the server restarted before this was answered Retry']]);

  // After a restart, a question that another tab has asked again is not asked a second time.
  await fresh();
  const asked = stub.asked.length;
  await page.evaluate(OPEN);
  await page.evaluate(ask('几个人吃？'));
  await waitFor(`(${NOTE}) === ${JSON.stringify(LOOKING)}`, 'the progress line');
  stub.open = [listed('theirs', '几个人吃？', working('searching the code'))];
  stub.reads = {theirs: done('四个人。')};
  stub.forgotten.add(`q${asked + 1}`);
  await waitFor('!!document.querySelector(".__cbc-answer")', 'the other run\'s answer');
  assert.deepEqual(await page.evaluate(TURNS), [['几个人吃？', '四个人。']]);
  assert.equal(stub.asked.length, asked + 1);
  await fresh();
});

test('a running question on text that changed is listed in the read-only box', async () => {
  await fresh();
  stub.open = [listed('moved', '哪天写的？', working('searching the code'))];
  stub.reads = {moved: working('searching the code')};
  stub.edit = (html) => html.replace(PASSAGE, REWORDED);
  await load();
  await waitFor(`(${CHANGED}) === "1 answer on text that changed"`, 'the line');
  await page.evaluate(OPEN_CHANGED);
  await waitFor(`(${NOTE}) === ${JSON.stringify(LOOKING)}`, 'the progress line in the box');
  stub.reads = {moved: done('四月三日。')};
  await waitFor('!!document.querySelector(".__cbc-answer")', 'its answer');
  stub.edit = (html) => html;
  await page.evaluate('sessionStorage.clear()');
});

// Clicks or taps a source link of the answer and returns the tab that it opens.
async function openSource(touch, sourcePath = SOURCE_PATH, index = 0) {
  await page.send('Page.bringToFront');
  // The box can move after its links are drawn: the click waits for a point that has held the link for three frames.
  const {x, y} = await page.evaluate(`new Promise((resolve, reject) => {
    const link = document.querySelectorAll(".__cbc-answer a")[${index}];
    const end = performance.now() + 2000;
    let last = "";
    let still = 0;
    const look = () => {
      link.scrollIntoView({block: "center"});
      const rect = link.getClientRects()[0];
      const x = rect.left + rect.width / 2;
      const y = rect.top + rect.height / 2;
      still = last === x + "," + y && document.elementFromPoint(x, y)?.closest("a") === link ? still + 1 : 0;
      last = x + "," + y;
      if (still === 3) resolve({x, y});
      else if (performance.now() > end) reject(new Error("the link does not stand still at " + last));
      else requestAnimationFrame(look);
    };
    requestAnimationFrame(look);
  })`);
  if (touch) {
    await page.send('Input.dispatchTouchEvent', {type: 'touchStart', touchPoints: [{x, y}]});
    await page.send('Input.dispatchTouchEvent', {type: 'touchEnd', touchPoints: []});
  } else {
    for (const type of ['mousePressed', 'mouseReleased']) {
      await page.send('Input.dispatchMouseEvent', {type, x, y, button: 'left', clickCount: 1});
    }
  }
  let target;
  for (const end = Date.now() + 5000; !target && Date.now() < end; await sleep(20)) {
    const {targetInfos} = await chrome.cdp.send('Target.getTargets');
    target = targetInfos.find((info) => info.type === 'page' && info.url.includes(sourcePath));
  }
  assert.ok(target, 'the link opens a tab');
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = target;
  const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  return new Page(chrome.cdp, sessionId, targetId);
}

test('the links of an answer stand where they stay as soon as they are drawn', async () => {
  // The address makes the plain text, which the box shows first, much taller than the formatted answer.
  const answer = `见[用量表](${SOURCE_PATH}?${'spoon'.repeat(120)})。`;
  await page.evaluate('sessionStorage.clear()');
  stub.records = [{quote: PASSAGE, context: '食谱里的用量', occurrence: 0, question: '一杯是多少？', answer, seconds: 3,
    lookups: [], answered_at: '2025-04-03T12:00:00Z'}];
  await resize({width: 1920, height: 955, touch: false});
  await load();
  await waitFor(`(${MARK}) === "Answer ready"`, 'the kept answer');
  const {drawn, later} = await page.evaluate(`new Promise((resolve) => {
    const place = () => Math.round(document.querySelector(".__cbc-answer a").getBoundingClientRect().top);
    new MutationObserver((records, observer) => {
      if (!document.querySelector(".__cbc-answer a")) return;
      observer.disconnect();
      const drawn = place();
      let frames = 0;
      const wait = () => (++frames < 10 ? requestAnimationFrame(wait) : resolve({drawn, later: place()}));
      requestAnimationFrame(wait);
    }).observe(document.documentElement, {subtree: true, childList: true});
    ${OPEN};
  })`);
  assert.equal(drawn, later);
  stub.records = [];
});

test('a source link of an answer opens the file at its line, in sight and highlighted', async () => {
  const answer = `一杯是 240 毫升（[amounts.yaml](${SOURCE_PATH}#L120-L124)）。`;
  await page.evaluate('sessionStorage.clear()');
  stub.records = [{quote: PASSAGE, context: '食谱里的用量', occurrence: 0, question: '一杯是多少？', answer, seconds: 3,
    lookups: [{text: 'reading amounts.yaml', href: SOURCE_PATH}], answered_at: '2025-04-03T12:00:00Z'}];
  for (const size of [{width: 1920, height: 955, touch: false}, {width: 411, height: 830, touch: true}]) {
    await resize(size);
    await load();
    await waitFor(`(${MARK}) === "Answer ready"`, 'the kept answer');
    await page.evaluate(OPEN);
    await waitFor('!!document.querySelector(".__cbc-answer a")', 'the link');
    const tab = await openSource(size.touch);
    try {
      await tab.send('Emulation.setDeviceMetricsOverride',
        {width: size.width, height: size.height, deviceScaleFactor: 1, mobile: false});
      // The tab first loads in a window of the browser's own size: load the address afresh in the size under test.
      const address = await tab.evaluate('location.href');
      await tab.send('Page.enable');
      for (const url of ['about:blank', address]) {
        await tab.send('Page.navigate', {url});
        for (const end = Date.now() + 5000; Date.now() < end; await sleep(20)) {
          if (await tab.evaluate(`location.href === ${JSON.stringify(url)} && document.readyState === "complete"`)) break;
        }
      }
      await sleep(100);
      if (!size.touch) await saveProofScreenshot(tab);
      const shown = await tab.evaluate(`(() => {
        const line = document.getElementById("L120");
        if (!line) return {url: location.pathname + location.search + location.hash};
        const rect = line.getBoundingClientRect();
        return {url: location.pathname + location.search + location.hash, text: line.textContent.split(":")[0],
          inSight: rect.top >= 0 && rect.bottom <= innerHeight,
          highlighted: getComputedStyle(line).backgroundColor !== getComputedStyle(line.previousSibling).backgroundColor,
          sideways: document.documentElement.scrollWidth > innerWidth};
      })()`);
      assert.deepEqual(shown, {url: `${SOURCE_PATH}?view=lines#L120`, text: 'cup_120', inSight: true,
        highlighted: true, sideways: false});
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: tab.targetId});
    }
    assert.equal(await page.evaluate('document.querySelector(".__cbc-answer-note a").getAttribute("href")'),
      `${SOURCE_PATH}?view=lines`);
  }
  stub.records = [];
});

test('a source link of an answer opens an HTML page at the sentence that its words name', async () => {
  // Each sentence's words as an answer writes them: plain, then encoded.
  const written = [
    [0, 'batter until smooth'], [0, 'batter%20until%20smooth'],
    [1, 'flour, then add'], [1, 'flour%2C%20then%20add'],
    [2, 'self-raising flour'], [2, 'self%2Draising%20flour'],
    [3, '要放在架子上晾凉'], [3, encodeURIComponent('要放在架子上晾凉')],
  ];
  const answer = written.map(([, words], i) => `[来源${i}](${NOTES_PATH}#:~:text=${words})`).join('，')
    + `，[整页](${NOTES_PATH}#L12)。`;
  await page.evaluate('sessionStorage.clear()');
  stub.records = [{quote: PASSAGE, context: '食谱里的用量', occurrence: 0, question: '步骤在哪？', answer, seconds: 3,
    lookups: [], answered_at: '2025-04-03T12:00:00Z'}];
  const inSight = (tab, note) => tab.evaluate(`(() => {
    const rect = document.getElementById("note${note}")?.getBoundingClientRect();
    return !!rect && rect.top >= 0 && rect.bottom <= innerHeight;
  })()`);
  const shows = async (tab, note, what) => {
    await tab.send('Page.bringToFront');
    for (const end = Date.now() + 5000; !(await inSight(tab, note)); await sleep(20)) {
      assert.ok(Date.now() < end, `${what}: the sentence is in sight`);
    }
  };
  for (const size of [{width: 1920, height: 955, touch: false}, {width: 411, height: 830, touch: true}]) {
    await resize(size);
    await load();
    await waitFor(`(${MARK}) === "Answer ready"`, 'the kept answer');
    await page.evaluate(OPEN);
    await waitFor(`document.querySelectorAll(".__cbc-answer a").length === ${written.length + 1}`, 'the links');
    const hrefs = await page.evaluate('[...document.querySelectorAll(".__cbc-answer a")]'
      + '.map((link) => link.getAttribute("href"))');
    assert.equal(hrefs.at(-1), NOTES_PATH);
    for (const [index, [note, words]] of written.entries()) {
      const tab = await openSource(size.touch, NOTES_PATH, index);
      try {
        await tab.send('Page.enable');
        await shows(tab, note, `${words}, clicked`);
        await tab.send('Emulation.setDeviceMetricsOverride',
          {width: size.width, height: size.height, deviceScaleFactor: 1, mobile: false});
        // The click opens a window of the browser's own size: load the box's address afresh in the size under test.
        await tab.send('Page.navigate', {url: 'about:blank'});
        await tab.send('Page.navigate', {url: `${base}${hrefs[index]}`});
        await shows(tab, note, `${words} at ${size.width}`);
        if (index === 0 && !size.touch) await saveProofScreenshot(tab);
      } finally {
        await chrome.cdp.send('Target.closeTarget', {targetId: tab.targetId});
      }
    }
  }
  stub.records = [];
});

const FLOUR = {
  strong: '「高筋粉」：发得高，口感有嚼劲，要多揉十分钟。',
  whole: '「全麦粉」：麦香浓，要多加一点水，醒发也慢一些。',
  steam: '「蒸汽」：表皮脆，要在烤盘里加一杯热水。',
  dry: '「不加」：省事，表皮软一些。',
};
const FORKS = '<div class="fork"><p class="q"><span class="fn">1</span> 面包用哪种面粉？</p><ul>'
  + `<li id="strong">${FLOUR.strong}</li><li id="whole">${FLOUR.whole}</li></ul></div>`
  + '<div class="fork"><p class="q"><span class="fn">2</span> 烤的时候加蒸汽吗？</p><ul>'
  + `<li id="steam">${FLOUR.steam}</li><li id="dry">${FLOUR.dry}</li></ul></div>`;

test('a comment on one option takes the answer seen on another option of the same question', async () => {
  // An earlier test leaves a question that the server still lists.
  stub.open = [];
  stub.edit = (html) => html.replace('<script>window.__cbcServerSessionId', `${FORKS}<script>window.__cbcServerSessionId`);
  const open = (id) => page.evaluate(`window.__cbcArtifactParts.openPopover(document.getElementById("${id}"))`);
  const close = () => page.evaluate(click('Close'));
  let asked = 0;
  const answer = async (id, question) => {
    stub.read = {state: 'done', seconds: 3, answer: `${question}的回答`, lookups: [],
      answered_at: new Date(Date.UTC(2025, 3, 3, 12, 0, ++asked)).toISOString()};
    await open(id);
    await page.evaluate(ask(question));
    await waitFor(`[...document.querySelectorAll(".__cbc-answer")].some((n) => n.textContent.trim() === "${question}的回答")`,
      question);
    await close();
  };
  // Adds a comment in the box of `id` and returns the line that its entry in the list shows, or ''.
  const comment = async (id, words) => {
    await open(id);
    await page.evaluate(`${FIELD}.value = ${JSON.stringify(words)}; ${click('Add')}`);
    // A folded list draws no entries.
    await page.evaluate('document.querySelector(".__cbc-tray-expand[aria-expanded=false]")?.click()');
    const item = '[...document.querySelectorAll(".__cbc-tray-item")]'
      + `.find((node) => node.textContent.includes(${JSON.stringify(words)}))`;
    // The side layout draws a card a frame after the press.
    await waitFor(`!!${item}`, words);
    return page.evaluate(`${item}.querySelector(".__cbc-tray-tie-text")?.textContent || ""`);
  };
  const send = async () => {
    stub.sent.length = 0;
    await page.evaluate('document.querySelector(".__cbc-tray-send").click()');
    const deadline = Date.now() + 3000;
    while (!stub.sent.length && Date.now() < deadline) await sleep(5);
    return stub.sent[0];
  };
  const withWhole = 'With the answer on 「全麦粉」 to “换成它呢？”';

  for (const size of [{width: 1920, height: 955, touch: false}, {width: 411, height: 830, touch: true}]) {
    await resize(size);
    await freshPage([], stub.edit, FORK_PATH);
    await answer('whole', '换成它呢？');
    await page.evaluate('[...document.querySelectorAll(".__cbc-picks button")]'
      + '.find((button) => button.textContent === "高筋粉").click()');
    const line = await comment('strong', '按你说的做');
    if (!size.touch) await saveProofScreenshot(page);
    assert.equal(line, withWhole, `${size.width}`);
    const sent = await send();
    assert.ok(sent.includes(`I asked this on the page, about "${FLOUR.whole}":\n`), sent);
    assert.match(sent, /> 换成它呢？[\s\S]*> 换成它呢？的回答[\s\S]*↳ 按你说的做/);

    await freshPage([], stub.edit, FORK_PATH);
    await answer('whole', '换成它呢？');
    assert.equal(await comment('strong', '按你说的做'), withWhole);
    await page.evaluate('document.querySelector(".__cbc-tray-untie").click()');
    const untied = await send();
    assert.ok(!untied.includes('I asked this') && !untied.includes('换成它呢'), untied);
  }

  await resize({width: 1920, height: 955, touch: false});
  await freshPage([], stub.edit, FORK_PATH);
  await answer('whole', '换成它呢？');
  await answer('strong', '要揉多久？');
  assert.equal(await comment('steam', '另一题'), '');
  assert.equal(await comment('passage', '题外'), '');
  // The passage's own answer stays first, also when another passage has a newer one.
  assert.equal(await comment('whole', '就它'), 'With the answer to “换成它呢？”');

  // An answer that arrived while its box was closed counts once the reader has opened it.
  stub.read = {state: 'working', seconds: 1, step: null};
  await open('dry');
  await page.evaluate(ask('省掉行吗？'));
  await close();
  stub.read = {state: 'done', seconds: 3, answer: '行。', lookups: [], answered_at: '2025-04-03T13:00:00.000Z'};
  await waitFor(`(() => document.querySelector("#dry .__cbc-ask-mark")?.dataset.label === "Answer ready")()`,
    'the answer');
  assert.equal(await comment('steam', '还没看'), '');
  await open('dry');
  await close();
  assert.equal(await comment('steam', '看过了'), 'With the answer on 「不加」 to “省掉行吗？”');

  // An answer kept from an earlier visit counts at once, on a passage that is no option line too.
  const title = '面包用哪种面粉？';
  await freshPage([keptRecord({page: 'artifacts/waiting_bread.html', quote: `1 ${title}`, question: '题目呢？'})], stub.edit,
    FORK_PATH);
  await waitFor(`(${MARK}) === "Answer ready"`, 'the kept answer');
  assert.equal(await comment('strong', '照旧'), `With the answer on 「1 ${title}」 to “题目呢？”`);
  Object.assign(stub, {records: [], edit: (html) => html});
  await page.evaluate('sessionStorage.clear()');
  await load();
});

// Loads the page with `html` added to it, selects from `from` to `to` (each a selector and a child index path with an
// offset), and presses the button of the selection. Returns the text field's value and the caret.
async function selectAndOpen(html, from, to) {
  await resize({width: 1920, height: 955, touch: false});
  await page.evaluate('sessionStorage.clear()');
  await load();
  await page.evaluate(`document.body.insertAdjacentHTML("beforeend", ${JSON.stringify(html)})`);
  const point = ([selector, offset]) => `document.querySelector(${JSON.stringify(selector)}).firstChild, ${offset}`;
  await page.evaluate(`getSelection().setBaseAndExtent(${point(from)}, ${point(to)})`);
  const button = 'document.querySelector(".__cbc-selection-trigger")';
  await waitFor(`!!${button} && ${button}.style.display === "flex"`, 'the button of the selection');
  await page.evaluate(`${button}.click()`);
  return page.evaluate(`[${FIELD_VALUE}, ${FIELD}.selectionStart]`);
}

test('a selection over two list items quotes both, shortens long ones and asks from the first', async () => {
  const first = '面'.repeat(25) + '粉'.repeat(25);
  const html = `<ul><li id="a">${first}</li><li id="b">全麦粉更香，水要多加。</li></ul>`;
  const quoted = `“${'面'.repeat(20)}…${'粉'.repeat(20)}” “全麦粉更香” `;
  // The drag runs upwards, from the later passage to the earlier one.
  assert.deepEqual(await selectAndOpen(html, ['#b', 5], ['#a', 0]), [quoted, quoted.length]);
  stub.read = {state: 'done', seconds: 3, answer: '高筋粉。', lookups: []};
  await page.evaluate(`(() => { ${FIELD}.value += "哪种发得高？"; ${click('Ask now')}; })()`);
  await waitFor('!!document.querySelector(".__cbc-answer")', 'the answer');
  assert.equal(stub.asked.at(-1), `${quoted}哪种发得高？`);
  assert.equal(stub.quote, first);
});

test('a selection over three passages quotes the first and the last, without text of no passage', async () => {
  const html = '<table><tr><td id="a">一炉</td><td>两炉</td><td id="c">三炉</td></tr></table>';
  const [value] = await selectAndOpen(html, ['#a', 0], ['#c', 2]);
  assert.equal(value, '“一炉” … “三炉” ');
});

test('a triple click counts as one passage', async () => {
  const html = '<p id="a">高筋粉发得高。</p><p id="b">全麦粉更香。</p>';
  const [value] = await selectAndOpen(html, ['#a', 0], ['#b', 0]);
  assert.equal(value, '');
  assert.equal(await page.evaluate('window.__cbcArtifactParts.commentState.hovered.id'), 'a');
});

test('a line break inside one of two passages reads as a space, and text the page hides is left out', async () => {
  const html = '<ul><li id="a">揉十分钟<br><span>再醒发</span><span style="display:none">旧稿</span><b>一次</b></li>'
    + '<li id="b">烤四十分钟</li></ul>';
  const [value] = await selectAndOpen(html, ['#a', 0], ['#b', 5]);
  assert.equal(value, '“揉十分钟 再醒发一次” “烤四十分钟” ');
});

// Opens the passage's box on a page with no kept question; with `question`, asks it and waits for `answer`.
async function openBox(size, question, answer = '单位沿用配料表里的写法。') {
  await resize(size);
  stub.read = {state: 'done', seconds: 3, answer, lookups: []};
  await freshPage([]);
  await page.evaluate(OPEN);
  if (!question) return;
  await page.evaluate(ask(question));
  await waitFor('!!document.querySelector(".__cbc-answer")', 'the answer');
}

const rectOf = (selector) => `document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect().toJSON()`;
const HEIGHT = `${FIELD}.offsetHeight`;
const typeInField = (value) => `(() => { const field = ${FIELD}; field.value = ${JSON.stringify(value)}; `
  + 'field.dispatchEvent(new Event("input", {bubbles: true})); })()';
const frames = () => sleep(100);

test('a low, wide window has the thread beside the text field and no shortcut buttons while a box is open', async () => {
  for (const [width, height] of [[1280, 637], [960, 477]]) {
    await openBox({width, height, touch: false});
    assert.equal(await page.evaluate(HEIGHT), 64, 'the field of a new box');
    await openBox({width, height, touch: false}, '单位怎么处理？', '单位沿用配料表里的写法。\n\n'.repeat(12));
    await frames();
    if (width === 960) await saveProofScreenshot(page);
    const thread = await page.evaluate(rectOf('.__cbc-thread'));
    const field = await page.evaluate(rectOf('.__cbc-popover textarea'));
    const buttons = await page.evaluate(rectOf('.__cbc-popover .__cbc-actions'));
    assert.ok(thread.right <= field.left && thread.right <= buttons.left, 'the thread stands at the left');
    assert.ok(field.width < 320 && field.top >= 0 && buttons.bottom <= height, JSON.stringify({field, buttons}));
    assert.equal(await page.evaluate(`${rectOf('.__cbc-shortcuts')}.height`), 0);
    await page.evaluate(click('Close'));
    await frames();
    assert.ok(await page.evaluate(`${rectOf('.__cbc-shortcuts')}.height`) > 0, 'the shortcut buttons come back');
  }
});

test('a long draft in a new box of a low window keeps the buttons inside the window', async () => {
  for (const [width, height, touch] of [[960, 477, false], [830, 411, true], [411, 830, true]]) {
    await openBox({width, height, touch});
    await page.evaluate(typeInField('很长的一行\n'.repeat(60)));
    await frames();
    const buttons = await page.evaluate(rectOf('.__cbc-popover .__cbc-actions'));
    assert.ok(buttons.bottom <= height, `${width}x${height}: ${buttons.bottom}`);
  }
});

test('the answer to a very long question is in sight when it arrives', async () => {
  const long = Array.from({length: 30}, (_, i) => `第 ${i + 1} 次的面团发得慢，室温大概十八度。`).join('\n');
  for (const size of [{width: 1280, height: 900, touch: false}, {width: 411, height: 830, touch: true}]) {
    await openBox(size, long);
    await frames();
    if (size.touch) await saveProofScreenshot(page);
    const thread = await page.evaluate(rectOf('.__cbc-thread'));
    const question = await page.evaluate(rectOf('.__cbc-question'));
    const answer = await page.evaluate(rectOf('.__cbc-answer'));
    assert.ok(answer.top + 18 <= thread.bottom, `${size.width}: ${answer.top} under ${thread.bottom}`);
    assert.ok(question.height < 100, `${question.height}`);
    assert.equal(await page.evaluate('(() => { const q = document.querySelector(".__cbc-question");'
      + ' return q.scrollHeight > q.clientHeight && getComputedStyle(q).overflowY; })()'), 'auto');
  }
});

test('Ctrl+Enter during an input method\'s composition neither asks nor comments', async () => {
  const press = async () => {
    for (const type of ['rawKeyDown', 'keyUp']) {
      await page.send('Input.dispatchKeyEvent', {type, key: 'Enter', code: 'Enter', modifiers: 2,
        windowsVirtualKeyCode: 13});
    }
    await frames();
  };
  const compose = async () => {
    await page.evaluate(`${FIELD}.focus()`);
    await page.send('Input.imeSetComposition', {text: 'zhe yang', selectionStart: 8, selectionEnd: 8});
    await press();
  };
  const pending = () => page.evaluate('window.__cbcArtifactParts.commentState.pending.length');

  for (const question of [undefined, '单位呢？']) {
    await openBox({width: 1280, height: 900, touch: false}, question);
    const asked = stub.asked.length;
    await compose();
    if (question) await saveProofScreenshot(page);
    assert.equal(stub.asked.length, asked, 'no question');
    assert.equal(await pending(), 0, 'no comment');
    assert.equal(await page.evaluate(FIELD_VALUE), 'zhe yang', 'the box stays');
    await page.send('Input.insertText', {text: '这样'});
    await press();
    assert.equal(question ? stub.asked.length - asked : await pending(), 1, 'the keys work after the composition');
  }
});

test('the text field grows with its text up to a limit and goes back when emptied', async () => {
  const long = '很长的一行\n'.repeat(60);
  for (const [size, question, share] of [
    [{width: 1920, height: 955, touch: false}, undefined, 0.5],
    [{width: 1920, height: 955, touch: false}, '单位呢？', 0.3],
    [{width: 411, height: 830, touch: true}, '单位呢？', 0.18],
  ]) {
    await openBox(size, question);
    await frames();
    const first = await page.evaluate(HEIGHT);
    assert.equal(first, question ? 44 : 140);
    const top = await page.evaluate(`${rectOf('.__cbc-popover')}.top`);
    await page.evaluate(typeInField('很长的一行\n'.repeat(5)));
    await frames();
    if (question && !size.touch) {
      await saveProofScreenshot(page);
      assert.ok(await page.evaluate(HEIGHT) > first, 'the field grows');
      assert.ok(Math.abs(await page.evaluate(`${rectOf('.__cbc-popover')}.top`) - top) <= 1,
        'the box stays level with its passage');
    }
    await page.evaluate(typeInField(long));
    await frames();
    const grown = await page.evaluate(HEIGHT);
    assert.ok(Math.abs(grown - size.height * share) <= 1, `${grown} for ${size.height * share}`);
    assert.ok(await page.evaluate(`${FIELD}.scrollHeight > ${FIELD}.clientHeight`), 'then it scrolls');
    await page.evaluate(typeInField(''));
    await frames();
    assert.equal(await page.evaluate(HEIGHT), first);
  }
});

test('a long draft under a long answer leaves the tray in the window', async () => {
  await openBox({width: 1920, height: 955, touch: false}, '单位呢？', '单位沿用配料表里的写法。\n\n'.repeat(40));
  await page.evaluate(typeInField('很长的一行\n'.repeat(60)));
  await frames();
  assert.ok(await page.evaluate(`${rectOf('.__cbc-tray')}.bottom <= innerHeight`), 'the tray stays in the window');
});

test('with no hover, a box opened on a conversation leaves the text field without the focus', async () => {
  const focused = () => page.evaluate('document.activeElement.tagName');
  for (const touch of [true, false]) {
    await openBox({width: 411, height: 830, touch});
    assert.equal(await focused(), 'TEXTAREA', 'a new box');
    await page.evaluate(ask('单位呢？'));
    await waitFor('!!document.querySelector(".__cbc-answer")', 'the answer');
    await page.evaluate(click('Close'));
    await page.evaluate(OPEN);
    if (touch) await saveProofScreenshot(page);
    assert.equal(await focused(), touch ? 'DIV' : 'TEXTAREA');
    await page.evaluate(click('Close'));
    await page.evaluate('window.__cbcArtifactParts.openPopover(document.getElementById("passage"), "半杯")');
    assert.equal(await focused(), 'TEXTAREA', 'a box that a selection opens');
  }
});

test('a pasted file is said not to be added, until the next typing', async () => {
  const paste = (type, words) => page.evaluate(`(() => { const data = new DataTransfer();`
    + ` data.items.add(new File([new Uint8Array(9)], "a", {type: ${JSON.stringify(type)}}));`
    + (words ? ` data.setData("text/plain", ${JSON.stringify(words)});` : '')
    + ` ${FIELD}.dispatchEvent(new ClipboardEvent("paste", {clipboardData: data, bubbles: true})); })()`);
  await openBox({width: 1280, height: 900, touch: false});
  await paste('image/png', 'words');
  assert.equal(await page.evaluate(ERROR), '');
  await paste('image/png');
  await saveProofScreenshot(page);
  assert.equal(await page.evaluate(ERROR), 'Only text can be sent here. The picture was not added.');
  await page.evaluate(typeInField('这块为什么是黑的？'));
  assert.equal(await page.evaluate(ERROR), '');
  await paste('application/pdf');
  assert.equal(await page.evaluate(ERROR), 'Only text can be sent here. The file was not added.');
  await page.evaluate('sessionStorage.clear()');
  await resize({width: 1280, height: 900, touch: false});
  await load();
});

test('words selected in an answer are quoted into the field of the same box, and the question gets no button',
  async () => {
    const answer = '先做冷藏发酵，酵母慢慢产气。';
    await openBox({width: 1920, height: 955, touch: false}, '能放一夜吗？', answer);
    await waitFor('!!document.querySelector(".__cbc-answer p")', 'the formatted answer');
    await page.evaluate('document.querySelector(".__cbc-popover").dataset.same = "1"');
    const button = 'document.querySelector(".__cbc-selection-trigger")';
    const shown = `!!${button} && ${button}.style.display === "flex"`;
    const select = (selector, start, end) => page.evaluate(`(() => {
      const node = document.querySelector(${JSON.stringify(selector)}).firstChild;
      getSelection().setBaseAndExtent(node, ${start}, node, ${end});
    })()`);
    const quote = async (words) => {
      const start = answer.indexOf(words);
      await select('.__cbc-answer p', start, start + words.length);
      await waitFor(shown, 'the button of the answer\'s words', 1500);
      await page.evaluate(`${button}.click()`);
      return page.evaluate(`[${FIELD_VALUE}, ${FIELD}.selectionStart]`);
    };
    const first = '“冷藏发酵” ';
    assert.deepEqual(await quote('冷藏发酵'), [first, first.length]);
    await saveProofScreenshot(page);
    assert.equal(await page.evaluate('document.querySelector(".__cbc-popover").dataset.same'), '1');
    const both = `${first}\n“酵母慢慢产气” `;
    assert.deepEqual(await quote('酵母慢慢产气'), [both, both.length]);
    assert.deepEqual(await quote('酵母慢慢产气'), [both, both.length], 'a quote the field holds is not added twice');
    await page.evaluate(`${FIELD}.blur()`);
    await select('.__cbc-question', 0, 3);
    await sleep(400);
    assert.equal(await page.evaluate(shown), false);
  });

test('the viewport tag asks for a layout that shrinks with the keyboard, and the box fits the lower window',
  async () => {
    const tag = '<meta name="viewport" content="width=device-width">';
    const content = () => page.evaluate('document.querySelector("meta[name=viewport]")?.content ?? null');
    await resize({width: 411, height: 830, touch: true});
    await freshPage([], (html) => html.replace(tag,
      '<meta name="viewport" content="width=device-width, interactive-widget=resizes-visual">'));
    assert.equal(await content(), 'width=device-width, interactive-widget=resizes-visual');
    await freshPage([], (html) => html.replace(tag, ''));
    assert.equal(await content(), null);

    await freshPage([]);
    await page.evaluate(OPEN);
    // A desktop browser has no screen keyboard: the window is made lower by the height of one.
    await resize({width: 411, height: 500, touch: true});
    await frames();
    await saveProofScreenshot(page);
    assert.equal(await content(), 'width=device-width, interactive-widget=resizes-content');
    const parts = await page.evaluate('[".__cbc-popover", ".__cbc-popover textarea", ".__cbc-popover button"]'
      + '.flatMap((selector) => [...document.querySelectorAll(selector)])'
      + '.map((node) => node.getBoundingClientRect().toJSON()).filter((box) => box.height > 0)');
    assert.ok(parts.length >= 5 && parts.every((box) => box.top >= 0 && box.bottom <= 500), JSON.stringify(parts));
    stub.edit = (html) => html;
  });

const PLAIN_DESKTOP = {width: 1920, height: 955, touch: false};

async function freshAt(size) {
  await resize(size);
  await page.evaluate('sessionStorage.clear()');
  await load();
}

const SHOWN = (selector) => `(() => { const node = document.querySelector(${JSON.stringify(selector)});`
  + ' return !!node && node.getClientRects().length > 0; })()';
const TRAY_PARTS = () => Promise.all(['.__cbc-tray-status', '.__cbc-tray-header', '.__cbc-tray-clear',
  '.__cbc-tray-send'].map((selector) => page.evaluate(SHOWN(selector))));

async function addAndSend() {
  await page.evaluate(OPEN);
  await page.evaluate(`${FIELD}.value = "Less sugar?"; ${click('Add')}`);
  await page.evaluate('document.querySelector(".__cbc-tray-send").click()');
  await waitFor(`(${text('.__cbc-tray-status')}).startsWith("Sent 1")`, 'the result of the send');
  await frames();
}

test('a page with no option question shows the result of Send alone, until the next box opens', async () => {
  for (const size of [PLAIN_DESKTOP, PHONE]) {
    await freshAt(size);
    await addAndSend();
    if (size.width === 411) await saveProofScreenshot(page);
    assert.deepEqual(await TRAY_PARTS(), [true, false, false, false], `${size.width} px`);
    await page.evaluate(OPEN);
    assert.equal(await page.evaluate(SHOWN('.__cbc-tray')), false, `${size.width} px with the next box`);
  }
  stub.reply = {status: 'accepted', dispatch_error: 'run already active'};
  await freshAt(PLAIN_DESKTOP);
  await addAndSend();
  await page.evaluate(OPEN);
  assert.deepEqual(await TRAY_PARTS(), [true, false, false, false]);
  assert.match(await page.evaluate(text('.__cbc-tray-status')), /did not start a run: run already active/);
  stub.reply = {status: 'accepted'};
});

test('a low narrow window shows a line of the answer, the whole box and the asked passage', async () => {
  stub.read = {state: 'done', seconds: 3, answer: 'One line of the answer.\n\n'.repeat(20), lookups: []};
  for (const [width, height] of [[504, 291], [411, 346]]) {
    await freshAt({width, height, touch: true});
    await page.evaluate(OPEN);
    await page.evaluate(ask('How long does the dough keep in the fridge, and does the crumb change? '.repeat(3)));
    await waitFor('!!document.querySelector(".__cbc-answer")', 'the answer');
    await settle();
    if (width === 411) await saveProofScreenshot(page);
    const got = await page.evaluate(`(() => {
      const rect = (selector) => document.querySelector(selector).getBoundingClientRect();
      const answer = rect('.__cbc-answer p'), thread = rect('.__cbc-thread'), box = rect('.__cbc-popover');
      const controls = [...document.querySelectorAll('.__cbc-popover textarea, .__cbc-actions button')]
        .map((node) => node.getBoundingClientRect());
      return {line: Math.min(answer.bottom, thread.bottom) - Math.max(answer.top, thread.top),
        inside: [box, ...controls].every((r) => r.top >= 0 && r.bottom <= innerHeight),
        shortcuts: document.querySelector('.__cbc-shortcuts').getClientRects().length};
    })()`);
    const what = `${width}x${height}: ${JSON.stringify(got)}`;
    assert.ok(got.line >= 18 && got.inside && got.shortcuts === 0, what);
    const seen = await page.evaluate('(() => { const p = passage.getBoundingClientRect(),'
      + ' area = document.body.getBoundingClientRect(); return {p: [p.top, p.bottom], area: [area.top, area.bottom]}; })()');
    assert.ok(seen.p[0] >= seen.area[0] - 1 && seen.p[0] < seen.area[1] - 20, `${what} ${JSON.stringify(seen)}`);
  }
});

const selectWordsAndOpen = () => page.evaluate(`(() => {
  getSelection().setBaseAndExtent(passage.firstChild, 2, passage.firstChild, 7);
  window.__cbcArtifactParts.setHovered(passage);
  document.querySelector('.__cbc-trigger').click();
  return ${FIELD_VALUE};
})()`);

test('words that the box brings by itself are no draft until the reader types', async () => {
  await freshAt(PLAIN_DESKTOP);
  const quoted = `“${PASSAGE.slice(2, 7)}” `;
  assert.equal(await selectWordsAndOpen(), quoted);
  await page.evaluate(click('Cancel'));
  await frames();
  await saveProofScreenshot(page);
  assert.equal(await page.evaluate(SHOWN('.__cbc-unadded')), false);
  await page.evaluate(OPEN);
  assert.equal(await page.evaluate(FIELD_VALUE), '');
  await page.evaluate(click('Cancel'));
  await selectWordsAndOpen();
  await page.evaluate(`${FIELD}.value += "why"; ${FIELD}.dispatchEvent(new Event("input"))`);
  await page.evaluate(click('Cancel'));
  await waitFor(SHOWN('.__cbc-unadded'), 'the line of text not added');
  await page.evaluate(OPEN);
  assert.equal(await page.evaluate(FIELD_VALUE), `${quoted}why`);
});

const TABLE = '| Setting | Meaning | Old | New | Owner |\n|---|---|---|---|---|\n'
  + '| learning_rate_schedule | how the learning rate changes over the whole run | linear-warmup-then-constant '
  + '| cosine_with_minimum_rate | training group |\n';

test('a wide table in an answer scrolls inside itself and keeps names and headers whole', async () => {
  stub.read = {state: 'done', seconds: 3, answer: TABLE, lookups: []};
  await freshAt(PHONE);
  await page.evaluate(OPEN);
  await page.evaluate(ask('What changed?'));
  await waitFor('!!document.querySelector(".__cbc-answer table")', 'the table');
  await settle();
  await saveProofScreenshot(page);
  const got = await page.evaluate(`(() => {
    const table = document.querySelector('.__cbc-answer table'), thread = document.querySelector('.__cbc-thread');
    const lines = (node) => {
      const range = document.createRange();
      range.selectNodeContents(node);
      return new Set([...range.getClientRects()].map((r) => Math.round(r.top))).size;
    };
    const whole = [...table.querySelectorAll('th'), ...[...table.querySelectorAll('td')].filter((c) => /[-_]/.test(
      c.textContent))];
    return {broken: whole.filter((cell) => lines(cell) !== 1).map((cell) => cell.textContent),
      table: table.scrollWidth - table.clientWidth, thread: thread.scrollWidth - thread.clientWidth};
  })()`);
  assert.deepEqual(got.broken, []);
  assert.ok(got.table > 0 && got.thread <= 0, JSON.stringify(got));
  stub.read = null;
});
