// ---------------------------------------------------------------------------
// The artifact-page comment tray, pressed with real pointer input at each window size in dev/window-sizes.json.
// The page is the plan template with two pending comments and one option pick. Each test:
// - hit-tests every control of the comment UI (the rail, the card column, the tray) in three tray states: the drafts
//   and the pick, the editor open on card A, and the cards after both edits;
// - presses Edit on card A: the textarea takes focus and holds the comment; the new text is typed, and Ctrl+Enter saves
//   it; the card and the stored draft both hold the new text;
// - presses Edit on card B, types, and saves by blur (a press on the tray header);
// - presses × on card A: the card and its draft entry go;
// - presses card B's body: the page scrolls its quote to the middle of the viewport.
// Each of three pages (a fixed body margin, a centred column and the padded template) keeps its body's left edge where
// its own CSS puts it, and its right edge clear of the rail, at each size, through resizes and the bottom strip's list.
// The presses go through pointerClick (web/tests/lib/hit_test.js): a cover of the element refuses the press and names
// the covering element. Below 1360 px the tray is the bottom strip and its list folds, so the test opens the list first.
// Selected words get a comment button beside them, and a press opens the box with those words.
// Two more checks run the same plan page under HOSTILE_PAGE_CSS, bare-element rules the layer must not follow:
// - the trigger, the popover, a card, the tray and the shortcut buttons keep the boxes they have on the same page
//   without those rules, and every shape of an icon is drawn with and without them;
// - the page's own svg chart keeps the box the page gives it, with the layer and without it.
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. CHARLIEBOT_TRAY_EDIT_SHOTS names a directory: each
// window size saves the editing state there as editing-<width>x<height>.png.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const {iconTableScript, readStatic, ARTIFACT_COMMENTS_PARTS} = require('./lib/static_sources');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {assertControlsReceivePointer, pointerClick} = require('./lib/hit_test');

const WEB_DIR = path.join(__dirname, '..');
const REPO_DIR = path.join(WEB_DIR, '..');
const TEMPLATE_PATH = path.join(REPO_DIR, 'prompts', 'plan_template.html');
const WINDOW_SIZES = JSON.parse(fs.readFileSync(path.join(REPO_DIR, 'dev', 'window-sizes.json'), 'utf8'));
const SHOTS_DIR = process.env.CHARLIEBOT_TRAY_EDIT_SHOTS;
const OWNER = 'owner-session';
const PAGE_PATH = `/sessions/${OWNER}/artifacts/plan_tray_edit.html`;
const PAGE_READY = 'typeof window.__cbcPageForks === "function" && !!document.querySelector(".__cbc-tray")';
// The rail is the right-hand column at this width and up; below it the tray is the bottom strip.
const RAIL_SIDE_MIN_WIDTH = 1360;
// The roots of the comment UI's controls: the dock (the tray, the shortcuts and the composer sit in it), the card
// column and the trigger. Every element under them is a candidate for the hit test.
const COMMENT_UI = '.__cbc-ui';
const EDIT_BUTTON = 'button.__cbc-tray-edit-btn';
const WAIT_MS = 3000;
const POLL_MS = 50;
// The Ctrl modifier's bit in Input.dispatchKeyEvent.
const CTRL = 2;

const FIRST = 'first draft comment';
const FIRST_EDITED = 'first comment, edited and saved with Ctrl+Enter';
const SECOND = 'second draft comment';
const SECOND_EDITED = 'second comment, edited and saved by a blur';

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// A second open question, after the template's last section. The pick leaves it open, so the tray shows Rest as
// recommended, which it shows only while a question is open and a pick is made.
const EXTRA_QUESTION = `    <section class="plan-section">
      <h2><span class="n">7</span> Run order</h2>
      <div class="fork">
        <p class="q"><span class="fn">3</span> Which order should the steps run in?</p>
        <ul>
          <li>「first」: run the check before the change.
          <li>「second」: run the change before the check.
        </ul>
        <p class="rec"><b>Recommendation:</b> 「first」, because the check guards the change.</p>
      </div>
      <figure class="page-figure"><svg class="page-chart" width="300" height="120" viewBox="0 0 300 120"><rect width="300" height="120" fill="#8b949e"/></svg></figure>
    </section>
`;

// The pages whose body the comment layer places. Each is the template with one body rule added to its head, except the
// padded one, which is the template as it is: its body has margin 0 and padding, and its .wrap is centred.
const CENTRED_WIDTH = 720;
const FIXED_PAGE_PATH = `/sessions/${OWNER}/artifacts/plan_margin_fixed.html`;
const CENTRED_PAGE_PATH = `/sessions/${OWNER}/artifacts/plan_margin_centred.html`;
const BODY_PAGES = [
  {kind: 'fixed', path: FIXED_PAGE_PATH, css: 'body { margin: 24px; padding: 0; }'},
  {kind: 'centred', path: CENTRED_PAGE_PATH, css: `body { margin: 0 auto; max-width: ${CENTRED_WIDTH}px; padding: 0; }`},
  {kind: 'padded', path: PAGE_PATH, css: ''},
];

// Pages whose body has a right margin of its own: the browser's default, a wider one, a set width and a centred column.
const MARGIN_PAGES = [
  {kind: 'default-margin', css: 'body { margin: 8px; padding: 0; }', marginRight: '8px'},
  {kind: 'own-margin', css: 'body { margin: 12px 24px; padding: 0; }', marginRight: '24px'},
  {kind: 'set-width', css: 'body { margin: 8px; padding: 0; width: 320px; }', marginRight: '8px'},
  {kind: 'capped', css: `body { margin: 8px auto; padding: 0; max-width: ${CENTRED_WIDTH}px; }`},
].map((spec) => ({...spec, path: `/sessions/${OWNER}/artifacts/plan_margin_${spec.kind}.html`}));

