// ---------------------------------------------------------------------------
// Option picks on a plan page in a headless Chrome. The test serves
// prompts/plan_template.html as a plan of session OWNER, with the script tags the
// server injects into an artifact page, and opens it with a viewing hash that
// names another session, the way a page opened from another session's chat is.
//
// Checks:
// - the page's own parser reads the shared fixture (rust/.../tests/data/plan_template_forks.json),
//   the browser side of the fixture that artifact_check.rs asserts on the Rust side;
// - each option is a button, and no text box stands beside the options;
// - two picks and one comment share one tray and one Send; the Send posts one message at once, to the session a
//   comment on the page reaches (the session named in the address, or the session the app shows inside the plan
//   panel);
// - a send from a page opened on its own reaches its archived session, and the tray reports it sent;
// - the bottom-sheet tray folds to one line and expands on tap; with every question picked neither the no-pick line
//   nor Rest as recommended shows, and with nothing pending no panel covers the plan.
//
// - with one pick made and one pending comment open, no floating control of the page layer (the tray, the shortcut
//   buttons, the anchored comment cards, the comment trigger and the composer) covers a content box at any scroll
//   position, at each viewport width, and every control stays inside the viewport;
// - at each window size in dev/window-sizes.json, with one pick and two pending comments, every comment-UI control and
//   option pick receives pointer input at each scroll position, in the drafts state and with the editor open; page
//   content that the expanded bottom sheet covers is exempt by the rule in web/tests/lib/hit_test.js.
//
// Every click in this suite is real pointer input (pointerClick and pointerClickEl in web/tests/lib/hit_test.js): a
// press on a comment-UI control, and a press on page text that opens a comment. A press at a control's centre is
// refused when another element covers that centre. Setting a text box's value is not a click, so it stays a script.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
// CHARLIEBOT_COVER_PAGE names the plan page the cover checks open, in place of the template.
// CHARLIEBOT_COVER_SHOTS names a file prefix: the cover checks save screenshots as <prefix>_<width>px_<state>_<label>.png.
// CHARLIEBOT_TASK_A_SHOTS names a file prefix for the three-size Task A state screenshots.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const {iconTable, iconTableScript, readStatic, ARTIFACT_COMMENTS_PARTS} = require('./lib/static_sources');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {until} = require('./session_page_fixture');
const {
  acceptChatPost, answerChatRequest, chatPageState, createChatStore, openChatPage, waitForComposer, waitForHistory,
} = require('./chat_page.fixture');
const {RECORD_POST_KEEPALIVE, readPendingSendRecord} = require('./lib/comment_post_probe');
const {
  EXPANDED_SHEET,
  assertControlsReceivePointer,
  hitTestControls,
  pointerClick,
  pointerClickEl,
} = require('./lib/hit_test');

const WEB_DIR = path.join(__dirname, '..');
const REPO_DIR = path.join(WEB_DIR, '..');
const TEMPLATE_PATH = path.join(REPO_DIR, 'prompts', 'plan_template.html');
// The plan page the cover checks open: the template, or the page CHARLIEBOT_COVER_PAGE names (a real plan on the host).
const COVER_PAGE_PATH = process.env.CHARLIEBOT_COVER_PAGE || TEMPLATE_PATH;
const TASK_A_SHOTS_PREFIX = process.env.CHARLIEBOT_TASK_A_SHOTS;
const FIXTURE_PATH = path.join(REPO_DIR, 'rust', 'crates', 'features', 'artifacts', 'tests', 'data',
  'plan_template_forks.json');
const ICON_PARITY_PATH = path.join(WEB_DIR, 'tests', 'icons_parity.json');
const OWNER = 'owner-session';
const VIEWER = 'viewer-session';
const PAGE_PATH = `/sessions/${OWNER}/artifacts/plan_picks.html`;
// The session the app shows when the page sits in the plan panel: the panel's live accessor reports it.
const LIVE = 'live-session';
// The plan panel: a page whose iframe holds the plan page, opened with the panel's marker in its hash.
const PANEL_PATH = '/panel/plan_picks_panel.html';
const PANEL_HTML = '<!doctype html><html><body>' +
  `<script>window.planPanel = {currentSessionId: () => ${JSON.stringify(LIVE)}};</script>` +
  `<iframe id="panel" src="${PAGE_PATH}#cbsession=${OWNER}&amp;cbpanel=1"></iframe>` +
  '</body></html>';
// The same panel with its frame not displayed, as the hidden Plans tab holds a plan page.
const HIDDEN_PANEL_PATH = `${PANEL_PATH}?hidden`;
const PAGE_READY = 'typeof window.__cbcPageForks === "function" && !!document.querySelector(".__cbc-tray")';
const PANEL_READY = '(() => { const frame = document.getElementById("panel"); ' +
  'const doc = frame && frame.contentDocument; return !!doc && !!doc.defaultView && ' +
  'typeof doc.defaultView.__cbcPageForks === "function" && !!doc.querySelector(".__cbc-tray"); })()';
// A send posts at once; the wait leaves room for the request and its render.
const SEND_WAIT_MS = 1500;
// The tray's list is rebuilt on the next animation frame, so a count read straight after a click waits for one.
const FRAME_WAIT_MS = 100;
// The page's open questions that have option buttons, in page order.
const PICKABLE_FORKS = '(() => Array.from(document.querySelectorAll(".fork"))' +
  '.filter((fork) => fork.querySelector(".__cbc-pick")))()';
// The first option button of the page's first open question.
const FIRST_PICK = `${PICKABLE_FORKS}[0].querySelector(".__cbc-pick")`;
// The page paragraphs that a press on the text opens a comment on: body text outside the forks and the comment layers.
const PAGE_PARAGRAPHS = '(Array.from(document.querySelectorAll("p")).filter((p) =>' +
  ' !p.closest(".fork, .__cbc-ui") && p.textContent.trim().length > 40 && p.getClientRects().length > 0))';

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// `reply` is the status and body the fake server answers each message post with. `pagePath` names the
// address the page is served at, so a genre's own file name reaches the page's pick pattern. `sessionDetail`
// is the body the fake server answers each session fetch with. `postControl.mode` answers each message post:
// 'answer' replies at once, 'hold' keeps each reply in postControl.held until the test calls it, and 'down' drops
// the connection. postControl.attempts counts the posts that arrive. `stored` is the answers the server holds for the
// page, which the page asks for once it is first on screen. With `holdAnswers`, each of those reads waits in that array
// for the test to call it with a status; `holdNames` does the same for each session fetch.
function serve(sent, sourcePath, reply = {status: 202, body: {status: 'accepted'}}, pagePath = PAGE_PATH,
  sessionDetail = {name: 'Viewing session'}, postControl = {mode: 'answer', attempts: 0, held: []},
  stored = {}, holdAnswers = null, holdNames = null) {
  const template = fs.readFileSync(sourcePath, 'utf8');
  const tags = `<script>window.__cbcServerSessionId=${JSON.stringify(OWNER)};</script>\n` +
    `<script>${iconTableScript()}</script>\n` +
    '<script src="/static/js/icons.js"></script>\n' +
    '<script src="/static/js/chat/pending-send.js"></script>\n' +
    '<script src="/static/js/comment_post.js"></script>\n' +
    '<script src="/static/js/reply_shortcuts.js"></script>\n' +
    '<script src="/static/features/artifacts/fork-counts.js"></script>\n' +
    ARTIFACT_COMMENTS_PARTS.map((name) => `<script src="/static/features/artifacts/${name}"></script>`).join('\n');
  const page = template.replace('</body>', `${tags}\n</body>`);
  const chatStore = createChatStore(VIEWER);
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    if (req.method === 'POST' && url.pathname.startsWith('/api/chat/') && url.pathname.endsWith('/message')) {
      postControl.attempts += 1;
      if (postControl.mode === 'down') {
        req.socket.destroy();
        return;
      }
      let body = '';
      req.on('data', (chunk) => { body += chunk; });
      req.on('end', () => {
        const session = url.pathname.split('/')[3];
        const message = JSON.parse(body);
        sent.push({session, body: message});
        // The server holds a message it takes at once; a held answer does not hold the message back.
        if (session === chatStore.sessionId) acceptChatPost(chatStore, message);
        const answer = () => {
          res.writeHead(reply.status, {'Content-Type': 'application/json'});
          res.end(JSON.stringify(reply.body));
        };
        if (postControl.mode === 'hold') postControl.held.push(answer);
        else answer();
      });
      return;
    }
    const statics = {
      '/static/js/icons.js': path.join(WEB_DIR, 'static', 'js', 'icons.js'),
      '/static/js/chat/pending-send.js': path.join(WEB_DIR, 'static', 'js', 'chat', 'pending-send.js'),
      '/static/js/comment_post.js': path.join(WEB_DIR, 'static', 'js', 'comment_post.js'),
      '/static/js/reply_shortcuts.js': path.join(WEB_DIR, 'static', 'js', 'reply_shortcuts.js'),
      '/static/features/artifacts/fork-counts.js':
        path.join(WEB_DIR, 'features', 'artifacts', 'static', 'fork-counts.js'),
      ...Object.fromEntries(ARTIFACT_COMMENTS_PARTS.map((name) => [
        `/static/features/artifacts/${name}`, path.join(WEB_DIR, 'features', 'artifacts', 'static', name),
      ])),
    };
    if (answerChatRequest(req, res, chatStore)) return;
    if (req.method === 'GET' && url.pathname === pagePath) {
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      res.end(page);
      return;
    }
    if (req.method === 'GET' && url.pathname === PANEL_PATH) {
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      res.end(url.searchParams.has('hidden') ? PANEL_HTML.replace('<iframe ', '<iframe hidden ') : PANEL_HTML);
      return;
    }
    if (req.method === 'GET' && url.pathname === '/api/artifacts/page-answers') {
      res.setHeader('Content-Type', 'application/json; charset=utf-8');
      const answer = (status) => {
        res.statusCode = status;
        res.end(JSON.stringify({answers: stored}));
      };
      if (holdAnswers) holdAnswers.push(answer);
      else answer(200);
      return;
    }
    // The tray names its target session; a name the server does not answer would fall back to the page owner.
    if (req.method === 'GET' && url.pathname.startsWith('/api/sessions/')) {
      const answer = (status) => {
        res.writeHead(status, {'Content-Type': 'application/json; charset=utf-8'});
        res.end(JSON.stringify(sessionDetail));
      };
      if (holdNames) holdNames.push(answer);
      else answer(200);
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
    server.listen(0, '127.0.0.1', () => resolve({
      server, chatStore, base: `http://127.0.0.1:${server.address().port}`,
    }));
  });
}

