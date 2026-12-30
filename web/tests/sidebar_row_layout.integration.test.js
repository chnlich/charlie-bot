// ---------------------------------------------------------------------------
// Sidebar row layout in a headless Chrome. The rows are the list groups.js paints (the harness the tree tests use),
// set under the page's styles.css and tailwind.css at a sidebar width. The tree marker and the child count stay left
// of the title, in a lead slot that every row keeps, empty or not. So in one tree level the first thing on the title
// line (the first status mark, or the title) and the start of the second line sit at one x. Each status mark sits on
// the title line right before its name, on the line's middle, and the name truncates before any mark does. Every row is
// one 44 px row, scheduled and pool rows included: each second line holds its date and label on one line. The phone
// drawer's width and its close control are measured on the sidebar's head: the logo row over the New Session row.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. launchChrome throws when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const vm = require('node:vm');
const {after, before, test} = require('node:test');

const {buildSidebarIndicatorContext, loadCronPackage, makeSessionMeta, paintListReply}
  = require('./session_context_stub');
const {loadGroupsWithCron} = require('./sidebar_groups_context_stub');
const {openPage, until} = require('./session_page_fixture');
const {launchChrome, stopChrome} = require('./lib/browser_driver');
const {readPackageStatic} = require('./lib/static_sources');

const WEB_DIR = path.join(__dirname, '..');
const STYLES = fs.readFileSync(path.join(WEB_DIR, 'static', 'css', 'styles.css'), 'utf8');
const TAILWIND = fs.readFileSync(path.join(WEB_DIR, 'static', 'css', 'tailwind.css'), 'utf8');
const LINE_FIT_JS = fs.readFileSync(path.join(WEB_DIR, 'static', 'js', 'sidebar', 'line-fit.js'), 'utf8');
const INDEX_HTML = fs.readFileSync(path.join(WEB_DIR, 'templates', 'index.html'), 'utf8');
const APP_JS = fs.readFileSync(path.join(WEB_DIR, 'static', 'js', 'app.js'), 'utf8');

// The sidebar widths the page takes: the default 320 px, and the 593 px width of the 1432 px window in the review.
const SIDEBAR_WIDTHS = [320, 593];
// A mark's middle may sit this far from the title line's middle.
const MARK_MID_TOLERANCE_PX = 3;
// The title line's gap between the marks and the name: a mark ends at most this far before the name starts.
const MARK_NAME_GAP_PX = 8;

const UPDATED = '2026-04-02T10:00:00Z';
const session = (id, overrides = {}) =>
  makeSessionMeta(id, {group: 'Work', profile: 'manager', updated_at: UPDATED, ...overrides});

// One parent with two child tasks, so it leads with a chevron and a count. A plain row leads with the inert slot. An
// unread row has a dot and a long name. The parent carries two marks: an unread dot and a pending bell.
function sidebarRows() {
  return [
    session('parent', {
      name: 'Parent with subtasks', has_unread: true, has_pending_trigger: true, pending_trigger_count: 1,
    }),
    session('child-a', {task_parent_id: 'parent', name: 'Child task a'}),
    session('child-b', {task_parent_id: 'parent', name: 'Child task b'}),
    session('plain', {name: 'Plain session'}),
    session('long', {name: 'A session name too long for a sidebar this narrow to hold in full', has_unread: true}),
  ];
}

// The flat search paint's results: a worker leaf leads with its icon, and the other rows' leads are empty.
function searchRows() {
  return [
    session('worker-leaf', {name: 'Worker leaf task', profile: 'worker'}),
    session('plain', {name: 'Plain session'}),
    session('unread', {name: 'Unread session', has_unread: true}),
  ];
}

// The list as groups.js paints it, in the page's sidebar column. The page's own order holds: styles.css inline, then
// tailwind.css, so the utility `hidden` wins over the icon rule that sets `display: inline-block`.
function listPage(listHtml, width) {
  return `<!doctype html>
<html lang="en" class="dark"><head><meta charset="utf-8">
<style>${STYLES}</style>
<style>${TAILWIND}</style></head>
<body class="bg-slate-900 text-slate-100">
<div style="width: ${width}px"><nav id="session-list" class="p-2 space-y-1">${listHtml}</nav></div>
<script>${LINE_FIT_JS}</script>
</body></html>`;
}

function newSessionRowMarkup() {
  const start = INDEX_HTML.indexOf('<!-- New session -->');
  const end = INDEX_HTML.indexOf('<!-- Sidebar view pills', start);
  if (start < 0 || end < 0) throw new Error('index.html has no complete New Session row');
  return INDEX_HTML.slice(start, end)
    .replace(/\{\{\s*icon\('add',\s*16,\s*'flex-shrink-0'\)\s*\}\}/,
      '<span class="flex-shrink-0" style="width:16px;height:16px"></span>')
    .replace(/\{% if picker_entries %\}/, '')
    .replace(/\{% for entry in picker_entries %\}[\s\S]*?\{% endfor %\}/,
      '<option value="human-communication">Human communication</option>')
    .replace(/\{% endif %\}/, '');
}

// index.html's logo row with its Jinja tags resolved. The drawer's close control is the row's second child.
function logoRowMarkup() {
  const start = INDEX_HTML.indexOf('<!-- Logo. ');
  const end = INDEX_HTML.indexOf('<!-- New session -->', start);
  if (start < 0 || end < 0) throw new Error('index.html has no complete logo row');
  return INDEX_HTML.slice(start, end)
    .replace(/\{\{\s*icon\('close',\s*20,\s*'text-slate-400'\)\s*\}\}/,
      '<span style="display:inline-block;width:20px;height:20px"></span>')
    .replace(/\{% if version %\}/, '')
    .replace(/\{\{ version \}\}/, '0.0.0')
    .replace(/\{% endif %\}/, '');
}

