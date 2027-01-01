const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const ROOT = path.resolve(__dirname, '../..');
const lib = (name) => require(path.join(ROOT, 'web/tests/lib', name));
const {iconTableScript, ARTIFACT_COMMENTS_PARTS} = lib('static_sources');
const {launchChrome, stopChrome} = lib('browser_driver');
const {pointerClick} = lib('hit_test');
const PAGE = '/absolute_filepath/tmp/objview/oven.html';
const scripts = ['/static/js/icons.js', '/static/js/chat/pending-send.js', '/static/js/comment_post.js',
  '/static/js/reply_shortcuts.js', '/static/features/artifacts/fork-counts.js',
  ...ARTIFACT_COMMENTS_PARTS.map((n) => `/static/features/artifacts/${n}`)];
const html = fs.readFileSync(path.join(__dirname, 'oven.html'), 'utf8').replace('</body>',
  `<script>window.__cbcServerSessionId="owner";</script><script>${iconTableScript()}</script>`
  + scripts.map((s) => `<script src="${s}"></script>`).join('') + '</body>');
const server = http.createServer((req, res) => {
  const p = new URL(req.url, 'http://x').pathname;
  const send = (type, body, status = 200) => { res.writeHead(status, {'Content-Type': type}); res.end(body); };
  const json = (b) => send('application/json', JSON.stringify(b));
  if (p === PAGE) return send('text/html; charset=utf-8', html);
  if (p === '/api/artifacts/page-ask') return json(req.method === 'POST' ? {id: 'q1'} : {records: []});
  if (p === '/api/artifacts/page-ask/q1') return json({state: 'done', seconds: 4, answer: 'It levels off.', lookups: []});
  if (p === '/api/artifacts/page-answers') return json({answers: {}});
  if (p.startsWith('/api/sessions/')) return json({name: 'Oven notes'});
  const f = p.match(/^\/static\/features\/artifacts\/([\w.-]+)$/);
  const file = f ? path.join(ROOT, 'web/features/artifacts/static', f[1]) : path.join(ROOT, 'web', p);
  if (fs.existsSync(file) && fs.statSync(file).isFile()) return send('text/javascript', fs.readFileSync(file));
  send('text/plain', 'no', 404);
});
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
(async () => {
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  const {INPUT_BROWSER_ARGS} = await import(path.join(ROOT, 'dev/improve/ux-input-profile.mjs'));
  const {Page} = await import(path.join(ROOT, 'dev/poor-network/chrome.mjs'));
  const sizes = JSON.parse(fs.readFileSync(path.join(ROOT, 'dev/window-sizes.json'), 'utf8'));
  console.log(JSON.stringify(sizes));
  for (const size of sizes) {
    const {width, height, touch} = size;
    const kind = width <= 700 ? 'narrow' : 'wide';
    const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'shot-'));
    const chrome = await launchChrome(profile, `${width},${height}`,
      touch ? ['--blink-settings=primaryHoverType=1,availableHoverTypes=1,primaryPointerType=2,availablePointerTypes=2'] : INPUT_BROWSER_ARGS);
    const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await page.send('Emulation.setDeviceMetricsOverride', {width, height, deviceScaleFactor: 1, mobile: false});
    if (touch) await page.send('Emulation.setTouchEmulationEnabled', {enabled: true, maxTouchPoints: 1});
    await page.send('Page.navigate', {url: `http://127.0.0.1:${server.address().port}${PAGE}`});
    await sleep(2500);
    const button = async (label) => page.evaluate(`[...document.querySelectorAll(".__cbc-popover button")]`
      + `.find((b) => b.textContent === ${JSON.stringify(label)}).click()`);
    const type = (words) => page.evaluate(`(() => { const t = document.querySelector(".__cbc-popover textarea");`
      + ` t.value = ${JSON.stringify(words)}; t.dispatchEvent(new Event("input")); })()`);
    const press = async (selector) => {
      await page.evaluate(`document.querySelector(${JSON.stringify(selector)}).scrollIntoView({block: "center"})`);
      await sleep(200);
      await pointerClick(page, selector, {touch});
      await sleep(300);
    };
    await press('.katex-display .katex-html');
    await type('Keep the symbol for the time constant.');
    await button('Add');
    await press(`figure:nth-of-type(1) svg.${kind}`);
    await type('Why does it level off?');
    await button('Ask now');
    await sleep(2500);
    await button('Close');
    await press('p .katex-html');
    await type('inline');
    await button('Add');
    await press('h2 .n');
    await type('heading');
    await button('Add');
    const quotes = await page.evaluate(`JSON.stringify(window.__cbcArtifactParts.commentState.pending.map((e) => e.quote))`);
    // The last two entries only check their quotes; the picture shows the formula's card.
    for (let i = 0; i < 2; i++) {
      await page.evaluate(`[...document.querySelectorAll(".__cbc-tray-item")]`
        + `.find((n) => !n.textContent.includes("[Formula")).querySelector(".__cbc-tray-remove").click()`);
      await sleep(200);
    }
    await page.evaluate('document.querySelector("section figure").scrollIntoView({block: "start"})');
    await sleep(300);
    await press(`figure:nth-of-type(2) svg.${kind}`);
    await sleep(600);
    const info = await page.evaluate(`JSON.stringify({hover: matchMedia("(hover: hover)").matches,`
      + ` mark: document.querySelector(".__cbc-ask-mark")?.getBoundingClientRect(),`
      + ` fig: document.querySelector("figure svg.` + kind + `").getBoundingClientRect()})`);
    console.log(width, height, quotes, info);
    const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
    fs.writeFileSync(path.join(__dirname, `objects-${width}x${height}.png`), Buffer.from(data, 'base64'));
    await stopChrome(chrome);
    fs.rmSync(profile, {recursive: true, force: true});
  }
  server.close();
})();
