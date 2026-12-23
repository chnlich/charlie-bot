// ---------------------------------------------------------------------------
// The composer's page picker in a headless Chrome. The page is the composer of web/templates/index.html with the
// artifacts package's input_buttons part, the shipped stylesheets, and the page's own draft, resize and escape
// functions. GET /api/artifacts/pages answers two fixed rows.
//
// The checks: a pick keeps the draft and the draft comes back after a session switch, two picks give two links, an
// input method's Enter inserts nothing, Escape returns the focus, and the narrow ⋯ menu opens the panel.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. launchChrome throws when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {openPage, renderJinja, section, until} = require('./session_page_fixture');
const {launchChrome, stopChrome} = require('./lib/browser_driver');

const WEB_DIR = path.join(__dirname, '..');
const PART_DIR = path.join(WEB_DIR, 'features', 'artifacts', 'templates', 'artifacts');
const read = (...parts) => fs.readFileSync(path.join(WEB_DIR, ...parts), 'utf8');
const part = (name) => fs.readFileSync(path.join(PART_DIR, name), 'utf8');

// One top-level function of a page script, as the page runs it.
function functionSource(file, name) {
  const found = new RegExp(`^function ${name}\\([\\s\\S]*?^}$`, 'm').exec(read('static', 'js', ...file));
  if (!found) throw new Error(`${file.join('/')} holds no function ${name}`);
  return found[0];
}

const ROWS = [
  {path: '/home/t/.charliebot/sessions/s/artifacts/first page_v2.html', title: 'First <b>page</b>',
    session_name: 'A & B', date: '2026-11-10', older: false},
  {path: '/home/t/.charliebot/sessions/s/artifacts/second.html', title: '第二份', session_name: 'two',
    date: '2026-11-09', older: true},
];

function pageHtml() {
  const buttons = part('page_input_buttons.html')
    .replace("{% include 'artifacts/page-picker.css' %}", () => part('page-picker.css'))
    .replace("{% include 'artifacts/page-picker.js' %}", () => part('page-picker.js'));
  const composer = section(read('templates', 'index.html'), '<!-- Input (a worker node', '{% for part in page_parts(\'tab_panels\')')
    .replace("{% for part in page_parts('input_buttons') %}{% include part %}{% endfor %}", () => buttons);
  const scripts = [
    'let DRAFT_KEY = "charliebot-draft-one"; let _draftTimer = null;',
    functionSource(['config.js'], 'saveDraftNow'),
    functionSource(['config.js'], 'saveDraft'),
    functionSource(['tabs.js'], 'autoResize'),
    functionSource(['chat', 'shared.js'], 'escapeHtml'),
    'const cbIcon = (key) => key;',
  ].join('\n');
  return `<!doctype html><html><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<link rel="stylesheet" href="/styles.css"><link rel="stylesheet" href="/tailwind.css"></head>
<body class="bg-slate-900 text-slate-100" style="margin:0;height:100vh;display:flex;flex-direction:column">
<div style="flex:1"></div><script>${scripts}</script>${renderJinja(composer)}</body></html>`;
}

let server = null;
let chrome = null;
let profileDir = null;
before(async () => {
  const bodies = {
    '/': ['text/html', pageHtml()],
    '/styles.css': ['text/css', read('static', 'css', 'styles.css')],
    '/tailwind.css': ['text/css', read('static', 'css', 'tailwind.css')],
  };
  server = http.createServer((request, response) => {
    const route = request.url.split('?')[0];
    const [type, body] = route === '/api/artifacts/pages'
      ? ['application/json', JSON.stringify(ROWS)] : bodies[route] || ['text/plain', ''];
    response.writeHead(200, {'Content-Type': type + '; charset=utf-8'});
    response.end(body);
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'page-picker-chrome-'));
  chrome = await launchChrome(profileDir, '1280,800');
});
after(() => {
  if (chrome) stopChrome(chrome);
  if (server) server.close();
  fs.rmSync(profileDir, {recursive: true, force: true});
});

async function composerPage(width) {
  const page = await openPage(chrome.cdp, `http://127.0.0.1:${server.address().port}/`, {width, height: 800});
  await until(() => page.evaluate("!!document.querySelector('#overflow-menu #page-picker-btn')"), 'the button');
  return page;
}

const rowsListed = (page) => until(
  () => page.evaluate("document.querySelectorAll('#page-picker-list li[data-index]').length === 2"), 'the rows');
const draft = (page) => page.evaluate("document.getElementById('msg-input').value");
const focused = (page) => page.evaluate('document.activeElement.id');
const press = (page, init) => page.evaluate(`document.activeElement.dispatchEvent(
  new KeyboardEvent('keydown', {bubbles: true, cancelable: true, ...${JSON.stringify(init)}}))`);

test('picks add to the draft and survive a session switch, and Escape returns the focus', async () => {
  const page = await composerPage(1280);
  await page.evaluate("localStorage.clear(); document.getElementById('msg-input').value = 'keep this'");
  await page.evaluate("document.getElementById('page-picker-btn').click()");
  await rowsListed(page);
  assert.equal(await focused(page), 'page-picker-query');

  await press(page, {key: 'Enter', isComposing: true});
  assert.equal(await draft(page), 'keep this', 'a composition Enter inserts nothing');

  await press(page, {key: 'Enter'});
  await press(page, {key: 'Enter'});
  await press(page, {key: 'ArrowDown'});
  await press(page, {key: 'Enter'});
  const link = (name) => `http://127.0.0.1:${server.address().port}/absolute_filepath/home/t/.charliebot/sessions/s/`
    + `artifacts/${name}`;
  const expected = `keep this\nFirst <b>page</b>\n${link('first%20page_v2.html')}\n第二份\n${link('second.html')}\n`;
  assert.equal(await draft(page), expected, 'two picks give two links, and one page is not added twice');
  assert.equal(await page.evaluate("document.querySelector('#page-picker-list b')"), null, 'a title is escaped');
  assert.equal(await page.evaluate(
    "[...document.querySelectorAll('.page-picker-check')].map((mark) => mark.textContent).join()"), 'done,done');

  // The switch a session open makes: flush the draft, then show the target's.
  await page.evaluate(`(() => {
    const show = (key) => {
      saveDraftNow();
      DRAFT_KEY = key;
      document.getElementById('msg-input').value = localStorage.getItem(key) || '';
      document.dispatchEvent(new CustomEvent('charliebot:session-view-teardown'));
    };
    show('charliebot-draft-two');
    show('charliebot-draft-one');
  })()`);
  assert.equal(await draft(page), expected);
  assert.equal(await page.evaluate("document.getElementById('page-picker').hidden"), true);

  await page.evaluate("document.getElementById('page-picker-btn').click()");
  await press(page, {key: 'Escape'});
  assert.equal(await focused(page), 'msg-input');
});

test('the narrow overflow menu opens the panel', async () => {
  const page = await composerPage(411);
  await page.evaluate("document.querySelector('.overflow-toggle').click()");
  await page.evaluate("document.getElementById('page-picker-btn').click()");
  await rowsListed(page);
  assert.equal(await page.evaluate("document.getElementById('overflow-menu').classList.contains('show')"), false);
  assert.equal(await focused(page), 'page-picker-query');
});
