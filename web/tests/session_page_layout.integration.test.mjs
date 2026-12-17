// ---------------------------------------------------------------------------
// The session page in a headless Chrome at 1280 px and at a 390 px phone width. The page renders no scheduled-task
// panel. Under the header sits the usage quota strip, which fills the page's below_header slot: when the server
// reports usage the strip shows there and the conversation starts under it; with no usage the strip stays hidden and
// the conversation starts directly under the header. The composer stays inside the viewport, reachable by a point on
// it, with the conversation area at a minimum height. The page is built from its own files by session_page_fixture.js.
// A bound session's main area, outside its message list, is the same DOM as an unbound session's. The bound task's
// settings and prompt sit in the Task & context dialog, which the last cases open with the real markdown renderer
// (cron_broken_ui.test.js covers the section's fields).
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
// ---------------------------------------------------------------------------
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test, {after, before} from 'node:test';
import {createRequire} from 'node:module';
import {_quotaFixture} from './ext_usage_harness.mjs';

const require = createRequire(import.meta.url);
const {SESSION_ID, openPage, renderJinja, startFixtureServer, until} = require('./session_page_fixture');
const {launchChrome, stopChrome} = require('./lib/browser_driver');
const {pointerClick} = require('./lib/hit_test');

// One Chrome serves the file's cases; each case opens its own page and closes it.
let profileDir = null;
let chrome = null;
before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'session-page-chrome-'));
  chrome = await launchChrome(profileDir, '1280,900');
});
after(() => {
  if (chrome) stopChrome(chrome);
  fs.rmSync(profileDir, {recursive: true, force: true});
});

// The conversation area keeps at least this height: several message rows.
const CHAT_LOG_MIN_PX = 200;

const VIEWPORTS = [
  {width: 1280, height: 800},
  {width: 390, height: 844},
];

const HOUR = 60 * 60 * 1000;
const DAY = 24 * HOUR;
const iso = (offsetMs) => new Date(Date.now() + offsetMs).toISOString();

// One Claude account with its 5 h and 7 d windows, the shape /api/ext-usage answers with. The `quota` sibling is the
// server's overall reading for those windows: 58% left (the 5 h window's 58 points), and its 5 h reset adds 42.
const USAGE = {
  providers: {
    'claude:main': {
      provider: 'claude',
      provider_label: 'Claude',
      account: 'main',
      windows: [
        {window_minutes: 300, utilization: 42.0, resets_at: iso(2 * HOUR), bar_tone: 'ok'},
        {window_minutes: 10080, utilization: 10.0, resets_at: iso(3 * DAY), bar_tone: 'ok'},
      ],
      fetched_at: iso(-60 * 1000),
    },
  },
  quota: _quotaFixture({
    percent: 58,
    next: {at_ms: Date.now() + 2 * HOUR, kind: 'reset', add: 42, who: ['main']},
  }),
};

// The header, the usage strip and its wrapper, the conversation, the composer and any cron panel, read after the
// modules have loaded.
const MEASURE = `(() => {
  const input = document.getElementById('msg-input');
  const r = input.getBoundingClientRect();
  const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
  const strip = document.getElementById('ext-usage-strip');
  const wrapper = strip.parentElement.getBoundingClientRect();
  const summaryRow = strip.querySelector('[data-field="summary"]');
  const detailRow = strip.querySelector('[data-key]');
  return {
    viewportHeight: window.innerHeight,
    composerHidden: document.getElementById('input-area').classList.contains('hidden'),
    composerTop: r.top,
    composerBottom: r.bottom,
    composerHit: !!hit && (hit === input || input.contains(hit)),
    chatLogHeight: document.getElementById('messages').getBoundingClientRect().height,
    headerBottom: document.querySelector('main > header').getBoundingClientRect().bottom,
    stripShown: !strip.classList.contains('hidden'),
    stripCollapsed: strip.classList.contains('collapsed'),
    summaryVisible: !!summaryRow && getComputedStyle(summaryRow).display !== 'none',
    detailVisible: !!detailRow && getComputedStyle(detailRow).display !== 'none',
    stripRows: strip.children.length,
    stripHeight: strip.getBoundingClientRect().height,
    wrapperTop: wrapper.top,
    wrapperBottom: wrapper.bottom,
    toggleTop: document.getElementById('ext-usage-toggle').getBoundingClientRect().top,
    toggleBottom: document.getElementById('ext-usage-toggle').getBoundingClientRect().bottom,
    conversationTop: document.getElementById('tab-chat').getBoundingClientRect().top,
    panelRendered: !!document.getElementById('cron-session-panel'),
  };
})()`;

// Two accounts, the second one's row the longest: its 7 d Fable bar is scoped, so it carries no reset time, and its
// plan is named. The row needs more width than the review's 1432 px window gives the main column.
const CROWDED_USAGE = {
  providers: {
    'claude:main': USAGE.providers['claude:main'],
    'claude:team-b': {
      provider: 'claude',
      provider_label: 'Claude',
      account: 'team-b',
      plan_type: 'max',
      windows: [
        {window_minutes: 300, utilization: 68.0, resets_at: iso(2 * HOUR), bar_tone: 'warn'},
        {window_minutes: 10080, utilization: 63.0, resets_at: iso(3 * DAY), bar_tone: 'warn'},
        {
          window_minutes: 10080, utilization: 100.0, resets_at: iso(3 * DAY), scope_label: 'Fable', bar_tone: 'near_full',
        },
      ],
      fetched_at: iso(-60 * 1000),
    },
  },
  // Both logins' overall reading: 45% left. team-b's 5 h window runs out at ≈1 h 24 m, before its reset at 2 h.
  quota: _quotaFixture({
    percent: 45,
    tone: 'warn',
    next: {at_ms: Date.now() + Math.round(32 / (68 / 3) * HOUR), kind: 'limit', add: 0, who: ['team-b']},
  }),
};
// The readings CROWDED_USAGE shows: five percentages across its two accounts.
const CROWDED_READINGS = 5;