// The server: the template with the script tags the server injects into an artifact page, the page's API and the
// static scripts. A message post is recorded, so a test can show that it sent nothing. `pageCss` goes into the page's
// head as the page's own rules. `withLayer` false leaves out the comment layer's scripts, so a test reads the page alone.
function serve(sent, {pageCss, withLayer}) {
  const html = fs.readFileSync(TEMPLATE_PATH, 'utf8');
  const at = html.indexOf('  </main>');
  if (at === -1) throw new Error('the template has no main element to add a question to');
  if (!html.includes('</head>')) throw new Error('the template has no head to hold the page rules');
  const withQuestion = html.slice(0, at) + EXTRA_QUESTION + html.slice(at);
  const template = withQuestion.replace('</head>', `<style>${pageCss}</style>\n</head>`);
  const tags = [
    `<script>window.__cbcServerSessionId=${JSON.stringify(OWNER)};</script>`,
    `<script>${iconTableScript()}</script>`,
    '<script src="/static/js/icons.js"></script>',
    '<script src="/static/js/chat/pending-send.js"></script>',
    '<script src="/static/js/comment_post.js"></script>',
    '<script src="/static/js/reply_shortcuts.js"></script>',
    '<script src="/static/features/artifacts/fork-counts.js"></script>',
    ...(withLayer ? ARTIFACT_COMMENTS_PARTS.map((name) => `<script src="/static/features/artifacts/${name}"></script>`) : []),
  ].join('\n');
  const page = template.replace('</body>', `${tags}\n</body>`);
  const pages = new Map([...BODY_PAGES, ...MARGIN_PAGES].map((spec) => [spec.path,
    spec.css ? page.replace('</head>', `<style>${spec.css}</style>\n</head>`) : page]));
  const statics = {
    '/static/js/icons.js': path.join(WEB_DIR, 'static', 'js', 'icons.js'),
    '/static/js/chat/pending-send.js': path.join(WEB_DIR, 'static', 'js', 'chat', 'pending-send.js'),
    '/static/js/comment_post.js': path.join(WEB_DIR, 'static', 'js', 'comment_post.js'),
    '/static/js/reply_shortcuts.js': path.join(WEB_DIR, 'static', 'js', 'reply_shortcuts.js'),
    '/static/features/artifacts/fork-counts.js':
      path.join(WEB_DIR, 'features', 'artifacts', 'static', 'fork-counts.js'),
    ...Object.fromEntries(ARTIFACT_COMMENTS_PARTS.map((name) => [
      `/static/features/artifacts/${name}`,
      path.join(WEB_DIR, 'features', 'artifacts', 'static', name),
    ])),
  };
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    if (req.method === 'POST' && url.pathname.endsWith('/message')) {
      let body = '';
      req.on('data', (chunk) => { body += chunk; });
      req.on('end', () => {
        sent.push(JSON.parse(body));
        res.writeHead(202, {'Content-Type': 'application/json'});
        res.end(JSON.stringify({status: 'accepted'}));
      });
      return;
    }
    if (req.method === 'GET' && pages.has(url.pathname)) {
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      res.end(pages.get(url.pathname));
      return;
    }
    if (req.method === 'GET' && url.pathname === '/api/artifacts/page-answers') {
      res.writeHead(200, {'Content-Type': 'application/json; charset=utf-8'});
      res.end(JSON.stringify({answers: {}}));
      return;
    }
    if (req.method === 'GET' && url.pathname.startsWith('/api/sessions/')) {
      res.writeHead(200, {'Content-Type': 'application/json; charset=utf-8'});
      res.end(JSON.stringify({name: 'Owner session'}));
      return;
    }
    if (req.method === 'GET' && statics[url.pathname]) {
      res.writeHead(200, {'Content-Type': 'text/javascript; charset=utf-8'});
      res.end(fs.readFileSync(statics[url.pathname], 'utf8'));
      return;
    }
    res.writeHead(404, {'Content-Type': 'text/plain; charset=utf-8'});
    res.end('not found');
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => resolve({server, base: `http://127.0.0.1:${server.address().port}`}));
  });
}

// Answers the hover query as a mouse pointer does. Headless Chrome reports no hover and cannot emulate it, and the
// comment trigger shows only on a device that hovers.
const HOVERING_DEVICE = `(() => {
  const matchMedia = window.matchMedia.bind(window);
  window.matchMedia = (query) => {
    const list = matchMedia(query);
    if (query !== '(hover: hover)') return list;
    return new Proxy(list, {
      get: (target, key) => {
        if (key === 'matches') return true;
        const value = target[key];
        return typeof value === 'function' ? value.bind(target) : value;
      },
    });
  };
})()`;

// Opens the page at a window size, in the input mode that size names: a touch window takes taps. The page is open
// when `ready` holds. `hovers` gives the page a hovering pointer, as a desktop window has.
async function openPage(cdp, url, size, ready, {hovers}) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Emulation.setDeviceMetricsOverride',
    {width: size.width, height: size.height, deviceScaleFactor: 1, mobile: false});
  if (size.touch) await page.send('Emulation.setTouchEmulationEnabled', {enabled: true, maxTouchPoints: 1});
  if (hovers) await page.send('Page.addScriptToEvaluateOnNewDocument', {source: HOVERING_DEVICE});
  await page.send('Page.navigate', {url});
  await waitFor(page, ready, 'the page to open');
  return page;
}

// Runs one check against the served plan page at a window size, then tears everything down, and returns the check's
// result. The check gets the list of posted messages; unless `sends` names how many the check's Send posts, no message
// may be posted. `pagePath` names the page; `pageCss` and `withLayer` go to serve; `hovers` goes to openPage.
async function withPlanPage(size, check,
  {sends = 0, pagePath = PAGE_PATH, pageCss = '', withLayer = true, hovers = false} = {}) {
  const sent = [];
  const {server, base} = await serve(sent, {pageCss, withLayer});
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'artifact-tray-chrome-'));
  let chrome = null;
  let result;
  try {
    chrome = await launchChrome(profileDir, null);
    const ready = withLayer ? PAGE_READY : CHART_READY;
    const page = await openPage(chrome.cdp, `${base}${pagePath}`, size, ready, {hovers});
    result = await check(page, sent);
    assert.equal(sent.length, sends, sends === 0 ? 'no step sends a comment' : 'the steps send the expected messages');
  } finally {
    if (chrome) stopChrome(chrome);
    server.closeAllConnections();
    server.close();
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
  return result;
}

async function waitFor(page, expression, what) {
  const deadline = Date.now() + WAIT_MS;
  while (!(await page.evaluate(expression))) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await sleep(POLL_MS);
  }
}

// The stored draft's entries, read through the page's own draft loader, and the cards the tray shows.
const DRAFT_ENTRIES = 'window.__cbcLoadDraft(location.pathname)';
const CARD_COUNT = 'document.querySelectorAll(".__cbc-tray-item").length';
const CARD_TEXTS = 'Array.from(document.querySelectorAll(".__cbc-tray-item-comment")).map((n) => n.textContent)';

async function waitForPendingCount(page, count) {
  const deadline = Date.now() + WAIT_MS;
  let drafts;
  let cards;
  do {
    drafts = await page.evaluate(`${DRAFT_ENTRIES}.length`);
    cards = await page.evaluate(CARD_COUNT);
    if (drafts === count && cards === count) return;
    await sleep(POLL_MS);
  } while (Date.now() < deadline);
  throw new Error(`timed out waiting for ${count} pending entries: ${drafts} drafts and ${cards} cards`);
}

