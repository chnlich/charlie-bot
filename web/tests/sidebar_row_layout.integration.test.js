// ---------------------------------------------------------------------------
// Sidebar row layout in a headless Chrome. The rows are the list groups.js paints (the harness the tree tests use),
// set under the page's styles.css and tailwind.css at a sidebar width. Each row's title starts at one x. The tree
// marker and the child count stay left of the title, in a lead slot whose width every row shares. Each status mark
// sits on the title line at its right end, on the line's middle.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. launchChrome throws when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {buildSidebarIndicatorContext, makeSessionMeta, paintListReply} = require('./session_context_stub');
const {launchChrome, openPage, stopChrome, until} = require('./session_page_fixture');

const WEB_DIR = path.join(__dirname, '..');
const STYLES = fs.readFileSync(path.join(WEB_DIR, 'static', 'css', 'styles.css'), 'utf8');
const TAILWIND = fs.readFileSync(path.join(WEB_DIR, 'static', 'css', 'tailwind.css'), 'utf8');

// The sidebar widths the page takes: the default 320 px, and the 593 px width of the 1432 px window in the review.
const SIDEBAR_WIDTHS = [320, 593];
// A mark's middle may sit this far from the title line's middle.
const MARK_MID_TOLERANCE_PX = 3;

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

// The list as groups.js paints it, in the page's sidebar column. The page's own order holds: styles.css inline, then
// tailwind.css, so the utility `hidden` wins over the icon rule that sets `display: inline-block`.
function listPage(listHtml, width) {
  return `<!doctype html>
<html lang="en" class="dark"><head><meta charset="utf-8">
<style>${STYLES}</style>
<style>${TAILWIND}</style></head>
<body class="bg-slate-900 text-slate-100">
<div style="width: ${width}px"><nav id="session-list" class="p-2 space-y-1">${listHtml}</nav></div>
</body></html>`;
}

// Each visible row: its title's left edge and line, the lead's marker and count boxes, and each status mark's box.
// A mark is any shown lead or mark-line child that is not the tree marker, the count or the inert slot.
const MEASURE_ROWS = `(() => {
  const rect = (el) => el.getBoundingClientRect();
  const shown = (el) => getComputedStyle(el).display !== 'none' && rect(el).width > 0;
  const isLeadKeep = (el) => el.matches('[data-tree-toggle], [data-tree-child-count], span.w-3.h-3');
  return [...document.querySelectorAll('#session-list .session-row')]
    .filter((row) => row.getClientRects().length > 0)
    .map((row) => {
      const lead = row.querySelector(':scope > .session-lead');
      const title = rect(row.querySelector('.session-name'));
      const leadKeep = [...lead.children].filter((el) => isLeadKeep(el) && shown(el)).map(rect);
      const marks = [...lead.children, ...row.querySelectorAll('.session-marks > *')]
        .filter((el) => !isLeadKeep(el) && shown(el))
        .map((el) => {
          const b = rect(el);
          return {left: b.left, mid: b.top + b.height / 2};
        });
      return {
        id: row.id,
        titleX: title.left,
        titleRight: title.right,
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
  chrome = await launchChrome(profileDir);
});
after(() => {
  stopChrome(chrome);
  fs.rmSync(profileDir, {recursive: true, force: true});
});

// The list the sidebar paints for `rows`, measured at one sidebar width.
async function measureRows(width) {
  const {context, nav} = buildSidebarIndicatorContext(sidebarRows().map((row) => row.id));
  paintListReply(context, sidebarRows(), 'all');
  const server = http.createServer((req, res) => {
    res.writeHead(200, {'content-type': 'text/html; charset=utf-8'});
    res.end(listPage(nav.innerHTML, width));
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  try {
    const page = await openPage(chrome.cdp, `http://127.0.0.1:${server.address().port}/`,
      {width: width + 40, height: 900});
    try {
      await until(async () => (await page.evaluate("document.readyState")) === 'complete', 'the sidebar page');
      return await page.evaluate(MEASURE_ROWS);
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
    }
  } finally {
    server.close();
  }
}

for (const width of SIDEBAR_WIDTHS) {
  test(`every row's title starts at one x at a ${width} px sidebar`, {timeout: 120000}, async () => {
    const rows = await measureRows(width);
    assert.equal(rows.length, 3, 'the three root rows paint; the children sit collapsed under the parent');
    const xs = new Set(rows.map((row) => Math.round(row.titleX)));
    assert.equal(xs.size, 1, `title x differs by row: ${rows.map((row) => `${row.id}=${row.titleX}`).join(', ')}`);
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

  test(`each status mark sits at the right end of its title line, at a ${width} px sidebar`,
    {timeout: 120000}, async () => {
      const rows = await measureRows(width);
      const parent = rows.find((row) => row.id === 'session-parent');
      assert.ok(parent.marks.length >= 2, `the parent carries its unread dot and bell (${parent.marks.length} marks)`);
      for (const row of rows) {
        for (const mark of row.marks) {
          assert.ok(mark.left >= row.titleRight - 1,
            `${row.id}: a mark at x ${mark.left} sits left of its title, which ends at ${row.titleRight}`);
          assert.ok(Math.abs(mark.mid - row.titleMid) <= MARK_MID_TOLERANCE_PX,
            `${row.id}: a mark's middle is ${mark.mid} px, off its title line's ${row.titleMid} px`);
        }
      }
    });
}
