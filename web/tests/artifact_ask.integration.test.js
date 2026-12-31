// ---------------------------------------------------------------------------
// The comment box's Ask now on an artifact page, in a headless Chrome against a stub of the two page-ask routes. One
// page load serves the tests, which run in order: a question that outlives its closed box and ends in an answer with
// its lookups; a failure, an empty question and a second question; a server that forgot the question, and a reload.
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
const PAGE_PATH = '/sessions/owner-session/artifacts/report.html';
const ASK_PATH = '/api/artifacts/page-ask';
const PASSAGE = '这种写法已经有人在用：部件模型的训练作业共用一个函数，配置作为参数传进去。所以新的作业类型不用加新功能，只加种类这一段。';
const ANSWER = '是 Bowen Example 写的，2026-12-07 随部件模型第一阶段的训练改动加进来（[提交 2b6d5e6]'
  + '(https://github.com/example/synthetic/commit/2b6d5e6)）。主分支上这个文件的历史只显示 Antonio Example，那是 '
  + 'Antonio 12-14 把整条分支合进主分支（[PR #12](https://github.com/example/synthetic/pull/12)），函数不是 Antonio '
  + '写的。<img src=x onerror="window.__ran=1"><script>window.__ran=1</script> ![pixel][r]\n\n[r]: /pixel.png';
const FILE = {text: 'shared.star', href: '/absolute_filepath/srv/repo/jobs/shared.star'};
const SHORT_LOOKUPS = [FILE, {text: 'git log shared.star'}];
const LONG_LOOKUPS = [FILE, ...['git log shared.star', 'git blame shared.star', 'git show 2b6d5e6',
  'search “train_job” in jobs', 'gh pr view 12 --repo example/synthetic', 'session dialog --session owner-session',
  'list jobs/**/*.star', 'git diff shared.star', 'gh search prs train_job', 'train_job_long_stage_one_eval.star']
  .map((text) => ({text}))];

// The stub's answers: what a read of a question returns, the ids it knows, and the questions it was asked.
const stub = {read: null, forgotten: new Set(), asked: [], broken: null};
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
    + '<h2>训练作业的写法</h2><p>这页说明部件模型的训练作业现在怎么写，以及新类型要改哪里。</p>'
    + `<p id="passage">${PASSAGE}</p><p>下一步是把评测作业也换成同一个函数。</p>`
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
        stub.asked.push(JSON.parse(body).question);
        json(res, 200, {id: `q${stub.asked.length}`});
      });
      return;
    }
    if (pathname.startsWith(`${ASK_PATH}/`)) {
      if (stub.forgotten.has(pathname.split('/').pop())) return json(res, 404, {detail: 'no such question'});
      return json(res, 200, stub.read);
    }
    if (pathname === PAGE_PATH) return send(res, 200, 'text/html; charset=utf-8', html);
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
const MARK = '(document.querySelector("#passage > .__cbc-ask-mark") || {dataset: {}}).dataset.label || ""';
const OPEN = 'window.__cbcArtifactParts.openPopover(document.getElementById("passage"))';
const click = (label) => `[...document.querySelectorAll(".__cbc-popover button")]`
  + `.find((button) => button.textContent === ${JSON.stringify(label)}).click()`;
const ask = (question) => `(() => { document.querySelector(".__cbc-popover textarea").value = `
  + `${JSON.stringify(question)}; ${click('Ask now')}; })()`;

async function load() {
  await page.send('Page.navigate', {url: `${base}${PAGE_PATH}`});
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
  chrome = await launchChrome(profileDir, '1280,900');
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
  stub.read = {state: 'working', seconds: 9, step: 'git log shared.star'};
  await page.evaluate(OPEN);
  await page.evaluate(ask('谁做的？'));
  await waitFor(`(${NOTE}).includes("git log") || (${ERROR}) !== ""`, 'the present step', 500).catch(() => {});
  await saveProofScreenshot(page);
  assert.equal(await page.evaluate(NOTE), 'Looking it up, 9 s · git log shared.star');

  await page.evaluate(click('Cancel'));
  assert.equal(await page.evaluate(MARK), 'Looking it up');
  stub.read = {state: 'done', seconds: 16, answer: ANSWER, lookups: LONG_LOOKUPS};
  await waitFor(`(${MARK}) === "Answer ready"`, 'the ready mark');
  await page.evaluate('document.querySelector("#passage > .__cbc-ask-mark").click()');
  await waitFor(`(${text('.__cbc-answer')}).includes("Bowen")`, 'the answer');
  assert.equal(await page.evaluate('document.querySelector(".__cbc-popover textarea").value'), '谁做的？');
  assert.equal(await page.evaluate(MARK), '');
  assert.equal(await page.evaluate('!!window.__ran || !!document.querySelector(".__cbc-answer img, '
    + '.__cbc-answer script")'), false, 'the answer\'s HTML stays text');
  const shown = () => page.evaluate('document.querySelector(".__cbc-answer-note").innerText');
  assert.match(await shown(), /^16 s · read this page, shared\.star, git log shared\.star, git blame[^,]* \+8 more$/);
  await page.evaluate('document.querySelector(".__cbc-more").click()');
  assert.match(await shown(), /train_job_long_stage_one_eval\.star/);
});