// Marks two consecutive body paragraphs of the template's second section, A and B. Their neighbourhood keeps both in
// view at once. False when the page has fewer than three long body paragraphs.
const MARK_ANCHORS = `(() => {
  document.body.scrollTop = 0;
  const paragraphs = Array.from(document.querySelectorAll('p')).filter((p) =>
    !p.closest('.fork, .__cbc-ui') && p.textContent.trim().length > 40 && p.getClientRects().length > 0);
  if (paragraphs.length < 3) return false;
  paragraphs[1].setAttribute('data-test-anchor', 'A');
  paragraphs[2].setAttribute('data-test-anchor', 'B');
  return true;
})()`;

// Marks the tray card whose comment reads `text`, or whose editor holds `text` while it is open, so a press can name
// the card. The mark is a test attribute; the page shows nothing new.
const markCardInPage = (mark, text) => {
  const item = Array.from(document.querySelectorAll('.__cbc-tray-item')).find((node) => {
    const comment = node.querySelector('.__cbc-tray-item-comment');
    const editor = node.querySelector('.__cbc-tray-edit');
    return (comment && comment.textContent === text) || (editor && editor.value === text);
  });
  if (!item) return false;
  item.setAttribute('data-test-card', mark);
  return true;
};

// Returns the selector of the marked card.
async function markCard(page, mark, text) {
  const found = await page.evaluate(`(${markCardInPage})(${JSON.stringify(mark)}, ${JSON.stringify(text)})`);
  assert.equal(found, true, `a card reads ${JSON.stringify(text)}`);
  return `[data-test-card="${mark}"]`;
}

// The tray's list shows its cards only when it is open: the bottom strip folds the list to one line until it opens.
async function openTrayList(page, touch) {
  const shown = await page.evaluate(
    '(() => { const list = document.querySelector(".__cbc-tray-list");\n' +
    '  return !!list && list.getClientRects().length > 0; })()');
  if (!shown) await pointerClick(page, '.__cbc-tray-expand', {touch});
}

async function addComment(page, anchor, text, touch) {
  const before = await page.evaluate(`${DRAFT_ENTRIES}.length`);
  await pointerClick(page, `[data-test-anchor="${anchor}"]`, {touch});
  await waitFor(page, 'document.querySelector(".__cbc-popover textarea") !== null', 'the composer');
  await pointerClick(page, '.__cbc-popover textarea', {touch});
  await page.send('Input.insertText', {text});
  assert.equal(await page.evaluate('document.querySelector(".__cbc-popover textarea").value'), text,
    `the composer for anchor ${anchor} holds the comment`);
  await pointerClick(page, '.__cbc-add', {touch});
  await waitForPendingCount(page, before + 1);
}

async function pressCtrlEnter(page) {
  const key = {key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13, nativeVirtualKeyCode: 13, modifiers: CTRL};
  await page.send('Input.dispatchKeyEvent', {type: 'keyDown', ...key});
  await page.send('Input.dispatchKeyEvent', {type: 'keyUp', ...key});
}

// The editor has taken focus and holds the comment its card showed.
async function waitForEditorHolding(page, text) {
  await waitFor(page, 'document.activeElement !== null && document.activeElement.classList.contains("__cbc-tray-edit")',
    'the editor to take focus');
  assert.equal(await page.evaluate('document.activeElement.value'), text, 'the focused editor holds the comment');
}

// The card shows the saved text, and the stored draft holds it.
async function assertSaved(page, text) {
  await waitFor(page, `${CARD_TEXTS}.includes(${JSON.stringify(text)})`, `the card to show ${JSON.stringify(text)}`);
  const stored = `${DRAFT_ENTRIES}.some((entry) => entry.comment === ${JSON.stringify(text)})`;
  assert.equal(await page.evaluate(stored), true, 'the stored draft holds the saved text');
}

async function saveEditorShot(page, size) {
  if (!SHOTS_DIR) return;
  fs.mkdirSync(SHOTS_DIR, {recursive: true});
  const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
  fs.writeFileSync(path.join(SHOTS_DIR, `editing-${size.width}x${size.height}.png`), Buffer.from(data, 'base64'));
}

// The rail's empty corner: the top-left point of the dock's padding. A transparent dock passes pointer input there to
// the page under it, so the dock is not among the elements at that point.
const CORNER_HITS_DOCK = `(() => {
  const box = document.querySelector(".__cbc-dock").getBoundingClientRect();
  return document.elementsFromPoint(box.left + 2, box.top + 2).some((el) => el.classList.contains("__cbc-dock"));
})()`;

// The cards of comments in the column are placed by their anchors, and a card whose anchor is off screen is hidden,
// as a user would not reach it. So the checks scroll the page to bring the anchors into view, and say so.
const FRAME_WAIT_MS = 150;

// Scrolls the page so the paragraph of anchor `mark` sits `top` px below the viewport's top edge.
const SCROLL_ANCHOR_TO_TOP = `((mark, top) => {
  const body = document.body;
  const anchor = document.querySelector('[data-test-anchor="' + mark + '"]');
  body.scrollTop += anchor.getBoundingClientRect().top - top;
})`;

// Whether the paragraph of anchor `mark` is inside the viewport.
const ANCHOR_VISIBLE = (mark) => `(() => {
  const r = document.querySelector('[data-test-anchor="${mark}"]').getBoundingClientRect();
  return r.top >= 0 && r.bottom <= innerHeight;
})()`;

// The middle of the page's visible body. A bottom sheet ends the body above it, so the body's middle is not the
// window's middle; scrollIntoView centres an element in the body.
const BODY_MIDDLE_Y = 'document.body.getBoundingClientRect().top + document.body.clientHeight / 2';
// The vertical centre of anchor `mark`'s paragraph in the viewport.
const ANCHOR_CENTRE_Y = (mark) => `(() => {
  const r = document.querySelector('[data-test-anchor="${mark}"]').getBoundingClientRect();
  return (r.top + r.bottom) / 2;
})()`;

// The tray's controls the spec names must be among the controls a state checks: they stay clickable in every state.
function assertNamed(checked, fragments, label) {
  for (const fragment of fragments) {
    assert.ok(checked.some((name) => name.includes(fragment)), `${label} checks ${fragment}`);
  }
}

const SHORTCUT_BUTTONS = ['"Rewrite"', '"Consolidate"', '"Explain"', '"Improve"', '"Shorten"', '"Verify"'];

// The Rewrite sentence the page's button queues, read from the table file the page loads.
const REWRITE_PAGE_SENTENCE = (() => {
  const context = {};
  vm.runInNewContext(readStatic('reply_shortcuts.js'), context, {filename: 'reply_shortcuts.js'});
  return context.REPLY_SHORTCUTS.find((row) => row.kind === 'rewrite').page;
})();
// The tray's two rows of shortcut buttons, top row first, each row's labels left to right.
const SHORTCUT_ROW_LABELS = `Array.from(document.querySelectorAll(".__cbc-shortcut-row")).map((row) =>
  Array.from(row.children).map((button) => button.textContent).join(","))`;
