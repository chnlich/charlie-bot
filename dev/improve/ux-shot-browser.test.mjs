// Tests of the improve-ux screenshot driver and of the first-screen recorder in the pinned Chrome. Each case starts
// the Chrome that IMPROVE_BROWSER names: the screenshot cases capture a view at each size against the access gate's
// server and read the page's answers; the driver-page cases count what a server receives from a page that writes; the
// first-screen cases record fixture pages and judge them. The browser-free cases are in ux-shot.test.mjs. ci.yml's
// node-integration-support job runs this file with the pinned Chrome installed, and the build host
// runs it through dev/remote-run/run.sh with IMPROVE_BROWSER set to its pinned Chrome.
//   IMPROVE_BROWSER=<pinned Chrome> node --test dev/improve/ux-shot-browser.test.mjs

import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { evaluate } from './live-page-facts.mjs';
import { installWriteGuard } from './live-read-guard.mjs';
import { clickTarget } from './ux-click-target.mjs';
import { DESKTOP, TOUCH } from './ux-input-profile-expected.mjs';
import { WINDOW_SIZES } from './ux-input-profile.mjs';
import { CATCH_UP_MARKER, cacheHoldsPath, installRecorder, judge, readRecord } from './ux-first-screen.mjs';
import { KEY, MOTION_PAGE, gatedServer, originOf, pageServer } from './ux-shot-fixture.mjs';
import { launchChrome, launchChromeOnProfile, pinnedBrowser, shootView } from './ux-shot.mjs';

// Read at load: without the pinned Chrome the file throws here, before any case starts, so no case runs or passes.
const PINNED_BROWSER = pinnedBrowser();

const DESKTOP_SIZE = WINDOW_SIZES.find((size) => !size.touch);
const TOUCH_SIZE = WINDOW_SIZES.find((size) => size.touch);

// The width and height that a PNG buffer's IHDR chunk names.
function pngDimensions(png) {
  return { width: png.readUInt32BE(16), height: png.readUInt32BE(20) };
}