// Opens `url` and waits until the expression `ready` is true in the page. With `inBackground` the page loads in a tab
// behind another one, as a link opened in a new background tab does: `load` fires, and the page gets no animation frame
// until the tab is shown. The tab is shown once `load` has fired.
async function openPage(cdp, url, viewport, ready, inBackground) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  if (viewport) {
    await page.send('Emulation.setDeviceMetricsOverride',
      {width: viewport.width, height: viewport.height, deviceScaleFactor: viewport.scale || 1, mobile: false});
    if (viewport.touch) await page.send('Emulation.setTouchEmulationEnabled', {enabled: true, maxTouchPoints: 1});
  }
  if (inBackground) await cdp.send('Target.createTarget', {url: 'about:blank'});
  await page.send('Page.navigate', {url});
  await until(() => page.evaluate(ready), 'the tray');
  if (inBackground) {
    await until(() => page.evaluate('document.readyState === "complete"'), 'the load event');
    assert.equal(await page.evaluate('document.visibilityState'), 'hidden', 'the page loaded behind the other tab');
    await page.send('Page.bringToFront');
  }
  return page;
}

// The page as a check sees it when it sits in the plan panel: each expression runs in the panel iframe's document, with
// the frame's own viewport size, and a press lands at the frame's content box in the top page (frameOrigin).
function inPanelFrame(page) {
  return {
    evaluate: (expression) => page.evaluate(
      '((frame) => ((document, innerWidth, innerHeight) => (' + expression + '))(frame.contentDocument, ' +
      'frame.contentWindow.innerWidth, frame.contentWindow.innerHeight))(document.getElementById("panel"))'),
    send: page.send.bind(page),
    // The content box starts inside the iframe's border, so the origin is the border box's corner plus the border.
    frameOrigin: () => page.evaluate('(() => { const frame = document.getElementById("panel");' +
      ' const r = frame.getBoundingClientRect();' +
      ' return {x: r.left + frame.clientLeft, y: r.top + frame.clientTop}; })()'),
  };
}

// Runs one check against a served page, then tears everything down. The page is the template unless `source` names
// another file, and the browser opens `url`: by default the plan page opened from the viewing session. `inFrame` gives
// the check the plan page inside the plan panel. A viewport, when given, is set before the page loads. `pagePath`
// moves the address the page is served at, and `sessionDetail` the body each session fetch is answered with.
// `postControl` answers the message posts as `serve` describes, and `inBackground` opens the page as `openPage`
// describes. The check gets the browser's CDP client third, for
// the tests that close the page's tab.
async function withPlanPage(check, {
  viewport,
  source = TEMPLATE_PATH,
  url = `${PAGE_PATH}#cbsession=${VIEWER}`,
  ready = PAGE_READY,
  inFrame = false,
  reply,
  pagePath = PAGE_PATH,
  sessionDetail,
  postControl,
  stored,
  holdAnswers,
  holdNames,
  inBackground = false,
} = {}) {
  const sent = [];
  const {server, base, chatStore} = await serve(sent, source, reply, pagePath, sessionDetail, postControl, stored,
    holdAnswers, holdNames);
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'artifact-picks-chrome-'));
  let chrome = null;
  try {
    // The desktop input profile: the page reads a hovering pointer, as a desktop window does at every width here.
    const {INPUT_BROWSER_ARGS} = await import('../../dev/improve/ux-input-profile.mjs');
    chrome = await launchChrome(profileDir, null, INPUT_BROWSER_ARGS);
    const page = await openPage(chrome.cdp, `${base}${url}`, viewport, ready, inBackground);
    await check(inFrame ? inPanelFrame(page) : page, sent, chrome.cdp, chatStore);
  } finally {
    if (chrome) stopChrome(chrome);
    server.closeAllConnections();
    server.close();
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
}

test('the icon table the page embeds is the Rust table for the parity keys', () => {
  const parity = JSON.parse(fs.readFileSync(ICON_PARITY_PATH, 'utf8')).script;
  const expected = JSON.parse(parity.replace(/^window\.CB_ICON_TABLE = /, '').replace(/;\n$/, ''));
  const table = iconTable();
  for (const key of Object.keys(expected)) assert.deepEqual(table[key], expected[key], `icon ${key}`);
});

// The not-a-question option: its button label, and the prefix of the answer its pick sends.
const NAQ_LABEL = 'This should not be a question';
const NAQ_PREFIX = `${NAQ_LABEL} → `;
// The fixture's recommended option, the one the not-a-question button names.
function recommendedOptionOf(fixture) {
  return fixture[0].options.find((option) => option.name === fixture[0].rec);
}

test('the browser parser reads the shared fixture and offers a button per option, no text box', async () => {
  await withPlanPage(async (page) => {
    const fixture = JSON.parse(fs.readFileSync(FIXTURE_PATH, 'utf8'));
    assert.deepEqual(await page.evaluate('window.__cbcPageForks()'), fixture);

    const buttons = await page.evaluate(
      'Array.from(document.querySelectorAll(".__cbc-picks button")).map((button) => button.textContent)');
    assert.deepEqual(buttons, [
      ...fixture[0].options.map((option) => option.name),
      `${NAQ_LABEL}Recommended: ${recommendedOptionOf(fixture).name}`,
    ]);
    assert.equal(await page.evaluate('document.querySelectorAll(".__cbc-picks textarea, .__cbc-picks input").length'), 0);
  });
});

// The page address of a link to fork-2, as the app stamps it with the viewing session. fork-2 stands near the page's end,
// so how high it can stand depends on the room that the bottom strip has taken from the page.
const LINKED_SECTION_URL = vm.runInNewContext(
  `${readStatic('artifact-link.js')}\nstampViewingSessionFragment(href, session)`,
  {href: `${PAGE_PATH}#fork-2`, session: VIEWER, Intl});
const PHONE = {width: 411, height: 830, touch: true};
const SECTION_WAIT_MS = 5000;

// Waits until the page has loaded, the bottom strip has its room and fork-2 stands in the upper half of the window. The
// failure names the last place read.
async function waitForLinkedSection(page) {
  let at = null;
  try {
    await until(async () => {
      at = await page.evaluate(`(() => {
        const strip = document.querySelector('.__cbc-dock-bottom');
        return {
          top: document.getElementById('fork-2').getBoundingClientRect().top,
          height: innerHeight,
          laidOut: document.readyState === 'complete' && strip !== null &&
            Math.abs(document.body.getBoundingClientRect().bottom - strip.getBoundingClientRect().top) < 1,
        };
      })()`);
      return at.laidOut && at.top >= 0 && at.top < at.height / 2;
    }, 'the linked section', SECTION_WAIT_MS);
  } catch (error) {
    await saveProofScreenshot(page);
    assert.fail(`${error.message}; last read: ${JSON.stringify(at)}`);
  }
  await saveProofScreenshot(page);
}

test('a stamped link that names a section opens at it and answers to the stamped session', async () => {
  await withPlanPage(async (page) => {
    await waitForLinkedSection(page);
    assert.equal(await page.evaluate('window.__cbcResolveSessionId(location.hash)'), VIEWER);
  }, {url: LINKED_SECTION_URL, viewport: PHONE});
});

test('a stamped link opened in a background tab stands at its section once the tab is shown', async () => {
  await withPlanPage(waitForLinkedSection, {url: LINKED_SECTION_URL, viewport: PHONE, inBackground: true});
});

// A wheel turn is an input event; a scroll from find in page or a phone's status bar is only a scroll event.
const SCROLLS_TO_TOP = {
  'by the wheel': (page) => page.send('Input.dispatchMouseEvent',
    {type: 'mouseWheel', x: 200, y: 200, deltaX: 0, deltaY: -10000}),
  'with no input event': (page) => page.evaluate('document.body.scrollTop = 0'),
};
for (const [how, scrollToTop] of Object.entries(SCROLLS_TO_TOP)) {
  test(`a reader who left the linked section ${how} stays there when the strip changes`, async () => {
    const fork = forkFixture();
    const held = [];
    const stripHeight = 'document.querySelector(".__cbc-dock-bottom").getBoundingClientRect().height';
    await withPlanPage(async (page) => {
      await waitForLinkedSection(page);
      await until(async () => (await page.evaluate(TRAY_LINE))?.[0] === LOOKUP_LINE[0], 'the lookup line');
      await scrollToTop(page);
      await until(() => page.evaluate('document.body.scrollTop === 0'), 'the top of the page');
      const before = await page.evaluate(stripHeight);
      await until(() => held.length > 0, 'the held lookup request');
      held[0](200);
      await until(async () => (await page.evaluate(stripHeight)) < before, 'the strip without its question line');
      assert.equal(await page.evaluate('document.body.scrollTop'), 0);
    }, {
      url: LINKED_SECTION_URL, viewport: PHONE, holdAnswers: held,
      stored: {[`Q${fork.n}`]: fork.options[0].text},
    });
  });
}

// The diff view opens every fold that holds a change and marks the changed leaves. A fold is an item's explainer, and
// its derivation lines can read like option lines. The fixture is the annotator's own output (plan_diff::annotate) for
// the template with one derivation line added inside the first fork's fold; its named fork options are the template's.
const DIFF_VIEW_PATH = path.join(__dirname, 'fixtures', 'plan_diff_view.html');

test('a diff-view plan page offers one button per named fork option, and an opened fold adds none', async () => {
  await withPlanPage(async (page) => {
    const fixture = JSON.parse(fs.readFileSync(FIXTURE_PATH, 'utf8'));
    await sleep(FRAME_WAIT_MS);
    assert.equal(await page.evaluate('document.querySelectorAll("details[open]").length > 0'), true,
      'the fixture carries the opened fold the diff view renders');
    assert.equal(await page.evaluate('document.querySelectorAll(".__cbc-picks button").length'),
      fixture[0].options.length + 1, 'one button per named fork option, plus the not-a-question button');
    assert.equal(await page.evaluate('document.querySelectorAll("details .__cbc-pick").length'), 0,
      'the opened fold holds no option button');
  }, {source: DIFF_VIEW_PATH});
});

// The template has one open question. Two picks need a second one, so the two-pick checks serve the template with this
// question added after its last section. Its number and its options are the ones the entries below name.
const SECOND_QUESTION_NUMBER = '3';
const SECOND_QUESTION_OPTION = '「first」: run the check before the change.';
const SECOND_QUESTION = `    <section class="plan-section">
      <h2><span class="n">7</span> Run order</h2>
      <div class="fork">
        <p class="q"><span class="fn">${SECOND_QUESTION_NUMBER}</span> Which order should the steps run in?</p>
        <ul>
          <li>${SECOND_QUESTION_OPTION}
          <li>「second」: run the change before the check.
        </ul>
        <p class="rec"><b>Recommendation:</b> 「first」, because the check guards the change.</p>
      </div>
    </section>
`;

// A question answered in the older form: no resolved line, and the answer is written in the rec line, which names
// the chosen option first. Its options are the page's own, so the question is pickable like any open one.
const OLDER_FORM_NUMBER = '4';
const OLDER_FORM_OPTION = '「keep」: leave the sessions at the root.';
const OLDER_FORM_QUESTION = `    <section class="plan-section">
      <h2><span class="n">7</span> Session roots</h2>
      <div class="fork">
        <p class="q"><span class="fn">${OLDER_FORM_NUMBER}</span> Where should the five sessions hang?</p>
        <ul>
          <li>${OLDER_FORM_OPTION}
          <li>「move」: hang them under the line.
        </ul>
        <p class="rec">已选「keep」（你在评论里选的；我原先推荐「move」）：they stay at the root.</p>
      </div>
    </section>
`;

