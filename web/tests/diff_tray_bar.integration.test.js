// ---------------------------------------------------------------------------
// The /diff page's pending tray folded to one line (diff_tray_bar.js) in a headless Chrome at each window size that
// dev/window-sizes.json names, through diff_tray_bar.fixture.js. Each size opens one expanded file, adds one and then
// three pending comments, and measures the tray at the top of the page and at the middle of its scroll, folded and
// open. No code line may show above the tray, the folded tray stays within 8% of the window height and the open list
// within half of it, and Send and Show list stay inside the tray. An editor opened on the last rows sits fully above
// the tray. Send posts the batch that the pending comments build, and the tray folds away.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {until} = require('./session_page_fixture');
const {launchChrome, stopChrome} = require('./lib/browser_driver');
const {
  startFixture,
  openDiffPage,
  pageTrayState,
  scrollDiffTo,
  addCommentOnRow,
} = require('./diff_tray_bar.fixture');

const WINDOW_SIZES = JSON.parse(fs.readFileSync(path.join(__dirname, '..', '..', 'dev', 'window-sizes.json'), 'utf8'));
const TOUCH_SIZE = WINDOW_SIZES.find((size) => size.touch);
const SETTLE_MS = 150;

// One Chrome and one fixture server serve the file's cases; each case opens its own page and closes it. The posted
// batches are the fixture's record of the POSTs that Send makes.
const posted = [];
let profileDir = null;
let chrome = null;
let fixture = null;
before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'diff-tray-bar-chrome-'));
  chrome = await launchChrome(profileDir, '1280,900');
  fixture = await startFixture(posted);
});
after(() => {
  if (fixture) fixture.server.close();
  if (chrome) stopChrome(chrome);
  fs.rmSync(profileDir, {recursive: true, force: true});
});

const settle = () => new Promise((resolve) => setTimeout(resolve, SETTLE_MS));

// Runs in the page: true once the Send button exists and is enabled.
const SEND_ENABLED = '(() => { const send = document.querySelector(".cbdc-send");'
  + ' return Boolean(send) && !send.disabled; })()';

async function openFirstFile(page) {
  await until(() => page.evaluate('document.querySelectorAll(".diff-file-row").length > 0'), 'the file list');
  await page.evaluate('document.querySelector(".diff-file-row").click()');
  await until(() => page.evaluate('document.querySelectorAll("#diff-output .cbdc-line").length > 0'),
    'the first file to render');
}

async function clickExpand(page) {
  await page.evaluate('document.querySelector(".cbdc-tray-expand").click()');
  await settle();
}

async function trayMode(page) {
  return page.evaluate('document.querySelector(".cbdc-tray").dataset.cbdcMode');
}

// The measurement at one position and one tray mode. The folded tray stays within 8% of the window height and the
// open list within half of it; no code row or code element shows under the tray; Send and Show list are inside it,
// and Clear too when the list is open; the tray keeps 8 px from each side of the window.
async function measure(page, where, mode, label) {
  await page.evaluate(`(${scrollDiffTo.toString()})(${JSON.stringify(where)})`);
  await settle();
  if ((await trayMode(page)) !== mode) await clickExpand(page);
  const state = await page.evaluate(`(${pageTrayState.toString()})()`);
  assert.equal(state.mode, mode, `${label}: the tray is ${mode}`);
  assert.ok(state.scrollBottomGap <= 1,
    `${label}: the scroll area ends at the tray's top edge (gap ${state.scrollBottomGap.toFixed(1)} px)`);
  assert.equal(state.rowsUnderTray, 0, `${label}: no code row shows under the tray`);
  assert.equal(state.gridHits, 0, `${label}: no code element is at a point across the tray`);
  assert.ok(state.sendReachable && state.showListReachable, `${label}: Send and Show list are inside the tray`);
  assert.equal(state.clearReachable, mode === 'expanded', `${label}: Clear is inside the tray when the list is open`);
  const cap = mode === 'collapsed' ? 0.08 : 0.5;
  const ratio = state.trayHeight / state.viewportHeight;
  assert.ok(ratio <= cap, `${label}: the tray covers ${(ratio * 100).toFixed(1)}% of the window, at most ${cap * 100}%`);
  assert.ok(Math.abs(state.trayLeft - 8) <= 1 && Math.abs(state.viewportWidth - 8 - state.trayRight) <= 1,
    `${label}: the tray keeps 8 px from each side of the window`);
  return state;
}