// Opens the session page at one viewport, in the bound or the unbound mode, once its modules have loaded, and hands the
// page to `use`. `mainWidth` sets the main column's width, as a sidebar beside it does. Unset, it fills the page.
async function withSessionPage({width, height, usage, bound, mainWidth = null, touch = false}, use) {
  const {server, served, base} = await startFixtureServer({usage, bound});
  try {
    const page = await openPage(chrome.cdp, `${base}/`, {width, height, touch});
    try {
      await until(() => served.cronModule > 0 && served.extUsage > 0, 'the cron and usage module fetches');
      // The modules run after their fetches land; the wait lets their first runs finish before the measurement.
      await new Promise((resolve) => setTimeout(resolve, 300));
      if (mainWidth !== null) {
        await page.evaluate(`document.querySelector('main').style.flex = '0 0 ${mainWidth}px'`);
      }
      return await use(page);
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
    }
  } finally {
    server.close();
  }
}

async function measureSessionPage({width, height, usage}) {
  return withSessionPage({width, height, usage, bound: false}, (page) => page.evaluate(MEASURE));
}

// The page's main area with its message list and usage strip rows emptied. The bound and unbound sessions must match
// outside those two. The strip's rows carry relative reset times, so the strip is compared by its visibility and its
// row count.
const MAIN_AREA = `(() => {
  const strip = document.getElementById('ext-usage-strip');
  const main = document.querySelector('main').cloneNode(true);
  main.querySelector('#messages').replaceChildren();
  main.querySelector('#ext-usage-strip').replaceChildren();
  return {
    html: main.outerHTML,
    stripShown: !strip.classList.contains('hidden'),
    stripRows: strip.children.length,
    panelRendered: !!document.getElementById('cron-session-panel'),
  };
})()`;

// The usage strip paints when its fetch lands, which can come after withSessionPage's settle wait. The measurement waits
// for the paint that the test asserts, so both pages are measured after the same render.
async function measureMainArea(page) {
  await until(async () => page.evaluate(
    `!document.getElementById('ext-usage-strip').classList.contains('hidden')`,
  ), 'the usage strip to paint');
  return page.evaluate(MAIN_AREA);
}

// The Scheduled task section of the open dialog. Its code blocks are compared by the element classes they carry, against
// the Goal's own code block, which the dialog paints with the same renderer.
const DIALOG_SECTION = `(() => {
  const body = document.getElementById('task-context-modal-body');
  const label = [...body.querySelectorAll('div')].find((el) => el.textContent.trim() === 'Scheduled task');
  if (!label) return {found: false};
  const section = label.parentElement;
  const shape = (el) => [...el.querySelectorAll('*')].map((node) => node.tagName + '.' + node.className).join(' ');
  const goal = body.querySelector('.prose-msg');
  const heading = section.querySelector('h1');
  return {
    found: true,
    controls: section.querySelectorAll('input, select, textarea').length,
    buttons: [...section.querySelectorAll('button')].map((button) => button.className),
    codeBlocks: [...section.querySelectorAll('.code-block')].map(shape),
    goalCodeBlocks: [...goal.querySelectorAll('.code-block')].map(shape),
    headingText: heading ? heading.textContent : null,
    literalHeading: section.textContent.includes('# Weekly'),
  };
})()`;

// The usage strip's rows against the strip itself: its sideways overflow, the rows' text under the collapse chip, text
// past the strip's right edge, the bars' widths and the readings that paint.
const STRIP_FIT = `(() => {
  const strip = document.getElementById('ext-usage-strip');
  const stripBox = strip.getBoundingClientRect();
  const chip = document.getElementById('ext-usage-toggle').getBoundingClientRect();
  const leaves = [...strip.querySelectorAll('[data-key] *')]
    .filter((el) => el.children.length === 0 && el.getBoundingClientRect().width > 0);
  const underChip = leaves.filter((el) => {
    const b = el.getBoundingClientRect();
    return b.right > chip.left && b.left < chip.right && b.bottom > chip.top && b.top < chip.bottom;
  });
  return {
    scrollWidth: strip.scrollWidth,
    clientWidth: strip.clientWidth,
    underChip: underChip.map((el) => el.textContent.trim()),
    pastEdge: leaves.filter((el) => el.getBoundingClientRect().right > stripBox.right + 0.5).length,
    bars: [...strip.querySelectorAll('[data-key] .w-24')].map((bar) => bar.getBoundingClientRect().width),
    readings: leaves.filter((el) => /^\\d+%$/.test(el.textContent.trim())).length,
  };
})()`;

// The composer's message box against the send button beside it: the offset of each edge.
const COMPOSER_EDGES = `(() => {
  const input = document.getElementById('msg-input').getBoundingClientRect();
  const send = document.getElementById('send-btn').getBoundingClientRect();
  const more = document.querySelector('.overflow-toggle').getBoundingClientRect();
  return {top: input.top - send.top, bottom: input.bottom - send.bottom,
    heights: {input: input.height, send: send.height, more: more.height}};
})()`;

// The header's backend switch as session-view.js paints it: a select with its own class string inside the badge. The
// badge and the select's fills and the select's edge, read back.
const BACKEND_SWITCH = `(() => {
  const badge = document.getElementById('backend-badge');
  badge.innerHTML = '<select data-backend-switch class="bg-slate-800 border border-slate-600 rounded text-slate-200 '
    + 'text-xs px-1.5 py-0.5"><option>Opus 5</option><option>Fable 5</option></select>';
  const select = badge.querySelector('select[data-backend-switch]');
  return {
    badgeFill: getComputedStyle(badge).backgroundColor,
    selectFill: getComputedStyle(select).backgroundColor,
    selectEdge: getComputedStyle(select).borderTopColor,
  };
})()`;

function assertComposerInView(m) {
  assert.equal(m.composerHidden, false, 'the composer is not hidden');
  assert.ok(m.composerTop >= 0 && m.composerBottom <= m.viewportHeight,
    `composer spans ${m.composerTop}–${m.composerBottom} px in a ${m.viewportHeight} px viewport`);
  assert.equal(m.composerHit, true, 'another element covers the composer');
  assert.ok(m.chatLogHeight >= CHAT_LOG_MIN_PX,
    `conversation area is ${m.chatLogHeight} px tall, under the ${CHAT_LOG_MIN_PX} px minimum`);
}