// Runs BODY with the pinned Chrome and the gate's server, which serves PAGE when a caller names one. Both close on
// every path, when BODY ends or when the browser does not start. A listening server would keep the test process alive.
async function withPinnedChrome(body, page) {
  const server = await gatedServer(page);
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

// The same-commit control: the chat page in motion, captured twice at each window size. The freeze holds the spinner,
// the pulse, the transition and the caret still, so each size's pair of PNGs is identical.
test('two captures of a page in motion are identical at every window size', {
  timeout: 300000,
}, () => withPinnedChrome(async (browser, origin) => {
  const view = `${origin}/?session=s1`;
  const first = await shootView(() => browser.openPage({ origin, key: KEY }), view, WINDOW_SIZES);
  const second = await shootView(() => browser.openPage({ origin, key: KEY }), view, WINDOW_SIZES);
  assert.equal(first.length, WINDOW_SIZES.length);
  first.forEach((capture, index) => {
    const { width, height } = capture.size;
    assert.ok(capture.png.equals(second[index].png), `the pair at ${width}x${height} differs`);
  });
}, MOTION_PAGE));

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

function identifiedRowsOf(from, to, hiddenIndex = null) {
  let rows = '';
  for (let eventIndex = from; eventIndex <= to; eventIndex += 1) {
    const hidden = eventIndex === hiddenIndex ? ' class="hidden" style="display:none"' : '';
    rows += `<div${hidden} data-message-id="message-${eventIndex}" data-event-index="${eventIndex}" style="height:40px">`
      + `row ${eventIndex}</div>`;
  }
  return rows;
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
  // The marker and the insert, with no bottom scroll: the list can scroll, so its frame needs one.
  '/marker-no-scroll': markerPage(true, ''),
};

// The refetch fixtures. The line has its `hidden` class from the first paint. The list holds rows 1 to 20 and a hidden
// holder at its end. 500 ms after the paint, one task refetches as the designed refetch does: it re-renders rows 19 and
// 20 in place (`rerender` runs for each row, with `index` and `fresh` in scope), re-creates the holder, inserts rows 21
// to 25 and scrolls to the bottom. The next task sets the catch-up marker, so the marker follows in the next run.
const refetchPage = (rerender, rows = identifiedRowsOf(1, 20)) => fixturePage(
  `${NEVER_SHOWN_LINE}<div id="messages" style="height:200px;overflow:auto">${rows}`
    + '<div class="hidden">For you</div></div>',
  `setTimeout(() => {
  const list = document.getElementById('messages');
  for (const index of [19, 20]) {
    const row = list.querySelector('[data-event-index="' + index + '"]');
    const fresh = row.cloneNode(true);
    ${rerender}
    row.replaceWith(fresh);
  }
  list.querySelector('.hidden').remove();
  list.insertAdjacentHTML('beforeend', '<div class="hidden">For you</div>');
  list.insertAdjacentHTML('beforeend', ${JSON.stringify(rowsOf(21, 25))});
  list.scrollTop = list.scrollHeight;
  setTimeout(() => list.setAttribute('${CATCH_UP_MARKER.attribute}', '${CATCH_UP_MARKER.value}'), 0);
}, 500);`,
);

const REFETCH_FIXTURES = {
  // Re-renders both rows with the same text and box, as new nodes.
  '/refetch-rerender': refetchPage(''),
  // Re-renders row 20 with other text.
  '/refetch-text-change': refetchPage("if (index === 20) fresh.textContent = 'row 20 edited';"),
  // Re-renders row 20 at a taller box.
  '/refetch-box-move': refetchPage("if (index === 20) fresh.style.height = '60px';"),
  '/refetch-id-change': refetchPage("if (index === 20) fresh.dataset.messageId = 'changed';"),
  '/refetch-no-id': refetchPage('', rowsOf(1, 20)),
  '/refetch-hidden-change': refetchPage(
    "if (index === 20) fresh.textContent = 'hidden row changed';",
    identifiedRowsOf(1, 20, 20),
  ),
  '/refetch-subpixel-move': refetchPage("if (index === 20) fresh.style.transform = 'translateY(0.04px)';"),
  // Re-renders row 20 with 41 trailing spaces and a 4 px taller box, as the copy's row grows on the page.
  '/refetch-whitespace': refetchPage(
    "if (index === 20) { fresh.textContent += ' '.repeat(41); fresh.style.height = '44px'; }",
  ),
};

// The fitting fixtures. The list holds rows 1 to 3 in a 200 px viewport, so it cannot scroll. 500 ms after the paint,
// one task inserts rows 4 and 5, which fills the viewport exactly, and sets the catch-up marker in the same run. The
// insert's frame shows a list whose scroll height equals its client height.
const FITTING_LIST = `<div id="messages" style="height:200px;overflow:auto">${rowsOf(1, 3)}</div>`;
const FIT_FIXTURES = {
  '/marker-fits': fixturePage(`${NEVER_SHOWN_LINE}${FITTING_LIST}`, `setTimeout(() => {
  const list = document.getElementById('messages');
  list.insertAdjacentHTML('beforeend', ${JSON.stringify(rowsOf(4, 5))});
  list.setAttribute('${CATCH_UP_MARKER.attribute}', '${CATCH_UP_MARKER.value}');
}, 500);`),
};

const FIRST_SCREEN_FIXTURES = {
  ...COMPLETION_FIXTURES,
  ...MARKER_FIXTURES,
  ...REFETCH_FIXTURES,
  ...FIT_FIXTURES,
  // Replaces row 20 with a copy of itself 500 ms after the paint: a re-render with the same id, text and box, and no
  // other change.
  '/rerender-only': fixturePage(`${NEVER_SHOWN_LINE}<div id="messages" style="height:200px;overflow:auto">`
    + `${identifiedRowsOf(1, 20)}</div>`, `setTimeout(() => {
    const row = document.querySelector('[data-message-id="message-20"]');
    row.replaceWith(row.cloneNode(true));
  }, 500);`),
  // Row 20 already holds a round-button group at paint; 500 ms later it replaces the group with an identical one, as
  // attachRoundButtons does on every projection.
  '/rerender-with-round-group': fixturePage(`${NEVER_SHOWN_LINE}<div id="messages" style="height:200px;overflow:auto">`
    + `${identifiedRowsOf(1, 19)}`
    + '<div data-message-id="message-20">row 20'
    + '<div class="round-buttons" data-round-event-index="124">Buttons</div></div></div>', `setTimeout(() => {
    const row = document.querySelector('[data-message-id="message-20"]');
    const stale = row.querySelector('.round-buttons');
    const fresh = stale.cloneNode(true);
    stale.remove();
    row.appendChild(fresh);
  }, 500);`),
  // Attaches a round-button group to a fixed-height row whose box does not grow when the group is added.
  '/round-attach-fixed-height': fixturePage(`${NEVER_SHOWN_LINE}<div id="messages" style="height:200px;overflow:auto">`
    + `${identifiedRowsOf(1, 19)}`
    + '<div data-message-id="message-20" style="height:40px;overflow:hidden">row 20</div></div>', `setTimeout(() => {
    document.querySelector('[data-message-id="message-20"]').insertAdjacentHTML('beforeend',
      '<div class="round-buttons" data-round-event-index="124">Buttons</div>');
  }, 500);`),
  // Attaches a round-button group, event 124, to row 20 500 ms after the paint, as the For-you projection attaches a
  // round's button group to the round's last reply. The list gets no other change.
  '/round-attach': fixturePage(`${NEVER_SHOWN_LINE}<div id="messages" style="height:200px;overflow:auto">`
    + `${identifiedRowsOf(1, 20)}</div>`, `setTimeout(() => {
    document.querySelector('[data-message-id="message-20"]').insertAdjacentHTML('beforeend',
      '<div class="round-buttons" data-round-event-index="124">Buttons</div>');
  }, 500);`),
  // Replaces an existing message node with the same id while adding its round-button group in the new subtree.
  '/round-replace': fixturePage(`${NEVER_SHOWN_LINE}<div id="messages" style="height:200px;overflow:auto">`
    + `${identifiedRowsOf(1, 20)}</div>`, `setTimeout(() => {
    const previous = document.querySelector('[data-message-id="message-20"]');
    const replacement = previous.cloneNode(true);
    replacement.insertAdjacentHTML('beforeend',
      '<div class="round-buttons" data-round-event-index="124">Buttons</div>');
    previous.replaceWith(replacement);
  }, 500);`),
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
  return browser.openUnguardedPage({ origin, key: KEY }).then(async (page) => {
    try {
      await installRecorder(page.send, FIXTURE_BOUND_MS);
      await page.navigate(`${origin}${path}`);
      return await readRecord(page.send, FIXTURE_BOUND_MS + 30000);
    } finally {
      await page.close();
    }
  });
}

// The fixture pages serve no session, so the server holds no message before their open: the bound set is empty, and
// the newest event it held is index -1, so every event a fixture causes is above it.
const judgeFixture = (record) => judge(record, {
  quietMs: FIXTURE_QUIET_MS,
  boundMs: FIXTURE_BOUND_MS,
  catchUpIds: [],
  lastEventIndex: -1,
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

// The refetch form. The insert's run re-renders the copy's rows, and the recorder counts each re-render by its id, text
// and box. A re-render that keeps all three is not a change; one that changes the text, or moves the box, is.
// The insert of a record: the first list event after the paint that inserts message nodes.
const insertAfterPaint = (record) => {
  let afterPaint = false;
  for (const event of record.events) {
    if (event.kind === 'paint') {
      afterPaint = true;
      continue;
    }
    if (afterPaint && event.kind === 'list' && event.inserted > 0) return event;
  }
  throw new Error('record has no insert after its first paint');
};

test('the first-screen recorder passes a refetch whose re-rendered rows keep their text and box', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/refetch-rerender');
  const insert = insertAfterPaint(record);
  assert.equal(insert.rewritten, 2);
  assert.equal(insert.rewritten_rerender, 2);
  assert.equal(insert.rewritten_changed, 0);
  assert.equal(insert.outside_shown, 0);
  // Each re-rendered row is attributed to its own message id: no round group changed in either.
  assert.deepEqual(insert.rewritten_causes, [
    { event_index: null, message_id: 'message-19', text_changed: false },
    { event_index: null, message_id: 'message-20', text_changed: false },
  ]);
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'settled');
  assert.notEqual(verdict.allowed_insert_ms, null);
}));