test('a failure and an empty question show their sentence, and a new question replaces the old', async () => {
  stub.read = {state: 'failed', seconds: 300, error: 'it ran for 5 minutes without finishing'};
  await page.evaluate(ask(''));
  assert.equal(await page.evaluate(ERROR), 'Type a question, then Ask now.');
  await page.evaluate(ask('第二个问题'));
  await waitFor(`(${ERROR}).startsWith("No answer: it ran for 5 minutes")`, 'the failure');
  assert.equal(await page.evaluate(`${text('.__cbc-answer')} + (${NOTE})`), '');
  assert.equal(await page.evaluate('document.querySelector(".__cbc-popover textarea").value'), '第二个问题');
  stub.read = {state: 'done', seconds: 3, answer: '只看这页就能回答。', lookups: []};
  await page.evaluate(ask('第三个问题'));
  await waitFor(`(${NOTE}) === "3 s · answered from this page alone"`, 'the answer of the new question');
  await page.evaluate(click('Cancel'));
  assert.equal(await page.evaluate('document.querySelectorAll(".__cbc-ask-mark").length'), 1);
});

test('a forgotten question is asked once more, and a reload keeps the answer', async () => {
  const before_ = stub.asked.length;
  stub.forgotten.add(`q${before_ + 1}`);
  stub.read = {state: 'done', seconds: 5, answer: '重新问到了。', lookups: SHORT_LOOKUPS};
  await page.evaluate(OPEN);
  await page.evaluate(ask('服务器换版本'));
  await page.evaluate(click('Cancel'));
  await waitFor(`(${MARK}) === "Answer ready"`, 'the answer after the second ask');
  assert.deepEqual(stub.asked.slice(before_), ['服务器换版本', '服务器换版本']);
  await load();
  assert.equal(await page.evaluate(MARK), 'Answer ready');
});

// A second run of the renderer files would show the answer's own HTML as markup.
test('a renderer file that fails once shows the error, not the answer', async () => {
  await page.send('Network.enable');
  await page.send('Network.setCacheDisabled', {cacheDisabled: true});
  await page.evaluate('sessionStorage.clear()');
  await load();
  stub.broken = 'highlight-11.9.0.min.js';
  stub.read = {state: 'done', seconds: 3, answer: ANSWER, lookups: []};
  await page.evaluate(OPEN);
  await page.evaluate(ask('渲染器'));
  await waitFor(`(${ERROR}) !== "" || !!document.querySelector(".__cbc-answer")`, 'the failed load');
  assert.match(await page.evaluate(ERROR), /highlight-11\.9\.0\.min\.js did not load/);
  assert.equal(await page.evaluate('!!document.querySelector(".__cbc-answer")'), false);
  await page.send('Network.setCacheDisabled', {cacheDisabled: false});
});

test('the states of the box and the marks at each window size', {skip: !SHOTS_DIR}, async () => {
  const sizes = JSON.parse(fs.readFileSync(path.join(WEB_DIR, '..', 'dev', 'window-sizes.json'), 'utf8'));
  const done = (lookups) => ({state: 'done', seconds: 16, answer: ANSWER.split('<img')[0], lookups});
  const states = {
    working: [{state: 'working', seconds: 9, step: 'git log shared.star'}, `(${NOTE}).startsWith("Looking it up")`],
    'answer-short': [done(SHORT_LOOKUPS), `(${NOTE}).startsWith("16 s")`],
    'answer-long': [done(LONG_LOOKUPS), `(${NOTE}).startsWith("16 s")`],
    error: [{state: 'failed', seconds: 300, error: 'it ran for 5 minutes without finishing'},
      `(${ERROR}).startsWith("No answer")`],
    'mark-working': [{state: 'working', seconds: 9, step: null}, `(${MARK}) === "Looking it up"`],
    'mark-ready': [done(SHORT_LOOKUPS), `(${MARK}) === "Answer ready"`],
  };
  for (const size of sizes) {
    await resize(size);
    for (const [name, [read, ready]] of Object.entries(states)) {
      stub.read = read;
      await load();
      await page.evaluate(OPEN);
      await page.evaluate(ask('谁做的？'));
      if (name.startsWith('mark')) await page.evaluate(click('Cancel'));
      await waitFor(ready, name, 10000);
      await sleep(200);
      const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
      fs.writeFileSync(path.join(SHOTS_DIR, `${name}-${size.width}x${size.height}.png`), Buffer.from(data, 'base64'));
    }
  }
});
