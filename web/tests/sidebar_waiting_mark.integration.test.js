// ---------------------------------------------------------------------------
// The sidebar's Waiting on you marks and improvement marks in a headless Chrome: a row shows at most one, through the first paint, each fold
// and each live change. The page runs the real sidebar scripts and styles, paints the list from made-up listing rows,
// and takes a live change the way the Status view's done boxes report it. The bell and the plan mark run on the same
// page: a status answer, then a badge repaint from the held rows.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. launchChrome throws when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {iconTableScript, readStatic, scriptParts} = require('./lib/static_sources');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {openPage, until} = require('./session_page_fixture');

const CSS_DIR = path.join(__dirname, '..', 'static', 'css');
const css = (name) => fs.readFileSync(path.join(CSS_DIR, name), 'utf8');

const OWN = 'Waiting on you';
const BELOW = 'Waiting on you in a session below';
const BOTH = 'Waiting on you, here and in a session below';

// The page's scripts the list paint and the marks run on, in the page's order.
const SCRIPTS = ['icons.js', 'utils.js', 'sidebar/namespace.js', 'chat/namespace.js', 'chat/shared.js',
  'sidebar/owed-read.js', 'sidebar/status.js', 'sidebar/groups.js'].flatMap(scriptParts);

const row = (id, name, overrides = {}) => ({
  id, name, group: 'Work', status: 'active', profile: 'manager', updated_at: '2026-04-02T10:00:00Z', ...overrides,
});
const waits = {has_waiting_items: true};

// `both` and `open` wait themselves over a waiting child; `below` has a waiting child only; `deep` waits itself over a
// waiting grandchild; `thread` is a chat thread's session, which the Workspace lists while it waits.
const ROWS = [
  row('both', 'Project A', waits), row('both-child', 'Child of A', {task_parent_id: 'both', ...waits}),
  row('below', 'Project B'), row('below-child', 'Child of B', {task_parent_id: 'below', ...waits}),
  row('open', 'Project C', waits), row('open-child', 'Child of C', {task_parent_id: 'open', ...waits}),
  row('deep', 'Project D', waits), row('deep-child', 'Child of D', {task_parent_id: 'deep'}),
  row('deep-grandchild', 'Grandchild of D', {task_parent_id: 'deep-child', ...waits}),
  row('thread', '#ops 04-02 10:00', {channel_platform: 'slack', ...waits}),
  row('thread-child', 'Child of the thread', {task_parent_id: 'thread', ...waits}),
];

function pageHtml() {
  const scripts = SCRIPTS.map((name) => `<script src="/js/${name}"></script>`).join('\n');
  return `<!doctype html>
<html lang="en" class="dark"><head><meta charset="utf-8">
<style>${css('styles.css')}</style>
<style>${css('tailwind.css')}</style></head>
<body class="bg-slate-900 text-slate-100">
<div style="width: 320px"><nav id="session-list" class="p-2 space-y-1"></nav></div>
<script>
window.SESSION_ID = 'none';
window.BACKEND_OPTIONS = {};
window.BACKEND_LABELS = {};
window.BACKEND_POOLS = [];
window.registerStatusPollHold = () => {};
window.currentFilter = 'all';
window.setSessionPendingTriggerTrayStatus = () => {};
${iconTableScript()}
</script>
${scripts}
<script>
const rows = ${JSON.stringify(ROWS)};
Sidebar.applyListingFacts(rows, Sidebar.factSeqAtRequest());
Sidebar.renderGroupedSessionList(rows, 'all');
window.painted = true;
</script>
</body></html>`;
}

// The server's rows after the listing: the first row's trigger ended, the second got one and a plan to approve.
const BELL = {has_pending_trigger: true, pending_trigger_count: 1, next_trigger_at: '2026-04-03T10:00:00Z'};
const MARK_ROWS = [row('export', 'Export tool', BELL), row('search', 'Search page')];
const SERVER_MARKS = {export: {}, search: {...BELL, has_pending_plan_approval: true}};

// The improving rows: `mine` improves itself, `parent` has an improving grandchild, `pair` improves itself over an
// improving child, `gone`'s only improving child is archived.
const keeps = {keep_improving: true};
const KEEP_ROWS = [
  row('mine', 'Project E', keeps), row('parent', 'Project F'), row('mid', 'Child of F', {task_parent_id: 'parent'}),
  row('leaf', 'Grandchild of F', {task_parent_id: 'mid', ...keeps}),
  row('pair', 'Project G', keeps), row('pair-child', 'Child of G', {task_parent_id: 'pair', ...keeps}),
  row('gone', 'Project H'), row('gone-child', 'Child of H', {task_parent_id: 'gone', status: 'archived', ...keeps}),
];