test('the first-screen recorder passes a page whose only change is an invisible re-render', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/rerender-only');
  const rewrite = record.events.find((event) => event.kind === 'list' && event.rewritten > 0);
  assert.equal(rewrite.rewritten_rerender, 1);
  assert.equal(rewrite.rewritten_changed, 0);
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'settled');
  assert.deepEqual(verdict.changes, []);
}));

test('the first-screen recorder keeps an identical round-button group replacement as an invisible re-render', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/rerender-with-round-group');
  const rewrite = record.events.find((event) => event.kind === 'list' && event.rewritten > 0);
  assert.equal(rewrite.rewritten_rerender, 1);
  assert.equal(rewrite.rewritten_changed, 0);
  const verdict = judge(record, {
    quietMs: FIXTURE_QUIET_MS,
    boundMs: FIXTURE_BOUND_MS,
    catchUpIds: [],
    lastEventIndex: 124,
  });
  assert.equal(verdict.verdict, 'settled');
  assert.deepEqual(verdict.changes, []);
}));

test('the first-screen recorder counts a round-button group added inside a fixed-height row', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/round-attach-fixed-height');
  const rewrite = record.events.find((event) => event.kind === 'list' && event.rewritten > 0);
  assert.equal(rewrite.rewritten_rerender, 0);
  assert.equal(rewrite.rewritten_changed, 1);
  const verdict = judge(record, {
    quietMs: FIXTURE_QUIET_MS,
    boundMs: FIXTURE_BOUND_MS,
    catchUpIds: [],
    lastEventIndex: 124,
  });
  assert.equal(verdict.verdict, 'finding');
  assert.deepEqual(verdict.changes.map((change) => change.kind), ['rewrite']);
}));

