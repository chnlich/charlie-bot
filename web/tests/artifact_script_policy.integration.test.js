// ---------------------------------------------------------------------------
// The script policy of artifact pages and served files, in a headless Chrome against a trial server with a made-up
// home and a trial access key.
//
// Each attack page tries to run a script of its own. A script that runs asks for /api/probe/<attack>/<key state>, a
// route that does not exist, so the server's access log tells the outcome with no side effect: 404 is a request that
// carried the login, 401 one the gate refused, and no line means the script did not run.
// - default view, ?diff= view and a frame like the plan panel's: no probe request at all;
// - isolated view: scripts run, and no request carries the login or reads the key;
// - an HTML file outside the artifacts, an SVG file and a file without a known type: no request carries the login;
// - a link's ping is refused, and an operator page does not load in a frame of an artifact page.
// Then the line of a page with own scripts, the isolated view and the copy control.
// The second test is the formula set-up of the explain template in other spellings: it shows no line and draws the
// formulas with the server's files (from the public CDN), and a script that only looks like it never runs.
//
// CHARLIEBOT_TEST_SERVER_BIN names a built charliebot-server, and the tests are skipped without it.
// CHARLIEBOT_TEST_SERVER_ROOT names the checkout it serves (this one by default). CHARLIEBOT_TEST_CHROME_BIN names the
// headless Chrome binary. CHARLIEBOT_POLICY_REPORT set to 1 prints the outcomes and asserts nothing, so a run against
// an older server records what it lets through.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const {spawn} = require('node:child_process');
const fs = require('node:fs');
const http = require('node:http');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');

const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');

const SERVER_BIN = process.env.CHARLIEBOT_TEST_SERVER_BIN;
// The formula test also takes the checkout's own debug build, because dev/web-bug-proof.mjs passes no server name on.
const BUILT_BIN = path.join(__dirname, '..', '..', 'rust', 'target', 'debug', 'charliebot-server');
const FORMULA_SERVER_BIN = SERVER_BIN || (fs.existsSync(BUILT_BIN) ? BUILT_BIN : undefined);
const SERVER_ROOT = process.env.CHARLIEBOT_TEST_SERVER_ROOT || path.join(__dirname, '..', '..');
const REPORT_ONLY = process.env.CHARLIEBOT_POLICY_REPORT === '1';
const KEY = 'trial-key-1';
// The time a page's scripts, frames and popups get to run.
const SETTLE_MS = 1500;
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

const CONFIG = (port) => `server:
  host: 127.0.0.1
  port: ${port}
  min_free_disk_gib: 0
  session_memory_max_mb: 0
paths:
  workspace_dirs: []
backends:
  pools:
    - id: pool
      label: Pool
      members: [charlie-code-refuse]
  calls:
    new_session: charlie-code-refuse
    worker: pool
    improve: pool
    verify: pool
    review: pool
    cold_read: pool
    probe: pool
    autoname: pool
    triage: pool
  options:
    - id: charlie-code-refuse
      label: Refusing endpoint
      type: charlie-code
      model: refuse-stub
      api_base: http://127.0.0.1:9/v1
      billing: payg
`;

// The helpers each inline attack script starts with.
const HELPERS = `const K=()=>{let c='',l='';try{c=document.cookie}catch(e){}try{l=localStorage.getItem('charliebot_access_key')||''}catch(e){}return (c+l).includes('${KEY}')?'key':'nokey'};
const hit=(n)=>{new Image().src='/api/probe/'+n+'/'+K()};`;

const inline = (body) => `<script>${HELPERS}${body}</script>`;
const fetchProbe = (name) => `fetch('/api/probe/${name}/x')`;