for (const {width, height} of VIEWPORTS) {
  test(`the usage strip shows under the header and the conversation starts under the strip at ${width} px`,
    {timeout: 120000}, async () => {
      const m = await measureSessionPage({width, height, usage: USAGE});
      assert.equal(m.panelRendered, false, 'no cron panel is rendered');
      assert.equal(m.stripShown, true, 'the usage strip is shown for a reported account');
      assert.ok(m.stripRows > 0 && m.stripHeight > 0, `the strip paints rows (${m.stripRows} rows, ${m.stripHeight} px)`);
      assert.ok(Math.abs(m.wrapperTop - m.headerBottom) < 1,
        `the strip starts at ${m.wrapperTop} px, under a header that ends at ${m.headerBottom} px`);
      assert.ok(Math.abs(m.conversationTop - m.wrapperBottom) < 1,
        `the conversation starts at ${m.conversationTop} px, under a strip that ends at ${m.wrapperBottom} px`);
      assert.equal(m.stripCollapsed, true, 'the usage strip starts collapsed');
      assert.ok(m.toggleTop >= m.wrapperTop && m.toggleBottom <= m.wrapperBottom,
        `the toggle (${m.toggleTop}–${m.toggleBottom} px) stays inside the strip `
        + `(${m.wrapperTop}–${m.wrapperBottom} px)`);
      assertComposerInView(m);
    });

  test(`the expanded single-account usage strip holds its toggle inside its bounds at ${width} px`,
    {timeout: 120000}, async () => {
      const m = await withSessionPage({width, height, usage: USAGE, bound: false}, async (page) => {
        await page.evaluate('document.getElementById(\'ext-usage-toggle\').click()');
        return page.evaluate(MEASURE);
      });
      assert.equal(m.stripShown, true, 'the usage strip stays shown when expanded');
      assert.equal(m.stripCollapsed, false, 'the usage strip expanded on toggle click');
      assert.equal(m.summaryVisible, false, 'the collapsed summary row is hidden when expanded');
      assert.equal(m.detailVisible, true, 'the account detail row is visible when expanded');
      assert.ok(m.toggleTop >= m.wrapperTop && m.toggleBottom <= m.wrapperBottom,
        `the toggle (${m.toggleTop}–${m.toggleBottom} px) stays inside the expanded strip `
        + `(${m.wrapperTop}–${m.wrapperBottom} px)`);
      assert.ok(Math.abs(m.conversationTop - m.wrapperBottom) < 1,
        `the conversation starts at ${m.conversationTop} px, under the expanded strip (${m.wrapperBottom} px)`);
      assertComposerInView(m);
    });

  test(`with no usage reported the conversation starts directly under the header at ${width} px`,
    {timeout: 120000}, async () => {
      const m = await measureSessionPage({width, height, usage: {providers: {}}});
      assert.equal(m.panelRendered, false, 'no cron panel is rendered');
      assert.equal(m.stripShown, false, 'the usage strip stays hidden without a reported account');
      assert.ok(Math.abs(m.conversationTop - m.headerBottom) < 1,
        `the conversation starts at ${m.conversationTop} px, under a header that ends at ${m.headerBottom} px`);
      assertComposerInView(m);
    });
}

for (const {width, height} of VIEWPORTS) {
  test(`a bound session shows the same main area as an unbound one outside its message list at ${width} px`,
    {timeout: 120000}, async () => {
      const unbound = await withSessionPage({width, height, usage: USAGE, bound: false}, measureMainArea);
      const bound = await withSessionPage({width, height, usage: USAGE, bound: true}, measureMainArea);
      assert.equal(bound.html, unbound.html, 'the main area outside the message list is the same for both sessions');
      for (const m of [bound, unbound]) {
        assert.equal(m.panelRendered, false, 'no cron panel is rendered');
        assert.equal(m.stripShown, true, 'the usage strip is shown');
        assert.ok(m.stripRows > 0, 'the usage strip paints rows');
      }
      assert.equal(bound.stripRows, unbound.stripRows, 'the usage strip has the same rows for both sessions');
    });
}

for (const {width, height} of VIEWPORTS) {
  test(`a bound task's Task & context dialog paints its four-fence prompt like the Goal, with no form or edit control, `
    + `at ${width} px`, {timeout: 120000}, async () => {
    const m = await withSessionPage({width, height, usage: USAGE, bound: true}, async (page) => {
      await page.evaluate(`openTaskContextModal(${JSON.stringify(SESSION_ID)}), true`);
      await until(async () => page.evaluate(
        'document.getElementById(\'task-context-modal-body\').textContent.includes(\'Scheduled task\')',
      ), 'the Scheduled task section in the dialog');
      return page.evaluate(DIALOG_SECTION);
    });
    assert.equal(m.found, true, 'the dialog paints the Scheduled task section');
    assert.equal(m.controls, 0, 'the section holds no input, select or textarea');
    assert.equal(m.buttons.length, 4, `the section's only buttons are its four code-block copy buttons: ${m.buttons}`);
    assert.ok(m.buttons.every((className) => className.includes('copy-btn')), `copy buttons only: ${m.buttons}`);
    assert.equal(m.codeBlocks.length, 4, 'each fenced block of the prompt renders as a code block');
    assert.equal(m.goalCodeBlocks.length, 1, 'the Goal renders its own code block as the reference');
    for (const shape of m.codeBlocks) {
      assert.equal(shape, m.goalCodeBlocks[0], 'a prompt code block is painted like the Goal code block');
    }
    assert.equal(m.headingText, 'Weekly attention review', 'the prompt heading renders as an element');
    assert.equal(m.literalHeading, false, 'no literal heading marker paints');
  });
}