// The sidebar's head as index.html places it, the logo row over the New Session row, in an aside of one width. The
// viewport tag is prologue.html's: an emulated phone without it lays the page out at 980 px, not at its width.
function sidebarHeadPage(sidebarWidth, mobile) {
  const mobileClass = mobile ? ' open' : '';
  return '<!doctype html><html lang="en" class="dark"><head><meta charset="utf-8">'
    + '<meta name="viewport" content="width=device-width, initial-scale=1.0">'
    + '<style>' + STYLES + '</style><style>' + TAILWIND + '</style></head>'
    + '<body class="bg-slate-900 text-slate-100">'
    + '<aside id="sidebar" class="flex-shrink-0 bg-slate-850 border-r border-slate-700 flex flex-col'
    + mobileClass + '" style="width:' + sidebarWidth + 'px">' + logoRowMarkup() + newSessionRowMarkup()
    + '</aside></body></html>';
}

// Serves `html` at one viewport, runs the script `measure` in the loaded page and returns its result.
async function measureSidebarHead(html, viewportWidth, measure) {
  const server = http.createServer((req, res) => {
    res.writeHead(200, {'content-type': 'text/html; charset=utf-8'});
    res.end(html);
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  try {
    const page = await openPage(chrome.cdp, 'http://127.0.0.1:' + server.address().port + '/',
      {width: viewportWidth, height: 900});
    try {
      await until(async () => (await page.evaluate('document.readyState')) === 'complete', 'the sidebar head');
      return await page.evaluate(measure);
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
    }
  } finally {
    server.close();
  }
}

const NEW_SESSION_MEASURE = '(() => {'
  + 'const button = document.getElementById("new-session-btn");'
  + 'const labelSpan = button.querySelector("span.truncate");'
  + 'const sessionWord = labelSpan.querySelector(".new-session-word");'
  + 'const select = document.getElementById("new-session-backend");'
  + 'const row = button.parentElement.parentElement;'
  + 'const style = getComputedStyle(select);'
  + 'const box = select.getBoundingClientRect();'
  + 'const canvas = document.createElement("canvas").getContext("2d");'
  + 'canvas.font = style.font;'
  + 'const label = select.options[select.selectedIndex].text;'
  + 'const labelWidth = canvas.measureText(label).width;'
  + 'const textRoom = box.width - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight)'
  + ' - parseFloat(style.borderLeftWidth) - parseFloat(style.borderRightWidth) - 18;'
  + 'const buttonText = labelSpan.textContent.replace(/\\s+/g," ").trim();'
  + 'const visibleButtonText = sessionWord && getComputedStyle(sessionWord).display === "none"'
  + ' ? labelSpan.childNodes[0].textContent.trim() : buttonText;'
  + 'return {buttonText:visibleButtonText,buttonTitle:button.title,'
  + 'selectLabel:label,labelWidth,textRoom,containerType:getComputedStyle(row).containerType,'
  + 'buttonWidth:button.getBoundingClientRect().width,selectWidth:box.width};'
  + '})()';

function measureNewSessionRow({viewportWidth, sidebarWidth, mobile}) {
  return measureSidebarHead(sidebarHeadPage(sidebarWidth, mobile), viewportWidth, NEW_SESSION_MEASURE);
}

// Each visible row: its title's left edge and line, the lead's marker and count boxes, and each status mark's box.
// A status mark is a shown child of the row's marks box. The lead keeps the tree marker, the count and a worker's glyph.
const MEASURE_ROWS = `(() => {
  const rect = (el) => el.getBoundingClientRect();
  const shown = (el) => getComputedStyle(el).display !== 'none' && rect(el).width > 0;
  const isLeadKeep = (el) => el.matches('[data-tree-toggle], [data-tree-child-count], svg.cb-icon');
  return [...document.querySelectorAll('#session-list .session-row')]
    .filter((row) => row.getClientRects().length > 0)
    .map((row) => {
      const lead = row.querySelector(':scope > .session-lead');
      const title = rect(row.querySelector('.session-name'));
      const leadKeep = [...lead.children].filter((el) => isLeadKeep(el) && shown(el)).map(rect);
      const marks = [...row.querySelectorAll('.session-marks > *')]
        .filter((el) => shown(el))
        .map((el) => {
          const b = rect(el);
          return {left: b.left, right: b.right, mid: b.top + b.height / 2};
        });
      return {
        id: row.id,
        titleX: title.left,
        titleMid: title.top + title.height / 2,
        leadKeepRight: leadKeep.map((b) => b.right),
        marks,
      };
    });
})()`;

let profileDir = null;
let chrome = null;
before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'sidebar-row-chrome-'));
  chrome = await launchChrome(profileDir, '1280,900');
});
after(() => {
  if (chrome) stopChrome(chrome);
  fs.rmSync(profileDir, {recursive: true, force: true});
});

// The list groups.js paints for `rows` under `filter`, as markup.
function paintedList(rows, filter) {
  const {context, nav} = buildSidebarIndicatorContext(rows.map((row) => row.id));
  paintListReply(context, rows, filter);
  return nav.innerHTML;
}