// Runs one check against the template with `question` added after its last section, then removes the copy it served.
async function withExtraQuestion(question, check, options = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'artifact-picks-questions-'));
  try {
    const html = fs.readFileSync(TEMPLATE_PATH, 'utf8');
    const at = html.indexOf('  </main>');
    if (at === -1) throw new Error('the template has no main element to add a question to');
    const source = path.join(dir, 'plan_extra_question.html');
    fs.writeFileSync(source, html.slice(0, at) + question + html.slice(at));
    await withPlanPage(check, {...options, source});
  } finally {
    fs.rmSync(dir, {recursive: true, force: true});
  }
}

// Runs one check against the template with the second open question.
function withTwoQuestionPage(check, options = {}) {
  return withExtraQuestion(SECOND_QUESTION, check, options);
}

// Writes a comment on the page paragraph at `index`, with real pointer input: a press on the text opens the composer,
// the text goes into its box, and a press on Add puts the comment in the tray.
async function commentOnParagraph(page, index, text) {
  await pointerClickEl(page, `${PAGE_PARAGRAPHS}[${index}]`);
  await page.evaluate(`document.querySelector('.__cbc-popover textarea').value = ${JSON.stringify(text)}`);
  await pointerClick(page, '.__cbc-add');
}

// Picks the first option of each of the two open questions, then writes one comment on a paragraph. Returns what
// the tray shows: its count of trays and Send buttons, and its header.
async function pickTwoAndComment(page) {
  await pointerClickEl(page, `${PICKABLE_FORKS}[0].querySelector(".__cbc-pick")`);
  await pointerClickEl(page, `${PICKABLE_FORKS}[1].querySelector(".__cbc-pick")`);
  await commentOnParagraph(page, 0, 'Check the tray against the page text.');
  return page.evaluate(`({
    trays: document.querySelectorAll('.__cbc-tray').length,
    sends: document.querySelectorAll('.__cbc-tray-send').length,
    header: document.querySelector('.__cbc-tray-header').textContent,
  })`);
}

async function pickAndOversizedComment(page) {
  await pointerClickEl(page, FIRST_PICK);
  await commentOnParagraph(page, 0, 'é'.repeat(32768));
}

// Each pick control of the first question: whether it is pressed, whether it is noted as the sent answer, and whether
// its row is dimmed.
const FIRST_ROW = `((row) => ({dimmed: row.classList.contains("__cbc-picks-sent"),` +
  ` buttons: Array.from(row.querySelectorAll(".__cbc-pick"), (button) => ({` +
  ` pressed: button.getAttribute("aria-pressed") === "true", disabled: button.disabled,` +
  ` sent: button.querySelector(".__cbc-pick-sent-note")?.textContent || ""}))}))` +
  `(${PICKABLE_FORKS}[0].querySelector(".__cbc-picks"))`;
const pressedOf = (row) => row.buttons.map((button) => button.pressed);
const sentNotesOf = (row) => row.buttons.map((button) => button.sent);

function forkFixture() {
  return JSON.parse(fs.readFileSync(FIXTURE_PATH, 'utf8'))[0];
}

test('a page opened again shows the stored answer, and another pick is a visible change that sends as today', async () => {
  const fork = forkFixture();
  await withPlanPage(async (page, sent) => {
    await sleep(SEND_WAIT_MS);
    const loaded = await page.evaluate(FIRST_ROW);
    await saveProofScreenshot(page);
    assert.equal(loaded.buttons[0].pressed, true, 'the stored option is pressed');
    assert.deepEqual(pressedOf(loaded).slice(1), loaded.buttons.slice(1).map(() => false));
    assert.equal(loaded.dimmed, true, 'the row looks as it does right after the send');
    assert.equal(await page.evaluate(SEND_DISABLED), true, 'nothing is pending on a fresh load');

    await pointerClickEl(page, `${PICKABLE_FORKS}[0].querySelectorAll(".__cbc-pick")[0]`);
    await sleep(FRAME_WAIT_MS);
    assert.equal(await page.evaluate(TRAY_ITEMS), 0, 'a click on the sent answer adds no pick');

    await pointerClickEl(page, `${PICKABLE_FORKS}[0].querySelectorAll(".__cbc-pick")[1]`);
    await sleep(FRAME_WAIT_MS);
    const changed = await page.evaluate(FIRST_ROW);
    assert.deepEqual(pressedOf(changed).slice(0, 2), [false, true]);
    assert.deepEqual(sentNotesOf(changed).slice(0, 2), ['sent before', '']);
    assert.equal(changed.dimmed, false);

    await pointerClick(page, '.__cbc-tray-send');
    await sleep(SEND_WAIT_MS);
    assert.equal(sent.length, 1);
    assert.ok(sent[0].body.content.split('\n').includes(`   ↳ ${fork.options[1].text}`));
    const after = await page.evaluate(FIRST_ROW);
    assert.deepEqual(pressedOf(after).slice(0, 2), [false, true]);
    assert.deepEqual(sentNotesOf(after).slice(0, 2), ['', '']);
    assert.equal(after.dimmed, true);
  }, {stored: {[`Q${fork.n}`]: fork.options[0].text}});
});

const TRAY_LINE = '(() => { const line = document.querySelector(".__cbc-tray-status");' +
  ' return line.style.display === "none" ? null :' +
  ' [line.textContent, line.classList.contains("__cbc-tray-status-error")]; })()';
const LOOKUP_LINE = ['Looking up the answers you sent earlier...', false];

const SHOW_FRAME = 'document.getElementById("panel").hidden = false';
const HIDE_FRAME = 'document.getElementById("panel").hidden = true';

test('a plan page in a hidden panel asks for the earlier answers once, when it first comes on screen', async () => {
  const fork = forkFixture();
  const held = [];
  await withPlanPage(async (page) => {
    await sleep(FRAME_WAIT_MS);
    assert.equal(held.length, 0, 'no read while hidden');
    await page.evaluate(SHOW_FRAME);
    await until(() => held.length === 1, 'the read of the shown page');
    held[0](200);
    await until(async () => (await inPanelFrame(page).evaluate(FIRST_ROW)).buttons[0].pressed, 'the stored answer');
    await page.evaluate(HIDE_FRAME);
    await sleep(FRAME_WAIT_MS);
    await page.evaluate(SHOW_FRAME);
    await sleep(FRAME_WAIT_MS);
    assert.equal(held.length, 1, 'a second show reads nothing');
  }, {url: HIDDEN_PANEL_PATH, ready: PANEL_READY, holdAnswers: held,
    stored: {[`Q${fork.n}`]: fork.options[0].text}});
});

test('a plan page first shown offline asks for the earlier answers when the network returns', async () => {
  const fork = forkFixture();
  const held = [];
  await withPlanPage(async (page) => {
    const network = (offline) => page.send('Network.emulateNetworkConditions',
      {offline, latency: 0, downloadThroughput: -1, uploadThroughput: -1});
    await page.send('Network.enable');
    await network(true);
    await page.evaluate(SHOW_FRAME);
    await sleep(FRAME_WAIT_MS);
    assert.equal(held.length, 0, 'no read while offline');
    assert.equal(await page.evaluate(
      'document.getElementById("panel").contentDocument.querySelector(".__cbc-tray-status").style.display'), 'none',
    'no error line');
    await network(false);
    await until(() => held.length === 1, 'the read once online');
    held[0](200);
    await until(async () => (await inPanelFrame(page).evaluate(FIRST_ROW)).buttons[0].pressed, 'the stored answer');
  }, {url: HIDDEN_PANEL_PATH, ready: PANEL_READY, holdAnswers: held,
    stored: {[`Q${fork.n}`]: fork.options[0].text}});
});

test('the tray says that the earlier answers are being looked up until they arrive', async () => {
  const fork = forkFixture();
  const held = [];
  await withPlanPage(async (page) => {
    await sleep(SEND_WAIT_MS);
    const waiting = await page.evaluate(TRAY_LINE);
    await saveProofScreenshot(page);
    assert.deepEqual(waiting, LOOKUP_LINE);
    await until(() => held.length > 0, 'the held lookup request');
    held[0](200);
    await until(async () => (await page.evaluate(FIRST_ROW)).buttons[0].pressed, 'the stored answer');
    assert.notDeepEqual(await page.evaluate(TRAY_LINE), LOOKUP_LINE);
  }, {stored: {[`Q${fork.n}`]: fork.options[0].text}, holdAnswers: held});
});

test('a failed lookup of the earlier answers replaces its line with the error', async () => {
  const held = [];
  await withPlanPage(async (page) => {
    await until(async () => (await page.evaluate(TRAY_LINE))?.[0] === LOOKUP_LINE[0], 'the lookup line');
    await until(() => held.length > 0, 'the held lookup request');
    held[0](500);
    await until(async () => (await page.evaluate(TRAY_LINE))[1], 'the error line');
    assert.match((await page.evaluate(TRAY_LINE))[0], /500/);
  }, {holdAnswers: held});
});

test('a stored answer whose option text the page no longer offers leaves its question open', async () => {
  const fork = forkFixture();
  await withPlanPage(async (page) => {
    await sleep(SEND_WAIT_MS);
    const row = await page.evaluate(FIRST_ROW);
    assert.deepEqual(pressedOf(row), row.buttons.map(() => false));
    assert.equal(row.dimmed, false);
  }, {stored: {[`Q${fork.n}`]: `${fork.options[0].text} (rewritten)`}});
});

test('two picks and a comment share one tray and one Send, which posts one message to the comment target', async () => {
  await withTwoQuestionPage(async (page, sent) => {
    const fixture = JSON.parse(fs.readFileSync(FIXTURE_PATH, 'utf8'));
    const shown = await pickTwoAndComment(page);
    // The entries are placed on the next animation frame, so the count waits for it.
    await sleep(FRAME_WAIT_MS);
    assert.deepEqual([shown.trays, shown.sends], [1, 1], 'one tray and one Send');
    assert.equal(await page.evaluate('document.querySelectorAll(".__cbc-tray-item").length'), 3,
      'the tray holds two picks and one comment');
    assert.match(shown.header, /^Pending \(3\)/);
    await pointerClick(page, '.__cbc-tray-send');
    await sleep(SEND_WAIT_MS);

    assert.equal(sent.length, 1, 'one message for the page');
    assert.equal(sent[0].session, VIEWER, 'the message goes to the comment target, the session the page opened on');
    const lines = sent[0].body.content.split('\n');
    assert.equal(lines[0], `[Artifact comments · ${PAGE_PATH}] (3)`, 'one header line for the batch');
    assert.equal(lines.filter((line) => /^\d+\. ▸ /.test(line)).length, 3, 'one numbered entry per pick or comment');
    assert.ok(lines.some((line) => line.endsWith(`▸ Q${fixture[0].n}`)), 'the first pick names its question');
    assert.ok(lines.includes(`   ↳ ${fixture[0].options[0].text}`), 'the first pick carries its option text verbatim');
    assert.ok(lines.includes(`   ↳ ${SECOND_QUESTION_OPTION}`), 'the second pick carries its option text verbatim');
    assert.ok(lines.includes('   ↳ Check the tray against the page text.'), 'the comment rides in the same message');
  });
});

