// Tests of the improve-ux screenshot driver and of the first-screen recorder in the pinned Chrome. Each case starts
// the Chrome that IMPROVE_BROWSER names: the screenshot cases capture a view at each size against the access gate's
// server and read the page's answers; the first-screen cases record fixture pages and judge them. The browser-free
// cases are in ux-shot.test.mjs. The Integration workflow runs this file with the pinned Chrome installed, and the
// build host runs it through dev/remote-run/run.sh with IMPROVE_BROWSER set to its pinned Chrome.
//   IMPROVE_BROWSER=<pinned Chrome> node --test dev/improve/ux-shot-browser.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { DESKTOP, PHONE } from './ux-input-profile-expected.mjs';
import { WINDOW_SIZES } from './ux-input-profile.mjs';
import { cacheHoldsPath, installRecorder, judge, readRecord } from './ux-first-screen.mjs';
import { KEY, gatedServer, originOf, pageServer } from './ux-shot-fixture.mjs';
import { evaluate, launchChrome, launchChromeOnProfile, pinnedBrowser, shootView } from './ux-shot.mjs';

// Read at load: without the pinned Chrome the file throws here, before any case starts, so no case runs or passes.
const PINNED_BROWSER = pinnedBrowser();

const DESKTOP_SIZE = WINDOW_SIZES.find((size) => !size.touch);
const PHONE_SIZE = WINDOW_SIZES.find((size) => size.touch);

// The width and height that a PNG buffer's IHDR chunk names.
function pngDimensions(png) {
  return { width: png.readUInt32BE(16), height: png.readUInt32BE(20) };
}

// Runs BODY with the pinned Chrome and the gate's server, and closes both when BODY ends or when the browser does not
// start. A listening server would keep the test process alive, so it closes on every path.
async function withPinnedChrome(body) {
  const server = await gatedServer();
  try {
    const browser = await launchChrome(PINNED_BROWSER);
    try {
      return await body(browser, originOf(server));
    } finally {
      await browser.close();
    }
  } finally {
    server.close();
  }
}

test('the pinned Chrome captures a desktop size and the phone size, each under its checked answers', {
  timeout: 120000,
}, () => withPinnedChrome(async (browser, origin) => {
  const captures = await shootView(
    () => browser.openPage({ origin, key: KEY }),
    `${origin}/?session=s1`,
    [DESKTOP_SIZE, PHONE_SIZE],
  );
  assert.deepEqual(captures.map((capture) => capture.readings), [DESKTOP, PHONE]);
  assert.deepEqual(captures.map((capture) => pngDimensions(capture.png)), [
    { width: DESKTOP_SIZE.width, height: DESKTOP_SIZE.height },
    { width: PHONE_SIZE.width, height: PHONE_SIZE.height },
  ]);
}));

test('the pinned Chrome gives the desktop size its fine pointer after the phone size', {
  timeout: 120000,
}, () => withPinnedChrome(async (browser, origin) => {
  const captures = await shootView(
    () => browser.openPage({ origin, key: KEY }),
    `${origin}/?session=s1`,
    [PHONE_SIZE, DESKTOP_SIZE],
  );
  assert.deepEqual(captures.map((capture) => capture.readings), [PHONE, DESKTOP]);
}));

// The first-screen fixtures run with a 3 s bound and a 1 s quiet window, so each case takes seconds, not the
// production 30 s. judge() takes the bound and the window as arguments, so the cases use the same rule.
const FIXTURE_BOUND_MS = 3000;
const FIXTURE_QUIET_MS = 1000;

// The rows FROM to TO of a chat list, each 40 px tall.
function rowsOf(from, to) {
  return Array.from({ length: to - from + 1 }, (_, index) => {
    const eventIndex = from + index;
    return `<div data-event-index="${eventIndex}" style="height:40px">row ${eventIndex}</div>`;
  }).join('');
}

// A chat list of rows FROM to TO in a 200 px viewport.
function listOf(from, to) {
  return `<div id="messages" style="height:200px;overflow:auto">${rowsOf(from, to)}</div>`;
}

function fixturePage(body, script = '') {
  return `<!doctype html><title>fixture</title><body style="margin:0">${body}<script>${script}</script>`;
}

const FIRST_SCREEN_FIXTURES = {
  // Paints once and stays: no change after its first paint.
  '/still': fixturePage(listOf(1, 5)),
  // Gains rows 500 ms after the paint, below the first screen's rows.
  '/inserts': fixturePage(listOf(1, 5), `setTimeout(() => {
    document.getElementById('messages').insertAdjacentHTML('beforeend', ${JSON.stringify(rowsOf(6, 10))});
  }, 500);`),
  // Jumps its scroll position 500 ms after the paint, so the rows it shows move.
  '/jumps': fixturePage(listOf(1, 60), `setTimeout(() => {
    document.getElementById('messages').scrollTop = 800;
  }, 500);`),
  // Keeps changing a row every 200 ms, so it never settles within the bound.
  '/ticking': fixturePage(listOf(1, 5), `setInterval(() => {
    document.querySelector('#messages [data-event-index]').textContent = 'tick ' + Date.now();
  }, 200);`),
  // Shows the completion mark, which never clears, and changes nothing.
  '/mark-stuck': fixturePage(
    `${listOf(1, 5)}<span id="freshness-mark" data-freshness="not-current">Not current</span>`,
  ),
};