// Marks the Rewrite button so a press can name it.
const MARK_REWRITE = `(() => {
  const button = Array.from(document.querySelectorAll(".__cbc-shortcut"))
    .find((node) => node.textContent === "Rewrite");
  if (!button) return false;
  button.setAttribute("data-test-rewrite", "");
  return true;
})()`;

async function waitForSent(sent, count) {
  const deadline = Date.now() + WAIT_MS;
  while (sent.length < count) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${count} posted messages`);
    await sleep(POLL_MS);
  }
}

// Rewrite: a press queues one entry, a second press adds none, a refresh keeps the entry pending, and Send posts it
// with a comment as two numbered entries, the Rewrite entry first.
for (const size of WINDOW_SIZES) {
  const label = `${size.width}x${size.height}${size.touch ? ' (touch)' : ''}`;
  test(`Rewrite queues once, survives a refresh, and Send posts it with a comment at ${label}`, async () => {
    await withPlanPage(size, async (page, sent) => {
      const touch = Boolean(size.touch);
      const side = size.width >= RAIL_SIDE_MIN_WIDTH;
      assert.deepEqual(await page.evaluate(SHORTCUT_ROW_LABELS),
        ['Rewrite,Consolidate,Explain', 'Improve,Shorten,Verify'], `the tray shows the two rows at ${label}`);

      assert.equal(await page.evaluate(MARK_REWRITE), true, 'the tray has a Rewrite button');
      await pointerClick(page, '[data-test-rewrite]', {touch});
      await waitForPendingCount(page, 1);
      await pointerClick(page, '[data-test-rewrite]', {touch});
      await sleep(FRAME_WAIT_MS);
      assert.equal(await page.evaluate(CARD_COUNT), 1, 'a second Rewrite press adds no entry');

      await page.send('Page.reload', {});
      await waitFor(page, PAGE_READY, 'the tray after the refresh');
      await waitForPendingCount(page, 1);
      assert.equal(await page.evaluate(`${DRAFT_ENTRIES}[0].kind`), 'rewrite',
        'the refreshed draft still holds the queued Rewrite');

      assert.equal(await page.evaluate(MARK_ANCHORS), true, 'the template has long body paragraphs');
      await addComment(page, 'A', FIRST, touch);
      if (!side) await openTrayList(page, touch);
      await waitFor(page, '!document.querySelector(".__cbc-tray-send").disabled', 'Send to be ready');
      await pointerClick(page, '.__cbc-tray-send', {touch});
      await waitForSent(sent, 1);

      const lines = sent[0].content.split('\n');
      assert.match(lines[0], /\] \(2\)$/, 'the message counts two entries');
      assert.deepEqual(lines.slice(2, 4), ['1. ▸ Rewrite', `   ↳ ${REWRITE_PAGE_SENTENCE}`],
        'the first entry is the Rewrite name with its full sentence');
      assert.ok(lines.some((line) => line.includes(FIRST)), 'the second entry carries the typed comment');
    }, {sends: 1});
  });
}

for (const size of WINDOW_SIZES) {
  const label = `${size.width}x${size.height}${size.touch ? ' (touch)' : ''}`;
  test(`tray Edit, ×, and card click work with real pointer input at ${label}`, async () => {
    await withPlanPage(size, async (page) => {
      const touch = Boolean(size.touch);
      const side = size.width >= RAIL_SIDE_MIN_WIDTH;
      // Brings the anchors A and B into view, A near the top, and opens the bottom strip's list when it folds.
      const showAnchors = async () => {
        await page.evaluate('document.body.scrollTop = 0');
        await page.evaluate(`(${SCROLL_ANCHOR_TO_TOP})('A', 80)`);
        await sleep(FRAME_WAIT_MS);
        assert.equal(await page.evaluate(ANCHOR_VISIBLE('A')) && await page.evaluate(ANCHOR_VISIBLE('B')), true,
          'both comment anchors are in view');
        if (!side) await openTrayList(page, touch);
      };

      assert.equal(await page.evaluate(MARK_ANCHORS), true, 'the template has three long body paragraphs');
      await addComment(page, 'A', FIRST, touch);
      await addComment(page, 'B', SECOND, touch);
      await waitForPendingCount(page, 2);
      await showAnchors();
      const {checked: open} = await assertControlsReceivePointer(page, `${label}, drafts and the question open`,
        {roots: COMMENT_UI});
      assertNamed(open, ['__cbc-tray-send', '__cbc-tray-clear', ...SHORTCUT_BUTTONS],
        `${label}, drafts and the question open`);
      if (!side) assertNamed(open, ['__cbc-tray-expand'], `${label}, drafts and the question open`);
      assert.equal(open.filter((name) => name.startsWith(EDIT_BUTTON)).length, 2,
        `both comment cards hit-test their Edit button; checked: ${open.join(' | ')}`);

      // The pick is pressed on the question below the anchors, which scrolls the page down; the cards then come back.
      await pointerClick(page, '.fork .__cbc-pick', {touch});
      await waitForPendingCount(page, 3);
      await showAnchors();
      const {checked: picked} = await assertControlsReceivePointer(page, `${label}, drafts and a pick`,
        {roots: COMMENT_UI});
      assert.equal(picked.filter((name) => name.startsWith(EDIT_BUTTON)).length, 2,
        `both comment cards hit-test their Edit button after the pick; checked: ${picked.join(' | ')}`);
      assertNamed(picked, ['Rest as recommended', '__cbc-tray-send', '__cbc-tray-clear', ...SHORTCUT_BUTTONS],
        `${label}, drafts and a pick`);
      assert.equal(await page.evaluate(CORNER_HITS_DOCK), false,
        "the dock covers the rail's empty corner; its empty area must pass pointer input through");
      // The pick's card is in the column when its question is in view, so the same check covers its ×.
      await page.evaluate('document.querySelector(".fork .__cbc-pick").scrollIntoView({block: "center"})');
      await sleep(FRAME_WAIT_MS);
      await assertControlsReceivePointer(page, `${label}, drafts and the pick's question in view`, {roots: COMMENT_UI});
      await showAnchors();

      const editA = await markCard(page, 'A', FIRST);
      await pointerClick(page, `${editA} .__cbc-tray-edit-btn`, {touch});
      await waitForEditorHolding(page, FIRST);
      await assertControlsReceivePointer(page, `${label}, editor open on card A`, {roots: COMMENT_UI});
      await saveEditorShot(page, size);
      await page.send('Input.insertText', {text: FIRST_EDITED});
      await pressCtrlEnter(page);
      await assertSaved(page, FIRST_EDITED);

      const editB = await markCard(page, 'B', SECOND);
      await pointerClick(page, `${editB} .__cbc-tray-edit-btn`, {touch});
      await waitForEditorHolding(page, SECOND);
      await page.send('Input.insertText', {text: SECOND_EDITED});
      await pointerClick(page, '.__cbc-tray-header', {touch});
      await assertSaved(page, SECOND_EDITED);
      await assertControlsReceivePointer(page, `${label}, both cards edited`, {roots: COMMENT_UI});

      const removeA = await markCard(page, 'A', FIRST_EDITED);
      await pointerClick(page, `${removeA} .__cbc-tray-remove`, {touch});
      await waitForPendingCount(page, 2);
      assert.equal(await page.evaluate(`${CARD_TEXTS}.includes(${JSON.stringify(FIRST_EDITED)})`), false,
        'card A is gone');

      // Quote B is brought into the top band, still in view, so its card is reachable. A press scrolls the page up to
      // the quote: it ends with the quote in the middle, or at the page's top when the quote is too near the top to
      // reach the middle.
      await page.evaluate(`(${SCROLL_ANCHOR_TO_TOP})('B', 40)`);
      await sleep(FRAME_WAIT_MS);
      assert.equal(await page.evaluate(ANCHOR_VISIBLE('B')), true, 'quote B is in view before the press');
      const scrollBefore = await page.evaluate('document.body.scrollTop');
      assert.ok(scrollBefore > 0, 'the page is scrolled before the press');
      const cardB = await markCard(page, 'B', SECOND_EDITED);
      await pointerClick(page, `${cardB} .__cbc-tray-item-quote`, {touch});
      await waitFor(page, 'document.body.scrollTop === 0 || ' +
        `Math.abs((${ANCHOR_CENTRE_Y('B')}) - (${BODY_MIDDLE_Y})) < document.body.clientHeight / 4`,
      'quote B to come to the middle of the viewport, or the page to reach its top');
      assert.ok(await page.evaluate('document.body.scrollTop') < scrollBefore, 'the press scrolled the page up');
      await assertControlsReceivePointer(page, `${label}, after the card press`, {roots: COMMENT_UI});
    });
  });
}