// The tray's one status line, and whether it reports a failure.
const TRAY_STATUS = 'document.querySelector(".__cbc-tray-status").textContent';
const TRAY_STATUS_SHOWN = 'getComputedStyle(document.querySelector(".__cbc-tray-status")).display !== "none"';
const TRAY_STATUS_IS_ERROR = 'document.querySelector(".__cbc-tray-status")' +
  '.classList.contains("__cbc-tray-status-error")';
const TRAY_ITEMS = 'document.querySelectorAll(".__cbc-tray-item").length';
const SEND_DISABLED = 'document.querySelector(".__cbc-tray-send").disabled';

test('one Send click posts once at once, and a later pagehide adds no second post', async () => {
  await withTwoQuestionPage(async (page, sent) => {
    await pickTwoAndComment(page);
    await sleep(FRAME_WAIT_MS);
    await pointerClick(page, '.__cbc-tray-send');
    // No five-second window: the request leaves the page immediately.
    await sleep(300);
    assert.equal(sent.length, 1, 'the click posts at once, with no timer between click and POST');
    await page.evaluate('window.dispatchEvent(new PageTransitionEvent("pagehide"))');
    await sleep(500);
    assert.equal(sent.length, 1, 'a leave after Send posts nothing more');
  });
});

// The live repro: a question whose answer sits only in its rec line (no resolved line) still has option buttons. A pick
// there must send, and the tray must show the result, so Send never goes dark without a reason.
test('a pick on a question whose answer is written in its rec line sends, and the tray shows the result', async () => {
  await withExtraQuestion(OLDER_FORM_QUESTION, async (page, sent) => {
    await pointerClickEl(page, `${PICKABLE_FORKS}.at(-1).querySelector(".__cbc-pick")`);
    await sleep(FRAME_WAIT_MS);
    assert.equal(await page.evaluate(TRAY_ITEMS), 1);
    assert.equal(await page.evaluate(TRAY_STATUS_SHOWN), false, 'a ready Send shows no status');
    assert.equal(await page.evaluate(SEND_DISABLED), false);

    await pointerClick(page, '.__cbc-tray-send');
    await sleep(SEND_WAIT_MS);

    assert.equal(sent.length, 1, 'one message');
    assert.equal(sent[0].session, VIEWER, 'the message goes to the comment target');
    const lines = sent[0].body.content.split('\n');
    assert.equal(lines.filter((line) => /^\d+\. ▸ /.test(line)).length, 1, 'one numbered entry');
    assert.ok(lines.includes(`1. ▸ Q${OLDER_FORM_NUMBER}`), 'the pick names its question');
    assert.ok(lines.includes(`   ↳ ${OLDER_FORM_OPTION}`), 'the pick carries its option text verbatim');
    // Send is dark once its entries have landed, so the tray must say what happened.
    assert.equal(await page.evaluate(SEND_DISABLED), true);
    assert.equal(await page.evaluate(TRAY_STATUS_SHOWN), true, 'the tray reports the send');
    assert.ok((await page.evaluate(TRAY_STATUS)).includes('Viewing session'), 'the tray names the session it sent to');
    assert.equal(await page.evaluate(TRAY_STATUS_IS_ERROR), false, 'a delivered send is not shown as an error');
  });
});

test('a send the server refuses keeps the entries pending and reports the reason in the tray', async () => {
  await withTwoQuestionPage(async (page, sent) => {
    await pickTwoAndComment(page);
    await pointerClick(page, '.__cbc-tray-send');
    await sleep(SEND_WAIT_MS);

    assert.equal(sent.length, 1, 'the post was made');
    assert.equal(await page.evaluate(TRAY_ITEMS), 3, 'the entries stay pending');
    assert.equal(await page.evaluate(TRAY_STATUS_IS_ERROR), true);
    assert.ok((await page.evaluate(TRAY_STATUS)).includes('log in to comment'), 'the reason the server gave');
    assert.equal(await page.evaluate(SEND_DISABLED), false, 'Send is ready to try again');
  }, {reply: {status: 401, body: {error: 'unauthorized'}}});
});

test('a message the server admits but cannot launch leaves the list and reports the reason in the tray', async () => {
  await withTwoQuestionPage(async (page, sent) => {
    await pickTwoAndComment(page);
    await pointerClick(page, '.__cbc-tray-send');
    await sleep(SEND_WAIT_MS);

    assert.equal(sent.length, 1);
    assert.equal(await page.evaluate(TRAY_ITEMS), 0, 'the admitted entries leave the list');
    assert.equal(await page.evaluate(TRAY_STATUS_IS_ERROR), true);
    assert.ok((await page.evaluate(TRAY_STATUS)).includes('run already active'), 'the reason the server gave');
  }, {reply: {status: 202, body: {status: 'accepted', dispatch_error: 'run already active'}}});
});

test('Send with nothing pending is disabled and the tray says what to do', async () => {
  await withTwoQuestionPage(async (page) => {
    // The first option of the first question, picked and then taken back: the list is empty again.
    await pointerClickEl(page, FIRST_PICK);
    await pointerClickEl(page, FIRST_PICK);
    await sleep(FRAME_WAIT_MS);

    assert.equal(await page.evaluate(TRAY_ITEMS), 0);
    assert.equal(await page.evaluate(SEND_DISABLED), true);
    assert.equal(await page.evaluate(TRAY_STATUS_SHOWN), true);
    assert.equal(await page.evaluate(TRAY_STATUS_IS_ERROR), false);
  }, {viewport: {width: 1440, height: 800, scale: 1}});
});

// The bottom sheet's folded tray: one line with the pending count, target, Send and the Show list control. Chao's
// window is 839 CSS px wide at device scale 1.875 (1573 device px), 800 CSS px tall.
const TRAY_MODE = 'document.querySelector(".__cbc-tray").getAttribute("data-cbc-mode")';
const TRAY_HEIGHT_RATIO = '(() => { const r = document.querySelector(".__cbc-tray").getBoundingClientRect();' +
  ' return r.height / window.innerHeight; })()';
const PICK_ROW_DISPLAY = 'getComputedStyle(document.querySelector(".__cbc-tray-picks")).display';
const TRAY_HEADER_TEXT = 'document.querySelector(".__cbc-tray-header").textContent';
const TRAY_SEND_TEXT = 'document.querySelector(".__cbc-tray-send").textContent';

for (const {label, viewport} of [
  {label: '839x800 at scale 1.875', viewport: {width: 839, height: 800, scale: 1.875}},
  {label: '390x844', viewport: {width: 390, height: 844, scale: 1}},
]) {
  test(`the pending tray folds to one line and expands on tap at ${label}`, async () => {
    await withTwoQuestionPage(async (page) => {
      await pickTwoAndComment(page);
      await sleep(FRAME_WAIT_MS);

      assert.equal(await page.evaluate(TRAY_MODE), 'collapsed', 'the bottom sheet starts folded to one line');
      assert.equal(await page.evaluate(TRAY_ITEMS), 3, 'all three entries are pending');
      const ratio = await page.evaluate(TRAY_HEIGHT_RATIO);
      assert.ok(ratio <= 0.12, `the folded tray covers ${(ratio * 100).toFixed(1)}% of the window, at most 12%`);
      assert.equal(await page.evaluate(TRAY_SEND_TEXT), 'Send 3', 'the one line names the count, not a repeated target');
      await until(async () => (await page.evaluate(TRAY_HEADER_TEXT)).includes('Viewing session'),
        'the target session name on the one line');

      await pointerClick(page, '.__cbc-tray-expand');
      await sleep(FRAME_WAIT_MS);
      assert.equal(await page.evaluate(TRAY_MODE), 'expanded', 'the Show list control opens the list');
      assert.equal(await page.evaluate(TRAY_ITEMS), 3, 'the expanded list keeps every card');

      await pointerClick(page, '.__cbc-tray-expand');
      await sleep(FRAME_WAIT_MS);
      assert.equal(await page.evaluate(TRAY_MODE), 'collapsed', 'Hide list folds it again');
    }, {viewport});
  });
}

test('with every question picked neither the no-pick line nor Rest as recommended shows, at either width', async () => {
  for (const viewport of [{width: 1536, height: 900, scale: 1}, {width: 390, height: 844, scale: 1}]) {
    await withTwoQuestionPage(async (page) => {
      await pickTwoAndComment(page);
      await sleep(FRAME_WAIT_MS);
      assert.equal(await page.evaluate(PICK_ROW_DISPLAY), 'none',
        'the pick row with its Rest as recommended button is hidden');
    }, {viewport});
  }
});

test('with nothing pending the Plans tab at 390 px shows only the one-line question panel', async () => {
  await withPlanPage(async (page) => {
    await sleep(FRAME_WAIT_MS);
    assert.equal(await page.evaluate(TRAY_MODE), 'empty', 'the tray is the compact question line');
    assert.equal(await page.evaluate('getComputedStyle(document.querySelector(".__cbc-tray-header")).display'),
      'none', 'the pending header is not drawn');
    assert.equal(await page.evaluate('getComputedStyle(document.querySelector(".__cbc-tray-list")).display'),
      'none', 'no pending list covers the plan');
    assert.equal(await page.evaluate('getComputedStyle(document.querySelector(".__cbc-tray-actions")).display'),
      'none', 'no action row covers the plan');
    const ratio = await page.evaluate(TRAY_HEIGHT_RATIO);
    assert.ok(ratio <= 0.12, `the one line covers ${(ratio * 100).toFixed(1)}% of the window, at most 12%`);
  }, {viewport: {width: 390, height: 844, scale: 1}});
});

test('the header names the target session by its readable name with nothing pending', async () => {
  await withTwoQuestionPage(async (page) => {
    assert.equal(await page.evaluate(TRAY_ITEMS), 0, 'nothing is pending');
    await until(async () => (await page.evaluate(TRAY_HEADER_TEXT)).includes('Viewing session'),
      'the session name in the header');
    assert.equal((await page.evaluate(TRAY_HEADER_TEXT)).includes(VIEWER.slice(0, 8)), false, 'the bare id is not shown');
  }, {viewport: {width: 1536, height: 900, scale: 1}});
});

// Longer than the side rail holds on one line.
const LONG_NAME = 'Viewing session with a name that is far too long for one line of the side rail';
// The places of the tray and of what stands in it. Send grows leftward on the side rail, so its place is its right edge.
const TRAY_PLACES = `['.__cbc-tray', '.__cbc-tray-header', '.__cbc-tray-list', '.__cbc-tray-clear', '.__cbc-tray-send',
  '.__cbc-tray-expand'].map((selector) => {
    const r = document.querySelector(selector).getBoundingClientRect();
    return [selector, selector === '.__cbc-tray-send' ? 0 : r.left, r.top, r.right, r.bottom];
  })`;

// Serves the page with the session fetch held, picks one option, and hands over once the request is waiting.
async function withNameHeld(check, viewport) {
  const held = [];
  await withTwoQuestionPage(async (page) => {
    await pointerClickEl(page, FIRST_PICK);
    await sleep(FRAME_WAIT_MS);
    await until(() => held.length > 0, 'the held session request');
    await check(page, (status) => held[0](status));
  }, {viewport, holdNames: held, sessionDetail: {name: LONG_NAME}});
}