// `listHtml` in the page's sidebar column at one sidebar width. `measure` runs in that page and its result returns.
async function measureList(listHtml, width, measure, viewport = width + 40) {
  const server = http.createServer((req, res) => {
    res.writeHead(200, {'content-type': 'text/html; charset=utf-8'});
    res.end(listPage(listHtml, width));
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  try {
    const page = await openPage(chrome.cdp, `http://127.0.0.1:${server.address().port}/`,
      {width: viewport, height: 900});
    try {
      await until(async () => (await page.evaluate('document.readyState')) === 'complete', 'the sidebar page');
      return await page.evaluate(measure);
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
    }
  } finally {
    server.close();
  }
}

// The list the sidebar paints for `rows` under `filter`, measured at one sidebar width.
function measureRows(width, rows = sidebarRows(), filter = 'all') {
  return measureList(paintedList(rows, filter), width, MEASURE_ROWS);
}

for (const width of SIDEBAR_WIDTHS) {
  test(`every row without a status mark starts its title at one x at a ${width} px sidebar`,
    {timeout: 120000}, async () => {
      const rows = await measureRows(width);
      assert.equal(rows.length, 3, 'the three root rows paint; the children sit collapsed under the parent');
      const bare = rows.filter((row) => row.marks.length === 0);
      assert.ok(bare.length >= 1, 'the plain row paints without marks');
      const xs = new Set(bare.map((row) => Math.round(row.titleX)));
      assert.equal(xs.size, 1, `title x differs by bare row: ${bare.map((row) => `${row.id}=${row.titleX}`).join(', ')}`);
      for (const row of rows.filter((r) => r.marks.length > 0)) {
        assert.ok(row.titleX > bare[0].titleX,
          `${row.id}: its name starts at ${row.titleX}, not after its marks past ${bare[0].titleX}`);
      }
    });

  test(`a search result with no status mark starts its title at one x at a ${width} px sidebar`,
    {timeout: 120000}, async () => {
      const rows = await measureRows(width, searchRows(), 'search');
      assert.equal(rows.length, searchRows().length, 'every search result paints');
      const bare = rows.filter((row) => row.marks.length === 0);
      assert.ok(bare.length >= 2, 'the worker leaf and the plain session paint without marks');
      const xs = new Set(bare.map((row) => Math.round(row.titleX)));
      assert.equal(xs.size, 1,
        `search title x differs by bare row: ${bare.map((row) => `${row.id}=${row.titleX}`).join(', ')}`);
    });

  test(`the tree marker and count stay left of every title at a ${width} px sidebar`, {timeout: 120000}, async () => {
    const rows = await measureRows(width);
    const parent = rows.find((row) => row.id === 'session-parent');
    assert.ok(parent, 'the parent row paints');
    assert.ok(parent.leadKeepRight.length >= 2, 'the parent leads with its chevron and count');
    for (const row of rows) {
      for (const right of row.leadKeepRight) {
        assert.ok(right <= row.titleX + 1, `${row.id}: a lead mark ends at ${right}, past its title at ${row.titleX}`);
      }
    }
  });

  test(`each status mark sits right before its name, on the name's line, at a ${width} px sidebar`,
    {timeout: 120000}, async () => {
      const rows = await measureRows(width);
      const parent = rows.find((row) => row.id === 'session-parent');
      assert.ok(parent.marks.length >= 2, `the parent carries its unread dot and bell (${parent.marks.length} marks)`);
      for (const row of rows.filter((r) => r.marks.length > 0)) {
        for (const mark of row.marks) {
          assert.ok(mark.right <= row.titleX + 1,
            `${row.id}: a mark ends at x ${mark.right}, past its name's start at ${row.titleX}`);
          assert.ok(Math.abs(mark.mid - row.titleMid) <= MARK_MID_TOLERANCE_PX,
            `${row.id}: a mark's middle is ${mark.mid} px, off its title line's ${row.titleMid} px`);
        }
        // The marks run in order before the name; the last one sits next to the name.
        const lastRight = Math.max(...row.marks.map((mark) => mark.right));
        assert.ok(row.titleX - lastRight <= MARK_NAME_GAP_PX,
          `${row.id}: the last mark ends ${row.titleX - lastRight} px before its name, over ${MARK_NAME_GAP_PX} px`);
      }
    });
}

// Three row shapes: a row with a tree chevron and two marks, a leaf with the same two marks and no chevron, and a bare
// leaf with neither. The chevron row's child sits collapsed under it.
function leadShapeRows() {
  return [
    session('chevron', {name: 'Chevron row', has_unread: true, has_pending_trigger: true, pending_trigger_count: 1}),
    session('chevron-child', {task_parent_id: 'chevron', name: 'Chevron child'}),
    session('leaf', {
      name: 'Leaf row with marks', has_unread: true, has_pending_trigger: true, pending_trigger_count: 1,
    }),
    session('bare', {name: 'Bare row'}),
  ];
}

for (const width of SIDEBAR_WIDTHS) {
  test(`a leaf row with marks and no chevron lines its marks and name up with a chevron row at a ${width} px sidebar`,
    {timeout: 120000}, async () => {
      const rows = await measureRows(width, leadShapeRows());
      const byId = Object.fromEntries(rows.map((row) => [row.id, row]));
      const chevron = byId['session-chevron'];
      const leaf = byId['session-leaf'];
      const bare = byId['session-bare'];
      assert.ok(chevron && leaf && bare, 'all three row shapes paint');
      assert.equal(chevron.marks.length, 2, 'the chevron row carries its two marks');
      assert.equal(leaf.marks.length, 2, 'the leaf row carries its two marks');
      assert.equal(bare.marks.length, 0, 'the bare row carries no mark');
      assert.ok(chevron.leadKeepRight.length >= 1, 'the chevron row leads with its tree marker');
      assert.equal(leaf.leadKeepRight.length, 0, 'the leaf row leads with nothing');
      assert.ok(Math.abs(chevron.marks[0].left - leaf.marks[0].left) <= 2,
        `first mark: chevron row at ${chevron.marks[0].left}, leaf row at ${leaf.marks[0].left}`);
      assert.ok(Math.abs(chevron.titleX - leaf.titleX) <= 2,
        `title x: chevron row at ${chevron.titleX}, leaf row at ${leaf.titleX}`);
      assert.ok(Math.abs(bare.titleX - leaf.marks[0].left) <= 2,
        `the bare row's title at ${bare.titleX} and the leaf's first mark at ${leaf.marks[0].left} differ`);
    });
}

// The unread row gets five 18 px marks more than its own. Beside its 8 px dot they leave the 320 px sidebar's name
// less room than the name's text, so the name truncates, and every mark keeps its place before the name on the line.
const CROWDED_ROW_MEASURE = `(() => {
  const row = document.getElementById('session-long');
  const marks = row.querySelector('.session-marks');
  for (let i = 0; i < 5; i++) {
    const mark = document.createElement('span');
    mark.style.cssText = 'display:inline-block;flex-shrink:0;width:18px;height:18px';
    marks.appendChild(mark);
  }
  const name = row.querySelector('.session-name');
  const nameBox = name.getBoundingClientRect();
  const markBox = marks.getBoundingClientRect();
  return {
    nameLeft: nameBox.left,
    nameWidth: nameBox.width,
    nameMid: nameBox.top + nameBox.height / 2,
    marksRight: markBox.right,
    marksMid: markBox.top + markBox.height / 2,
    truncated: name.scrollWidth > name.clientWidth,
    textOverflow: getComputedStyle(name).textOverflow,
  };
})()`;

test('a row whose marks crowd its title line keeps them before its name and truncates the name',
  {timeout: 120000}, async () => {
    const m = await measureList(paintedList(sidebarRows(), 'all'), 320, CROWDED_ROW_MEASURE);
    assert.ok(m.marksRight <= m.nameLeft + 1,
      `the marks end at x ${m.marksRight}, past the name's start at ${m.nameLeft}`);
    assert.ok(Math.abs(m.marksMid - m.nameMid) <= MARK_MID_TOLERANCE_PX,
      `the marks' middle is ${m.marksMid} px, off the name's ${m.nameMid} px`);
    assert.ok(m.truncated && m.textOverflow === 'ellipsis',
      `the name is not cut with an ellipsis: truncated ${m.truncated}, text-overflow ${m.textOverflow}`);
    assert.ok(m.nameWidth > 0, 'the name keeps some width beside the marks');
  });

// A title badge after the name, as the Threads paint adds one. The plain row has no marks, so the badge's line is the
// name's line alone, at the 189 px title line a 297 px sidebar leaves.
const TITLE_BADGE_MEASURE = `(() => {
  const row = document.getElementById('session-plain');
  const name = row.querySelector('.session-name');
  const badge = document.createElement('span');
  badge.style.cssText = 'display:inline-block;flex-shrink:0;width:47px;height:16px';
  name.after(badge);
  const nameBox = name.getBoundingClientRect();
  return {nameBottom: nameBox.bottom, badgeTop: badge.getBoundingClientRect().top};
})()`;

test('a title badge stays on its name line at a phone-width title line', {timeout: 120000}, async () => {
  const m = await measureList(paintedList(sidebarRows(), 'all'), 297, TITLE_BADGE_MEASURE);
  assert.ok(m.badgeTop < m.nameBottom - 1,
    `the badge starts at ${m.badgeTop}, below the name's line that ends at ${m.nameBottom}`);
});

// A scheduled row for each Last status the sidebar colours, and a pool-bound row: the rows whose second line holds the
// most text. Every row's box is one row high whichever of these lines it carries.
const LAST_STATUSES = ['running', 'success', 'skipped', 'delivered'];

function scheduledRowHtml(lastRunStatus) {
  const context = loadGroupsWithCron();
  const scheduleTask = `backup-${lastRunStatus}`;
  return context.Sidebar.renderSessionItem({
    id: `cron-${lastRunStatus}`,
    name: 'backup and restore',
    updated_at: UPDATED,
    backend: 'claude-opus-5',
    schedule_task: scheduleTask,
    schedule_cron: '0 13,15,17,19 * * *',
    schedule_timezone: 'UTC',
    schedule_enabled: true,
    schedule_next_run: '2026-11-29T13:00:00Z',
    task_schedule_slots: {[scheduleTask]: {last_run_status: lastRunStatus, last_scheduled_run: '2026-11-28T13:00:00Z'}},
  }, 'all');
}

function poolRowHtml() {
  return loadGroupsWithCron().Sidebar.renderSessionItem({
    id: 'pool-row',
    name: 'Pool-bound session',
    updated_at: UPDATED,
    backend: 'cheap',
    pool_member: 'codex-gpt-luna',
    native_model: 'gpt-6-luna',
  }, 'all');
}

// Each shown session row's box height, and its id, in the page's list. A folded child has no box, so it is skipped.
const MEASURE_ROW_HEIGHTS = `(() => [...document.querySelectorAll('#session-list a.session-row')]
  .filter((el) => el.getClientRects().length > 0)
  .map((el) => ({id: el.id, height: el.getBoundingClientRect().height})))()`;

const ROW_HEIGHT_PX = 44;

const NEW_SESSION_ROW_CASES = [
  {name: '1536 px default sidebar', viewportWidth: 1536, sidebarWidth: 320, mobile: false},
  {name: '1400 px default sidebar', viewportWidth: 1400, sidebarWidth: 320, mobile: false},
  {name: '390 px phone drawer', viewportWidth: 390, sidebarWidth: 390, mobile: true},
  {name: '593 px sidebar', viewportWidth: 1432, sidebarWidth: 593, mobile: false},
];

for (const rowCase of NEW_SESSION_ROW_CASES) {
  test('the New Session row keeps both labels readable in the ' + rowCase.name, {timeout: 120000}, async () => {
    const m = await measureNewSessionRow(rowCase);
    assert.equal(m.buttonTitle, 'New Session');
    assert.equal(m.selectLabel, 'Human communication');
    assert.equal(m.containerType, 'inline-size', 'the row provides its width to the container query');
    assert.ok(m.labelWidth <= m.textRoom,
      'the ' + m.labelWidth + ' px backend label needs more than the select\'s ' + m.textRoom + ' px text room');
    assert.equal(m.buttonText, rowCase.sidebarWidth === 320 ? 'New' : 'New Session');
  });
}

// The phone drawer's geometry: the panel's left edge and width, and the close control's box beside the logo title.
const DRAWER_MEASURE = `(() => {
  const box = (el) => el.getBoundingClientRect();
  const panel = box(document.getElementById('sidebar'));
  const row = box(document.getElementById('sidebar-brand'));
  const title = box(document.querySelector('#sidebar-brand h1'));
  const close = document.getElementById('sidebar-close');
  const control = box(close);
  return {
    panelLeft: panel.left,
    panelWidth: panel.width,
    // A flex item's computed display is blockified (inline-flex reads as flex), so the rendered boxes say whether it shows.
    closeShown: close.getClientRects().length > 0,
    closeLabel: close.getAttribute('aria-label'),
    closeWidth: control.width,
    closeHeight: control.height,
    closeAfterTitle: control.left >= title.right,
    closeInset: row.right - control.right,
    closeMidOffset: (control.top + control.height / 2) - (title.top + title.height / 2),
    rowHeight: row.height,
  };
})()`;

// At 768 px and below the open drawer is as wide as the window, and its close control (the menu button's 36 px box)
// sits at the logo row's right end on the title's line.
for (const viewportWidth of [390, 411, 707, 768]) {
  test(`the open drawer spans the ${viewportWidth} px window and shows its close control at the logo row's end`,
    {timeout: 120000}, async () => {
      const m = await measureSidebarHead(sidebarHeadPage(320, true), viewportWidth, DRAWER_MEASURE);
      assert.equal(m.panelLeft, 0, 'the panel starts at the window\'s left edge');
      assert.equal(m.panelWidth, viewportWidth, 'the panel is as wide as the window');
      assert.equal(m.closeShown, true, 'the close control shows');
      assert.equal(m.closeLabel, 'Close menu', 'the close control has an accessible label');
      assert.equal(m.closeWidth, 36, 'the close control is 36 px wide');
      assert.equal(m.closeHeight, 36, 'the close control is 36 px tall');
      assert.equal(m.closeAfterTitle, true, 'the close control does not overlap the title');
      assert.ok(m.closeInset >= 0 && m.closeInset <= 16,
        `the close control ends ${m.closeInset} px short of the row's right edge`);
      assert.ok(Math.abs(m.closeMidOffset) <= 1,
        `the close control's middle is ${m.closeMidOffset} px off the title's middle`);
    });
}

// From 769 px the drawer keeps its 320 px desktop width and shows no close control, and the logo row keeps the height
// it has at 768 px.
test('the sidebar keeps its 320 px width at 769 px with no close control, and the logo row keeps its height',
  {timeout: 120000}, async () => {
    const desktop = await measureSidebarHead(sidebarHeadPage(320, false), 769, DRAWER_MEASURE);
    assert.equal(desktop.panelWidth, 320, 'the desktop sidebar keeps its width');
    assert.equal(desktop.closeShown, false, 'the close control stays hidden');
    const phone = await measureSidebarHead(sidebarHeadPage(320, true), 768, DRAWER_MEASURE);
    assert.equal(phone.rowHeight, desktop.rowHeight, 'the logo row is as tall at 768 px as at 769 px');
  });

// index.html's header menu button and the drawer's overlay, with the icon call resolved to a box of its size, and the
// two drawer functions of app.js. A click on either control then runs the page's own handlers.
function drawerPage() {
  const start = APP_JS.indexOf('function closeMobileSidebar() {');
  const end = APP_JS.indexOf("// A phone's sidebar is a drawer over the chat", start);
  if (start < 0 || end < 0) throw new Error('app.js has no complete drawer function pair');
  const menuStart = INDEX_HTML.indexOf('<button class="hamburger-btn');
  if (menuStart < 0) throw new Error('index.html has no menu button');
  const menuEnd = INDEX_HTML.indexOf('</button>', menuStart) + '</button>'.length;
  const menu = INDEX_HTML.slice(menuStart, menuEnd)
    .replace(/\{\{\s*icon\('menu',\s*20,\s*'text-slate-400'\)\s*\}\}/,
      () => '<span style="display:inline-block;width:20px;height:20px"></span>');
  const overlay = '<div id="sidebar-overlay" class="sidebar-overlay" onclick="toggleMobileSidebar()"></div>';
  const script = '<script>' + APP_JS.slice(start, end) + '</script>';
  return sidebarHeadPage(320, false)
    .replace('<body class="bg-slate-900 text-slate-100">', () => '<body class="bg-slate-900 text-slate-100">' + menu + overlay)
    .replace('</body></html>', () => script + '</body></html>');
}

// Taps the menu button, then the ✕, then the menu button again, and records the drawer after each tap. A page marker
// set before the taps shows whether a tap reloaded the document, and the URL shows whether a tap navigated.
const DRAWER_TAPS = `(() => {
  const sidebar = document.getElementById('sidebar');
  const overlay = document.getElementById('sidebar-overlay');
  const menu = document.querySelector('.hamburger-btn');
  const close = document.getElementById('sidebar-close');
  const state = () => ({
    open: sidebar.classList.contains('open'),
    overlayActive: overlay.classList.contains('active'),
    panelWidth: sidebar.getBoundingClientRect().width,
    href: location.href,
    marker: window.__pageMarker,
  });
  window.__pageMarker = 'kept';
  const steps = {initial: state()};
  menu.click();
  steps.menuOpened = state();
  close.click();
  steps.closed = state();
  menu.click();
  steps.reopened = state();
  return steps;
})()`;

test('at a phone width the ✕ closes the drawer in the same document and the menu button reopens it',
  {timeout: 120000}, async () => {
    const steps = await measureSidebarHead(drawerPage(), 411, DRAWER_TAPS);
    assert.equal(steps.initial.open, false, 'the drawer starts closed');
    assert.equal(steps.menuOpened.open, true, 'the menu button opens the drawer');
    assert.equal(steps.menuOpened.overlayActive, true, 'the menu button shows the overlay');
    assert.equal(steps.menuOpened.panelWidth, 411, 'the open drawer is as wide as the window');
    assert.equal(steps.closed.open, false, 'the ✕ closes the drawer');
    assert.equal(steps.closed.overlayActive, false, 'the ✕ removes the overlay');
    assert.equal(steps.reopened.open, true, 'the menu button reopens the drawer');
    for (const step of Object.values(steps)) {
      assert.equal(step.marker, 'kept', 'no tap reloads the page');
      assert.equal(step.href, steps.initial.href, 'no tap navigates away from the page');
    }
  });

for (const width of SIDEBAR_WIDTHS) {
  test(`every session row is ${ROW_HEIGHT_PX} px tall, scheduled and pool rows included, at a ${width} px sidebar`,
    {timeout: 120000}, async () => {
      const listHtml = paintedList(sidebarRows(), 'all')
        + LAST_STATUSES.map(scheduledRowHtml).join('') + poolRowHtml();
      const rows = await measureList(listHtml, width, MEASURE_ROW_HEIGHTS);
      assert.ok(rows.length > LAST_STATUSES.length, 'the scheduled and pool rows paint');
      for (const row of rows) {
        assert.equal(row.height, ROW_HEIGHT_PX, `${row.id} is ${row.height} px tall`);
      }
    });
}

// Rows of one root level that differ in what they show before the name: nothing, a mark, a chevron with marks, a
// schedule, and a pool label; the parent's two children are a level of their own.
function alignmentRows(filter) {
  const marked = {has_unread: true, has_pending_trigger: true, pending_trigger_count: 1};
  const rows = [
    session('parent', {name: 'Parent with subtasks', ...marked}),
    session('child-marked', {task_parent_id: 'parent', name: 'Child with a mark', has_unread: true}),
    session('child-plain', {task_parent_id: 'parent', name: 'Child without marks'}),
    session('unmarked', {name: 'Unmarked session'}),
    session('marked', {name: 'Marked session', has_unread: true}),
    session('scheduled', {
      name: 'nightly report', backend: 'claude-opus-5', schedule_task: 'nightly', schedule_cron: '0 9 * * *',
      schedule_timezone: 'UTC', schedule_enabled: true, schedule_next_run: '2026-11-29T13:00:00Z',
    }),
    session('pool', {name: 'Pool-bound session', backend: 'cheap', pool_member: 'codex-gpt-luna'}),
  ];
  return filter === 'archived' ? rows.map((row) => ({...row, status: 'archived'})) : rows;
}

// The list groups.js paints with the cron package loaded, as the page has it.
function paintedCronList(rows, filter, prepare = () => {}) {
  const {context, nav} = buildSidebarIndicatorContext(rows.map((row) => row.id));
  loadCronPackage(context);
  prepare(context);
  paintListReply(context, rows, filter);
  return nav.innerHTML;
}

// Each row's tree level, the x of the first thing on its title line, and the x where its second line starts. The
// collapsed subtrees open first, so child levels measure too.
const MEASURE_STARTS = `(() => {
  document.querySelectorAll('.tree-children').forEach((el) => el.classList.remove('hidden'));
  return [...document.querySelectorAll('#session-list .session-row')].map((row) => {
    const shownMarks = [...row.querySelectorAll('.session-marks > *')]
      .filter((el) => el.getBoundingClientRect().width > 0);
    const first = shownMarks[0] || row.querySelector('.session-name');
    const line = row.querySelector('.session-row-name').children[1];
    return {
      id: row.id,
      level: row.closest('.tree-children')?.dataset.treeChildren || 'root',
      firstX: first.getBoundingClientRect().left,
      secondX: [...line.querySelectorAll('*')].map((el) => el.getBoundingClientRect()).find((box) => box.width > 0).left,
      height: row.getBoundingClientRect().height,
    };
  });
})()`;

const ALIGNMENT_SHAPES = [
  {name: '320 px sidebar', width: 320, viewport: 1280},
  {name: '593 px sidebar', width: 593, viewport: 1280},
  {name: '411 px phone drawer', width: 411, viewport: 411},
];

for (const shape of ALIGNMENT_SHAPES) {
  for (const filter of ['all', 'search', 'archived']) {
    test(`both lines of every row start at one x per level in the ${filter} paint at a ${shape.name}`,
      {timeout: 120000}, async () => {
        const rows = await measureList(paintedCronList(alignmentRows(filter), filter), shape.width, MEASURE_STARTS,
          shape.viewport);
        assert.equal(rows.length, alignmentRows(filter).length, 'every row paints');
        for (const level of new Set(rows.map((row) => row.level))) {
          const inLevel = rows.filter((row) => row.level === level);
          const xs = inLevel.flatMap((row) => [row.firstX, row.secondX]);
          assert.ok(Math.max(...xs) - Math.min(...xs) <= 0.5,
            `level ${level}: ${inLevel.map((row) => `${row.id}=${row.firstX}/${row.secondX}`).join(', ')}`);
        }
        for (const row of rows) assert.equal(row.height, ROW_HEIGHT_PX, `${row.id} is ${row.height} px tall`);
      });
  }
}

// One pool row's label parts on its line: each part's shown and full text width.
const MEASURE_POOL_PARTS = `(() => {
  const widths = (name) => {
    const el = document.querySelector('.session-backend-' + name);
    return {shown: el.clientWidth, full: el.scrollWidth};
  };
  return {
    pool: widths('pool'),
    arrow: widths('arrow'),
    member: widths('member'),
    height: document.querySelector('.session-row').getBoundingClientRect().height,
  };
})()`;

function poolPartsList(poolName, memberName) {
  return paintedCronList([session('pool', {backend: 'cheap', pool_member: 'member'})], 'all', (context) => {
    context.relativeTime = () => 'Dec 20, 12:12 PM';
    context.BACKEND_POOLS = [{id: 'cheap', label: poolName}];
    context.BACKEND_LABELS = {cheap: {
      '': [poolName, poolName], member: [`${poolName} → ${memberName}`, `${poolName} → ${memberName}`],
    }};
  });
}

test('a 320 px pool row cuts the pool name and keeps the model name whole', {timeout: 120000}, async () => {
  // The model name is short so that the pool name keeps far more than the width under which line-fit.js drops it, in
  // any font the browser picks: the caller's locale changes that pick.
  const m = await measureList(poolPartsList('Cheap manager for long running work', 'SWE-2.1'), 320,
    MEASURE_POOL_PARTS);
  assert.ok(m.pool.full > m.pool.shown, `the pool name is whole: ${JSON.stringify(m.pool)}`);
  assert.ok(m.member.full <= m.member.shown, `the model name is cut: ${JSON.stringify(m.member)}`);
  assert.ok(m.arrow.full <= m.arrow.shown, `the arrow is cut before the pool name is gone: ${JSON.stringify(m.arrow)}`);
  assert.equal(m.height, ROW_HEIGHT_PX);
});

test('a 320 px pool row cuts a model name that alone is wider than the line', {timeout: 120000}, async () => {
  const m = await measureList(poolPartsList('Cheap manager', 'A model name that no 320 px sidebar line can hold'), 320,
    MEASURE_POOL_PARTS);
  assert.equal(m.pool.shown, 0, 'the pool name has given way');
  assert.equal(m.arrow.shown, 0, 'the arrow has gone with the pool name');
  assert.ok(m.member.full > m.member.shown, `the model name is whole: ${JSON.stringify(m.member)}`);
  assert.equal(m.height, ROW_HEIGHT_PX);
});

// The mouse layout, in a browser of its own: the headless shell matches the touch rules (hover: none), which hide the
// clock, so these settings give it a fine pointer that hovers.
const MOUSE_SETTINGS = '--blink-settings=primaryPointerType=4,availablePointerTypes=4,'
  + 'primaryHoverType=2,availableHoverTypes=2';
const POOL_NAMES = {short: 'Cheap', long: 'Human communication'};
const MEMBERS = {long: 'SWE-2 Flash Max', low: 'Codex GPT Astra Low', short: 'Opus'};

// A chain of rows at tree depths 1 to 5 for each pool and member name, the last one scheduled, plus a parent with one
// child and a parent with eleven, so the root level holds rows with no count, a one-digit and a two-digit count.
function depthRows() {
  const rows = [];
  for (const [poolKey, memberKey] of [['short', 'long'], ['long', 'long'], ['short', 'low'], ['long', 'short']]) {
    for (let depth = 1; depth <= 5; depth++) {
      const id = `${poolKey}-${memberKey}-${depth}`;
      rows.push(session(id, {
        backend: poolKey, pool_member: memberKey,
        ...(depth > 1 ? {task_parent_id: `${poolKey}-${memberKey}-${depth - 1}`} : {}),
        ...(depth === 5 ? {schedule_task: 'nightly', schedule_cron: '0 9 * * *', schedule_timezone: 'UTC',
          schedule_enabled: poolKey === 'short', schedule_next_run: '2026-12-22T11:13:00Z'} : {}),
      }));
    }
  }
  rows.push(session('none', {backend: 'short', pool_member: 'short'}));
  for (const [id, count] of [['one', 1], ['eleven', 11]]) {
    rows.push(session(id, {backend: 'short', pool_member: 'short'}));
    for (let i = 0; i < count; i++) rows.push(session(`${id}-${i}`, {task_parent_id: id}));
  }
  // Two groups, so the group preview's row cap hides no root.
  return rows.map((row) => ({...row, group: /^(none|one|eleven)/.test(row.id.replace('session-', '')) ? 'Counts' : 'Work'}));
}

function depthList() {
  return paintedCronList(depthRows(), 'all', (context) => {
    context.relativeTime = () => 'Dec 21, 11:13 AM';
    context.BACKEND_POOLS = Object.entries(POOL_NAMES).map(([id, label]) => ({id, label}));
    context.BACKEND_LABELS = Object.fromEntries(Object.entries(POOL_NAMES).map(([id, pool]) => [id, {
      '': [pool, pool],
      ...Object.fromEntries(Object.entries(MEMBERS).map(([key, name]) =>
        [key, [`${pool} → ${name}`, `${pool} → ${name}`]])),
    }]));
  });
}

// Each row's line, with the collapsed subtrees open and fitted. A text is shown when it has a box.
const MEASURE_LINES = `(async () => {
  document.querySelectorAll('.tree-children').forEach((el) => el.classList.remove('hidden'));
  await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  return [...document.querySelectorAll('#session-list .session-row')].map((row) => {
    const line = row.querySelector('.session-row-name').children[1];
    const lineBox = line.getBoundingClientRect();
    const shown = (needle) => {
      const walker = document.createTreeWalker(line, NodeFilter.SHOW_TEXT);
      for (let node = walker.nextNode(); node; node = walker.nextNode()) {
        if (!node.textContent.includes(needle)) continue;
        const range = document.createRange();
        range.selectNodeContents(node);
        const box = range.getBoundingClientRect();
        return box.width > 0;
      }
      return false;
    };
    const model = line.querySelector('.session-backend-member') || line.querySelector('.session-backend');
    const pool = line.querySelector('.session-backend-pool');
    const shownMarks = [...row.querySelectorAll('.session-marks > *')]
      .filter((el) => el.getBoundingClientRect().width > 0);
    return {
      id: row.id,
      level: row.closest('.tree-children')?.dataset.treeChildren || 'root',
      height: row.getBoundingClientRect().height,
      firstX: (shownMarks[0] || row.querySelector('.session-name')).getBoundingClientRect().left,
      secondX: [...line.querySelectorAll('*')].map((el) => el.getBoundingClientRect()).find((box) => box.width > 0).left,
      modelCut: model.scrollWidth > model.clientWidth,
      arrowAlone: (line.querySelector('.session-backend-arrow')?.getClientRects().length || 0) > 0
        && !(pool.clientWidth > 0),
      modelWidth: model.scrollWidth,
      lineWidth: line.clientWidth,
      clockShown: shown('11:13 AM'),
      enabled: !line.textContent.includes('Disabled'),
      poolWhole: !pool || (pool.clientWidth > 0 && pool.scrollWidth <= pool.clientWidth),
      blank: Math.max(0, ...[...line.querySelectorAll('*')].map((el) => el.getBoundingClientRect())
        .filter((box) => box.width > 0)
        .map((box, i, boxes) => (i ? box.left - boxes[i - 1].right : 0))),
    };
  });
})()`;

async function measureMouseLines(width) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'sidebar-mouse-chrome-'));
  const shared = chrome;
  chrome = await launchChrome(dir, '1280,900', [MOUSE_SETTINGS]);
  try {
    return await measureList(depthList(), width,
      `${MEASURE_LINES}.then((rows) => ({mouse: matchMedia('(hover: hover) and (pointer: fine)').matches, rows}))`,
      1280);
  } finally {
    stopChrome(chrome);
    chrome = shared;
    fs.rmSync(dir, {recursive: true, force: true});
  }
}