// On a phone the bottom strip with an open question takes at most a tenth of the screen until the user opens the
// list, and the page's end scrolls clear of it.
test('at 411x830 the folded strip covers at most 10% of the height, before and after a pick', async () => {
  const size = WINDOW_SIZES.find((candidate) => candidate.width === 411);
  await withPlanPage(size, async (page) => {
    const assertSmall = async (what) => {
      await sleep(FRAME_WAIT_MS);
      const {cover, clear} = await page.evaluate(`(() => {
        const top = document.querySelector('.__cbc-dock').getBoundingClientRect().top;
        document.body.scrollTop = document.body.scrollHeight;
        return {cover: innerHeight - top, clear: document.body.getBoundingClientRect().bottom <= top + 0.5};
      })()`);
      assert.ok(cover <= size.height / 10, `${what}: the strip covers ${cover} px of ${size.height}`);
      assert.equal(clear, true, `${what}: the page's box ends above the strip`);
      await assertControlsReceivePointer(page, what, {roots: COMMENT_UI});
    };
    await assertSmall('an unanswered page');
    await page.evaluate('document.querySelector(".fork .__cbc-pick").scrollIntoView({block: "start"})');
    await pointerClick(page, '.fork .__cbc-pick', {touch: true});
    await waitForPendingCount(page, 1);
    await assertSmall('one pick pending and a question open');
  });
});

// The comment layer's rail: a right-hand column from 1360 px up, and on a hovering device a 40 px trigger strip —
// beside the body in the side layout, inside it as right padding in the bottom strip.
const RAIL_WIDTH = 320;
const TRIGGER_STRIP = 40;

// The right edge of the body's text column. Beside the side rail the body's right padding can hold the rail's strip.
const COLUMN_RIGHT = `(document.body.getBoundingClientRect().left + document.body.clientLeft + document.body.clientWidth
  - parseFloat(getComputedStyle(document.body).paddingRight))`;

// The body's rendered edges at the window's current size, read once.
const BODY_EDGES = `(() => {
  const rect = document.body.getBoundingClientRect();
  return {left: rect.left, right: ${COLUMN_RIGHT}, innerWidth: window.innerWidth,
    hovers: window.matchMedia('(hover: hover)').matches};
})()`;

// The left edge a page's own rule gives its body at a window size, and the right limit the rail leaves. A fixed margin
// keeps its 24 px and the padded body keeps 0. A centred column sits in the middle and moves left only by the part the
// strip covers, down to 0.
function expectedBody(kind, {innerWidth, hovers}) {
  const reserved = innerWidth >= RAIL_SIDE_MIN_WIDTH
    ? RAIL_WIDTH + (hovers ? TRIGGER_STRIP : 0)
    : 0;
  const limit = innerWidth - reserved;
  if (kind === 'fixed') return {left: 24, limit};
  if (kind === 'padded') return {left: 0, limit};
  const centred = (innerWidth - CENTRED_WIDTH) / 2;
  return {left: Math.max(0, Math.min(centred, limit - CENTRED_WIDTH)), limit};
}

// Waits until the body sits where its page's rule puts it at the window's size and its text column clears the rail. The
// layer places the body on the next frame after a resize, so the check polls; a body that never settles fails by name.
async function waitForBodyPlaced(page, kind, what) {
  const deadline = Date.now() + WAIT_MS;
  let edges;
  let want;
  do {
    edges = await page.evaluate(BODY_EDGES);
    want = expectedBody(kind, edges);
    if (Math.abs(edges.left - want.left) < 0.5 && edges.right <= want.limit + 0.5) return;
    await sleep(POLL_MS);
  } while (Date.now() < deadline);
  assert.equal(edges.left, want.left, `${what}: the body's left edge at ${edges.innerWidth} px`);
  assert.ok(edges.right <= want.limit + 0.5,
    `${what}: the text column's right edge (${edges.right}) clears the rail, which starts at ${want.limit}`);
}

