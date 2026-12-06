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

import { DESKTOP, TOUCH } from './ux-input-profile-expected.mjs';
import { WINDOW_SIZES } from './ux-input-profile.mjs';
import { CATCH_UP_MARKER, cacheHoldsPath, installRecorder, judge, readRecord } from './ux-first-screen.mjs';
import { KEY, gatedServer, originOf, pageServer } from './ux-shot-fixture.mjs';
import { evaluate, launchChrome, launchChromeOnProfile, pinnedBrowser, shootView } from './ux-shot.mjs';

// Read at load: without the pinned Chrome the file throws here, before any case starts, so no case runs or passes.
const PINNED_BROWSER = pinnedBrowser();

const DESKTOP_SIZE = WINDOW_SIZES.find((size) => !size.touch);
const TOUCH_SIZE = WINDOW_SIZES.find((size) => size.touch);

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

test('the pinned Chrome captures a desktop size and the touch size, each under its checked answers', {
  timeout: 120000,
}, () => withPinnedChrome(async (browser, origin) => {
  const captures = await shootView(
    () => browser.openPage({ origin, key: KEY }),
    `${origin}/?session=s1`,
    [DESKTOP_SIZE, TOUCH_SIZE],
  );
  assert.deepEqual(captures.map((capture) => capture.readings), [DESKTOP, TOUCH]);
  assert.deepEqual(captures.map((capture) => pngDimensions(capture.png)), [
    { width: DESKTOP_SIZE.width, height: DESKTOP_SIZE.height },
    { width: TOUCH_SIZE.width, height: TOUCH_SIZE.height },
  ]);
}));

test('the pinned Chrome gives the desktop size its fine pointer after the touch size', {
  timeout: 120000,
}, () => withPinnedChrome(async (browser, origin) => {
  const captures = await shootView(
    () => browser.openPage({ origin, key: KEY }),
    `${origin}/?session=s1`,
    [TOUCH_SIZE, DESKTOP_SIZE],
  );
  assert.deepEqual(captures.map((capture) => capture.readings), [TOUCH, DESKTOP]);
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

// The completion fixtures. Each paints with #catch-up-line shown, over rows 1 to 20 in a 200 px viewport, so the list
// has a bottom to scroll to. 500 ms after the paint, one task inserts rows 21 to 25 and hides the line; the fixture's
// own script then does the one thing its name says, in that task or in a later frame.
const COMPLETION_LIST = `<div id="messages" style="height:200px;overflow:auto">${rowsOf(1, 20)}</div>`;
const COMPLETION_LINE = '<div id="catch-up-line" style="height:20px">Caught up</div>';
const COMPLETION_INSERT = `const list = document.getElementById('messages');
  list.insertAdjacentHTML('beforeend', ${JSON.stringify(rowsOf(21, 25))});
  document.getElementById('catch-up-line').classList.add('hidden');`;
const completionPage = (after) => fixturePage(`${COMPLETION_LINE}${COMPLETION_LIST}`, `setTimeout(() => {
  ${COMPLETION_INSERT}
  ${after}
}, 500);`);

const COMPLETION_FIXTURES = {
  // Scrolls to the bottom in the insert's task: the scroll lands in the insert's frame.
  '/completion-bottom': completionPage('list.scrollTop = list.scrollHeight;'),
  // Scrolls to the bottom two frames after the insert's task, so the scroll takes effect after the frame that paints
  // the insert.
  '/completion-next-frame': completionPage(`requestAnimationFrame(() => requestAnimationFrame(() => {
    list.scrollTop = list.scrollHeight;
  }));`),
  // Scrolls to the bottom in the insert's task, then to row 2 in a microtask, which runs after the insert's observer
  // callback and before the frame. The second scroll reaches the list in the insert's frame.
  '/completion-second-scroll': completionPage(`list.scrollTop = list.scrollHeight;
  Promise.resolve().then(() => { list.scrollTop = 100; });`),
  // Scrolls to 2 CSS px above the bottom in the insert's task.
  '/completion-above-bottom': completionPage('list.scrollTop = list.scrollHeight - list.clientHeight - 2;'),
  // Adds a non-message element to the list in the insert's task, then scrolls to the bottom.
  '/completion-sentinel': completionPage(`list.insertAdjacentHTML('beforeend',
    '<div id="load-more-sentinel" class="flex">Load more</div>');
  list.scrollTop = list.scrollHeight;`),
};

// The marker completion fixtures. The line has its `hidden` class from the first paint, so it never shows. 500 ms after
// the paint, one task inserts rows 21 to 25 and, when `marked`, sets the catch-up marker on the list, as the page does
// when catch-up ends; the fixture's own script then does the one thing its name says, in that task.
const NEVER_SHOWN_LINE = '<div id="catch-up-line" class="hidden" style="height:20px">Caught up</div>';
const markerPage = (marked, after) => fixturePage(`${NEVER_SHOWN_LINE}${COMPLETION_LIST}`, `setTimeout(() => {
  const list = document.getElementById('messages');
  list.insertAdjacentHTML('beforeend', ${JSON.stringify(rowsOf(21, 25))});
  ${marked ? `list.setAttribute('${CATCH_UP_MARKER.attribute}', '${CATCH_UP_MARKER.value}');` : ''}
  ${after}
}, 500);`);

const MARKER_FIXTURES = {
  // Sets the marker and scrolls to the bottom in the insert's task: the marker and the scroll share the insert's run.
  '/marker-completion-bottom': markerPage(true, 'list.scrollTop = list.scrollHeight;'),
  // Scrolls to 100 px in a microtask after the marker's MutationObserver callback.
  '/marker-completion-second-scroll': markerPage(true, `list.scrollTop = list.scrollHeight;
  Promise.resolve().then(() => { list.scrollTop = 100; });`),
  // Neither the line nor the marker: the insert and its bottom scroll, with no completion signal.
  '/completion-neither': markerPage(false, 'list.scrollTop = list.scrollHeight;'),
};

const FIRST_SCREEN_FIXTURES = {
  ...COMPLETION_FIXTURES,
  ...MARKER_FIXTURES,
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

// The fixture pages serve no session, so the server holds no message before their open: the bound set is empty.
const judgeFixture = (record) => judge(record, {
  quietMs: FIXTURE_QUIET_MS,
  boundMs: FIXTURE_BOUND_MS,
  catchUpIds: [],
});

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

// The insert and its scroll. Each case records one completion fixture in the pinned Chrome and judges its timeline.
test('the first-screen recorder passes one insert whose bottom scroll lands in the insert\'s frame', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const verdict = judgeFixture(await recordFixture(browser, origin, '/completion-bottom'));
  assert.equal(verdict.verdict, 'settled');
  assert.equal(verdict.changes_after_paint, 0);
  assert.equal(verdict.allowed_scroll.association, 'same_run');
  assert.equal(verdict.completion_line.left_at_ms, verdict.allowed_insert_ms);
  assert.ok(!verdict.reasons.some((reason) => reason.startsWith('missing completion signal')));
}));

test('the first-screen recorder flags a bottom scroll that lands in the frame after the insert\'s frame', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/completion-next-frame');
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'finding');
  assert.notEqual(verdict.allowed_insert_ms, null);
  assert.equal(verdict.allowed_scroll, null);
  assert.equal(verdict.changes.filter((change) => change.kind === 'scroll').length, 1);
  // The scroll arrives after the insert's frame marker, the last frame event of the record.
  const scroll = record.events.findIndex((event) => event.kind === 'scroll' && event.run === undefined);
  assert.ok(scroll > record.events.findLastIndex((event) => event.kind === 'frame'));
}));