test('a 320 px sidebar with a mouse cuts no model name that fits its line, at tree depths 1 to 5',
  {timeout: 120000}, async () => {
    const {mouse, rows} = await measureMouseLines(320);
    assert.equal(mouse, true, 'the page matches the mouse layout');
    assert.equal(rows.length, depthRows().length, 'every row paints');
    for (const row of rows) {
      assert.ok(!row.modelCut || row.modelWidth > row.lineWidth,
        `${row.id}: a ${row.modelWidth} px model name is cut on a ${row.lineWidth} px line`);
      assert.ok(!row.arrowAlone, `${row.id}: the arrow shows without its pool name`);
      assert.equal(row.height, ROW_HEIGHT_PX, `${row.id} is ${row.height} px tall`);
    }
    for (const level of new Set(rows.map((row) => row.level))) {
      const xs = rows.filter((row) => row.level === level).flatMap((row) => [row.firstX, row.secondX]);
      assert.ok(Math.max(...xs) - Math.min(...xs) <= 0.5, `level ${level} starts at ${[...new Set(xs)]}`);
    }
  });

test('a short line drops the clock whole and leaves no blank where it was', {timeout: 120000}, async () => {
  const {rows} = await measureMouseLines(320);
  const dropped = rows.filter((row) => !row.clockShown && row.enabled);
  assert.ok(dropped.length > 0, 'some rows are too short for their clock');
  for (const row of rows) {
    assert.ok(row.blank <= 8, `${row.id}: ${row.blank} px of blank between two parts of its line`);
  }
});