// Each page's body keeps the place its own CSS gives it at every window size, through a resize to each other size and
// back and through the bottom strip's expand button. A queued comment shows the tray, which holds the expand button.
// The rail is a column from 1360 px up, so the resizes cross it.
for (const spec of BODY_PAGES) {
  for (const size of WINDOW_SIZES) {
    const label = `${size.width}x${size.height}${size.touch ? ' (touch)' : ''}`;
    test(`the ${spec.kind} page's body keeps its place at ${label}, through resizes and the tray list`, async () => {
      await withPlanPage(size, async (page) => {
        const touch = Boolean(size.touch);
        await waitForBodyPlaced(page, spec.kind, `${label}, as opened`);
        assert.equal(await page.evaluate(MARK_ANCHORS), true, 'the template has long body paragraphs');
        await addComment(page, 'A', FIRST, touch);
        await waitForBodyPlaced(page, spec.kind, `${label}, with a comment in the tray`);
        for (const width of [1024, 1920, size.width]) {
          await page.send('Emulation.setDeviceMetricsOverride',
            {width, height: size.height, deviceScaleFactor: 1, mobile: false});
          await waitForBodyPlaced(page, spec.kind, `${label}, resized to ${width} px`);
        }
        if (size.width < RAIL_SIDE_MIN_WIDTH) {
          await pointerClick(page, '.__cbc-tray-expand', {touch});
          await waitForBodyPlaced(page, spec.kind, `${label}, after the tray list's first toggle`);
          await pointerClick(page, '.__cbc-tray-expand', {touch});
          await waitForBodyPlaced(page, spec.kind, `${label}, after the tray list's second toggle`);
        }
      }, {pagePath: spec.path});
    });
  }
}

// The bottom strip reserves no column, so the body keeps the right margin its own CSS gives it; the side rail's strip
// takes that margin's place. Neither makes the body wider than the window.
const RIGHT_SIDE = `(() => {
  const body = document.body;
  return {margin: getComputedStyle(body).marginRight, gap: innerWidth - body.getBoundingClientRect().right,
    column: ${COLUMN_RIGHT}, innerWidth, sideways: body.scrollWidth - body.clientWidth};
})()`;

for (const size of WINDOW_SIZES.filter((s) => ['1920x955', '859x826', '954x730', '411x830']
  .includes(`${s.width}x${s.height}`))) {
  const label = `${size.width}x${size.height}${size.touch ? ' (touch)' : ''}`;
  test(`a body's own right margin stays under the comment layer at ${label}`, async () => {
    for (const spec of MARGIN_PAGES) {
      const read = (withLayer) => withPlanPage(size, async (page) => {
        await sleep(FRAME_WAIT_MS);
        if (withLayer && spec.kind === 'default-margin') await saveProofScreenshot(page);
        return page.evaluate(RIGHT_SIDE);
      }, {pagePath: spec.path, withLayer});
      const got = await read(true);
      const what = `${spec.kind} at ${label}: ${JSON.stringify(got)}`;
      // The template's own wide content can scroll a narrow body sideways without the layer too.
      assert.ok(got.gap >= -0.5 && (got.sideways <= 0 || (await read(false)).sideways > 0),
        `the layer adds no sideways overflow, ${what}`);
      if (size.width >= RAIL_SIDE_MIN_WIDTH) {
        assert.ok(got.column <= got.innerWidth - RAIL_WIDTH + 0.5, `the text clears the rail, ${what}`);
      } else if (spec.marginRight) {
        assert.equal(got.margin, spec.marginRight, `the body keeps its own right margin, ${what}`);
      }
    }
  });
}

// The side rail starts at 1360 px, where the text keeps 1000 px beside it. Below that the bottom strip takes over:
// the body reaches the window's right edge and a hovering device keeps the trigger's room as the body's right
// padding. A resize across the threshold ends in the fresh-load layout and keeps an unsent comment.
test('at 964 px with hover the bottom strip fills the width, and the threshold holds at 1359 and 1360 px', async () => {
  await withPlanPage({width: 964, height: 760, touch: false}, async (page) => {
    const railState = `(() => {
      const dock = document.querySelector('.__cbc-dock');
      const rect = document.body.getBoundingClientRect();
      return {
        side: dock.classList.contains('__cbc-dock-side'),
        bottom: dock.classList.contains('__cbc-dock-bottom'),
        right: rect.right,
        columnRight: ${COLUMN_RIGHT},
        innerWidth: window.innerWidth,
        padRight: parseFloat(getComputedStyle(document.body).paddingRight),
      };
    })()`;
    const assertStrip = async (what) => {
      const state = await page.evaluate(railState);
      assert.equal(state.bottom, true, `${what}: the rail is the bottom strip`);
      assert.equal(state.right, state.innerWidth,
        `${what}: the body's right edge (${state.right}) is the window's right edge`);
      assert.ok(state.padRight >= 40, `${what}: the trigger room is at least 40 px of right padding`);
    };
    const resize = async (width) => {
      await page.send('Emulation.setDeviceMetricsOverride',
        {width, height: 760, deviceScaleFactor: 1, mobile: false});
    };

    assert.equal(await page.evaluate('window.matchMedia("(hover: hover)").matches'), true,
      'the page has a hovering pointer');
    await waitFor(page, 'document.querySelector(".__cbc-dock").classList.contains("__cbc-dock-bottom")',
      'the bottom strip at 964 px');
    await assertStrip('964 px as opened');

    assert.equal(await page.evaluate(MARK_ANCHORS), true, 'the template has long body paragraphs');
    await addComment(page, 'A', FIRST, false);
    await waitForPendingCount(page, 1);
    await assertStrip('964 px with a comment in the tray');

    await resize(1359);
    await waitFor(page, 'document.querySelector(".__cbc-dock").classList.contains("__cbc-dock-bottom")',
      'the bottom strip at 1359 px');
    await assertStrip('1359 px');
    assert.equal(await page.evaluate(`${DRAFT_ENTRIES}.length`), 1, 'the draft survives 1359 px');

    await resize(1360);
    await waitFor(page, 'document.querySelector(".__cbc-dock").classList.contains("__cbc-dock-side")',
      'the side rail at 1360 px');
    await waitFor(page, 'document.querySelectorAll(".__cbc-gutter .__cbc-tray-item").length === 1',
      'the anchored card in the column at 1360 px');
    const side = await page.evaluate(railState);
    assert.ok(side.columnRight <= 1360 - RAIL_WIDTH - TRIGGER_STRIP,
      `the side rail keeps its 360 px reservation at 1360 px: the text column ends at ${side.columnRight}`);
    assert.equal(await page.evaluate(`${DRAFT_ENTRIES}.length`), 1, 'the draft survives 1360 px');

    await resize(964);
    await waitFor(page, 'document.querySelector(".__cbc-dock").classList.contains("__cbc-dock-bottom")',
      'the bottom strip again at 964 px');
    await assertStrip('964 px after the resize down');
    await waitFor(page, 'document.querySelectorAll(".__cbc-tray-list .__cbc-tray-item").length === 1',
      'the card back in the tray list at 964 px');
    assert.equal(await page.evaluate(`${DRAFT_ENTRIES}.length`), 1, 'the draft survives the resize down');
  }, {hovers: true});
});