for (const viewport of [{width: 1920, height: 955}, {width: 859, height: 826, touch: true}]) {
  test(`no session id shows while the name loads, and its arrival moves nothing at ${viewport.width}px`, async () => {
    await withNameHeld(async (page, answer) => {
      const side = viewport.width > 1360;
      await saveProofScreenshot(page);
      assert.equal(await page.evaluate(TRAY_SEND_TEXT), 'Send 1');
      assert.equal(await page.evaluate(TRAY_HEADER_TEXT), 'Pending (1)' + (side ? '' : ' · 1 not picked'));
      const before = await page.evaluate(TRAY_PLACES);
      answer(200);
      await until(async () => (await page.evaluate(TRAY_HEADER_TEXT)).includes(LONG_NAME), 'the name in the header');
      assert.equal(await page.evaluate(TRAY_SEND_TEXT), side ? `Send 1 → ${LONG_NAME}` : 'Send 1');
      assert.deepEqual(await page.evaluate(TRAY_PLACES), before);
    }, viewport);
  });
}

test('a failed session name request shows the short id', async () => {
  await withNameHeld(async (page, answer) => {
    answer(500);
    const arrow = ` → ${VIEWER.slice(0, 8)}`;
    await until(async () => (await page.evaluate(TRAY_HEADER_TEXT)).endsWith(arrow), 'the short id in the header');
    assert.equal(await page.evaluate(TRAY_SEND_TEXT), `Send 1${arrow}`);
  }, {width: 1920, height: 955});
});

test('a send result names no session until the name arrives', async () => {
  await withNameHeld(async (page, answer) => {
    const status = 'document.querySelector(".__cbc-tray-status").textContent';
    await pointerClick(page, '.__cbc-tray-send');
    await until(async () => (await page.evaluate(status)) === 'Sent 1.', 'the result without a target');
    answer(200);
    await until(async () => (await page.evaluate(status)) === `Sent 1 to ${LONG_NAME}.`, 'the result with the name');
  }, {width: 1920, height: 955});
});

test('an oversized batch posts as one normal request', async () => {
  await withTwoQuestionPage(async (page, sent) => {
    await pickAndOversizedComment(page);
    await sleep(FRAME_WAIT_MS);
    await pointerClick(page, '.__cbc-tray-send');
    await sleep(SEND_WAIT_MS);

    assert.equal(sent.length, 1, 'the send posts the whole batch');
    assert.equal(sent[0].session, VIEWER, 'the message goes to the comment target');
    assert.ok(Buffer.byteLength(sent[0].body.content, 'utf8') > 64 * 1024, 'the batch is over 64 KiB');
    assert.equal(await page.evaluate(TRAY_ITEMS), 0, 'the sent entries leave the list');
    assert.equal(await page.evaluate(TRAY_STATUS_IS_ERROR), false, 'a delivered send is not shown as an error');
  });
});

test('Rest as recommended picks only the questions that have no pick', async () => {
  await withTwoQuestionPage(async (page, sent) => {
    // The first question's second option is not its recommendation, so Rest must leave this pick alone.
    await pointerClickEl(page, `${PICKABLE_FORKS}[0].querySelectorAll(".__cbc-pick")[1]`);
    await sleep(FRAME_WAIT_MS);
    // Rest as recommended is in the list, which a bottom sheet folds to one line: the list opens first, as a user does.
    if ((await page.evaluate(TRAY_MODE)) === 'collapsed') await pointerClick(page, '.__cbc-tray-expand');
    await pointerClickEl(page, 'Array.from(document.querySelectorAll(".__cbc-tray-action"))' +
      '.find((button) => button.textContent.includes("Rest as recommended"))');
    await sleep(FRAME_WAIT_MS);

    assert.equal(await page.evaluate(TRAY_ITEMS), 2, 'the earlier pick and the one Rest added');
    assert.equal(await page.evaluate(
      `${PICKABLE_FORKS}[0].querySelectorAll(".__cbc-pick")[1].getAttribute("aria-pressed")`), 'true');
    assert.equal(await page.evaluate(
      `${PICKABLE_FORKS}[1].querySelectorAll(".__cbc-pick")[0].getAttribute("aria-pressed")`), 'true');
    assert.equal(await page.evaluate(
      'document.querySelector(".__cbc-tray-picks-label").textContent.includes("0 of 2")'),
    true, 'no question is left without a pick');
    assert.equal(sent.length, 0);
  });
});

// ---- The not-a-question option ----

// Every registered genre serves the same template under its own file name, so the pick pattern reads
// the genre from the page's address alone.
const NAQ_GENRES = ['plan', 'understanding', 'waiting', 'debug', 'explain', 'sitrep'];
for (const genre of NAQ_GENRES) {
  test(`the ${genre} page offers the not-a-question button with the recommendation beneath the label`, async () => {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'artifact-picks-genre-'));
    try {
      const source = path.join(directory, `${genre}_picks.html`);
      fs.copyFileSync(TEMPLATE_PATH, source);
      await withPlanPage(async (page) => {
        const fixture = JSON.parse(fs.readFileSync(FIXTURE_PATH, 'utf8'));
        assert.equal(await page.evaluate('document.querySelectorAll(".__cbc-pick-naq").length'), 1,
          'one not-a-question button on the recommended question');
        const lines = await page.evaluate('Array.from(document.querySelector(".__cbc-pick-naq")' +
          '.querySelectorAll("span")).map((span) => span.textContent)');
        assert.deepEqual(lines.slice(-2), [NAQ_LABEL, `Recommended: ${recommendedOptionOf(fixture).name}`],
          'the label, then the recommended option\'s button label');
      }, {source, pagePath: `/sessions/${OWNER}/artifacts/${genre}_picks.html`,
        url: `/sessions/${OWNER}/artifacts/${genre}_picks.html#cbsession=${VIEWER}`});
    } finally {
      fs.rmSync(directory, {recursive: true, force: true});
    }
  });
}

test('a not-a-question pick sends its question and the full recommendation line as one answer', async () => {
  await withPlanPage(async (page, sent) => {
    const fixture = JSON.parse(fs.readFileSync(FIXTURE_PATH, 'utf8'));
    await pointerClick(page, '.__cbc-pick-naq');
    await sleep(FRAME_WAIT_MS);
    await pointerClick(page, '.__cbc-tray-send');
    await sleep(SEND_WAIT_MS);

    assert.equal(sent.length, 1, 'one message for the page');
    assert.equal(sent[0].session, VIEWER, 'the message goes to the comment target');
    const lines = sent[0].body.content.split('\n');
    assert.equal(lines[0], `[Artifact comments · ${PAGE_PATH}] (1)`, 'one header line for the batch');
    assert.ok(lines.includes(`1. ▸ Q${fixture[0].n}`), 'the pick names its question');
    assert.ok(lines.includes(`   ↳ ${NAQ_PREFIX}${recommendedOptionOf(fixture).text}`),
      'the answer is the prefix plus the full recommendation line');
  });
});

test('the not-a-question pick is mutually exclusive with an option pick and toggles off on a second click',
  async () => {
    await withPlanPage(async (page) => {
      const fixture = JSON.parse(fs.readFileSync(FIXTURE_PATH, 'utf8'));
      const comment = 'document.querySelector(".__cbc-tray-item-comment").textContent';
      const naqPressed = 'document.querySelector(".__cbc-pick-naq").getAttribute("aria-pressed")';
      await pointerClick(page, '.__cbc-pick-naq');
      await sleep(FRAME_WAIT_MS);
      assert.equal(await page.evaluate(TRAY_ITEMS), 1);
      assert.equal(await page.evaluate(comment), `${NAQ_PREFIX}${recommendedOptionOf(fixture).text}`);
      assert.equal(await page.evaluate(naqPressed), 'true');

      await pointerClickEl(page, 'document.querySelectorAll(".__cbc-picks button")[0]');
      await sleep(FRAME_WAIT_MS);
      assert.equal(await page.evaluate(TRAY_ITEMS), 1, 'the option pick replaces the not-a-question pick');
      assert.equal(await page.evaluate(comment), fixture[0].options[0].text);
      assert.equal(await page.evaluate(naqPressed), 'false');

      await pointerClick(page, '.__cbc-pick-naq');
      await sleep(FRAME_WAIT_MS);
      assert.equal(await page.evaluate(comment), `${NAQ_PREFIX}${recommendedOptionOf(fixture).text}`);
      assert.equal(await page.evaluate(naqPressed), 'true');

      await pointerClick(page, '.__cbc-pick-naq');
      await sleep(FRAME_WAIT_MS);
      assert.equal(await page.evaluate(TRAY_ITEMS), 0, 'the second click takes the pick back');
    });
  });

// A question whose recommendation names a high-consequence step: the sent answer must write the whole
// recommendation line out, the step included, because only a pick whose text names the step takes off.
const HIGH_CONSEQUENCE_NUMBER = '5';
const HIGH_CONSEQUENCE_OPTION = '「不保留」: writes the answer into the IT-read table and retires the key.';
const HIGH_CONSEQUENCE_QUESTION = `    <section class="plan-section">
      <h2><span class="n">8</span> Old key</h2>
      <div class="fork">
        <p class="q"><span class="fn">${HIGH_CONSEQUENCE_NUMBER}</span> How should the old key be filled?</p>
        <ul>
          <li>${HIGH_CONSEQUENCE_OPTION}
          <li>「保留」: leave the key in place.
        </ul>
        <p class="rec"><b>Recommendation:</b> 「不保留」, because the key has had no use since April.</p>
      </div>
    </section>
`;

test('a not-a-question pick on a high-consequence recommendation carries the full recommendation text', async () => {
  await withExtraQuestion(HIGH_CONSEQUENCE_QUESTION, async (page, sent) => {
    await pointerClickEl(page, '(() => { const buttons = document.querySelectorAll(".__cbc-pick-naq");' +
      ' return buttons[buttons.length - 1]; })()');
    await sleep(FRAME_WAIT_MS);
    await pointerClick(page, '.__cbc-tray-send');
    await sleep(SEND_WAIT_MS);

    assert.equal(sent.length, 1, 'one message for the page');
    const lines = sent[0].body.content.split('\n');
    assert.ok(lines.includes(`1. ▸ Q${HIGH_CONSEQUENCE_NUMBER}`), 'the pick names its question');
    assert.ok(lines.includes(`   ↳ ${NAQ_PREFIX}${HIGH_CONSEQUENCE_OPTION}`),
      'the sent answer writes the full recommendation line out, the high-consequence step included');
  });
});

test('a send from a page opened on its own reaches its archived session and the tray reports the send', async () => {
  await withPlanPage(async (page, sent) => {
    await pointerClickEl(page, FIRST_PICK);
    await sleep(FRAME_WAIT_MS);
    await pointerClick(page, '.__cbc-tray-send');
    await sleep(SEND_WAIT_MS);

    assert.equal(sent.length, 1, 'one message is posted');
    assert.equal(sent[0].session, OWNER, 'the post names the session the page address names');
    assert.equal(await page.evaluate(TRAY_ITEMS), 0, 'the sent pick leaves the tray');
    assert.equal(await page.evaluate(TRAY_STATUS_IS_ERROR), false, 'the send is not an error');
    assert.match(await page.evaluate(TRAY_STATUS), /^Sent 1 to /);
  }, {url: PAGE_PATH, sessionDetail: {name: 'Owner', archived: true, successor_session_id: 'next-session'}});
});

