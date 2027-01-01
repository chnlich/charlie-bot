// ---------------------------------------------------------------------------
// A picture, a diagram and a formula on an artifact page, pressed with real pointer input in a headless Chrome: what a
// click outlines, what the quote says, and that the card and the Ask now mark find the same passage after a reload.
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {test} = require('node:test');

const {iconTableScript, ARTIFACT_COMMENTS_PARTS} = require('./lib/static_sources');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {pointerClick} = require('./lib/hit_test');

const WEB_DIR = path.join(__dirname, '..');
const PAGE_PATH = '/sessions/owner-session/artifacts/oven.html';
const PICTURE = '<svg xmlns="http://www.w3.org/2000/svg" width="320" height="120"><rect width="320" height="120" '
  + 'fill="#8b949e"/></svg>';
// The markup KaTeX writes: the formula as MathML with its TeX source, and again as drawn spans.
const formula = (tex, drawn, display) => `<span class="katex"><span class="katex-mathml"><math${
  display ? ' display="block"' : ''}><semantics><mrow><mi>${drawn}</mi></mrow><annotation `
  + `encoding="application/x-tex">${tex}</annotation></semantics></math></span><span class="katex-html">`
  + `<span style="display:table-cell">${drawn}</span></span></span>`;

function pageHtml() {
  const scripts = ['/static/js/icons.js', '/static/js/chat/pending-send.js', '/static/js/comment_post.js',
    '/static/js/reply_shortcuts.js', '/static/features/artifacts/fork-counts.js',
    ...ARTIFACT_COMMENTS_PARTS.map((name) => `/static/features/artifacts/${name}`)];
  return '<!DOCTYPE html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width">'
    + '<style>body{font:16px/1.7 sans-serif;margin:0 auto;max-width:720px;padding:16px}'
    + 'h2{display:flex;gap:8px}h2 .n{display:inline-flex;width:28px;justify-content:center;background:#ddd}'
    + 'img,#diagram{display:block;margin:12px 0}.katex-display{display:block;text-align:center}'
    + '.katex-mathml{position:absolute;clip:rect(1px,1px,1px,1px);width:1px;height:1px;overflow:hidden}'
    + '</style></head><body><section><h2 id="heading"><span class="n" id="number">1</span> 烤箱怎样升温</h2>'
    + '<p>下面两张图的说明一样。</p><img id="first" src="/pic.svg" alt="升温曲线">'
    + '<img id="second" src="/pic.svg" alt="升温曲线">'
    + '<svg id="diagram" width="320" height="90" viewBox="0 0 320 90"><rect width="140" height="60" fill="#eee"/>'
    + '<text id="label" x="12" y="34">预热</text><text x="180" y="34">烘烤</text></svg>'
    + `<span class="katex-display" id="display">${formula('T(t)=T_0+kt', 'T', true)}</span>`
    + `<p id="sentence">热量按 ${formula('Q_t', 'Q', false)} 累积。</p>`
    + '<p id="iconic">按下<svg width="16" height="16" id="icon"><circle cx="8" cy="8" r="8"/></svg>开始。</p>'
    + '</section><script>window.__cbcServerSessionId="owner-session";</script>'
    + `<script>${iconTableScript()}</script>`
    + scripts.map((src) => `<script src="${src}"></script>`).join('') + '</body></html>';
}

function serve() {
  const html = pageHtml();
  const server = http.createServer((req, res) => {
    const pathname = new URL(req.url, 'http://127.0.0.1').pathname;
    const send = (type, body, status = 200) => {
      res.writeHead(status, {'Content-Type': type});
      res.end(body);
    };
    const json = (body) => send('application/json', JSON.stringify(body));
    if (pathname === PAGE_PATH) return send('text/html; charset=utf-8', html);
    if (pathname === '/pic.svg') return send('image/svg+xml', PICTURE);
    if (pathname === '/api/artifacts/page-ask') return json(req.method === 'POST' ? {id: 'q1'} : {records: [], open: []});
    if (pathname === '/api/artifacts/page-ask/q1') return json({state: 'working', seconds: 1, step: null});
    if (pathname === '/api/artifacts/page-answers') return json({answers: {}});
    if (pathname.startsWith('/api/sessions/')) return json({name: 'Owner session'});
    const feature = pathname.match(/^\/static\/features\/artifacts\/([\w.-]+)$/);
    const file = feature ? path.join(WEB_DIR, 'features', 'artifacts', 'static', feature[1])
      : path.join(WEB_DIR, pathname.replace(/\.\./g, ''));
    if (fs.existsSync(file) && fs.statSync(file).isFile()) {
      return send('text/javascript; charset=utf-8', fs.readFileSync(file));
    }
    return send('text/plain', 'not found', 404);
  });
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server)));
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