let statusRows = SERVER_MARKS;
let releaseCron = null;
let profileDir = null;
let chrome = null;
let server = null;
before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'sidebar-waiting-chrome-'));
  chrome = await launchChrome(profileDir, '1280,900');
  server = http.createServer((req, res) => {
    const name = req.url.startsWith('/js/') ? req.url.slice('/js/'.length) : null;
    if (req.url === '/') {
      res.writeHead(200, {'content-type': 'text/html; charset=utf-8'});
      res.end(pageHtml());
    } else if (req.url === '/api/cron/tasks') {
      releaseCron = () => res.writeHead(200, {'content-type': 'application/json'}).end('[]');
    } else if (req.url.startsWith('/api/sessions/status')) {
      res.writeHead(200, {'content-type': 'application/json'}).end(JSON.stringify({rows: statusRows}));
    } else if (SCRIPTS.includes(name)) {
      res.writeHead(200, {'content-type': 'application/javascript; charset=utf-8'});
      res.end(readStatic(name));
    } else {
      res.writeHead(404);
      res.end();
    }
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
});
after(() => {
  if (chrome) stopChrome(chrome);
  if (server) server.close();
  fs.rmSync(profileDir, {recursive: true, force: true});
});

async function withPage(run) {
  const page = await openPage(chrome.cdp, `http://127.0.0.1:${server.address().port}/`, {width: 1280, height: 900});
  try {
    await until(() => page.evaluate('window.painted === true'), 'the list to paint');
    await run(page);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
  }
}

// The marks a row draws, each as [kind, hover text, accessible name].
const marksOf = (page, id) => page.evaluate(`['waiting-marker', 'waiting-subtree-marker']
  .map((kind) => [kind, document.getElementById(kind + '-${id}')])
  .filter(([, el]) => getComputedStyle(el).display !== 'none')
  .map(([kind, el]) => [kind === 'waiting-marker' ? 'filled' : 'hollow', el.title, el.getAttribute('aria-label')])`);
const filled = (text) => [['filled', text, text]];
const HOLLOW = [['hollow', BELOW, BELOW]];

const toggle = (page, id) => page.evaluate(`document.querySelector('[data-tree-toggle="${id}"]')
  .dispatchEvent(new MouseEvent('click', {bubbles: true, cancelable: true}))`);
const report = (page, id, hasUnchecked) =>
  page.evaluate(`Sidebar.reportWaitingCheckState('${id}', ${hasUnchecked})`);

test('a row shows one waiting mark, folded or open, at any depth and on a thread session', {timeout: 120000},
  async () => {
    await withPage(async (page) => {
      await toggle(page, 'open');
      await saveProofScreenshot(page);
      assert.deepEqual(await marksOf(page, 'both'), filled(BOTH), 'folded, itself and a child wait');
      assert.deepEqual(await marksOf(page, 'below'), HOLLOW, 'folded, only a child waits');
      assert.deepEqual(await marksOf(page, 'open'), filled(OWN), 'open, itself and a child wait');
      assert.deepEqual(await marksOf(page, 'open-child'), filled(OWN));
      assert.deepEqual(await marksOf(page, 'deep'), filled(BOTH), 'folded, a grandchild waits');
      assert.deepEqual(await marksOf(page, 'deep-child'), HOLLOW);
      assert.deepEqual(await marksOf(page, 'thread'), filled(BOTH), 'a waiting thread session in the Workspace');
    });
  });

test('the waiting mark and its text follow each fold and each live change', {timeout: 120000}, async () => {
  await withPage(async (page) => {
    await toggle(page, 'both');
    assert.deepEqual(await marksOf(page, 'both'), filled(OWN), 'open: the text names the row alone');
    await toggle(page, 'both');
    assert.deepEqual(await marksOf(page, 'both'), filled(BOTH), 'folded again');

    await report(page, 'both', false);
    assert.deepEqual(await marksOf(page, 'both'), HOLLOW, 'the row’s item is settled, the child still waits');
    await report(page, 'both', true);
    assert.deepEqual(await marksOf(page, 'both'), filled(BOTH), 'the row gets its own item');

    await report(page, 'both-child', false);
    assert.deepEqual(await marksOf(page, 'both'), filled(OWN), 'the child’s item is settled');
    await report(page, 'both', false);
    assert.deepEqual(await marksOf(page, 'both'), [], 'nothing waits');
  });
});

test('a cron answer that lands after the status answer leaves the bell and the plan mark as the server has them',
  {timeout: 120000}, async () => {
    await withPage(async (page) => {
      await page.evaluate(`
        const listed = ${JSON.stringify(MARK_ROWS)};
        Sidebar.applyListingFacts(listed, Sidebar.factSeqAtRequest());
        Sidebar.renderSessionList(listed, 'all');
        window.badges = fetch('/api/cron/tasks').then(() => paintWorkspaceBadges('<span></span>'));
        Sidebar.pollSessionStatus();`);
      await until(() => page.evaluate(`!document.getElementById('pending-plan-approval-search')
        .classList.contains('hidden')`), 'the status answer to paint');
      await until(() => releaseCron !== null, 'the cron request');
      releaseCron();
      await page.evaluate('window.badges');
      await saveProofScreenshot(page);
      for (const [id, server] of Object.entries(SERVER_MARKS)) {
        const shown = await page.evaluate(`['pending-trigger-${id}', 'pending-plan-approval-${id}']
          .map((mark) => getComputedStyle(document.getElementById(mark)).display !== 'none')`);
        assert.deepEqual(shown, [!!server.has_pending_trigger, !!server.has_pending_plan_approval], id);
      }
    });
  });