test('picks and a comment from a page in the plan panel reach the session the app shows, not the page owner', async () => {
  await withTwoQuestionPage(async (page, sent) => {
    await pickTwoAndComment(page);
    await pointerClick(page, '.__cbc-tray-send');
    await sleep(SEND_WAIT_MS);

    assert.deepEqual(sent.map((entry) => entry.session), [LIVE], 'one message, to the session the app shows');
  }, {url: PANEL_PATH, ready: PANEL_READY, inFrame: true});
});

// The tray is the side rail from this width up; below it the tray is the bottom sheet, which folds to one line.
const SIDE_RAIL_MIN_WIDTH = 1360;
// The widths and the scroll positions of the cover checks. The shots name the three positions a reader meets.
const COVER_WIDTHS = [1570, 1280, 390];
const COVER_VIEWPORT_HEIGHT = 800;
const COVER_SCROLLS = [0, 0.2, 0.4, 0.5, 0.6, 0.8, 1];
const COVER_SHOT_LABELS = {0: 'top', 0.5: 'mid', 1: 'end'};

// The landing evidence sizes, each at device pixel ratio 1.
const TASK_A_VIEWPORTS = require('../../dev/window-sizes.json');

const SCROLL_TO_NOT_A_QUESTION = `(() => {
  const button = document.querySelector('.__cbc-pick-naq');
  button.closest('.fork').scrollIntoView({block: 'center'});
  return button.getAttribute('aria-pressed');
})()`;

// The first paragraph's comment is written, the pick row's not-a-question button is scrolled into view, and Send's
// disabled state is returned.
async function addScreenshotComment(page) {
  await commentOnParagraph(page, 0, 'The selected recommendation is ready to send with this note.');
  return page.evaluate(`(() => {
    document.querySelector('.__cbc-pick-naq').closest('.fork').scrollIntoView({block: 'center'});
    return document.querySelector('.__cbc-tray-send').disabled;
  })()`);
}

// One pick and one pending comment, typed into the composer and sent to the tray, then the trigger shown by a hover.
async function pickAndComment(page) {
  await pointerClick(page, '.__cbc-pick');
  await commentOnParagraph(page, 0, 'Check the tray against the page text.');
  await page.evaluate(`${PAGE_PARAGRAPHS}[2].dispatchEvent(new MouseEvent('mouseover', {bubbles: true}))`);
  return page.evaluate(`({pickLabel: document.querySelector('.__cbc-tray-picks-label').textContent,
    trigger: document.querySelector('.__cbc-trigger').style.display})`);
}

// The composer open on a block, as a press on page text opens it.
async function openComposer(page) {
  await pointerClickEl(page, `${PAGE_PARAGRAPHS}[4]`);
  return page.evaluate('document.querySelector(".__cbc-popover") !== null');
}

// Runs in the page. It reads the page's floating controls and its content boxes from the layout the browser computed,
// clips each content box to the part of the page a reader sees, and reports each control box that covers a content
// box and each control box that lies outside the viewport.
function coverProbe() {
  const area = (r) => Math.max(0, r.right - r.left) * Math.max(0, r.bottom - r.top);
  const clip = (a, b) => ({
    left: Math.max(a.left, b.left),
    top: Math.max(a.top, b.top),
    right: Math.min(a.right, b.right),
    bottom: Math.min(a.bottom, b.bottom),
  });
  const body = document.body;
  const bodyBox = body.getBoundingClientRect();
  const viewport = {left: 0, top: 0, right: window.innerWidth, bottom: window.innerHeight};
  // The body's own box bottom, not clientHeight: clientHeight rounds to whole pixels, so a strip that starts exactly at
  // the body's bottom edge would count as a sub-pixel overlap.
  const reader = clip({
    left: bodyBox.left + body.clientLeft,
    top: bodyBox.top + body.clientTop,
    right: bodyBox.left + body.clientLeft + body.clientWidth,
    bottom: bodyBox.bottom,
  }, viewport);
  const contents = [];
  for (const el of body.querySelectorAll('*')) {
    if (el.closest('.__cbc-ui')) continue;
    if (!Array.from(el.childNodes).some((node) => node.nodeType === 3 && node.textContent.trim())) continue;
    for (const rect of el.getClientRects()) {
      const box = clip(rect, reader);
      if (area(box) > 0) contents.push({box, text: el.textContent.trim().slice(0, 40)});
    }
  }
  // A control's visible box: its own box, cut by each scroll container between it and the fixed box that holds it.
  // A control in the rail's scrolling stack shows only the part of it the rail shows.
  const visibleBox = (el) => {
    let box = el.getBoundingClientRect();
    if (getComputedStyle(el).position === 'fixed') return box;
    for (let node = el.parentElement; node; node = node.parentElement) {
      const style = getComputedStyle(node);
      if (style.overflowX !== 'visible' || style.overflowY !== 'visible') box = clip(box, node.getBoundingClientRect());
      if (style.position === 'fixed') break;
    }
    return box;
  };
  const controls = [];
  const selector = '.__cbc-dock, .__cbc-dock > *, .__cbc-gutter, .__cbc-gutter .__cbc-tray-item, .__cbc-trigger';
  for (const el of document.querySelectorAll(selector)) {
    const box = visibleBox(el);
    if (area(box) > 0) controls.push({el, box});
  }
  const overlaps = [];
  for (const control of controls) {
    for (const content of contents) {
      if (area(clip(control.box, content.box)) > 1) {
        overlaps.push(`${control.el.className} covers "${content.text}"`);
      }
    }
  }
  const offscreen = controls
    .filter((control) => control.box.left < -0.5 || control.box.top < -0.5 ||
      control.box.right > window.innerWidth + 0.5 || control.box.bottom > window.innerHeight + 0.5)
    .map((control) => control.el.className);
  return {overlaps, offscreen, contents: contents.length, controls: controls.length};
}

function assertCoverClear(report, state) {
  assert.ok(report.controls > 0, `${state} shows floating controls to inspect`);
  assert.ok(report.contents > 0, `${state} shows page content to inspect`);
  assert.deepEqual(report.overlaps, [], `${state} controls leave page content readable`);
  assert.deepEqual(report.offscreen, [], `${state} controls stay inside the viewport`);
}

// Saves the viewport as <CHARLIEBOT_COVER_SHOTS>_<width>px_<state>_<top|mid|end>.png when that prefix is set.
async function saveCoverShot(page, width, state, label) {
  const prefix = process.env.CHARLIEBOT_COVER_SHOTS;
  if (!prefix) return;
  const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
  fs.mkdirSync(path.dirname(prefix), {recursive: true});
  fs.writeFileSync(`${prefix}_${width}px_${state}_${label}.png`, Buffer.from(data, 'base64'));
}

async function saveTaskAShot(page, viewport, state) {
  const prefix = path.resolve(REPO_DIR, TASK_A_SHOTS_PREFIX);
  const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
  fs.mkdirSync(path.dirname(prefix), {recursive: true});
  fs.writeFileSync(`${prefix}_${viewport.width}x${viewport.height}_${state}.png`, Buffer.from(data, 'base64'));
}

// The cover findings at every scroll position from the top to the end of the page, one line per finding.
async function coverFindings(page, width, state) {
  const end = await page.evaluate(`(() => {
    const body = document.body;
    return Math.max(document.documentElement.scrollHeight - window.innerHeight, body.scrollHeight - body.clientHeight);
  })()`);
  const findings = [];
  for (const fraction of COVER_SCROLLS) {
    const y = Math.round(end * fraction);
    await page.evaluate(`(() => { window.scrollTo(0, ${y}); document.body.scrollTop = ${y}; return true; })()`);
    await sleep(60);
    const report = await page.evaluate(`(${coverProbe})()`);
    assert.ok(report.controls > 0, 'the page layer has floating controls to check');
    assert.ok(report.contents > 0, 'the page has content boxes to check');
    for (const overlap of report.overlaps) findings.push(`${state} at ${y}px: ${overlap}`);
    for (const name of report.offscreen) findings.push(`${state} at ${y}px: ${name} lies outside the viewport`);
    const label = COVER_SHOT_LABELS[fraction];
    if (label) await saveCoverShot(page, width, state, label);
  }
  return findings;
}

for (const width of COVER_WIDTHS) {
  test(`with a pick and a pending comment open, no floating control covers page content at ${width}px`, async () => {
    await withPlanPage(async (page) => {
      const state = await pickAndComment(page);
      // The tray's cards are built on the next animation frame, so the count waits for it.
      await sleep(100);
      const pending = await page.evaluate('document.querySelectorAll(".__cbc-tray-item").length');
      assert.match(state.pickLabel, /\b0 of 1\b/, 'the one question is picked');
      assert.equal(pending, 2, 'one pick and one comment are pending');
      assert.equal(state.trigger, 'flex', 'the comment trigger shows over the hovered block');
      const findings = await coverFindings(page, width, 'tray');
      if (width >= SIDE_RAIL_MIN_WIDTH) {
        // The card follows its paragraph, and the scan to the page's end moved it out of the column, so the paragraph
        // comes back into view first. The card column sits under the rail's dock, so the press must reach the card.
        await page.evaluate(`${PAGE_PARAGRAPHS}[0].scrollIntoView({block: 'center'})`);
        await sleep(FRAME_WAIT_MS);
        await pointerClick(page, '.__cbc-gutter .__cbc-tray-edit-btn');
        assert.equal(await page.evaluate('document.activeElement.tagName'), 'TEXTAREA', 'Edit opens the card editor');
      }
      assert.equal(await openComposer(page), true, 'the composer opens');
      findings.push(...await coverFindings(page, width, 'composer'));
      assert.deepEqual(findings, []);
    }, {viewport: {width, height: COVER_VIEWPORT_HEIGHT}, source: COVER_PAGE_PATH});
  });
}