test('the first-screen recorder names the round-button event that caused a rewrite of its reply', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/round-attach');
  const rewrites = record.events.filter((event) => event.kind === 'list' && event.rewritten > 0);
  assert.equal(rewrites.length, 1);
  assert.deepEqual(rewrites[0].rewritten_causes, [{ event_index: 124, message_id: null, text_changed: false }]);
  const rewriteChanges = (lastEventIndex) => judge(record, {
    quietMs: FIXTURE_QUIET_MS,
    boundMs: FIXTURE_BOUND_MS,
    catchUpIds: [],
    lastEventIndex,
  }).changes.filter((change) => change.kind === 'rewrite');
  // Event 124 is above the open-time id -1: a live update, which does not count.
  assert.equal(rewriteChanges(-1).length, 0);
  // Event 124 is held before the open at id 124: its rewrite counts outside the allowed run.
  assert.equal(rewriteChanges(124).length, 1);
}));

test('the first-screen recorder attributes a round group inside a replaced message subtree', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/round-replace');
  const rewrites = record.events.filter((event) => event.kind === 'list' && event.rewritten > 0);
  assert.equal(rewrites.length, 1);
  assert.deepEqual(rewrites[0].rewritten_causes, [{ event_index: 124, message_id: null, text_changed: false }]);
  const rewriteChanges = (lastEventIndex) => judge(record, {
    quietMs: FIXTURE_QUIET_MS,
    boundMs: FIXTURE_BOUND_MS,
    catchUpIds: [],
    lastEventIndex,
  }).changes.filter((change) => change.kind === 'rewrite');
  assert.equal(rewriteChanges(-1).length, 0);
  assert.equal(rewriteChanges(124).length, 1);
}));

test('the first-screen recorder flags a refetch whose re-rendered row changed its text', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/refetch-text-change');
  const insert = insertAfterPaint(record);
  assert.equal(insert.rewritten_rerender, 1);
  assert.equal(insert.rewritten_changed, 1);
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
}));

test('the first-screen recorder flags a refetch whose re-rendered row moved its box', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/refetch-box-move');
  const insert = insertAfterPaint(record);
  assert.equal(insert.rewritten_rerender, 1);
  assert.equal(insert.rewritten_changed, 1);
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
}));

test('the first-screen recorder flags a refetch whose re-rendered row changed its id', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/refetch-id-change');
  const insert = insertAfterPaint(record);
  assert.equal(insert.rewritten_changed, 1);
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
}));

test('the first-screen recorder flags a refetch whose rewritten rows have no message ids', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/refetch-no-id');
  const insert = insertAfterPaint(record);
  assert.equal(insert.rewritten_rerender, 0);
  assert.equal(insert.rewritten_changed, 2);
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
}));

test('the first-screen recorder ignores a rewritten row that stays hidden through the refetch', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/refetch-hidden-change');
  const insert = insertAfterPaint(record);
  assert.equal(insert.rewritten, 2);
  assert.equal(insert.rewritten_rerender, 1);
  assert.equal(insert.rewritten_changed, 0);
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'settled');
}));