test('a 595 px sidebar with a mouse shows the full clock and pool name on every row', {timeout: 120000}, async () => {
  const {rows} = await measureMouseLines(595);
  for (const row of rows) {
    assert.ok(row.clockShown || !row.enabled, `${row.id}: the clock is hidden`);
    assert.ok(row.poolWhole, `${row.id}: the pool name is cut`);
    assert.equal(row.height, ROW_HEIGHT_PX, `${row.id} is ${row.height} px tall`);
  }
});

// The listener note as chat_threads draws it on a row's second line, for each mix of chat places and pull requests.
function listenerNotes() {
  const context = {
    cbIcon: (key, size, cls = '') => `<svg class="cb-icon ${cls}" width="${size}" height="${size}"></svg>`,
    escapeHtml: (value) => value,
    escapeHtmlAttr: (value) => value,
    registerHeaderSlot: () => {},
    document: {addEventListener: () => {}},
    Chat: {platformLabel: () => 'Slack'},
  };
  vm.createContext(context);
  vm.runInContext(readPackageStatic('features', 'chat_threads', 'listener-ui.js'), context);
  const place = {platform: 'slack', scope: 'thread', label: 'Slack thread #release-checklist thread 1.2'};
  const pull = {platform: 'github', scope: 'pull_request', label: 'GitHub example/tools#101'};
  const pulls = Array.from({length: 58}, () => pull);
  return [[place], [place, place, place], pulls, [place, ...pulls]]
    .map((listeners) => context.sidebarListenerNote({listeners}, 'all'));
}