test('a picture, a diagram, a formula and a heading number are each picked as what they are', async (t) => {
  const server = await serve();
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'artifact-objects-chrome-'));
  const {INPUT_BROWSER_ARGS} = await import('../../dev/improve/ux-input-profile.mjs');
  const chrome = await launchChrome(profileDir, '1280,900', INPUT_BROWSER_ARGS);
  t.after(() => {
    stopChrome(chrome);
    server.closeAllConnections();
    server.close();
    fs.rmSync(profileDir, {recursive: true, force: true});
  });
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(chrome.cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');

  const waitFor = async (expression, what) => {
    const deadline = Date.now() + 5000;
    while (!(await page.evaluate(expression))) {
      if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
      await sleep(5);
    }
  };
  const load = async () => {
    await page.send('Page.navigate', {url: `http://127.0.0.1:${server.address().port}${PAGE_PATH}`});
    await waitFor('document.readyState === "complete" && !!document.querySelector(".__cbc-tray")', 'the page');
  };
  const drafts = () => page.evaluate(
    `JSON.parse(sessionStorage.getItem("cbc-draft:${PAGE_PATH}") || "[]").map((entry) => entry.quote)`);
  // The passage the open box outlines.
  const outlined = () => page.evaluate('(document.querySelector(".__cbc-hover") || {}).id || ""');
  const press = async (label) => {
    await page.evaluate(`[...document.querySelectorAll(".__cbc-popover button")]`
      + `.find((button) => button.textContent === ${JSON.stringify(label)}).click()`);
  };
  const type = (words) => page.evaluate(`(() => { const field = document.querySelector(".__cbc-popover textarea");`
    + ` field.value = ${JSON.stringify(words)}; field.dispatchEvent(new Event("input")); })()`);
  const addOn = async (selector) => {
    await pointerClick(page, selector);
    const picked = await outlined();
    await type(`about ${picked}`);
    await press('Add');
    return [picked, (await drafts()).at(-1)];
  };

  await load();
  await pointerClick(page, '#second');
  await saveProofScreenshot(page);
  assert.equal(await outlined(), 'second');
  await press('Cancel');

  const picked = [];
  for (const selector of ['#second', '#label', '#display .katex-html span', '#number', '#sentence .katex-html span',
    '#icon']) {
    picked.push(await addOn(selector));
  }
  assert.deepEqual(picked.slice(0, 3), [
    ['second', '[Picture 2] 升温曲线'],
    ['diagram', '[Picture 3] 预热 烘烤'],
    ['display', '[Formula 1] T(t)=T_0+kt'],
  ]);
  assert.deepEqual(picked[3], ['heading', '1 烤箱怎样升温']);
  assert.deepEqual(picked[4], ['sentence', '热量按 Q_t 累积。']);
  assert.equal(picked[5][0], 'iconic');

  await pointerClick(page, '#first');
  await type('这条曲线说明什么？');
  await press('Ask now');
  await press('Close');
  // A draft kept before quotes held a formula once has the sentence with both copies.
  await page.evaluate(`(() => { const key = "cbc-draft:${PAGE_PATH}";`
    + ` const list = JSON.parse(sessionStorage.getItem(key));`
    + ' list[4].quote = window.__cbcArtifactParts.cleanText(document.getElementById("sentence"), 400);'
    + ' sessionStorage.setItem(key, JSON.stringify(list)); })()');
  await load();
  await waitFor('!!document.querySelector(".__cbc-ask-mark")', 'the mark');
  assert.equal(await page.evaluate('document.querySelector(".__cbc-ask-mark").previousElementSibling.id'), 'first');
  assert.deepEqual(await page.evaluate('window.__cbcArtifactParts.commentState.pending.map((entry) => entry.el?.id)'),
    ['second', 'diagram', 'display', 'heading', 'sentence', 'iconic']);
  await pointerClick(page, '.__cbc-ask-mark > span');
  assert.equal(await outlined(), 'first');
});