// Bare-element rules a page may carry, one per element the spec names, none !important. Each sizes, spaces and boxes
// its elements. The svg rule is the one that grew the trigger's icon to 640 px.
const HOSTILE_PAGE_CSS = [
  'svg{width:100%;min-width:640px;height:auto;display:block;margin:20px;padding:12px;border:6px solid red}',
  'button{width:300px;height:90px;min-width:200px;padding:20px 30px;margin:14px;border:9px solid red;' +
    'box-sizing:content-box;display:block}',
  // The page's own divs nest, so a width or a height on them would push the page's content under the rail or over
  // its neighbours; the minimum width and the padding and border still change every layer div's box.
  'div{min-width:300px;padding:14px;border:5px dashed blue;box-sizing:content-box}',
  'span{display:block;width:120px;padding:8px;margin:6px;border:3px solid green;box-sizing:content-box}',
  'p{width:500px;max-width:200px;padding:12px;margin:20px;border:4px solid teal;box-sizing:content-box}',
  'textarea{width:600px;height:400px;min-height:300px;padding:30px;margin:20px;border:9px double black;' +
    'box-sizing:content-box;position:absolute}',
  // html and body keep their boxes: the body's margins are the layer's own, and a change to them moves the rail.
  '*:not(html):not(body){margin:7px;padding:5px;border:2px solid orange;box-sizing:content-box;position:relative}',
].join('\n');

const CHART_READY = 'document.querySelector(".page-chart") !== null';
// The page's own chart, as its rules size it: the content width the computed style gives the chart, and the content
// width of its figure. The page's rule makes the chart the figure's width, at least 640px.
const CHART_SIZE = `(() => {
  const chart = document.querySelector(".page-chart");
  const figure = chart.parentElement;
  return {
    width: parseFloat(getComputedStyle(chart).width),
    figure: parseFloat(getComputedStyle(figure).width),
  };
})()`;
const chartSize = (page) => page.evaluate(CHART_SIZE);

// Marks the third long body paragraph, C, which the popover check presses. False when the page has fewer than four.
const MARK_THIRD = `(() => {
  const paragraphs = Array.from(document.querySelectorAll('p')).filter((p) =>
    !p.closest('.fork, .__cbc-ui') && p.textContent.trim().length > 40 && p.getClientRects().length > 0);
  if (paragraphs.length < 4) return false;
  paragraphs[3].setAttribute('data-test-anchor', 'C');
  return true;
})()`;

// The boxes the comment layer draws, as the page shows them: width and height, and where each box sits. The trigger
// and side popover follow the block. The bottom strip and its controls stay fixed in the viewport.
const readLayerBoxes = (blockSelector, anchorSelector) => {
  const box = (el) => el.getBoundingClientRect();
  const size = (el) => ({w: Math.round(box(el).width), h: Math.round(box(el).height)});
  const place = (el) => ({...size(el), x: Math.round(box(el).left), y: Math.round(box(el).top)});
  // The x of a box that follows an element is fixed in the viewport; its y is measured from that element, since the
  // page's own content moves with its rules.
  const followingY = (el, ref) => ({
    ...size(el),
    x: Math.round(box(el).left),
    dy: Math.round(box(el).top - box(ref).top),
  });
  const block = document.querySelector(blockSelector);
  const anchor = document.querySelector(anchorSelector);
  const popover = document.querySelector('.__cbc-popover');
  const trigger = document.querySelector('.__cbc-trigger');
  const card = document.querySelector('.__cbc-tray-item');
  // A card in the column follows its anchor; a card in the tray's list sits in the fixed dock.
  const inColumn = card.closest('.__cbc-gutter') !== null;
  return {
    trigger: trigger ? followingY(trigger, block) : null,
    card: inColumn ? followingY(card, anchor) : place(card),
    tray: place(document.querySelector('.__cbc-tray')),
    popover: popover && popover.closest('.__cbc-dock-side') ? followingY(popover, block)
      : popover ? place(popover) : null,
    shortcuts: Array.from(document.querySelectorAll('.__cbc-shortcut')).map(size),
    icons: Array.from(document.querySelectorAll('.__cbc-ui svg')).map(size),
    // Each shape of a rendered icon. An icon inside a hidden control (display: none) has no box on any page, so it is
    // skipped. A horizontal line has no height, so a shape counts as drawn when its box has some size.
    shapes: Array.from(document.querySelectorAll('.__cbc-ui svg'))
      .filter((svg) => box(svg).width > 0)
      .flatMap((svg) => Array.from(svg.querySelectorAll('*')).map(size)),
  };
};
const layerBoxesCall = (blockSelector, anchorSelector) =>
  `(${readLayerBoxes})(${JSON.stringify(blockSelector)}, ${JSON.stringify(anchorSelector)})`;
const TRIGGER_SHOWN = 'getComputedStyle(document.querySelector(".__cbc-trigger")).display !== "none"';

// Moves the pointer over the element `selector` names, at the middle of the part the viewport shows, so the page
// shows its trigger. A block that lies below the fold is hovered where it is visible.
async function hoverCentre(page, selector) {
  const {x, y} = await page.evaluate(`(() => {
    const r = document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect();
    const top = Math.max(r.top, 0);
    const bottom = Math.min(r.bottom, innerHeight);
    return {x: r.left + r.width / 2, y: (top + bottom) / 2};
  })()`);
  await page.send('Input.dispatchMouseEvent', {type: 'mouseMoved', x, y});
}

// Scrolls the body until the paragraph of anchor `mark` sits near the top of the viewport.
async function scrollAnchorToTop(page, mark) {
  await page.evaluate(`(${SCROLL_ANCHOR_TO_TOP})('${mark}', 80)`);
  await sleep(FRAME_WAIT_MS);
}