test('the first-screen recorder flags a second scroll in the insert\'s frame', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/completion-second-scroll');
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_scroll.association, 'same_run');
  assert.equal(verdict.changes.filter((change) => change.kind === 'scroll').length, 1);
  // The second scroll arrives before the insert's frame marker, so it is a second scroll in that frame.
  const second = record.events.findIndex((event) => event.kind === 'scroll' && event.to === 100);
  assert.ok(second !== -1 && second < record.events.findLastIndex((event) => event.kind === 'frame'));
}));

test('the first-screen recorder flags an insert whose scroll ends above the bottom', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const verdict = judgeFixture(await recordFixture(browser, origin, '/completion-above-bottom'));
  assert.equal(verdict.verdict, 'finding');
  assert.notEqual(verdict.allowed_insert_ms, null);
  assert.equal(verdict.allowed_scroll, null);
  assert.ok(verdict.reasons.some((reason) => reason.includes('no scroll to the bottom in its render frame')));
  assert.equal(verdict.changes.filter((change) => change.kind === 'scroll').length, 1);
}));

test('the first-screen recorder flags a non-message element added to the list in the insert\'s run', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const verdict = judgeFixture(await recordFixture(browser, origin, '/completion-sentinel'));
  assert.equal(verdict.verdict, 'finding');
  assert.notEqual(verdict.allowed_insert_ms, null);
  assert.notEqual(verdict.allowed_scroll, null);
  const listChanges = verdict.changes.filter((change) => change.kind === 'list');
  assert.equal(listChanges.length, 1);
  assert.deepEqual(listChanges[0].targets, ['div#load-more-sentinel.flex']);
}));

// The catch-up marker is the completion signal when the line never shows. Its set is an event of the insert's run, not
// a change to the list, so the insert with its bottom scroll passes.
test('the first-screen recorder passes one insert whose run sets the catch-up marker, with the line never shown', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/marker-completion-bottom');
  const markerEvent = record.events.find((event) => event.kind === 'catch_up' && event.done);
  const insertEvent = record.events.find((event) => event.kind === 'list' && event.inserted > 0
    && event.run === markerEvent.run);
  assert.ok(Number.isFinite(markerEvent.t));
  assert.equal(markerEvent.run, insertEvent.run);
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'settled');
  assert.equal(verdict.changes_after_paint, 0);
  assert.equal(verdict.completion_line.seen, false);
  assert.equal(verdict.allowed_scroll.association, 'same_run');
  assert.equal(verdict.completion_marker.set_at_ms, verdict.allowed_insert_ms);
  assert.ok(!verdict.reasons.some((reason) => reason.startsWith('missing completion signal')));
}));

test('the first-screen recorder ignores a scroll recorded after the marker callback', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/marker-completion-second-scroll');
  const markerIndex = record.events.findIndex((event) => event.kind === 'catch_up' && event.done);
  const lateScrollIndex = record.events.findIndex((event, index) => index > markerIndex
    && event.kind === 'scroll' && event.to === 100);
  assert.ok(markerIndex >= 0);
  assert.ok(lateScrollIndex > markerIndex);
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'settled');
  assert.equal(verdict.changes_after_paint, 0);
}));

test('the first-screen recorder flags an insert with neither the line nor the marker', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const verdict = judgeFixture(await recordFixture(browser, origin, '/completion-neither'));
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
  assert.equal(verdict.completion_marker.set_at_ms, null);
  assert.ok(verdict.reasons.some((reason) => reason.startsWith('missing completion signal')));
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