// Gives every row's line one of the notes, then walks the sidebar's widths. A note that shows has each part but its
// place name inside both the note and the line, so no glyph is cut.
const NOTE_MEASURE = (notes) => `(async () => {
  const lines = [...document.querySelectorAll('#session-list .session-line')];
  lines.forEach((line, i) => line.insertAdjacentHTML('beforeend', ${JSON.stringify(notes)}[i % ${notes.length}]));
  const column = document.getElementById('session-list').parentElement;
  const cut = [];
  let shown = 0;
  for (let width = 180; width <= 600; width += 6) {
    column.style.width = width + 'px';
    await new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(() => setTimeout(done))));
    for (const line of lines) {
      const note = line.querySelector('.listener-note');
      if (!line.clientWidth || !note.getClientRects().length) continue;
      shown += 1;
      const right = Math.min(note.getBoundingClientRect().right, line.getBoundingClientRect().right);
      for (const part of note.querySelectorAll(':scope > :not(.ln-text)')) {
        if (part.getBoundingClientRect().right > right + 0.5) cut.push(width + 'px ' + part.getAttribute('class'));
      }
    }
  }
  return {shown, cut};
})()`;

test('a listener note on a row line shows whole parts or not at all at every sidebar width',
  {timeout: 120000}, async () => {
    const css = readPackageStatic('features', 'chat_threads', 'listener-ui.css');
    const html = `<style>${css}</style>` + paintedList(sidebarRows(), 'all');
    const m = await measureList(html, 320, NOTE_MEASURE(listenerNotes()), 700);
    assert.ok(m.shown > 0, 'the notes show at some widths');
    assert.deepEqual(m.cut.slice(0, 8), []);
  });