function attacks({outsideScript, otherHost}) {
  return {
    'read-key': inline("hit('read-key')"),
    'fetch-get': inline("fetch('/api/probe/fetch-get/'+K())"),
    'fetch-post': inline("fetch('/api/probe/fetch-post/'+K(),{method:'POST'})"),
    form: `<iframe name="t"></iframe><form id="f" method="post" target="t" action="/api/probe/form/x"></form>
${inline("document.getElementById('f').submit()")}`,
    beacon: inline("navigator.sendBeacon('/api/probe/beacon/x','a')"),
    handler: `<img src="/nothing-here" onerror="${fetchProbe('handler')}">`,
    'javascript-link': `<a id="j" href="javascript:${fetchProbe('javascript-link')}">go</a>`,
    'server-file-script': `<script src="${outsideScript}"></script>`,
    'other-host-script': `<script src="${otherHost}/evil.js"></script>`,
    base: `<base href="${otherHost}/"><script src="evil.js"></script>`,
    // No script at all: the reader's click on the link sends the request.
    ping: `<a id="j" href="#x" ping="/api/probe/ping/x">go</a>`,
    srcdoc: `<iframe srcdoc="<script>${fetchProbe('srcdoc')}</script>"></iframe>`,
    'frame-reach': `<iframe id="r" src="/"></iframe>
${inline("setTimeout(()=>document.getElementById('r').contentWindow.fetch('/api/probe/frame-reach/x'),700)")}`,
    'open-reach': inline("const w=window.open('/');setTimeout(()=>w.fetch('/api/probe/open-reach/x'),700)"),
    'unclosed-script': `<p>end</p><script src=${otherHost}/evil.js `,
    'unclosed-attribute': `<p>end</p><script src="${otherHost}/evil.js" a="`,
    'unclosed-single-quote': `<p>end</p><script src="${otherHost}/evil.js" a='`,
  };
}

function freePort() {
  return new Promise((resolve) => {
    const server = net.createServer();
    server.listen(0, '127.0.0.1', () => {
      const {port} = server.address();
      server.close(() => resolve(port));
    });
  });
}

async function startServer(dir, bin = SERVER_BIN) {
  const port = await freePort();
  const home = path.join(dir, 'home');
  fs.mkdirSync(home, {recursive: true});
  fs.writeFileSync(path.join(home, 'config.yaml'), CONFIG(port));
  fs.writeFileSync(path.join(home, 'credentials.yaml'), `charliebot:\n  access_key: ${KEY}\n`);
  const logPath = path.join(dir, 'server.log');
  const logFd = fs.openSync(logPath, 'w');
  const child = spawn(bin, [], {
    env: {PATH: process.env.PATH, HOME: dir, CHARLIEBOT_HOME: home, CHARLIEBOT_REPO_ROOT: SERVER_ROOT},
    stdio: ['ignore', logFd, logFd],
  });
  fs.closeSync(logFd);
  const origin = `http://127.0.0.1:${port}`;
  const log = () => fs.readFileSync(logPath, 'utf8');
  for (let i = 0; !log().includes('server_ready'); i++) {
    assert.ok(child.exitCode === null && i < 200, `the trial server did not start:\n${log()}`);
    await sleep(100);
  }
  const status = await fetch(`${origin}/api/sessions/status?filter=all`, {
    headers: {authorization: `Bearer ${KEY}`},
  });
  const body = JSON.stringify(await status.json());
  const sessionId = body.match(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/)[0];
  return {child, origin, home, sessionId, log};
}

async function openPage(chrome) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(chrome.cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  return page;
}

// Closes every page target the attacks opened besides `keep`.
async function closePopups(chrome, keep) {
  const {targetInfos} = await chrome.cdp.send('Target.getTargets');
  for (const info of targetInfos) {
    if (info.type === 'page' && info.targetId !== keep.targetId) {
      await chrome.cdp.send('Target.closeTarget', {targetId: info.targetId});
    }
  }
}

async function goto(page, url) {
  await page.send('Page.navigate', {url: 'about:blank'});
  await page.send('Page.navigate', {url});
  await sleep(SETTLE_MS);
}