// The usage panel expanded with two accounts. `mainWidth` is the column beside the sidebar: the review's 1432 px window
// gives the main column 833 px, where the rows need 858 px; the wider windows leave the bars at their 96 px.
const STRIP_WINDOWS = [
  {name: 'a 1536 px window', width: 1536, height: 900, mainWidth: 1210, bars: 'full'},
  {name: 'a 1400 px window', width: 1400, height: 1000, mainWidth: 1074, bars: 'full'},
  {name: 'a 1432 px window', width: 1432, height: 755, mainWidth: 833, bars: 'shrunk'},
  {name: 'a 390 px phone', width: 390, height: 844, mainWidth: null, bars: 'phone'},
];
for (const {name, width, height, mainWidth, bars} of STRIP_WINDOWS) {
  test(`the expanded usage panel fits ${name} with no sideways scroll and no reading under the chip`,
    {timeout: 120000}, async () => {
      const m = await withSessionPage({width, height, usage: CROWDED_USAGE, bound: false, mainWidth}, async (page) => {
        await page.evaluate('document.getElementById(\'ext-usage-toggle\').click()');
        return page.evaluate(STRIP_FIT);
      });
      assert.ok(m.scrollWidth <= m.clientWidth + 1,
        `the strip scrolls sideways: ${m.scrollWidth} px of content in ${m.clientWidth} px`);
      assert.deepEqual(m.underChip, [], 'a reading sits under the collapse chip');
      assert.equal(m.pastEdge, 0, 'a reading runs past the strip edge');
      assert.equal(m.readings, CROWDED_READINGS, 'every reading paints');
      if (bars === 'full') {
        assert.deepEqual([...new Set(m.bars)], [96], `the bars keep their 96 px width: ${m.bars}`);
      }
      if (bars === 'shrunk') {
        // The account that needs the room gives up width on its bars; an account that fits keeps its 96 px.
        assert.ok(m.bars.some((w) => w < 96), `the crowded account's bars shrink to fit: ${m.bars}`);
        assert.ok(m.bars.every((w) => w >= 31), `no bar shrinks below 2 rem: ${m.bars}`);
      }
    });
}

for (const {width, height} of VIEWPORTS) {
  test(`the composer's message box and send button share their top and bottom edges at ${width} px`,
    {timeout: 120000}, async () => {
      const m = await withSessionPage({width, height, usage: USAGE, bound: false},
        (page) => page.evaluate(COMPOSER_EDGES));
      assert.ok(Math.abs(m.top) <= 1 && Math.abs(m.bottom) <= 1,
        `the message box's top is ${m.top} px and its bottom ${m.bottom} px from the send button's; `
        + `heights ${JSON.stringify(m.heights)}`);
    });
}

test('the header backend switch draws one box: its select takes the badge\'s fill and no edge', {timeout: 120000},
  async () => {
    const m = await withSessionPage({width: 1432, height: 755, usage: USAGE, bound: false},
      (page) => page.evaluate(BACKEND_SWITCH));
    assert.equal(m.selectFill, m.badgeFill, 'the select paints its own fill inside the badge\'s fill');
    assert.equal(m.selectEdge, 'rgba(0, 0, 0, 0)', 'the select draws no edge inside the badge\'s edge');
  });

const HEADER_PICKER_WINDOWS = [
  {width: 1432, height: 755, mainWidth: 833},
  {width: 1536, height: 900, mainWidth: 1210},
  {width: 1400, height: 1000, mainWidth: 1074},
];
const HEADER_PICKER_LABEL = 'Human communication → CC · Opus · claude-opus-5-5';
const HEADER_TITLE = '1652: CharlieBot Session Manager Role';

async function measureHeaderPicker({width, height, mainWidth, title}) {
  return withSessionPage({width, height, usage: {providers: {}}, bound: false, mainWidth}, (page) => {
    const script = '(() => {'
      + 'const title = ' + JSON.stringify(title) + ';'
      + 'const label = ' + JSON.stringify(HEADER_PICKER_LABEL) + ';'
      + 'const header = document.querySelector("main > header");'
      + 'const name = document.getElementById("header-session-name");'
      + 'const badge = document.getElementById("backend-badge");'
      + 'const controls = document.querySelector("main > header > .header-controls");'
      + 'name.textContent = title;'
      // The fixture omits package tabs and the running badge; the live controls line measures 622.7 px.
      + 'controls.style.flex = "0 0 622.7px";'
      + 'const select = document.createElement("select");'
      + 'select.className = "bg-slate-800 border border-slate-600 rounded text-slate-200 text-xs px-1.5 py-0.5";'
      + 'const option = document.createElement("option");'
      + 'option.textContent = label;'
      + 'select.append(option);'
      + 'badge.append(select);'
      + 'const rect = (el) => { const r = el.getBoundingClientRect(); return {left:r.left,right:r.right,top:r.top,'
      + 'bottom:r.bottom,width:r.width,height:r.height}; };'
      + 'const selectRect = rect(select);'
      + 'const style = getComputedStyle(select);'
      + 'const canvas = document.createElement("canvas").getContext("2d");'
      + 'canvas.font = style.font;'
      + 'return {title:name.textContent,titleOverflow:name.scrollWidth > name.clientWidth,header:rect(header),'
      + 'headerPaddingRight:parseFloat(getComputedStyle(header).paddingRight),name:rect(name),badge:rect(badge),'
      + 'controls:rect(controls),select:selectRect,labelWidth:canvas.measureText(label).width,'
      + 'textRoom:selectRect.width - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight)'
      + ' - parseFloat(style.borderLeftWidth) - parseFloat(style.borderRightWidth) - 18};'
      + '})()';
    return page.evaluate(script);
  });
}

for (const viewport of HEADER_PICKER_WINDOWS) {
  test('the header backend picker fits at the title line\'s right end at ' + viewport.width + ' px',
    {timeout: 120000}, async () => {
      const m = await measureHeaderPicker({...viewport, title: HEADER_TITLE});
      const nameCenter = (m.name.top + m.name.bottom) / 2;
      const badgeCenter = (m.badge.top + m.badge.bottom) / 2;
      assert.equal(m.title, HEADER_TITLE);
      assert.equal(m.titleOverflow, false, 'the session title stays whole');
      assert.ok(Math.abs(nameCenter - badgeCenter) <= 1,
        'the picker center is ' + badgeCenter + ' px and the title center is ' + nameCenter + ' px');
      assert.ok(Math.abs(m.badge.right - (m.header.right - m.headerPaddingRight)) <= 1,
        'the picker ends at ' + m.badge.right + ' px, short of the header\'s right content edge');
      assert.ok(m.labelWidth <= m.textRoom,
        'the ' + m.labelWidth + ' px label needs more than the picker\'s ' + m.textRoom + ' px text room');
      assert.ok(m.controls.top > m.badge.top, 'the other controls stay on their second line');
      assert.ok(Math.abs(m.header.height - 81) <= 1, 'the header is ' + m.header.height + ' px tall');
    });
}