if (TASK_A_SHOTS_PREFIX) {
  for (const viewport of TASK_A_VIEWPORTS) {
    test(`Task A screenshot evidence at ${viewport.width}x${viewport.height}`, async () => {
      assert.notEqual(fs.realpathSync(COVER_PAGE_PATH), fs.realpathSync(TEMPLATE_PATH),
        'Task A evidence uses the approved real plan page');
      await withPlanPage(async (page) => {
        assert.equal(await page.evaluate(SCROLL_TO_NOT_A_QUESTION), 'false', 'the recommendation starts unselected');
        await sleep(60);
        const unselectedReport = await page.evaluate(`(${coverProbe})()`);
        assertCoverClear(unselectedReport, 'unselected state');
        await saveTaskAShot(page, viewport, 'unselected');

        await pointerClick(page, '.__cbc-pick-naq');
        await sleep(FRAME_WAIT_MS);
        assert.equal(await page.evaluate('document.querySelector(".__cbc-pick-naq").getAttribute("aria-pressed")'),
          'true', 'the not-a-question recommendation is selected');
        assert.equal(await page.evaluate(TRAY_ITEMS), 1, 'the selected answer appears in the unified tray');
        await page.evaluate(SCROLL_TO_NOT_A_QUESTION);
        await sleep(60);
        const selectedReport = await page.evaluate(`(${coverProbe})()`);
        assertCoverClear(selectedReport, 'selected state');
        await saveTaskAShot(page, viewport, 'selected');

        assert.equal(await addScreenshotComment(page), false, 'Send is ready with the pick and comment');
        await sleep(FRAME_WAIT_MS);
        assert.equal(await page.evaluate(TRAY_ITEMS), 2, 'the ready tray contains the pick and comment');
        const readyReport = await page.evaluate(`(${coverProbe})()`);
        assertCoverClear(readyReport, 'ready-to-send state');
        await saveTaskAShot(page, viewport, 'ready-to-send');

        await pointerClick(page, '.__cbc-tray-send');
        await sleep(SEND_WAIT_MS);
        assert.equal(await page.evaluate(TRAY_ITEMS), 0, 'the send delivers the pick and the comment');
        assert.match(await page.evaluate(TRAY_STATUS), /^Sent 2 to /);
        await page.evaluate(SCROLL_TO_NOT_A_QUESTION);
        await sleep(60);
        assert.equal(await page.evaluate(
          '!!document.querySelector(".__cbc-pick-naq").closest(".__cbc-picks-sent")'), true,
        'the answered question dims its row');
        await saveTaskAShot(page, viewport, 'answered');
      }, {viewport, source: COVER_PAGE_PATH});

      await withPlanPage(async (page, sent) => {
        await pointerClick(page, '.__cbc-pick-naq');
        await sleep(FRAME_WAIT_MS);
        assert.equal(await page.evaluate('document.querySelector(".__cbc-pick-naq").getAttribute("aria-pressed")'),
          'true', 'the not-a-question pick is selected before the archived send');
        await pointerClick(page, '.__cbc-tray-send');
        await sleep(SEND_WAIT_MS);
        assert.equal(sent.length, 1, 'the send posts to the archived session');
        assert.equal(await page.evaluate(TRAY_ITEMS), 0, 'the sent pick leaves the tray');
        assert.equal(await page.evaluate(TRAY_STATUS_IS_ERROR), false, 'the send is not an error');
        assert.match(await page.evaluate(TRAY_STATUS), /^Sent 1 to /);
        await page.evaluate(SCROLL_TO_NOT_A_QUESTION);
        const archivedReport = await page.evaluate(`(${coverProbe})()`);
        assertCoverClear(archivedReport, 'archived-session sent state');
        await saveTaskAShot(page, viewport, 'archived-session-sent');
      }, {
        viewport,
        source: COVER_PAGE_PATH,
        url: PAGE_PATH,
        sessionDetail: {name: 'Owner', archived: true, successor_session_id: 'next-session'},
      });
    });
  }
}

// ---------------------------------------------------------------------------
// The comment UI's controls at each window size in dev/window-sizes.json, pressed with real pointer input. Each size
// runs the template with one option pick and two pending comments. At each scroll position of the page, the hit test
// (web/tests/lib/hit_test.js) must find every visible control of the comment UI, the option pick row included,
// receiving pointer input at its centre. Two states are swept: the drafts and the pick, and the editor open on the
// first card. At the narrow sizes the expanded bottom sheet is open, so the test also checks the sheet rule on the
// page, with two probes under the sheet's first card.
// ---------------------------------------------------------------------------
const HIT_TEST_SIZES = require('../../dev/window-sizes.json');
const HIT_FIRST = 'first draft comment';
const HIT_SECOND = 'second draft comment';

// Marks the first two long body paragraphs as the comment anchors A and B. The marks are test attributes.
const HIT_MARK_ANCHORS = `(() => {
  document.body.scrollTop = 0;
  const paragraphs = Array.from(document.querySelectorAll('p')).filter((p) =>
    !p.closest('.fork, .__cbc-ui') && p.textContent.trim().length > 40 && p.getClientRects().length > 0);
  if (paragraphs.length < 3) return false;
  paragraphs[1].setAttribute('data-test-anchor', 'A');
  paragraphs[2].setAttribute('data-test-anchor', 'B');
  return true;
})()`;

const HIT_LIST_SHOWN = '(() => { const list = document.querySelector(".__cbc-tray-list");' +
  ' return !!list && list.getClientRects().length > 0; })()';

async function waitForSelector(page, selector) {
  const present = `!!document.querySelector(${JSON.stringify(selector)})`;
  await until(() => page.evaluate(present), selector);
}

// Types one comment on the anchor `mark` with real pointer input: a press on the anchor opens the composer, the text
// is typed in, and a press on Add puts the comment in the tray.
async function addPointerComment(page, mark, text, touch) {
  await pointerClick(page, `[data-test-anchor="${mark}"]`, {touch});
  await waitForSelector(page, '.__cbc-popover textarea');
  await pointerClick(page, '.__cbc-popover textarea', {touch});
  await page.send('Input.insertText', {text});
  await pointerClick(page, '.__cbc-add', {touch});
  await sleep(FRAME_WAIT_MS);
}

// The bottom sheet folds its list to one line; its Show list control opens the list, as a user opens it.
async function openHitTestList(page, touch) {
  if (!(await page.evaluate(HIT_LIST_SHOWN))) await pointerClick(page, '.__cbc-tray-expand', {touch});
}

// Counts each name in one scroll position's check: two cards' Edit buttons share a name and count twice.
function tally(names) {
  const counts = new Map();
  for (const name of names) counts.set(name, (counts.get(name) || 0) + 1);
  return counts;
}

// Keeps, for each name, the most copies seen at one scroll position.
function keepMostCopies(into, counts) {
  for (const [name, count] of counts) into.set(name, Math.max(into.get(name) || 0, count));
}

// Hit-tests the comment UI at each scroll position of the page: from the top in steps of a third of the viewport, and
// down to the bottom. Returns, per control name, the most copies checked at one position.
async function sweepCommentUi(page, label) {
  const {end, step} = await page.evaluate(`({
    end: Math.max(document.documentElement.scrollHeight - window.innerHeight,
      document.body.scrollHeight - document.body.clientHeight),
    step: Math.round(window.innerHeight / 3),
  })`);
  const positions = [];
  for (let y = 0; y < end; y += step) positions.push(y);
  positions.push(end);
  const checked = new Map();
  for (const y of positions) {
    await page.evaluate(`(() => { window.scrollTo(0, ${y}); document.body.scrollTop = ${y}; return true; })()`);
    await sleep(60);
    const result = await assertControlsReceivePointer(page, `${label}, scrolled to ${y}px`, {roots: '.__cbc-ui'});
    keepMostCopies(checked, tally(result.checked));
  }
  return checked;
}

// The number of controls whose name contains `fragment`.
const countNamed = (counts, fragment) =>
  [...counts].filter(([name]) => name.includes(fragment)).reduce((sum, [, copies]) => sum + copies, 0);
// The option buttons of the pick row; the not-a-question button (button.__cbc-pick-naq) is not counted.
const countPicks = (counts) =>
  [...counts].filter(([name]) => /^button\.__cbc-pick( |$)/.test(name)).reduce((sum, [, copies]) => sum + copies, 0);

// Puts a button at the centre of the expanded sheet's first card, as a fixed box so that no ancestor clips it. A
// comment layer's control is a root the comment UI attaches to the body, so the button takes the layer class; without
// it the button is page content.
const PROBE_UNDER_SHEET = (id, commentLayer) => `(() => {
  const card = document.querySelector(${JSON.stringify(EXPANDED_SHEET + ' .__cbc-tray-item')});
  const r = card.getBoundingClientRect();
  const button = document.createElement('button');
  button.id = ${JSON.stringify(id)};
  button.textContent = 'probe';
  if (${commentLayer}) button.className = '__cbc-ui';
  button.style.cssText = 'position:fixed;z-index:1;width:40px;height:20px;left:' + (r.left + r.width / 2 - 20) +
    'px;top:' + (r.top + r.height / 2 - 10) + 'px';
  document.body.appendChild(button);
  return true;
})()`;

// The sheet rule of hit_test.js, on the page with the expanded sheet open: page content under the sheet is exempt, and
// a comment layer's control under it still fails, with the sheet named as its cover.
async function checkSheetRule(page, label) {
  await page.evaluate(PROBE_UNDER_SHEET('hit-probe-page', false));
  const content = await hitTestControls(page, {roots: '#hit-probe-page'});
  await page.evaluate('document.getElementById("hit-probe-page").remove()');
  assert.deepEqual(content.covered, [], `${label}: page content under the sheet is exempt`);
  assert.equal(content.underSheet.length, 1, `${label}: the sheet covers the page probe`);
  assert.match(content.underSheet[0].by, /__cbc-tray/, `${label}: the sheet's element covers the page probe`);

  await page.evaluate(PROBE_UNDER_SHEET('hit-probe-layer', true));
  const layer = await hitTestControls(page, {roots: '#hit-probe-layer'});
  await page.evaluate('document.getElementById("hit-probe-layer").remove()');
  assert.equal(layer.covered.length, 1, `${label}: a comment layer's control under the sheet is covered`);
  assert.match(layer.covered[0].by, /__cbc-tray/, `${label}: the sheet covers the layer's control`);
}

for (const size of HIT_TEST_SIZES) {
  const label = `${size.width}x${size.height}${size.touch ? ' (touch)' : ''}`;
  test(`every comment-UI control and option pick receives pointer input at ${label}`, async () => {
    await withPlanPage(async (page) => {
      const touch = Boolean(size.touch);
      const side = size.width >= SIDE_RAIL_MIN_WIDTH;
      assert.equal(await page.evaluate(HIT_MARK_ANCHORS), true, 'the template has three long body paragraphs');
      await addPointerComment(page, 'A', HIT_FIRST, touch);
      await addPointerComment(page, 'B', HIT_SECOND, touch);
      await pointerClick(page, '.fork .__cbc-pick', {touch});
      await sleep(FRAME_WAIT_MS);
      assert.equal(await page.evaluate(TRAY_ITEMS), 3, 'two comments and one pick are pending');
      if (!side) await openHitTestList(page, touch);

      const drafts = await sweepCommentUi(page, `${label}, drafts and a pick`);
      assert.equal(countNamed(drafts, '__cbc-tray-edit-btn'), 2,
        `both cards hit-test their Edit button; checked: ${[...drafts.keys()].join(' | ')}`);
      assert.ok(countNamed(drafts, '__cbc-tray-send') > 0, 'Send hit-tests');
      assert.ok(countPicks(drafts) > 0, 'the option pick row hit-tests at some scroll position');
      if (!side) await checkSheetRule(page, `${label}, drafts and a pick`);

      // The first card sits beside anchor A, so the page scrolls A into view before the press on its Edit button.
      await page.evaluate(`document.querySelector('[data-test-anchor="A"]').scrollIntoView({block: 'center'})`);
      await sleep(FRAME_WAIT_MS);
      await pointerClick(page, '.__cbc-tray-item .__cbc-tray-edit-btn', {touch});
      await waitForSelector(page, 'textarea.__cbc-tray-edit');
      const editing = await sweepCommentUi(page, `${label}, editor open on the first card`);
      assert.ok(countNamed(editing, 'textarea.__cbc-tray-edit') > 0, 'the open editor hit-tests');
    }, {viewport: {width: size.width, height: size.height, touch: size.touch}});
  });
}

