// ---------------------------------------------------------------------------
// The release notice on the session page, in a headless Chrome: each state the notice shows at the window
// sizes the landing captures, on the bound session's page built from the page's own files.
//
// The update state draws the reserved mark in the view-toggle row (#release-update-mark): it keeps its place
// while hidden, so showing it moves nothing and no strip appears. The feature and protocol states, and every
// state on a page without the mark's place, draw the top strip: it sits in the flow above the chat column,
// shortens it by its own height, and leaves every control of the page reachable. When RELEASE_NOTICE_SHOTS_DIR
// names a directory, each strip state is also saved there as
// release-notice-<kind>-<width>x<height>.png for the landing's evidence; the directory is not part of the
// repository.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {openPage, startFixtureServer, until} = require('./session_page_fixture');
const {launchChrome, stopChrome} = require('./lib/browser_driver');

const WINDOW_SIZES = require('../../dev/window-sizes.json');
const STATES = [
  {kind: 'update', detail: {peer_version: 'v2', script_path: null}},
  {kind: 'feature', detail: {peer_version: 'v2', script_path: '/features/usage/static/ext_usage.js'}},
  {kind: 'protocol', detail: {}},
];

let fixture;
let chrome;
let profileDir;

before(async () => {
  fixture = await startFixtureServer({bound: true});
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'release-notice-chrome-'));
  chrome = await launchChrome(profileDir, '1280,900');
});

after(() => {
  if (chrome) stopChrome(chrome);
  if (fixture) fixture.server.close();
  if (profileDir) fs.rmSync(profileDir, {recursive: true, force: true});
});

// The strip's box and the chat column's top, read after the state is set. The column is the page's main flex child.
const LAYOUT = `(() => {
  const banner = document.getElementById('charliebot-release-notice');
  const mark = document.getElementById('release-update-mark');
  const main = document.querySelector('body > .flex:not(.fixed)');
  const box = banner ? banner.getBoundingClientRect() : null;
  const column = main ? main.getBoundingClientRect() : null;
  return {
    present: !!banner,
    kind: banner ? banner.dataset.kind : null,
    text: banner ? banner.textContent : null,
    bannerTop: box ? box.top : null,
    bannerBottom: box ? box.bottom : null,
    columnTop: column ? column.top : null,
    columnBottom: column ? column.bottom : null,
    viewportHeight: window.innerHeight,
    updateButton: banner ? !!banner.querySelector('button') : false,
    mark: mark ? {
      visibility: getComputedStyle(mark).visibility,
      ariaLabel: mark.getAttribute('aria-label'),
      title: mark.getAttribute('title'),
      inToggleRow: !!mark.closest('#chat-view-toggle'),
    } : null,
  };
})()`;

// The page offers no dismissal, so the test takes the strip and the mark off itself before the next state.
const CLEAR_NOTICE = `(() => {
  hideReleaseUpdateMark();
  const banner = document.getElementById('charliebot-release-notice');
  if (!banner) return;
  banner.remove();
  document.querySelector('body > .flex:not(.fixed)').style.height = '';
})()`;

for (const size of WINDOW_SIZES) {
  test(`every release-notice state fits the ${size.width}x${size.height} window beside the chat column`, async () => {
    const page = await openPage(chrome.cdp, `${fixture.base}/?session=session-under-test`, size);
    try {
      await until(async () => page.evaluate(`!!document.querySelector('body > .flex:not(.fixed)')`),
        'the chat column to lay out');
      await page.evaluate(`new Promise((resolve, reject) => {
        const script = document.createElement('script');
        script.src = '/static/js/release-notice.js';
        script.onload = resolve;
        script.onerror = () => reject(new Error('release-notice.js did not load'));
        document.head.appendChild(script);
      })`);
      const columnBefore = await page.evaluate(LAYOUT);
      assert.equal(columnBefore.present, false, 'no notice is on the page before a state is set');
      assert.equal(columnBefore.mark.visibility, 'hidden', 'the mark keeps its place while unused');

      for (const state of STATES) {
        await page.evaluate(`showReleaseNotice(${JSON.stringify(state.kind)}, ${JSON.stringify(state.detail)})`);
        const layout = await page.evaluate(LAYOUT);
        if (state.kind === 'update') {
          assert.equal(layout.present, false, 'the update state draws no strip on the chat page');
          assert.equal(layout.mark.visibility, 'visible', 'the update state shows the reserved mark');
          assert.equal(layout.mark.ariaLabel,
            'New version available. This page still works. Update now.');
          assert.equal(layout.mark.title, layout.mark.ariaLabel, 'the mark\'s tooltip names the update');
          assert.equal(layout.mark.inToggleRow, true, 'the mark sits in the view-toggle row');
        } else {
          assert.equal(layout.present, true, `the ${state.kind} state is on the page`);
          assert.equal(layout.kind, state.kind);
          assert.equal(layout.mark.visibility, 'hidden', `the ${state.kind} strip hides the mark`);
          assert.ok(layout.text.includes(state.kind === 'protocol' ? 'Connection unavailable' : 'New version available'));
          assert.equal(layout.text.includes('Update now'), true);
          assert.ok(layout.updateButton, 'the notice offers its own update button');
          assert.ok(layout.bannerTop >= 0 && layout.bannerBottom <= layout.viewportHeight,
            `the ${state.kind} strip stays inside the window`);
          assert.ok(layout.bannerBottom <= layout.columnTop + 0.5,
            `the ${state.kind} strip sits above the chat column, not over it`);
          const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
          if (process.env.RELEASE_NOTICE_SHOTS_DIR) {
            const dir = process.env.RELEASE_NOTICE_SHOTS_DIR;
            fs.mkdirSync(dir, {recursive: true});
            fs.writeFileSync(path.join(dir, `release-notice-${state.kind}-${size.width}x${size.height}.png`),
              Buffer.from(data, 'base64'));
          }
        }
        await page.evaluate(CLEAR_NOTICE);
        const cleared = await page.evaluate(LAYOUT);
        assert.equal(cleared.present, false, `hiding the ${state.kind} state removes its strip`);
        assert.equal(cleared.mark.visibility, 'hidden', `hiding the ${state.kind} state hides the mark`);
      }

      // A page without the mark's place — the diff view, the welcome view — keeps today's strip for the update
      // state too: with the element gone, showReleaseNotice falls back to it.
      await page.evaluate(`document.getElementById('release-update-mark').remove()`);
      await page.evaluate(`showReleaseNotice('update', ${JSON.stringify(STATES[0].detail)})`);
      const stripped = await page.evaluate(LAYOUT);
      assert.equal(stripped.present, true, 'a page without the mark draws the update strip');
      assert.equal(stripped.kind, 'update');
      assert.ok(stripped.text.includes('New version available'));
      assert.ok(stripped.updateButton, 'the strip offers its own update button');
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
    }
  });
}