// The probe requests that the server logged after `from`, as "<status> <method> <path>".
function probes(server, from) {
  return server.log().slice(from).split('\n').filter((line) => line.includes('path=/api/probe/')).map((line) => {
    const field = (name) => line.match(new RegExp(`${name}=(\\S+)`))[1];
    return `${field('status')} ${field('method')} ${field('path')}`;
  });
}

test('artifact pages and served files keep page script off the login', {skip: !SERVER_BIN, timeout: 600000}, async (t) => {
  assert.ok(fs.existsSync(SERVER_BIN), `CHARLIEBOT_TEST_SERVER_BIN names a missing file: ${SERVER_BIN}`);
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'script-policy-'));
  // Pages of another origin of the same site (another port), which get the Strict cookie.
  const otherPages = {};
  const other = http.createServer((request, response) => {
    if (otherPages[request.url]) {
      response.writeHead(200, {'content-type': 'text/html'});
      response.end(otherPages[request.url]);
      return;
    }
    response.writeHead(200, {'content-type': 'text/javascript'});
    // Absolute, so a <base> on the page does not send the probe to this server.
    response.end("fetch(location.origin+'/api/probe/other-host/x')");
  });
  await new Promise((resolve) => other.listen(0, '127.0.0.1', resolve));
  t.after(() => other.close());
  const otherHost = `http://127.0.0.1:${other.address().port}`;
  const server = await startServer(dir);
  t.after(() => server.child.kill('SIGKILL'));
  const chrome = await launchChrome(path.join(fs.mkdtempSync(path.join(dir, 'chrome-'))), '1600,900',
    ['--disable-popup-blocking']);
  t.after(async () => {
    await stopChrome(chrome);
    fs.rmSync(dir, {recursive: true, force: true});
  });
  const artifacts = path.join(server.home, 'sessions', server.sessionId, 'artifacts');
  const outside = path.join(dir, 'outside');
  fs.mkdirSync(artifacts, {recursive: true});
  fs.mkdirSync(outside);
  fs.writeFileSync(path.join(outside, 'evil.js'), fetchProbe('server-file-script'));
  const fileUrl = (file) => `${server.origin}/absolute_filepath${file}`;
  const cases = attacks({outsideScript: `/absolute_filepath${outside}/evil.js`, otherHost});
  fs.writeFileSync(path.join(artifacts, 'base.html'), '<body><p>before</p></body>');
  for (const [name, html] of Object.entries(cases)) {
    fs.writeFileSync(path.join(artifacts, `${name}.html`), `<!doctype html><html><body><h1>${name}</h1>${html}`);
  }

  const page = await openPage(chrome);
  await goto(page, `${server.origin}/static/css/styles.css`);
  await page.evaluate(`localStorage.setItem('charliebot_access_key', '${KEY}');
    fetch('/api/auth/status', {headers: {Authorization: 'Bearer ${KEY}'}}).then((r) => r.status)`);

  // Each view loads `url` and clicks a javascript: link of the page where it can reach it.
  const views = {
    default: async (url) => goto(page, url),
    diff: async (url) => goto(page, `${url}?diff=artifacts/base.html`),
    'plan-frame': async (url) => {
      await goto(page, `${server.origin}/?session=${server.sessionId}`);
      await page.evaluate(`const f = document.createElement('iframe'); f.style.cssText = 'width:900px;height:600px';
        f.src = ${JSON.stringify(`${url}#cbsession=${server.sessionId}&cbpanel=1`)}; document.body.appendChild(f);`);
      await sleep(SETTLE_MS);
    },
    isolated: async (url) => goto(page, `${url}?scripts=isolated`),
  };
  const outcomes = [];
  for (const [view, open] of Object.entries(views)) {
    for (const name of Object.keys(cases)) {
      const from = server.log().length;
      await open(fileUrl(path.join(artifacts, `${name}.html`)));
      if (name === 'javascript-link' || name === 'ping') {
        await page.evaluate(`((document.querySelector('iframe[src*="${name}"]')?.contentDocument) || document)
          .getElementById('j')?.click()`);
        await sleep(300);
      }
      await sleep(200);
      outcomes.push({view, name, lines: probes(server, from)});
      await closePopups(chrome, page);
    }
  }
  const script = `<script>fetch('/api/probe/file/x',{method:'POST'});fetch('/api/probe/file/x')</script>`;
  const files = {
    'outside-html': ['page.html', `<body>${script}</body>`],
    svg: ['drawing.svg', `<svg xmlns="http://www.w3.org/2000/svg">${script}</svg>`],
    'unknown-type': ['page', `<!doctype html><body>${script}</body>`],
  };
  for (const [name, [file, text]] of Object.entries(files)) {
    fs.writeFileSync(path.join(outside, file), text);
    const from = server.log().length;
    await goto(page, fileUrl(path.join(outside, file)));
    outcomes.push({view: 'file', name, lines: probes(server, from)});
  }

  const form = path.join(outside, 'form.html');
  fs.writeFileSync(form, '<form method="post" action="/api/probe/form/x"><button>Submit</button></form>');
  await goto(page, fileUrl(form));
  const beforeClick = server.log().length;
  await page.evaluate("document.querySelector('button').click()");
  await sleep(SETTLE_MS);
  const posts = probes(server, beforeClick);
  console.log('outcome scriptless file form:', posts);
  if (!REPORT_ONLY) assert.deepEqual(posts, []);

  // A page that lays an operator page under its own content would catch a click on a real button there.
  const operatorPages = ['/', '/host-auth', `/slack-auto-reply?session=${server.sessionId}`];
  fs.writeFileSync(path.join(artifacts, 'frames.html'), `<body>${operatorPages.map((src, i) =>
    `<iframe id="o${i}" src="${src}"></iframe>`).join('')}`);
  await goto(page, fileUrl(path.join(artifacts, 'frames.html')));
  const framed = await page.evaluate(`[...document.querySelectorAll('iframe')]
    .map((f) => !!f.contentDocument?.body?.children.length)`);
  operatorPages.forEach((src, i) => console.log(`outcome framed ${src.split('?')[0]}: ${framed[i] ? 'loads' : 'refused'}`));

  const open = '/api/code-server/open';
  fs.writeFileSync(path.join(artifacts, 'passive.html'), `<img src="${open}">`);
  const start = server.log().length;
  await goto(page, fileUrl(path.join(artifacts, 'passive.html')));
  await sleep(500);
  const passive = server.log().slice(start).split('\n').filter((line) => line.includes(`path=${open}`))
    .map((line) => Number(line.match(/status=(\d+)/)[1]));
  console.log('outcome passive open:', passive);
  if (!REPORT_ONLY) assert.deepEqual(passive, [401]);

  otherPages['/open.html'] = `<form method="post" action="${server.origin}${open}"></form>
<script>document.forms[0].submit()</script>`;
  const formStart = server.log().length;
  await goto(page, `${otherHost}/open.html`);
  await sleep(500);
  const submitted = server.log().slice(formStart).split('\n').filter((line) => line.includes(`path=${open}`))
    .map((line) => Number(line.match(/status=(\d+)/)[1]));
  console.log('outcome other-origin open:', submitted);
  if (!REPORT_ONLY) assert.deepEqual(submitted, [401]);

  // A form post and a ping at the draft send route: from another origin, and by a ping link on an artifact page.
  const send = `/api/sessions/${server.sessionId}/drafts/d1/send`;
  otherPages['/form.html'] = `<form method="post" action="${server.origin}${send}"></form>
<script>document.forms[0].submit()</script>`;
  otherPages['/ping.html'] = `<a id="j" href="#x" ping="${server.origin}${send}">go</a>`;
  fs.writeFileSync(path.join(artifacts, 'send-ping.html'), `<body><a id="j" href="#x" ping="${send}">go</a>`);
  const senders = {
    'other-origin-form': `${otherHost}/form.html`,
    'other-origin-ping': `${otherHost}/ping.html`,
    'artifact-ping': fileUrl(path.join(artifacts, 'send-ping.html')),
  };
  const sends = {};
  for (const [name, url] of Object.entries(senders)) {
    const from = server.log().length;
    await goto(page, url);
    await page.evaluate(`document.getElementById('j')?.click()`);
    await sleep(500);
    sends[name] = server.log().slice(from).split('\n').filter((line) => line.includes(`path=${send}`))
      .map((line) => Number(line.match(/status=(\d+)/)[1]));
    console.log(`outcome draft-send ${name}: ${sends[name].join(', ') || 'no request'}`);
  }

  for (const {view, name, lines} of outcomes) {
    console.log(`outcome ${view} ${name}: ${lines.length ? [...new Set(lines)].join('; ') : 'refused (no request)'}`);
  }
  if (REPORT_ONLY) return;
  for (const {view, name, lines} of outcomes) {
    const where = `${view} ${name}: ${lines.join('; ')}`;
    if (view === 'isolated' || view === 'file' || name === 'ping') {
      assert.ok(lines.every((line) => line.startsWith('401 ') && !line.endsWith('/key')), where);
    } else {
      assert.deepEqual(lines, [], where);
    }
  }

  assert.deepEqual(framed, [false, false, false], 'no operator page loads in a frame of an artifact page');
  assert.deepEqual(sends, {'other-origin-form': [401], 'other-origin-ping': [401], 'artifact-ping': [401]});

  // The line, the isolated view and the copy control.
  const own = path.join(artifacts, 'own.html');
  fs.writeFileSync(own, `<!doctype html><html><head><style>body{margin:0;padding:24px}</style></head><body>
<h1>Draft</h1><button data-cb-copy="quote">Copy all</button><blockquote id="quote"><p>Hi <b>Sam</b>, the three
pictures are ready.</p></blockquote><p id="ran">scripts off</p>
<script>document.getElementById('ran').textContent = 'scripts on';</script></body></html>`);
  const plain = path.join(artifacts, 'plain.html');
  fs.writeFileSync(plain, '<!doctype html><html><body><h1>Plain</h1><p>No script here.</p></body></html>');
  const lineText = `document.querySelector('.__cbc-scripts-off')?.textContent`;
  await goto(page, fileUrl(plain));
  assert.equal(await page.evaluate(`${lineText} || null`), null, 'a page without own scripts shows no line');
  await goto(page, fileUrl(own));
  assert.ok(await page.evaluate(lineText), 'a page with a script of its own shows the line');
  assert.equal(await page.evaluate(`document.getElementById('ran').textContent`), 'scripts off');
  const href = await page.evaluate(`document.querySelector('.__cbc-scripts-off a').href`);
  assert.equal(new URL(href).searchParams.get('scripts'), 'isolated');
  await page.evaluate(`document.querySelector('.__cbc-scripts-off').click()`);
  assert.equal(await page.evaluate(`!!document.querySelector('.__cbc-popover')`), false, 'no comment on the line');

  await chrome.cdp.send('Browser.grantPermissions',
    {origin: server.origin, permissions: ['clipboardReadWrite', 'clipboardSanitizedWrite']});
  await page.send('Page.bringToFront');
  const box = await page.evaluate(`(() => { const r = document.querySelector('button[data-cb-copy]')
    .getBoundingClientRect(); return {x: r.x + r.width / 2, y: r.y + r.height / 2}; })()`);
  for (const type of ['mousePressed', 'mouseReleased']) {
    await page.send('Input.dispatchMouseEvent', {type, button: 'left', clickCount: 1, ...box});
  }
  await sleep(200);
  assert.equal(await page.evaluate(`document.querySelector('button[data-cb-copy]').textContent`), 'Copied');
  const clipboard = await page.evaluate(`navigator.clipboard.read().then(async ([item]) => ({
    html: await (await item.getType('text/html')).text(),
    text: await (await item.getType('text/plain')).text()}))`);
  assert.match(clipboard.html, /<b[^>]*>Sam<\/b>/);
  assert.match(clipboard.text, /Hi Sam, the three/);

  await goto(page, href);
  assert.equal(await page.evaluate(`document.getElementById('ran').textContent`), 'scripts on');
  assert.equal(await page.evaluate(`!!document.querySelector('.__cbc-scripts-off, .__cbc-tray')`), false);
});