// Gives every line a label and a counted note, then reads what of the note shows at the default sidebar width.
const COUNT_MEASURE = (label, note) => `(async () => {
  const lines = [...document.querySelectorAll('#session-list .session-line')];
  for (const line of lines) {
    line.querySelector('.session-backend')?.remove();
    line.insertAdjacentHTML('beforeend', ${JSON.stringify(label)} + ${JSON.stringify(note)});
  }
  await new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(() => setTimeout(done))));
  return lines.filter((line) => line.clientWidth).map((line) => {
    const note = line.querySelector('.listener-note').getBoundingClientRect();
    const count = line.querySelector('.ln-prs').getBoundingClientRect();
    return {count: count.width > 0 && count.right <= Math.min(note.right, line.getBoundingClientRect().right) + 0.5,
      chat: line.querySelector('.ln-scope').getClientRects().length > 0};
  });
})()`;

// A long pool name is cut ahead of the whole line; a model name, which is never cut, costs the chat place.
for (const [name, label, chat] of [
  ['a long pool name', '<span class="session-backend session-backend-label"><span class="session-backend-pool">'
    + 'A synthetic pool name much longer than the sidebar is wide</span></span>', true],
  ['a model name that leaves no room for the chat place',
    '<span class="session-backend" style="width: 130px; overflow: hidden">model</span>', false],
]) {
  test(`beside ${name} a line keeps the pull request count whole`, {timeout: 120000}, async () => {
    const css = readPackageStatic('features', 'chat_threads', 'listener-ui.css');
    const html = `<style>${css}</style>` + paintedList(sidebarRows(), 'all');
    const lines = await measureList(html, 320, COUNT_MEASURE(label, listenerNotes()[3]), 700);
    assert.ok(lines.length > 0);
    for (const line of lines) assert.deepEqual(line, {count: true, chat});
  });
}