// ---------------------------------------------------------------------------
// The plan page's Send when its tab closes right after it (comment_post.js). A Send the server holds reaches it once
// though the tab closes first. A Send the server does not take, closed while it retries, stays in the pending-send
// store under the comment target session. While the plan page stays open, no chat tab takes the text.
// ---------------------------------------------------------------------------
const PLAN_COMMENT = 'Check the tray against the page text.';

// Picks and comments on the two-question page, then clicks Send. The page records the keepalive flag of its POSTs.
async function pickCommentAndSend(page) {
  await page.evaluate(RECORD_POST_KEEPALIVE);
  await pickTwoAndComment(page);
  await sleep(FRAME_WAIT_MS);
  await pointerClick(page, '.__cbc-tray-send');
}

test('a Send the server holds reaches it once, though the plan tab closes before the answer', async () => {
  const postControl = {mode: 'hold', attempts: 0, held: []};
  await withTwoQuestionPage(async (page, sent, cdp) => {
    await pickCommentAndSend(page);
    await until(() => sent.length === 1, 'the POST to reach the server');
    assert.deepEqual(await page.evaluate('window.postKeepalive'), [true], 'the POST asks to outlive the page');
    await cdp.send('Target.closeTarget', {targetId: page.targetId});
    postControl.held.forEach((answer) => answer());
    await sleep(500);
    assert.equal(sent.length, 1, 'the server takes the message once');
    assert.equal(sent[0].session, VIEWER, 'the message goes to the comment target');
    assert.ok(sent[0].body.content.includes(PLAN_COMMENT), 'the message carries the comment');
  }, {postControl});
});

test('a Send the server does not take is kept under the viewer session when the plan tab closes', async () => {
  const postControl = {mode: 'down', attempts: 0, held: []};
  await withTwoQuestionPage(async (page, sent, cdp) => {
    await pickCommentAndSend(page);
    await until(() => postControl.attempts >= 2, 'the POST to be tried, and its plain resend');
    const origin = await page.evaluate('location.origin');
    await cdp.send('Target.closeTarget', {targetId: page.targetId});
    const sends = await readPendingSendRecord(cdp, origin, VIEWER);
    assert.ok(sends, 'the unanswered message is in the store');
    assert.equal(sends.length, 1, 'one record for the one message');
    assert.ok(sends[0].content.includes(PLAN_COMMENT), 'the record carries the comment');
    assert.equal(typeof sends[0].request_id, 'string', 'the record carries the request id');
    assert.equal(sent.length, 0, 'the server took nothing');
  }, {postControl});
});

test('an answered post of a plan page that stayed open leaves no record', async () => {
  const postControl = {mode: 'down', attempts: 0, held: []};
  await withTwoQuestionPage(async (page, sent, cdp) => {
    await pickCommentAndSend(page);
    // The first retry waits one second after the two tries above.
    await until(() => postControl.attempts >= 3, 'the post to retry after its wait');
    const origin = await page.evaluate('location.origin');
    postControl.mode = 'answer';
    await until(() => sent.length === 1, 'a retry to reach the server');
    await until(async () => await readPendingSendRecord(cdp, origin, VIEWER) === null,
      'the answered post to leave the store');
  }, {postControl});
});

test('a Send the server does not take is in the viewer session\'s chat composer once the plan tab closes', async () => {
  const postControl = {mode: 'down', attempts: 0, held: []};
  await withTwoQuestionPage(async (page, sent, cdp) => {
    await pickCommentAndSend(page);
    await until(() => postControl.attempts >= 2, 'the POST to be tried, and its plain resend');
    const origin = await page.evaluate('location.origin');
    await cdp.send('Target.closeTarget', {targetId: page.targetId});

    const chat = await openChatPage(cdp, origin, VIEWER);
    try {
      await waitForComposer(chat.page, PLAN_COMMENT);
      const state = await chatPageState(chat.page, PLAN_COMMENT);
      assert.ok(state.composer.includes(PLAN_COMMENT), 'the composer holds the unsent comment');
      assert.equal(state.inHistory, false, 'the server never took the message, so the history lacks it');
    } finally {
      await cdp.send('Target.closeTarget', {targetId: chat.targetId});
    }
  }, {postControl});
});

test('a Send the server takes after the plan tab closed is in the viewer session\'s chat history, the composer empty',
  async () => {
    const postControl = {mode: 'hold', attempts: 0, held: []};
    await withTwoQuestionPage(async (page, sent, cdp) => {
      await pickCommentAndSend(page);
      await until(() => sent.length === 1, 'the POST to reach the server');
      const origin = await page.evaluate('location.origin');
      await cdp.send('Target.closeTarget', {targetId: page.targetId});
      postControl.held.forEach((answer) => answer());

      const chat = await openChatPage(cdp, origin, VIEWER);
      try {
        await waitForHistory(chat.page, PLAN_COMMENT);
        const state = await chatPageState(chat.page, PLAN_COMMENT);
        assert.equal(state.composer, '', 'the composer stays empty');
        assert.equal(state.inHistory, true, 'the history shows the message the server took');
      } finally {
        await cdp.send('Target.closeTarget', {targetId: chat.targetId});
      }
    }, {postControl});
  });

test('a chat tab that renders the session while the plan page retries leaves the composer empty', async () => {
  const postControl = {mode: 'down', attempts: 0, held: []};
  await withTwoQuestionPage(async (page, sent, cdp) => {
    await pickCommentAndSend(page);
    await until(() => postControl.attempts >= 2, 'the POST to be tried, and its plain resend');
    const origin = await page.evaluate('location.origin');

    const chat = await openChatPage(cdp, origin, VIEWER);
    try {
      const state = await chatPageState(chat.page, PLAN_COMMENT);
      assert.equal(state.composer, '', 'the composer stays empty while the plan page still holds the post');
      assert.equal(state.inHistory, false, 'the history does not show a message still on its way');
      const attemptsBefore = postControl.attempts;
      await until(() => postControl.attempts > attemptsBefore, 'the plan page to retry while the chat tab is open');
    } finally {
      await cdp.send('Target.closeTarget', {targetId: chat.targetId});
    }
  }, {postControl});
});

// ---- Text that a press of Send would leave out ----

const LEFT_SIZES = [
  {width: 1920, height: 955, touch: false},
  {width: 859, height: 826, touch: true},
  {width: 411, height: 830, touch: true},
];
// The option lines of the two questions: a press on one opens its box.
const OPTION_LINE = (fork) => `${PICKABLE_FORKS}[${fork}].querySelectorAll("li")[1]`;
const BOX_VALUE = 'document.querySelector(".__cbc-popover textarea")?.value';
const NOT_ADDED = '(document.querySelector(".__cbc-unadded") || {}).textContent || ""';
// The dock takes its side or bottom place on its first animation frame. Until then it stands at the end of the page.
// No frame is painted that way, so only a script can read the line there, and a press waits for the place.
const NOT_ADDED_PLACED = '!!document.querySelector(".__cbc-dock-side .__cbc-unadded, .__cbc-dock-bottom .__cbc-unadded")';
const LATE_FRAMES = 'const frame = window.requestAnimationFrame.bind(window);' +
  'window.requestAnimationFrame = (run) => setTimeout(() => frame(run), 500);';

// Opens the box of an option line and types into it, as a reader does.
async function typeOnOption(page, fork, words) {
  await pointerClickEl(page, OPTION_LINE(fork));
  await page.send('Input.insertText', {text: words});
  await sleep(FRAME_WAIT_MS);
}

test('Send takes the text in the open box, and its number counts that text while it is typed', async () => {
  for (const viewport of LEFT_SIZES) {
    await withTwoQuestionPage(async (page, sent) => {
      await pointerClickEl(page, FIRST_PICK);
      await typeOnOption(page, 1, '   ');
      assert.match(await page.evaluate(TRAY_SEND_TEXT), /^Send 1/, 'blanks count as no text');
      await page.send('Input.insertText', {text: 'take this one'});
      await sleep(FRAME_WAIT_MS);
      if (viewport === LEFT_SIZES[0]) await saveProofScreenshot(page);
      assert.match(await page.evaluate(TRAY_SEND_TEXT), /^Send 2/, `${viewport.width}: the typed text counts`);

      await pointerClick(page, '.__cbc-tray-send');
      await until(() => sent.length === 1, 'the send');
      assert.match(sent[0].body.content, /\(2\)[\s\S]*take this one/, `${viewport.width}: both entries go out`);
      assert.equal(await page.evaluate('!!document.querySelector(".__cbc-popover")'), false, 'the box closes');
    }, {viewport});
  }
});

test('text left on a closed box is named by a line that opens it, and Send leaves it', async () => {
  for (const viewport of LEFT_SIZES) {
    await withTwoQuestionPage(async (page, sent) => {
      await pointerClickEl(page, FIRST_PICK);
      await typeOnOption(page, 0, 'wait for the numbers');
      assert.equal(await page.evaluate(NOT_ADDED), '', 'the open box\'s own text does not count');
      await pointerClickEl(page, OPTION_LINE(1));
      await sleep(FRAME_WAIT_MS);
      assert.equal(await page.evaluate(NOT_ADDED), 'Text on 1 passage is not added', `${viewport.width}`);

      await pointerClick(page, '.__cbc-tray-send');
      await until(() => sent.length === 1, 'the send');
      assert.equal(sent[0].body.content.includes('wait for the numbers'), false);

      // Late frames after the reload: the line is in the DOM before the dock has its place.
      await page.send('Page.addScriptToEvaluateOnNewDocument', {source: LATE_FRAMES});
      // The mark tells the old document, which still shows the line, from the reloaded one.
      await page.evaluate('window.beforeReload = true; location.reload()');
      await until(() => page.evaluate(`!window.beforeReload && ${NOT_ADDED_PLACED}`).catch(() => false),
        'the line after a reload');
      await pointerClick(page, '.__cbc-unadded');
      assert.equal(await page.evaluate(BOX_VALUE), 'wait for the numbers');
      assert.equal(await page.evaluate(NOT_ADDED), '');
    }, {viewport});
  }
});

test('the folded line names the questions without a pick', async () => {
  for (const viewport of LEFT_SIZES) {
    await withTwoQuestionPage(async (page) => {
      await pointerClickEl(page, FIRST_PICK);
      await sleep(FRAME_WAIT_MS);
      const header = await page.evaluate(TRAY_HEADER_TEXT);
      const folded = viewport.width < 1360;
      assert.equal(header.startsWith('Pending (1) · 1 not picked → '), folded, `${viewport.width}: ${header}`);
      await pointerClickEl(page, `${PICKABLE_FORKS}[1].querySelector(".__cbc-pick")`);
      await sleep(FRAME_WAIT_MS);
      assert.equal((await page.evaluate(TRAY_HEADER_TEXT)).includes('not picked'), false, 'none is left');
    }, {viewport});
  }
});