const OWN_KEEP = [['own', 'Keeps improving', 'Keeps improving']];
const BELOW_KEEP = [['below', 'Keeps improving in a session below', 'Keeps improving in a session below']];

const keepMarksOf = (page, id) => page.evaluate(`['keep-marker', 'keep-subtree-marker']
  .map((kind) => [kind, document.getElementById(kind + '-${id}')])
  .filter(([, el]) => el && getComputedStyle(el).display !== 'none')
  .map(([kind, el]) => [kind === 'keep-marker' ? 'own' : 'below', el.title, el.getAttribute('aria-label')])`);

test('the improvement mark follows the row, its fold, a search paint, the status answer and a badge repaint',
  {timeout: 120000}, async () => {
    await withPage(async (page) => {
      await page.evaluate(`
        window.listed = ${JSON.stringify(KEEP_ROWS)};
        window.before = Sidebar.factSeqAtRequest();
        Sidebar.applyListingFacts(listed, before);
        Sidebar.renderSessionList(listed, 'all');`);
      await saveProofScreenshot(page);
      assert.deepEqual(await keepMarksOf(page, 'mine'), OWN_KEEP);
      assert.deepEqual(await keepMarksOf(page, 'parent'), BELOW_KEEP, 'folded, a grandchild improves');
      assert.deepEqual(await keepMarksOf(page, 'pair'), OWN_KEEP, 'its own mark wins');
      assert.deepEqual(await keepMarksOf(page, 'gone'), [], 'an archived child passes none up');
      await toggle(page, 'parent');
      assert.deepEqual(await keepMarksOf(page, 'parent'), [], 'expanded');
      assert.deepEqual(await keepMarksOf(page, 'mid'), BELOW_KEEP);
      await toggle(page, 'parent');
      assert.deepEqual(await keepMarksOf(page, 'parent'), BELOW_KEEP, 'folded again');

      const repaint = () => page.evaluate(`paintWorkspaceBadges('<span></span>')`);
      // A status answer leaves a false flag out, so each row here turns off or on by the answer alone.
      statusRows = {mine: {}, parent: keeps};
      await page.evaluate('Sidebar.pollSessionStatus()');
      for (const when of ['the status answer', 'a badge repaint']) {
        assert.deepEqual(await keepMarksOf(page, 'mine'), [], `off after ${when}`);
        assert.deepEqual(await keepMarksOf(page, 'parent'), OWN_KEEP, `on after ${when}`);
        await repaint();
      }
      await page.evaluate('Sidebar.applyListingFacts(listed, before)');
      await repaint();
      assert.deepEqual(await keepMarksOf(page, 'mine'), [], 'an older reply brings no mark back');
      assert.deepEqual(await keepMarksOf(page, 'parent'), OWN_KEEP);

      await page.evaluate(`Sidebar.renderSessionList(listed.filter((r) => r.id === 'parent'), 'search')`);
      assert.deepEqual(await keepMarksOf(page, 'parent'), OWN_KEEP, 'a search row');
    });
  });

// The quota_paced mark uses the same pair: each row's marks as [kind, hover text], in row order after the improvement mark.
const quotaPacedMarksOf = (page, id) => page.evaluate(`['keep-marker', 'quota-paced-marker', 'quota-paced-subtree-marker']
  .map((kind) => [kind, document.getElementById(kind + '-${id}')])
  .filter(([, el]) => el && getComputedStyle(el).display !== 'none')
  .sort(([, a], [, b]) => a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING ? -1 : 1)
  .map(([kind, el]) => [kind, el.title])`);

test('the quota_paced mark sits beside the improvement mark, stands for a folded child and clears',
  {timeout: 120000}, async () => {
    await withPage(async (page) => {
      const rows = [
        row('both', 'Project I', {keep_improving: true, quota_paced: true}),
        row('folded', 'Project J'), row('folded-child', 'Child of J', {task_parent_id: 'folded', quota_paced: true}),
      ];
      await page.evaluate(`
        const listed = ${JSON.stringify(rows)};
        Sidebar.applyListingFacts(listed, Sidebar.factSeqAtRequest());
        Sidebar.renderSessionList(listed, 'all');`);
      const own = ['quota-paced-marker', 'Runs more or less often with the quota left'];
      assert.deepEqual(await quotaPacedMarksOf(page, 'both'), [['keep-marker', 'Keeps improving'], own]);
      assert.deepEqual(await quotaPacedMarksOf(page, 'folded'),
        [['quota-paced-subtree-marker', 'Runs more or less often with the quota left, in a session below']]);
      statusRows = {both: {keep_improving: true}, 'folded-child': {}};
      await page.evaluate('Sidebar.pollSessionStatus()');
      assert.deepEqual(await quotaPacedMarksOf(page, 'both'), [['keep-marker', 'Keeps improving']]);
      assert.deepEqual(await quotaPacedMarksOf(page, 'folded'), []);
    });
  });