// Runs BODY with a fixture server for FIRST_SCREEN_FIXTURES and a pinned Chrome, and closes both on every path.
async function withFixturePages(body) {
  const server = await pageServer(FIRST_SCREEN_FIXTURES);
  try {
    const browser = await launchChrome(PINNED_BROWSER);
    try {
      return await body(browser, originOf(server));
    } finally {
      await browser.close();
    }
  } finally {
    server.close();
  }
}

// Records the first screen of the fixture at PATH from its first paint to the fixture bound.
function recordFixture(browser, origin, path) {
  return browser.openPage({ origin, key: KEY }).then(async (page) => {
    try {
      await installRecorder(page.send, FIXTURE_BOUND_MS);
      await page.navigate(`${origin}${path}`);
      return await readRecord(page.send, FIXTURE_BOUND_MS + 30000);
    } finally {
      await page.close();
    }
  });
}

const judgeFixture = (record) => judge(record, { quietMs: FIXTURE_QUIET_MS, boundMs: FIXTURE_BOUND_MS });

test('the first-screen recorder passes a page that paints once and stays', { timeout: 120000 }, () =>
  withFixturePages(async (browser, origin) => {
    const verdict = judgeFixture(await recordFixture(browser, origin, '/still'));
    assert.equal(verdict.verdict, 'settled');
    assert.equal(verdict.changes_after_paint, 0);
  }));

test('the first-screen recorder flags a page whose list gains rows after its first paint', { timeout: 120000 }, () =>
  withFixturePages(async (browser, origin) => {
    const verdict = judgeFixture(await recordFixture(browser, origin, '/inserts'));
    assert.equal(verdict.verdict, 'finding');
    assert.ok(verdict.changes_after_paint > 0);
  }));

test('the first-screen recorder flags a page whose scroll jumps after its first paint', { timeout: 120000 }, () =>
  withFixturePages(async (browser, origin) => {
    const verdict = judgeFixture(await recordFixture(browser, origin, '/jumps'));
    assert.equal(verdict.verdict, 'finding');
    assert.ok(verdict.changes_after_paint > 0);
  }));

test('the first-screen recorder flags a page that keeps changing to the bound', { timeout: 120000 }, () =>
  withFixturePages(async (browser, origin) => {
    const verdict = judgeFixture(await recordFixture(browser, origin, '/ticking'));
    assert.equal(verdict.verdict, 'finding');
    assert.equal(verdict.settled_at_ms, null);
  }));

test('the first-screen recorder flags a page whose completion mark still shows at the bound', { timeout: 120000 }, () =>
  withFixturePages(async (browser, origin) => {
    const verdict = judgeFixture(await recordFixture(browser, origin, '/mark-stuck'));
    assert.equal(verdict.verdict, 'finding');
    assert.equal(verdict.completion_mark.shown_at_end, true);
  }));

// A page's stored copy survives two launches only when the launches share one profile and the first one closes
// through the protocol. The fixture writes its copy once, so the second launch shows the first launch's write.
const WARM_FIXTURE = fixturePage('<p>warm</p>', `if (localStorage.getItem('stored') === null) {
  caches.open('fixture-copy')
    .then((cache) => cache.put('/api/sessions/s1/bootstrap', new Response('{}')))
    .then(() => localStorage.setItem('stored', '1'));
}`);

async function waitForPage(send, expression) {
  for (let attempt = 0; attempt < 200; attempt += 1) {
    if (await evaluate(send, expression)) return;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(`the page never reached ${expression}`);
}

test('a profile the caller owns keeps a stored copy across two launches', { timeout: 120000 }, async () => {
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'ux-first-screen-test-'));
  const server = await pageServer({ '/': WARM_FIXTURE });
  try {
    const origin = originOf(server);
    const first = await launchChromeOnProfile(PINNED_BROWSER, profile);
    try {
      const page = await first.openPage({ origin, key: KEY });
      await page.navigate(`${origin}/`);
      await waitForPage(page.send, "localStorage.getItem('stored') === '1'");
      await page.close();
    } finally {
      await first.close();
    }
    const second = await launchChromeOnProfile(PINNED_BROWSER, profile);
    try {
      const page = await second.openPage({ origin, key: KEY });
      await page.navigate(`${origin}/`);
      assert.equal(await evaluate(page.send, "localStorage.getItem('stored')"), '1');
      assert.equal(await cacheHoldsPath(page.send, '/api/sessions/s1/bootstrap'), true);
      await page.close();
    } finally {
      await second.close();
    }
  } finally {
    server.close();
    fs.rmSync(profile, { recursive: true, force: true });
  }
});