// Adds two comments on anchors A and B, reads the boxes with the trigger shown for C (a block without a comment, so
// the pointer's move onto it opens the trigger) and the card of A in view, then reads the popover opened on C. The
// page's own rules may move the paragraphs, so every box is read against its anchor or against the fixed dock.
async function layerBoxes(page, size) {
  const touch = Boolean(size.touch);
  const side = size.width >= RAIL_SIDE_MIN_WIDTH;
  const anchorA = '[data-test-anchor="A"]';
  const blockC = '[data-test-anchor="C"]';
  assert.equal(await page.evaluate(MARK_ANCHORS), true, 'the template has long body paragraphs');
  assert.equal(await page.evaluate(MARK_THIRD), true, 'the template has a third long body paragraph');
  // A touch window's bottom sheet covers the lower part of the viewport, so each anchor is pressed from the top band.
  if (touch) await scrollAnchorToTop(page, 'A');
  await addComment(page, 'A', FIRST, touch);
  if (touch) await scrollAnchorToTop(page, 'B');
  await addComment(page, 'B', SECOND, touch);
  await waitForPendingCount(page, 2);
  if (!side) await openTrayList(page, touch);
  await page.evaluate(`(${SCROLL_ANCHOR_TO_TOP})('A', 80)`);
  await sleep(FRAME_WAIT_MS);
  await hoverCentre(page, blockC);
  // A device that does not hover shows no trigger, so a touch window reads the trigger's box as it is.
  if (!touch) await waitFor(page, TRIGGER_SHOWN, 'the trigger to show for block C');
  const shown = await page.evaluate(layerBoxesCall(blockC, anchorA));
  // Leave room below C for the side popover and above it for both cards. On touch, keep C above the sheet.
  await page.evaluate(`(${SCROLL_ANCHOR_TO_TOP})('C', ${touch ? 0 : 360})`);
  await sleep(FRAME_WAIT_MS);
  await pointerClick(page, blockC, {touch});
  await waitFor(page, 'document.querySelector(".__cbc-popover") !== null', 'the popover to open');
  const opened = await page.evaluate(layerBoxesCall(blockC, anchorA));
  return {...shown, popover: opened.popover};
}

for (const size of WINDOW_SIZES) {
  const label = `${size.width}x${size.height}${size.touch ? ' (touch)' : ''}`;
  test(`bare-element page rules leave the comment layer's boxes where they are at ${label}`, async () => {
    const hovers = !size.touch;
    const plain = await withPlanPage(size, (page) => layerBoxes(page, size), {hovers});
    const hostile = await withPlanPage(size, (page) => layerBoxes(page, size), {pageCss: HOSTILE_PAGE_CSS, hovers});
    assert.deepEqual(hostile, plain, 'the boxes under the page rules match the boxes without them');
    // Equal boxes would also hold for two blank icons, so each icon shape must be drawn on both pages.
    for (const [name, boxes] of [['without', plain], ['under', hostile]]) {
      assert.ok(boxes.shapes.length > 0, `the layer draws its icons ${name} the page rules`);
      assert.ok(boxes.shapes.every((shape) => shape.w + shape.h > 0),
        `every icon shape has a box ${name} the page rules: ${JSON.stringify(boxes.shapes)}`);
    }
  });
  test(`the page's own svg chart keeps the box the page gives it, with or without the layer, at ${label}`, async () => {
    // The layer scrolls the body in its own box, so the body's width differs with the layer; the chart's own rule is
    // what the check reads: the chart is as wide as its figure, and never narrower than the page's 640px minimum.
    for (const withLayer of [true, false]) {
      const chart = await withPlanPage(size, chartSize, {pageCss: HOSTILE_PAGE_CSS, withLayer});
      assert.equal(chart.width, Math.max(640, chart.figure),
        `the page's rule sizes the chart with ${withLayer ? 'the layer' : 'no layer'}`);
    }
  });
}

// Selects the middle words of anchor A, as a finger or a drag leaves them, and returns the words.
const SELECT_WORDS = `(() => {
  const text = document.querySelector('[data-test-anchor="A"]').firstChild;
  const range = document.createRange();
  range.setStart(text, 4);
  range.setEnd(text, 16);
  getSelection().removeAllRanges();
  getSelection().addRange(range);
  return range.toString().replace(/\\s+/g, ' ').trim();
})()`;
const SELECTION_BUTTON_SHOWN = '!!document.querySelector(".__cbc-selection-trigger")?.getClientRects().length';
// Where the button stands against the selected words.
const SELECTION_BUTTON_PLACE = `(() => {
  const button = document.querySelector('.__cbc-selection-trigger');
  const box = button.getBoundingClientRect();
  const rects = Array.from(getSelection().getRangeAt(0).getClientRects());
  const end = rects[rects.length - 1];
  return {
    size: box.width,
    name: button.getAttribute('aria-label'),
    inside: box.left >= 0 && box.top >= 0 && box.right <= innerWidth && box.bottom <= innerHeight,
    covers: rects.some((r) => box.left < r.right && box.right > r.left && box.top < r.bottom && box.bottom > r.top),
    below: box.top - end.bottom,
    aside: Math.abs(box.left + box.width / 2 - end.right),
  };
})()`;
// A selection from one passage into the next.
const SELECT_TWO_PASSAGES = `(() => {
  const a = document.querySelector('[data-test-anchor="A"]').firstChild;
  const b = document.querySelector('[data-test-anchor="B"]').firstChild;
  getSelection().setBaseAndExtent(a, 4, b, 6);
})()`;
// Longer than the button's wait for a selection to settle.
const SETTLED_MS = 500;

for (const size of WINDOW_SIZES.filter((s) => ['1920x955', '859x826', '411x830'].includes(`${s.width}x${s.height}`))) {
  const touch = Boolean(size.touch);
  test(`selected words get a comment button beside them at ${size.width}x${size.height}`, async () => {
    await withPlanPage(size, async (page) => {
      assert.equal(await page.evaluate(MARK_ANCHORS), true, 'the template has long body paragraphs');
      await scrollAnchorToTop(page, 'A');
      const words = await page.evaluate(SELECT_WORDS);
      await waitFor(page, SELECTION_BUTTON_SHOWN, 'the button beside the words');
      await saveProofScreenshot(page);
      const place = await page.evaluate(SELECTION_BUTTON_PLACE);
      assert.equal(place.name, 'Comment on the selected words');
      assert.ok(place.inside && !place.covers, `the button covers no word: ${JSON.stringify(place)}`);
      assert.ok(place.below > 0 && place.below <= 40 && place.aside <= 40, `beside the end: ${JSON.stringify(place)}`);
      if (touch) assert.ok(place.size >= 40 && place.below >= 24, `clear of the handle: ${JSON.stringify(place)}`);

      await page.evaluate(SELECT_TWO_PASSAGES);
      await sleep(SETTLED_MS);
      assert.equal(await page.evaluate(SELECTION_BUTTON_SHOWN), false, 'two passages get no button');

      await page.evaluate(SELECT_WORDS);
      await waitFor(page, SELECTION_BUTTON_SHOWN, 'the button to come back');
      // A tap can clear the selection before its click arrives.
      if (touch) await page.evaluate('getSelection().removeAllRanges()');
      await pointerClick(page, '.__cbc-selection-trigger', {touch});
      await waitFor(page, 'document.querySelector(".__cbc-popover textarea") !== null', 'the box to open');
      assert.equal(await page.evaluate('document.querySelector(".__cbc-popover textarea").value'), `“${words}” `);
      assert.equal(await page.evaluate(SELECTION_BUTTON_SHOWN), false, 'the open box has the button gone');
    }, {hovers: !touch});
  });
}