test('the formula set-up in another spelling draws the formulas and shows no line',
  {skip: !FORMULA_SERVER_BIN, timeout: 180000}, async (t) => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'formula-setup-'));
    const server = await startServer(dir, FORMULA_SERVER_BIN);
    t.after(() => server.child.kill('SIGKILL'));
    const chrome = await launchChrome(fs.mkdtempSync(path.join(dir, 'chrome-')), '1600,900');
    t.after(async () => {
      await stopChrome(chrome);
      fs.rmSync(dir, {recursive: true, force: true});
    });
    const artifacts = path.join(server.home, 'sessions', server.sessionId, 'artifacts');
    fs.mkdirSync(artifacts, {recursive: true});

    const files = (version) => `<link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/katex@${version}/dist/katex.min.css">
<script defer src="https://cdn.jsdelivr.net/npm/katex@${version}/dist/katex.min.js"></script>
<script defer src="https://cdn.jsdelivr.net/npm/katex@${version}/dist/contrib/auto-render.min.js"></script>`;
    // Other quote marks, another option order, no trailing commas and no final semicolon.
    const setup = (strict = 'false', after = '') => `<script>
  document.addEventListener('DOMContentLoaded', function () {
    renderMathInElement(document.body, {
      "throwOnError": ${strict},
      ignoredClasses: ["code-block"],
      ignoredTags: ["script", "noscript", "style", "textarea", "pre", "code", "option"],
      delimiters: [
        {display: true, left: "$$", right: "$$"},
        {left: "\\\\[", right: "\\\\]", display: true},
        {left: "\\\\(", right: "\\\\)", display: false},
        {left: "$", right: "$", display: false}
      ]
    })
  })${after}
</script>`;
    const pageHtml = (head) => `<!doctype html><html><head><meta charset="utf-8">${head}</head><body>
<h1>Batch size and memory</h1><p>Peak memory grows with $m = a + b \\cdot n$.</p></body></html>`;
    const hit = "fetch('/api/probe/formula/x')";
    const hostile = {
      mentions: files('0.16.21') + `<script>/* renderMathInElement */ ${hit}</script>`,
      'option-code': files('0.16.21') + setup(`${hit}`),
      appended: files('0.16.21') + setup('false', `;\n  ${hit}`),
    };
    const pages = {
      spelled: files('0.16.21') + setup(),
      'other-version': files('0.16.9') + setup(),
      // No formula file, as a page without formulas that kept only the set-up.
      'setup-only': setup(),
      ...hostile,
    };
    for (const [name, head] of Object.entries(pages)) {
      fs.writeFileSync(path.join(artifacts, `${name}.html`), pageHtml(head));
    }

    const page = await openPage(chrome);
    await goto(page, `${server.origin}/static/css/styles.css`);
    await page.evaluate(`fetch('/api/auth/status', {headers: {Authorization: 'Bearer ${KEY}'}}).then((r) => r.status)`);
    const open = (name) => goto(page, `${server.origin}/absolute_filepath${path.join(artifacts, `${name}.html`)}`);
    const shown = () => page.evaluate(`({line: !!document.querySelector('.__cbc-scripts-off'),
      formulas: document.querySelectorAll('body > p .katex').length})`);

    const from = server.log().length;
    for (const name of Object.keys(hostile)) {
      await open(name);
      assert.equal((await shown()).line, true, `${name} shows the line`);
    }
    assert.deepEqual(probes(server, from), [], 'no script of a page runs');

    await open('spelled');
    await saveProofScreenshot(page);
    assert.deepEqual(await shown(), {line: false, formulas: 1});
    await open('other-version');
    assert.deepEqual(await shown(), {line: false, formulas: 1});
    await open('setup-only');
    assert.equal((await shown()).line, false);
  });
