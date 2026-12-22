// ---------------------------------------------------------------------------
// The search list's chunked paint (static/js/sidebar/search-rows.js) in a headless Chrome, where the DOM keeps the
// order of the rows and the loading line. The first screen's rows are in the list when the paint returns; the rows
// still to come insert above the loading line in later tasks; a newer paint leaves no row of the older list behind.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. launchChrome throws when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {openPage, until} = require('./session_page_fixture');
const {launchChrome, stopChrome} = require('./lib/browser_driver');

const WEB_DIR = path.join(__dirname, '..');
const SEARCH_ROWS_JS = fs.readFileSync(path.join(WEB_DIR, 'static', 'js', 'sidebar', 'search-rows.js'), 'utf8');
const NOTE = 'Searching message text…';
// The rows the first paint holds: search-rows.js's SEARCH_FIRST_CHUNK_ROWS.
const FIRST_CHUNK = 16;

let profileDir = null;
let chrome = null;
before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'search-rows-chrome-'));
  chrome = await launchChrome(profileDir, '800,600');
});
after(() => {
  if (chrome) stopChrome(chrome);
  fs.rmSync(profileDir, {recursive: true, force: true});
});

// A page with the list element and the module loaded as a classic script, as the page loads it.
async function listPage() {
  const page = await openPage(chrome.cdp, 'about:blank', {width: 800, height: 600});
  await page.evaluate(`(() => {
    document.body.innerHTML = '<nav id="session-list"></nav>';
    const script = document.createElement('script');
    script.textContent = ${JSON.stringify(SEARCH_ROWS_JS)};
    document.head.appendChild(script);
    globalThis.rowMarkup = (id) => '<div class="row" data-id="' + id + '"></div>';
  })()`);
  return page;
}

const listedRows = (page) => page.evaluate(
  "[...document.getElementById('session-list').querySelectorAll(':scope > .row')].map((row) => row.dataset.id)");

test('the first screen is listed when the paint returns, and the rest insert above the loading line', async () => {
  const page = await listPage();
  const ids = Array.from({length: 40}, (_, i) => `title-${i}`);

  // The first screen is read in the same task as the paint: a later task would already have appended rows.
  const firstScreen = await page.evaluate(`(() => {
    const nav = document.getElementById('session-list');
    paintSearchRows(nav, '', ${JSON.stringify(ids)}, rowMarkup, '<p class="note">${NOTE}</p>');
    return [...nav.querySelectorAll(':scope > .row')].map((row) => row.dataset.id);
  })()`);
  assert.deepEqual(firstScreen, ids.slice(0, FIRST_CHUNK), 'the first screen is listed at once');

  await until(async () => (await listedRows(page)).length === ids.length, 'the rows still to come');
  assert.deepEqual(await listedRows(page), ids, 'every row is listed in order');
  assert.equal(
    await page.evaluate("document.getElementById('session-list').querySelectorAll(':scope > .note').length"), 1,
    'the loading line is listed once');
  assert.equal(
    await page.evaluate("document.getElementById('session-list').lastElementChild.textContent"), NOTE,
    'the loading line stays below the last row');
});

test('a newer paint of the list leaves no row of the older list to append', async () => {
  const page = await listPage();
  const older = Array.from({length: 40}, (_, i) => `older-${i}`);

  await page.evaluate(`(() => {
    const nav = document.getElementById('session-list');
    paintSearchRows(nav, '', ${JSON.stringify(older)}, rowMarkup, '<p class="note">${NOTE}</p>');
    paintSearchRows(nav, '', ['newer'], rowMarkup, '');
  })()`);
  await new Promise((resolve) => setTimeout(resolve, 200));

  assert.deepEqual(await listedRows(page), ['newer'], 'the older rows never append under the newer list');
  assert.equal(
    await page.evaluate("document.getElementById('session-list').querySelectorAll(':scope > .note').length"), 0,
    'the older loading line is gone with its paint');
});