for (const size of WINDOW_SIZES) {
  const sizeLabel = `${size.width}x${size.height}${size.touch ? ' touch' : ''}`;
  test(`the pending tray folds to one line that no code line shows under, at ${sizeLabel}`, async () => {
    const {page, targetId} = await openDiffPage(chrome.cdp, fixture.base, size);
    try {
      await openFirstFile(page);
      await page.evaluate(`(${addCommentOnRow.toString()})(10, "first note")`);
      // The folded tray carries a loading reason line until the target session loads, which exceeds the 8% height cap.
      await until(() => page.evaluate(SEND_ENABLED), 'Send to be enabled');
      await settle();
      for (const where of ['top', 'middle']) {
        await measure(page, where, 'collapsed', `${sizeLabel}, 1 pending, ${where}, folded`);
      }
      for (const where of ['top', 'middle']) {
        await measure(page, where, 'expanded', `${sizeLabel}, 1 pending, ${where}, open`);
      }
      // The list is open now; two more comments are added while it stays open.
      await page.evaluate(`(${addCommentOnRow.toString()})(40, "second note")`);
      await settle();
      await page.evaluate(`(${addCommentOnRow.toString()})(80, "third note")`);
      await settle();
      assert.equal(await trayMode(page), 'expanded', 'a comment added while the list is open keeps the list open');
      await clickExpand(page);
      assert.equal(await trayMode(page), 'collapsed', 'Hide list folds the list again');
      for (const where of ['top', 'middle']) {
        await measure(page, where, 'collapsed', `${sizeLabel}, 3 pending, ${where}, folded`);
      }
      for (const where of ['top', 'middle']) {
        await measure(page, where, 'expanded', `${sizeLabel}, 3 pending, ${where}, open`);
      }
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId});
    }
  });
}

test('an editor opened on the last rows sits fully above the folded tray', async () => {
  const {page, targetId} = await openDiffPage(chrome.cdp, fixture.base, TOUCH_SIZE);
  try {
    await openFirstFile(page);
    await page.evaluate(`(${addCommentOnRow.toString()})(10, "first note")`);
    await settle();
    await page.evaluate('document.getElementById("diff-scroll").scrollTop = 1e9');
    await settle();
    await page.evaluate('(() => { const rows = document.querySelectorAll("#diff-output .cbdc-line");'
      + ' rows[rows.length - 1].querySelector(".cbdc-add").click(); })()');
    await settle();
    const geometry = await page.evaluate(`(() => {
      const editor = document.querySelector('.cbdc-editor').getBoundingClientRect();
      const tray = document.querySelector('.cbdc-tray').getBoundingClientRect();
      const scroller = document.getElementById('diff-scroll').getBoundingClientRect();
      return {editorTop: editor.top, editorBottom: editor.bottom, trayTop: tray.top, scrollerTop: scroller.top};
    })()`);
    assert.ok(geometry.editorBottom <= geometry.trayTop + 1,
      `the editor's footer ends above the tray (editor bottom ${geometry.editorBottom}, tray top ${geometry.trayTop})`);
    assert.ok(geometry.editorTop >= geometry.scrollerTop - 1, 'the editor starts inside the scroll area');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
});

test('Send posts the batch that the pending comments build, and the folded tray goes away', async () => {
  posted.length = 0;
  const {page, targetId} = await openDiffPage(chrome.cdp, fixture.base, TOUCH_SIZE);
  try {
    await openFirstFile(page);
    // What the switch after "Update now" reads of this page (release-update.js): the refs the URL filled are not
    // typed text, an added comment is held, and a ref the user types is.
    await page.evaluate(fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'release-update.js'), 'utf8'));
    const held = () => page.evaluate('[typedTextHeld(document, false), window.__cbdcHasPending()]');
    assert.notEqual(await page.evaluate('document.getElementById("head-input").value'), 'HEAD');
    assert.deepEqual(await held(), [false, false], 'an untouched diff page holds nothing');
    await page.evaluate(`(${addCommentOnRow.toString()})(10, "first note")`);
    assert.deepEqual(await held(), [false, true], 'the added comment is held');
    await page.evaluate(`(() => { const head = document.getElementById('head-input'); head.focus(); head.select();
      document.execCommand('insertText', false, 'typed-ref'); })()`);
    assert.deepEqual(await held(), [true, true], 'typed text is held');
    // Send enables once the target session has loaded (diff_comments.js sets its disabled state); a click before
    // that does nothing, so the test waits for the enabled state instead of a fixed time.
    await until(() => page.evaluate(SEND_ENABLED), 'Send to be enabled');
    await page.evaluate('document.querySelector(".cbdc-send").click()');
    await until(() => posted.length > 0, 'the batch POST');
    assert.equal(posted.length, 1, 'one batch is posted');
    assert.ok(posted[0].includes('[Diff comments · ~/workspace/charlie-bot · 7abe62829~1..7abe62829 @ 7abe628]'),
      'the batch names the repo, the refs and the head sha');
    assert.ok(posted[0].includes('first note'), 'the batch carries the comment');
    await until(() => page.evaluate('document.querySelector(".cbdc-tray").style.display === "none"'),
      'the tray to fold away after Send');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
});