test('the first-screen recorder flags a re-render that moves its box by less than one tenth of a pixel', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/refetch-subpixel-move');
  const insert = insertAfterPaint(record);
  assert.equal(insert.rewritten_changed, 1);
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
}));

test('the first-screen recorder flags a refetch whose re-rendered row grows with trailing whitespace', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/refetch-whitespace');
  const insert = insertAfterPaint(record);
  assert.equal(insert.rewritten_rerender, 1);
  assert.equal(insert.rewritten_changed, 1);
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
}));

// The recorder's frame carries the list's geometry, and a list that fits its viewport settles without a bottom scroll.
test('the first-screen recorder passes an insert whose frame shows a list that fits its viewport', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/marker-fits');
  const insert = insertAfterPaint(record);
  const frame = record.events.find((event) => event.kind === 'frame' && event.run === insert.run);
  assert.equal(frame.scroll_top, 0);
  assert.equal(frame.scroll_height, 200);
  assert.equal(frame.client_height, 200);
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'settled');
  assert.notEqual(verdict.allowed_insert_ms, null);
  assert.equal(verdict.allowed_scroll, null);
}));

test('the first-screen recorder flags an insert whose list can scroll and gets no bottom scroll', {
  timeout: 120000,
}, () => withFixturePages(async (browser, origin) => {
  const record = await recordFixture(browser, origin, '/marker-no-scroll');
  const insert = insertAfterPaint(record);
  const frame = record.events.find((event) => event.kind === 'frame' && event.run === insert.run);
  assert.ok(frame.scroll_height > frame.client_height);
  const verdict = judgeFixture(record);
  assert.equal(verdict.verdict, 'finding');
  assert.notEqual(verdict.allowed_insert_ms, null);
  assert.ok(verdict.reasons.includes('the one-step insert had no scroll to the bottom in its render frame'));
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

// The driver's page and its writes. WRITE_PAGES' server records every request it receives as `METHOD path`, and every
// text frame of a WebSocket as `FRAME text`.
const BUTTON_PAGE = `<!doctype html><button id="send" onclick="send('/w/send?draft=1')">Send</button>
<script>
  window.failed = [];
  const send = (path) => fetch(path, { method: 'POST', body: 'x' }).catch(() => window.failed.push(path));
</script>`;

const WRITE_PAGES = {
  '/': BUTTON_PAGE,
  '/worker-app': `<!doctype html><script>navigator.serviceWorker?.register('/sw.js');</script>`,
  '/sw.js': `self.addEventListener('install', () => self.skipWaiting());
    self.addEventListener('activate', (event) => event.waitUntil(clients.claim()));
    self.addEventListener('message', () => fetch('/w/service-worker', { method: 'POST' }));`,
  '/tab': `<!doctype html><script>fetch('/w/new-tab', { method: 'POST' }).catch(() => {});</script>`,
  '/worker.js': `fetch('/w/worker', { method: 'POST' }).catch(() => {});
    const socket = new WebSocket(location.origin.replace('http', 'ws') + '/ws/terminal');
    socket.onopen = () => socket.send('worker-frame');`,
};

// The text of each masked client frame in CHUNK that is short enough to hold its length in one byte.
function textFrames(chunk) {
  const texts = [];
  for (let at = 0; at < chunk.length; at += 6 + (chunk[at + 1] & 0x7f)) {
    const mask = chunk.subarray(at + 2, at + 6);
    const payload = chunk.subarray(at + 6, at + 6 + (chunk[at + 1] & 0x7f));
    if (chunk[at] === 0x81) texts.push(Buffer.from(payload.map((byte, i) => byte ^ mask[i % 4])).toString());
  }
  return texts;
}

async function withWritePages(body) {
  const received = [];
  const sockets = new Set();
  const server = http.createServer((request, response) => {
    received.push(`${request.method} ${request.url}`);
    const type = request.url.endsWith('.js') ? 'text/javascript' : 'text/html';
    response.writeHead(200, { 'content-type': type });
    response.end(WRITE_PAGES[request.url] ?? 'ok');
  });
  server.on('upgrade', (request, socket) => {
    received.push(`UPGRADE ${request.url}`);
    sockets.add(socket);
    socket.on('error', () => {});
    const accept = createHash('sha1')
      .update(`${request.headers['sec-websocket-key']}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`)
      .digest('base64');
    socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n'
      + `Sec-WebSocket-Accept: ${accept}\r\n\r\n`);
    socket.on('data', (chunk) => received.push(...textFrames(chunk).map((text) => `FRAME ${text}`)));
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const browser = await launchChrome(PINNED_BROWSER);
  try {
    // The writes and frames the server has received, once what is under way has had time to arrive.
    const writes = async () => {
      await new Promise((resolve) => setTimeout(resolve, 1000));
      return received.filter((line) => !/^(GET|UPGRADE) /.test(line));
    };
    return await body({ browser, origin: originOf(server), writes });
  } finally {
    await browser.close();
    for (const socket of sockets) socket.destroy();
    server.close();
    server.closeAllConnections();
  }
}

async function driverPage(browser, origin, path, named) {
  const page = await browser.openDriverPage({ origin, key: KEY, writes: named });
  await page.navigate(`${origin}${path}`);
  return page;
}

async function pressBothWays(page) {
  await evaluate(page.send, "document.getElementById('send').click()");
  await clickTarget(page.send, { selector: '#send', waitMs: 1000 });
}

test("a driver's page sends no write, whichever way its button is pressed, and shows the failure after release", {
  timeout: 120000,
}, () => withWritePages(async ({ browser, origin, writes }) => {
  const page = await driverPage(browser, origin, '/');
  await pressBothWays(page);
  assert.deepEqual(await writes(), []);
  assert.deepEqual(page.refusedRequests(), Array(2).fill({ method: 'POST', path: '/w/send' }));
  assert.equal(await evaluate(page.send, 'window.failed.length'), 0);
  await page.release();
  await waitForPage(page.send, 'window.failed.length === 2');
  await evaluate(page.send, "document.getElementById('send').click()");
  await page.close();
  assert.deepEqual(await writes(), []);
}));

test("a named write of a driver's page reaches the server and an unnamed one does not", {
  timeout: 120000,
}, () => withWritePages(async ({ browser, origin, writes }) => {
  const page = await driverPage(browser, origin, '/', [{ method: 'POST', path: '/w/send' }]);
  await pressBothWays(page);
  await evaluate(page.send, "void send('/w/other')");
  assert.deepEqual(await writes(), Array(2).fill('POST /w/send?draft=1'));
  assert.deepEqual(page.refusedRequests(), [{ method: 'POST', path: '/w/other' }]);
  await page.close();
}));

test("a page's Service Worker, new tab, worker and leave requests send no write past a driver's page", {
  timeout: 120000,
}, () => withWritePages(async ({ browser, origin, writes }) => {
  const app = await driverPage(browser, origin, '/worker-app');
  assert.equal(await evaluate(app.send, "'serviceWorker' in navigator"), false);
  await app.close();
  const page = await driverPage(browser, origin, '/');
  await evaluate(page.send, `void (
    window.open('/tab', '_blank', 'noopener'),
    new Worker('/worker.js'),
    addEventListener('pagehide', () => {
      fetch('/w/leave', { method: 'POST', keepalive: true });
      navigator.sendBeacon('/w/beacon', 'x');
    }))`);
  assert.deepEqual(await writes(), []);
  await page.close();
  assert.deepEqual(await writes(), []);
}));

test('a second write guard of a script keeps the subscribe frame passing and records the dropped frames', {
  timeout: 120000,
}, () => withWritePages(async ({ browser, origin, writes }) => {
  const page = await browser.openDriverPage({ origin, key: KEY });
  await installWriteGuard(page.send);
  await page.navigate(`${origin}/`);
  await evaluate(page.send, `void (() => {
    const socket = new WebSocket(location.origin.replace('http', 'ws') + '/ws/sessions/s1');
    socket.onopen = () => {
      socket.send('{"type":"subscribe"}');
      socket.send('{"type":"message"}');
    };
  })()`);
  assert.deepEqual(await writes(), ['FRAME {"type":"subscribe"}']);
  assert.equal(await evaluate(page.send, 'JSON.stringify(globalThis.__uxWriteGuard.dropped)'),
    '[{"path":"/ws/sessions/s1","type":"message"}]');
  await page.close();
}));