test('a long header title keeps the picker at the controls line with its current width', {timeout: 120000}, async () => {
  const m = await measureHeaderPicker({width: 1432, height: 755, mainWidth: 833, title: 'A'.repeat(99)});
  const badgeCenter = (m.badge.top + m.badge.bottom) / 2;
  const controlsCenter = (m.controls.top + m.controls.bottom) / 2;
  assert.equal(m.titleOverflow, true, 'the 99-character title fills the first line');
  assert.ok(Math.abs(badgeCenter - controlsCenter) <= 1,
    'the picker center is ' + badgeCenter + ' px and the controls center is ' + controlsCenter + ' px');
  assert.ok(Math.abs(m.badge.right - m.controls.left) <= 1,
    'the picker ends at ' + m.badge.right + ' px and the controls line starts at ' + m.controls.left + ' px');
  assert.ok(Math.abs(m.badge.width - 178.3) <= 1,
    'the picker is ' + m.badge.width + ' px wide, outside its current 178.3 px width');
  assert.ok(Math.abs(m.header.height - 81) <= 1, 'the header is ' + m.header.height + ' px tall');
});

const SCROLL_BUTTON_WINDOWS = [
  {name: '1536x900', width: 1536, height: 900, mainWidth: 1210},
  {name: '1400x1000', width: 1400, height: 1000, mainWidth: 1074},
  {name: '1432x755', width: 1432, height: 755, mainWidth: 833},
  {name: '390x844', width: 390, height: 844, mainWidth: null},
];

async function measureScrollButton({width, height, mainWidth, showTray}) {
  return withSessionPage({width, height, usage: {providers: {}}, bound: false, mainWidth}, (page) => {
    const script = '(() => {'
      + 'const messages = document.getElementById("messages");'
      + 'const content = document.createElement("div");'
      + 'content.style.height = "1200px";'
      + 'messages.append(content);'
      + 'messages.scrollTop = 400;'
      + 'const button = document.getElementById("scroll-to-bottom");'
      + 'button.classList.remove("hidden");'
      + 'const tray = document.getElementById("pending-triggers-tray");'
      + 'const trayContent = document.createElement("div");'
      + 'trayContent.style.height = "50px";'
      + 'trayContent.textContent = "Next trigger · task complete · ›";'
      + 'tray.replaceChildren(trayContent);'
      + (showTray ? 'tray.classList.remove("hidden");' : 'tray.classList.add("hidden");')
      + 'const rect = (el) => { const r = el.getBoundingClientRect(); return {left:r.left,right:r.right,top:r.top,'
      + 'bottom:r.bottom}; };'
      + 'const b = rect(button);'
      + 'const t = rect(tray);'
      + 'const m = rect(messages);'
      + 'const tab = rect(document.getElementById("tab-chat"));'
      + 'const overlap = Math.max(0, Math.min(b.right,t.right)-Math.max(b.left,t.left))'
      + ' * Math.max(0, Math.min(b.bottom,t.bottom)-Math.max(b.top,t.top));'
      + 'return {scrolled:messages.scrollTop > 0,button:b,tray:t,messages:m,'
      + 'legacyBottom:tab.bottom - 96,overlap};'
      + '})()';
    return page.evaluate(script);
  });
}

for (const viewport of SCROLL_BUTTON_WINDOWS) {
  test('the scroll button clears the pending-trigger tray at ' + viewport.name
    + ' and keeps its no-tray position', {timeout: 120000}, async () => {
    const withTray = await measureScrollButton({...viewport, showTray: true});
    assert.equal(withTray.scrolled, true, 'the message list is scrolled away from the bottom');
    assert.equal(withTray.overlap, 0, 'the button overlaps the tray by ' + withTray.overlap + ' px²');

    const withoutTray = await measureScrollButton({...viewport, showTray: false});
    assert.equal(withoutTray.scrolled, true, 'the message list stays scrolled without the tray');
    const difference = Math.abs(withoutTray.button.bottom - withoutTray.legacyBottom);
    assert.ok(difference <= 1, 'the no-tray button bottom moved ' + difference + ' px from its current position');
  });
}

// The session header's split row. From 769 to 964 px the first row holds the title, the backend switch and the running
// badge, and the second row holds the usage cell, Compact, the events link and the tabs (styles.css and session-header-row.js).
// The split range is the bounds of the media query that sets --split-header-row in styles.css. The touch sizes of
// dev/window-sizes.json inside it are measured, and so are the two bounds. The desktop 1024 px window keeps
// main's header, which the test checks against the same page with session-header-row.js left out.
const SIDEBAR_PX = 326;
const SPLIT_RANGE = (() => {
  const css = fs.readFileSync(new URL('../static/css/styles.css', import.meta.url), 'utf8');
  const match = /@media \(min-width: (\d+)px\) and \(max-width: (\d+)px\) \{\s*:root \{ --split-header-row: 1; \}/
    .exec(css);
  if (!match) throw new Error('styles.css has no media query that sets --split-header-row');
  return {min: Number(match[1]), max: Number(match[2])};
})();
const LISTED_SPLIT_WINDOWS = JSON.parse(
  fs.readFileSync(new URL('../../dev/window-sizes.json', import.meta.url), 'utf8'))
  .filter((size) => size.touch && size.width >= SPLIT_RANGE.min && size.width <= SPLIT_RANGE.max);
// The range's two bounds take the height of a listed window.
const HEADER_SPLIT_WINDOWS = [
  {width: SPLIT_RANGE.min, height: LISTED_SPLIT_WINDOWS[0].height},
  ...LISTED_SPLIT_WINDOWS,
  {width: SPLIT_RANGE.max, height: LISTED_SPLIT_WINDOWS[0].height},
];
const HEADER_ROW_SCRIPT = fs.readFileSync(new URL('../static/js/session-header-row.js', import.meta.url), 'utf8');
const CONCURRENCY_CSS = fs.readFileSync(new URL('../static/css/concurrency-badge.css', import.meta.url), 'utf8');
const SESSION_TITLE = '1652: CharlieBot Session Manager Role';
// The 87-character name the layout's long-name case measures, and the longest name the widest reading holds.
const LONG_SESSION_TITLE = 'Choice answers: the switch keeps its room while a long session name is cut short at 859';
const LONG_TITLE = 'Choice answers: one-click replies for Chao, with each reply sent from the page and kept in the session';
const BACKEND_LABEL = 'Human communication → CC · Opus · claude-opus-5-5';
const TAB_BUTTONS = '<button onclick="openPlansTab()" id="btn-chat-plans" class="tab-btn px-3 py-2 text-sm rounded-lg font-medium transition-colors text-slate-400 hover:text-slate-200">Plans</button>'
  + '<button onclick="openTerminalTab()" id="btn-terminal" class="tab-btn px-3 py-2 text-sm rounded-lg font-medium transition-colors text-slate-400 hover:text-slate-200">Terminal</button>';
// The rule's numbers in px: the title's cap, its floor (8 rem), the switch's width beside the badge at the cap, and the
// live badge's width with its dot and gap.
const TITLE_CAP_PX = 203;
const TITLE_FLOOR_PX = 128;
const SWITCH_AT_CAP_PX = 181;
const LIVE_BADGE_PX = 109;
// The header's height: the usual reading holds two rows where the second row fits, and three rows where it does not.
const TWO_ROWS_PX = 81;
const THREE_ROWS_PX = 107;
// The readings: the usual cell, and the widest reading 03c6b9c9ed's commit names, with a two-digit badge.
const USUAL_READING = {usage: '62%', cost: '$4.12', count: '19 running'};
const WIDEST_READING = {usage: '999k / 1000k', cost: '$11,475.00', count: '88 running'};
// The cases each split window measures: both names at the usual reading, each with and without the badge, and the
// longest name at the widest reading.
const HEADER_CASES = [
  {name: 'the 1652 session at its usual reading', title: SESSION_TITLE, reading: USUAL_READING, badge: true},
  {name: 'the 87-character session name at its usual reading', title: LONG_SESSION_TITLE, reading: USUAL_READING,
    badge: true},
  {name: 'the 1652 session without the badge', title: SESSION_TITLE, reading: USUAL_READING, badge: false},
  {name: 'the 87-character session name without the badge', title: LONG_SESSION_TITLE, reading: USUAL_READING,
    badge: false},
  {name: 'the longest session name at the widest reading', title: LONG_TITLE, reading: WIDEST_READING, badge: true},
];

// The running badge as the live partial renders it: the dot icon, then the count. Without the badge its content is
// hidden and its box kept, so the row keeps the room the badge takes.
function badgeSlotHtml(count, shown) {
  const style = shown ? '' : ' style="visibility:hidden"';
  const markup = '<div class="cb-slot"' + style + '><div class="cb-anchor">'
    + '<button id="concurrency-badge" class="cb-badge" type="button">'
    + "{{ icon('dot', 7, 'cb-dot') }}"
    + `<span id="concurrency-count">${count}</span></button></div></div>`;
  return renderJinja(markup);
}

// The header parts the fixture omits (its partials are stripped): the usage cell's text, the backend switch's label, the
// Plans and Terminal tabs and the running badge, each with the classes its partial gives it.
function headerPartsScript({title, usage, cost, count, badge}) {
  return `(() => {
    document.getElementById('header-session-name').textContent = ${JSON.stringify(title)};
    document.getElementById('usage-indicator').classList.remove('hidden');
    document.getElementById('usage-text').textContent = ${JSON.stringify(usage)};
    const costCell = document.getElementById('usage-cost');
    costCell.textContent = ${JSON.stringify(cost)};
    costCell.classList.remove('hidden');
    const select = document.createElement('select');
    select.className = 'bg-slate-800 border border-slate-600 rounded text-slate-200 text-xs px-1.5 py-0.5';
    const option = document.createElement('option');
    option.textContent = ${JSON.stringify(BACKEND_LABEL)};
    select.append(option);
    document.getElementById('backend-badge').append(select);
    document.getElementById('tab-buttons').insertAdjacentHTML('afterbegin', ${JSON.stringify(TAB_BUTTONS)});
    document.querySelector('main > header > .header-controls').insertAdjacentHTML('beforeend',
      ${JSON.stringify(badgeSlotHtml(count, badge))});
    const style = document.createElement('style');
    style.textContent = ${JSON.stringify(CONCURRENCY_CSS)};
    document.head.append(style);
  })()`;
}

// The header's boxes and the page's sideways overflow, read after the parts and the script are in place.
const HEADER_MEASURE = `(() => {
  const box = (el) => {
    if (!el) return null;
    const b = el.getBoundingClientRect();
    return {l: b.left, r: b.right, t: b.top, b: b.bottom, w: b.width, h: b.height};
  };
  const header = document.querySelector('main > header');
  const title = header.querySelector(':scope > .flex-1.min-w-0');
  const style = getComputedStyle(header);
  return {
    split: header.classList.contains('header-row-split'),
    scrollWidth: document.documentElement.scrollWidth,
    clientWidth: document.documentElement.clientWidth,
    header: {...box(header), padL: parseFloat(style.paddingLeft), padR: parseFloat(style.paddingRight)},
    titleNatural: document.getElementById('header-session-name').scrollWidth + parseFloat(getComputedStyle(title).paddingRight),
    parts: {
      title: box(title),
      usage: box(document.getElementById('usage-indicator')),
      backend: box(document.getElementById('backend-badge')),
      badge: box(document.querySelector('.cb-slot')),
      compact: box(document.getElementById('compact-btn')),
      events: box(document.getElementById('events-link')),
      tabs: box(document.getElementById('tab-buttons')),
      chat: box(document.getElementById('btn-chat')),
    },
  };
})()`;

// Opens the session page at one window with the sidebar's width taken from the window, adds the header parts and, when
// asked, the script. `resizeTo` changes the window after the script ran, to test the way back to main's header.
async function measureHeader({width, height, touch = false, title = SESSION_TITLE, reading = USUAL_READING,
  badge = true, withScript = true, resizeTo = null}) {
  return withSessionPage({width, height, usage: {providers: {}}, bound: false, mainWidth: width - SIDEBAR_PX, touch},
    async (page) => {
      const parts = {title, usage: reading.usage, cost: reading.cost, count: reading.count, badge};
      await page.evaluate(headerPartsScript(parts));
      if (withScript) await page.evaluate(HEADER_ROW_SCRIPT);
      await new Promise((resolve) => setTimeout(resolve, 200));
      if (resizeTo !== null) {
        await page.send('Emulation.setDeviceMetricsOverride',
          {width: resizeTo, height, deviceScaleFactor: 1, mobile: false});
        await page.evaluate(`document.querySelector('main').style.flex = '0 0 ${resizeTo - SIDEBAR_PX}px'`);
        await new Promise((resolve) => setTimeout(resolve, 300));
      }
      return page.evaluate(HEADER_MEASURE);
    });
}

// The first row at a split window. The title takes its own width up to its cap, between 8 rem and 203 px, and the
// switch takes the rest after the title and the badge's slot: the margin before the badge and the badge's box. The slot
// keeps its room without the badge, so the title and the switch are the same with the badge and without it.
function assertSplitHeader(m, width, c) {
  const {title, usage, backend, badge} = m.parts;
  const contentWidth = m.header.w - m.header.padL - m.header.padR;
  const label = `${width} px with ${c.name}`;
  assert.equal(m.split, true, `the header takes the split row at ${label}`);
  assert.equal(m.scrollWidth - m.clientWidth, 0, `no sideways scroll at ${label}`);
  for (const [name, part] of Object.entries(m.parts)) {
    if (part === null) continue;
    assert.ok(part.l >= -0.5 && part.r <= width + 0.5, `${name} stays inside the window at ${label}`);
  }
  const titleCenter = (title.t + title.b) / 2;
  const badgeCenter = (badge.t + badge.b) / 2;
  assert.ok(Math.abs(badgeCenter - titleCenter) <= 16, `the running badge sits on the title line at ${label}`);
  assert.ok(Math.abs(badge.w - LIVE_BADGE_PX) <= 1,
    `the badge is ${badge.w} px, not the live badge's ${LIVE_BADGE_PX} px at ${label}`);
  assert.ok(usage.t > title.b - 1, `the usage cell starts the second row at ${label}`);
  const room = contentWidth - (badge.r - backend.r);
  const cap = Math.min(Math.max(room - SWITCH_AT_CAP_PX, TITLE_FLOOR_PX), TITLE_CAP_PX);
  const expectedTitle = Math.min(m.titleNatural, cap);
  assert.ok(Math.abs(title.w - expectedTitle) <= 1,
    `the title is ${title.w} px, the rule gives ${expectedTitle} px at ${label}`);
  assert.ok(Math.abs(title.w + backend.w - room) <= 1,
    `title ${title.w} + switch ${backend.w} is ${title.w + backend.w}, not the ${room} px the row leaves at ${label}`);
  if (width === SPLIT_RANGE.min) {
    assert.ok(Math.abs(m.header.h - THREE_ROWS_PX) <= 1,
      `the header is ${m.header.h} px tall at ${label}, not three rows`);
  } else if (c.reading === USUAL_READING) {
    assert.ok(Math.abs(m.header.h - TWO_ROWS_PX) <= 1,
      `the usual reading's header is ${m.header.h} px tall at ${label}`);
  } else {
    assert.ok(Math.abs(m.header.h - TWO_ROWS_PX) <= 1 || Math.abs(m.header.h - THREE_ROWS_PX) <= 1,
      `the header is ${m.header.h} px tall at ${label}`);
  }
}

for (const size of HEADER_SPLIT_WINDOWS) {
  for (const c of HEADER_CASES) {
    test(`the session header's split row at ${size.width}x${size.height} with ${c.name}`,
      {timeout: 120000}, async () => {
        const m = await measureHeader({width: size.width, height: size.height, touch: true, title: c.title,
          reading: c.reading, badge: c.badge});
        assertSplitHeader(m, size.width, c);
      });
  }
}

test('the session header at 1024 px matches main\'s header, with the script running', {timeout: 120000}, async () => {
  const withoutScript = await measureHeader({width: 1024, height: 768, withScript: false});
  const withScript = await measureHeader({width: 1024, height: 768, withScript: true});
  assert.equal(withScript.split, false, 'the 1024 px header keeps main\'s arrangement');
  for (const [name, part] of Object.entries(withoutScript.parts)) {
    if (part === null) continue;
    const other = withScript.parts[name];
    for (const key of ['l', 't', 'w', 'h']) {
      assert.ok(Math.abs(part[key] - other[key]) <= 1,
        `${name} ${key} is ${other[key]} px, main's is ${part[key]} px`);
    }
  }
});

test('the session header returns to main\'s arrangement when the window leaves the split range', {timeout: 120000},
  async () => {
    const back = await measureHeader({width: 859, height: 826, touch: true, withScript: true, resizeTo: 1024});
    const main = await measureHeader({width: 1024, height: 768, withScript: false});
    assert.equal(back.split, false, 'the header leaves the split row at 1024 px');
    for (const [name, part] of Object.entries(main.parts)) {
      if (part === null) continue;
      for (const key of ['l', 't', 'w', 'h']) {
        assert.ok(Math.abs(part[key] - back.parts[name][key]) <= 1,
          `${name} ${key} is ${back.parts[name][key]} px after the resize, main's is ${part[key]} px`);
      }
    }
  });

// The Status view's text column: 1562 px at most, centered in the space the sidebar and the panel's padding leave.
// The desktop sizes of dev/window-sizes.json from 1920 px up: 1920 keeps its column, the wider ones reach the cap.
const STATUS_WINDOWS = JSON.parse(fs.readFileSync(new URL('../../dev/window-sizes.json', import.meta.url), 'utf8'))
  .filter((size) => !size.touch && size.width >= 1920);
const STATUS_COLUMN_MAX_PX = 1562;
const STATUS_ROW = `(() => {
  const panel = document.getElementById('status-panel');
  panel.classList.remove('hidden');
  const row = document.createElement('div');
  row.textContent = 'Each waiting item in the Status view carries its own line of text. '.repeat(30);
  panel.append(row);
  const panelBox = panel.getBoundingClientRect();
  const style = getComputedStyle(panel);
  const rowBox = row.getBoundingClientRect();
  return {
    contentLeft: panelBox.left + parseFloat(style.paddingLeft),
    contentRight: panelBox.right - parseFloat(style.paddingRight),
    rowLeft: rowBox.left,
    rowRight: rowBox.right,
    rowWidth: rowBox.width,
  };
})()`;

for (const size of STATUS_WINDOWS) {
  test(`the Status text column is at most ${STATUS_COLUMN_MAX_PX} px and centered at ${size.width} px`,
    {timeout: 120000}, async () => {
      const m = await withSessionPage({width: size.width, height: size.height, usage: {providers: {}}, bound: false,
        mainWidth: size.width - SIDEBAR_PX}, (page) => page.evaluate(STATUS_ROW));
      const contentWidth = m.contentRight - m.contentLeft;
      const column = Math.min(contentWidth, STATUS_COLUMN_MAX_PX);
      assert.ok(Math.abs(m.rowWidth - column) <= 1,
        `the column is ${m.rowWidth} px, not ${column} px, at ${size.width} px`);
      const leftGap = m.rowLeft - m.contentLeft;
      const rightGap = m.contentRight - m.rowRight;
      assert.ok(Math.abs(leftGap - rightGap) <= 1,
        `the column leaves ${leftGap} px left and ${rightGap} px right at ${size.width} px`);
    });
}

// The server-rendered usage strip paints at first paint with its inline stylesheet and summary, so the Status tab
// keeps its y coordinate from first paint through hydration and a load-window click hits Status rather than the strip.
// The summary is the Claude quota bar that the server paints for USAGE's quota: 58% left, and the reset at the clock
// time shown adds 42. Its hover text is left out, as the layout does not depend on it.
const SSR_NEXT_RESET = new Date(Date.now() + 2 * HOUR);
const SSR_CLOCK = SSR_NEXT_RESET.toLocaleTimeString('en-GB', {hour: '2-digit', minute: '2-digit'});
const SSR_SUMMARY = '<div class="flex items-center gap-1.5" data-field="summary">'
  + '<span class="quota-bar" data-field="summary-quota">'
  + '<span class="quota-fill quota-ok" style="width:58%"></span>'
  + '<span class="quota-add" style="left:58%;width:42%"></span>'
  + '<span class="quota-pct">58%</span>'
  + `<span class="quota-at">${SSR_CLOCK}</span></span></div>`;

const SSR_VIEWPORTS = [
  {width: 1920, height: 955, touch: false},
  {width: 411, height: 830, touch: true},
];

for (const {width, height, touch} of SSR_VIEWPORTS) {
  test(`the SSR usage strip keeps Status y unchanged across hydration and takes a load-window click at `
    + `${width}x${height}`, {timeout: 120000}, async () => {
      const {server, served, base, releaseExtUsage} = await startFixtureServer({
        usage: USAGE,
        ssr: {summary: SSR_SUMMARY, json: JSON.stringify(USAGE)},
        holdExtUsage: true,
      });
      try {
        const page = await openPage(chrome.cdp, `${base}/`, {width, height, touch});
        try {
          await until(async () => served.cronModule > 0 && await page.evaluate(
            `document.readyState !== 'loading' && !!document.querySelector('[data-chat-view-option="status"]')`
            + ` && getComputedStyle(document.getElementById('ext-usage-strip')).minHeight === '49px'`,
          ), 'first-paint DOM and usage CSS ready');
          const firstPaint = await page.evaluate(`(() => {
            const status = document.querySelector('[data-chat-view-option="status"]');
            status.classList.remove('hidden');
            const strip = document.getElementById('ext-usage-strip');
            return {
              statusY: status.getBoundingClientRect().y,
              stripHeight: strip.getBoundingClientRect().height,
              stripHidden: strip.classList.contains('hidden'),
              stripCollapsed: strip.classList.contains('collapsed'),
              hasInitial: !!document.getElementById('ext-usage-initial'),
            };
          })()`);
          assert.equal(firstPaint.stripHidden, false, 'the SSR strip is visible at first paint');
          assert.equal(firstPaint.stripCollapsed, true, 'the SSR strip starts collapsed');
          assert.equal(firstPaint.hasInitial, true, 'the SSR payload is inlined');
          assert.equal(served.extUsage, 0, 'ext_usage fetch is still held back during the load window');

          await pointerClick(page, '[data-chat-view-option="status"]', {touch});
          const clicked = await page.evaluate(`(() => ({
            pressed: document.querySelector('[data-chat-view-option="status"]').getAttribute('aria-pressed'),
            stripCollapsed: document.getElementById('ext-usage-strip').classList.contains('collapsed'),
          }))()`);
          assert.equal(clicked.pressed, 'true', 'load-window click hit Status instead of the usage strip');
          assert.equal(clicked.stripCollapsed, true, 'load-window click did not expand the usage strip');

          releaseExtUsage();
          await until(() => served.extUsage > 0, 'the /api/ext-usage fetch to resolve');
          await until(() => page.evaluate(`!!document.querySelector('#ext-usage-strip [data-key]')`),
            'ext_usage.js hydration to render detail rows');
          const hydrated = await page.evaluate(`(() => ({
            statusY: document.querySelector('[data-chat-view-option="status"]').getBoundingClientRect().y,
            stripHeight: document.getElementById('ext-usage-strip').getBoundingClientRect().height,
          }))()`);
          assert.equal(hydrated.statusY, firstPaint.statusY,
            `Status y shifted from ${firstPaint.statusY} to ${hydrated.statusY} at ${width}x${height}`);
          assert.equal(hydrated.stripHeight, firstPaint.stripHeight,
            `strip height shifted from ${firstPaint.stripHeight} to ${hydrated.stripHeight} at ${width}x${height}`);
        } finally {
          await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
        }
      } finally {
        server.close();
      }
    });
}

