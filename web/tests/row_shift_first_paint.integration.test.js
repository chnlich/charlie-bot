// ---------------------------------------------------------------------------
// The rows of a session at its first paint, in a headless Chrome at a phone size (954x730, touch). The page is the chat
// page of chat_page.fixture.js with the artifacts feature's page scripts, and the session is data/row_shift_11row.json:
// eleven rows of filler text with the row count, data ids, roles and settled heights of a live session. Rows 3, 4, 7,
// 10 and 11 each carry one artifact link into the session's directory, as the live session's rows do, and the session's
// plan registry registers the plan versions those links name. A registered link renders as a plan card, and the
// unregistered one renders as an artifact card. Row 5 is a user row long enough to fold, and its "Show full text"
// control appears when the fold is measured.
//
// Check: from the resize frame on, no row inside the list's viewport moves. A row moves when its distance from the list's
// bottom edge changes by more than HALF_PX between two painted frames, or when its height changes. Scroll range that is
// added above the viewport moves no row in view, so it is allowed. Each painted frame from the resize on keeps the
// page-bottom gap within SLACK_PX. The sampler records each frame's row boxes after the frame has painted, and a failure
// names each step's frame, row and distance. The first-row frame of each open also ends at the list's bottom. The
// replay case reproduces the failing open's order from run 50087287740: the viewport shrinks REPLAY_LEAD_FRAMES samples
// after the first row, the card module releases in that gap, and the cards above the viewport add their scroll range in
// the resize frame or the frame after it. The For you case is a manager session,
// which opens in For you, with three user rows
// long enough to fold (rows 1, 5 and 8): each unset fold control adds its box to the list before the pin is written.
//
// The forced-order case holds the artifact-cards module back until after the first-row frame. The first-row frame
// paints each plan's link, and the card code then arrives. An off-screen link takes its card at once; an on-screen link
// keeps its link until its row leaves the viewport. The late-card cases check that a link opens its plan in a tab, that
// a row scrolled out and back shows its card, and that a new message moves no visible row.
//
// The stalled-panel case makes loadPlansPanel never return, and holds the card code past the first-row frame. The
// first-row frame shows each link as a link, a link on screen keeps it, no row moves, and a row painted after the card
// code loads takes its plan card from the bootstrap registry, without the panel's script.
//
// The late-marker case holds each file-link probe's answer until the first row has painted. Each marker then arrives
// after that frame and before the resize, and the open list must not move by more than HALF_PX in the frames between.
//
// Each open loads the page into one browser, so the second open runs with the first open's caches. The server answers
// the page's requests over the DevTools pipe (lib/serve_over_cdp.js), so a change of the host's network interfaces
// cannot abort a script load.
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {answerChatRequest, createChatStore, STATIC_ASSET_VERSION} = require('./chat_page.fixture');
const {launchChrome, stopChrome} = require('./lib/browser_driver');
const {serveOverCdp} = require('./lib/serve_over_cdp');
const {makePlan, makeVersion} = require('./plan_factories_stub');
const {until} = require('./session_page_fixture');

const WEB_DIR = path.join(__dirname, '..');
const ARTIFACT_CARDS_PATH = '/static/features/artifacts/artifact-cards.js';
const PLAN_PANEL_PATH = '/static/features/artifacts/plan-panel.js';
const FIXTURE = JSON.parse(fs.readFileSync(path.join(__dirname, 'data', 'row_shift_11row.json'), 'utf8'));
const SESSION_ID = 'row-shift-11row';
// The For you session: the fixture's rows in a manager session, with three of its user rows long enough to fold.
const FOR_YOU_SESSION_ID = 'row-shift-foryou-3user';
const FOR_YOU_USER_ROWS = [1, 5, 8];
const FOR_YOU_USER_WORDS = 400;
const SIZE = FIXTURE.sizeOpen;
// The opens of the cases that wait for a random order, and of the cases that force the order: the late-marker, the
// late-module and the stalled-panel cases.
const OPENS = 12;
const FORCED_OPENS = 3;
const SAMPLE_MS = 4000;
// The viewport height the harness removes once the first row has painted: a resize that adds no scroll range.
const RESIZE_PX = 40;
// The replay's resize is the sample this many after the first row's sample: the sampler holds the sample before it, and
// the viewport shrinks in that gap. Run 50087287740's failing open had a lead of 3.
const REPLAY_LEAD_FRAMES = 3;
// The plans panel's registry answer (its own fetch, after the panel's script loads) arrives this long after the
// request. A card that reads that answer, on a page without a bootstrap registry, waits for it.
const PLANS_ANSWER_DELAY_MS = 400;
const HALF_PX = 0.5;
// The most the first-row frame may leave unused below the list's bottom: the open's bound at every window size.
const SLACK_PX = 2;
// The first-row bound of the For you case: the list's bottom within 2 px.
const FOR_YOU_SLACK_PX = 2;
const FILLER = 'lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod tempor'.split(' ');
const INDEX_OF_ID = new Map(FIXTURE.rows.map((row) => [row.id, row.index]));

// The rows of the For you session: the fixture's rows, with the FOR_YOU_USER_ROWS as long user texts.
function forYouRows() {
  return FIXTURE.rows.map((row) => (FOR_YOU_USER_ROWS.includes(row.index)
    ? {...row, role: 'user', words: FOR_YOU_USER_WORDS} : row));
}

// The file-server prefix of a file-link probe, the page's marker count, and a wait for three animation frames: the
// sampler records each frame before the wait ends.
const FILE_SERVER_PATH = '/absolute_filepath/';
const MARKER_COUNT = "document.querySelectorAll('.file-link-missing, .file-link-broken').length";
const THREE_FRAMES = 'new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(() =>'
  + ' requestAnimationFrame(r))))';
// The session's artifact links by row index, and the file of each. The session directory (window.SESSIONS_ROOT is /tmp
// in the chat page fixture) makes each link an absolute artifact path under the file-server prefix.
const SESSION_DIR = `/tmp/${SESSION_ID}`;
const LINK_FILES = new Map([[3, 'artifacts/plan_01.html'], [4, 'artifacts/plan_02.html'], [7, 'artifacts/plan_03.html'],
  [10, 'artifacts/notes.html'], [11, 'artifacts/plan_03.html']]);
const PLAN_REGISTRY = {
  plans: [
    makePlan(1, [makeVersion(1, 'artifacts/plan_01.html'), makeVersion(2, 'artifacts/plan_02.html')],
      {title: 'Row-shift plan one', state: 'awaiting approval'}),
    makePlan(2, [makeVersion(1, 'artifacts/plan_03.html')], {title: 'Row-shift plan two', state: 'in flight'}),
  ],
  errors: [],
};
// The plan card each registered file shows: the "<plan>.v<version>" the registry names for the file's basename. The
// sampler records a card's plan and version in that form.
const REGISTERED_CARD = new Map(PLAN_REGISTRY.plans.flatMap((plan) => plan.versions.map(
  (version) => [path.basename(version.file), `${plan.id}.v${version.v}`])));

// A session's history: each row's filler text, sized by its word count. A linked session's rows carry their artifact
// links, and its plan registry registers the plan versions those links name. The For you session has neither.
function storeFor(sessionId, rows, profile, linked) {
  const store = createChatStore(sessionId);
  store.profile = profile;
  if (linked) store.planRegistry = PLAN_REGISTRY;
  store.messages = rows.map((row, j) => {
    const words = Array.from({length: row.words}, (_, k) => FILLER[k % FILLER.length]);
    const file = linked ? LINK_FILES.get(row.index) : undefined;
    if (file !== undefined) words.push(`[artifact](/absolute_filepath${SESSION_DIR}/${file})`);
    return {id: row.id, role: row.role, content: words.join(' '), event_index: j, timestamp: null,
      input_mode: null, uploaded_files: null};
  });
  return store;
}
const STORE = storeFor(SESSION_ID, FIXTURE.rows, null, true);
const FOR_YOU_STORE = storeFor(FOR_YOU_SESSION_ID, forYouRows(), 'manager', false);

// The wrapping session: each row holds a markdown link and a plain path to missing files, after filler text whose length
// grows by row. The lengths step across a line's width, so some link ends where any added width would wrap it.
const WRAP_SESSION_ID = 'row-shift-wrapping-links';
const WRAP_STEP_CHARS = 6;
// A user row shows its text as written and is not marked.
const WRAP_LINKS = FIXTURE.rows.filter((row) => row.role !== 'user').length * 2;
const WRAP_STORE = storeFor(WRAP_SESSION_ID, FIXTURE.rows, null, false);
WRAP_STORE.messages.forEach((message, j) => {
  const text = (offset) => FILLER.join(' ').repeat(3).slice(0, j * WRAP_STEP_CHARS * 2 + offset).trim();
  message.content = `${text(60)} [report](/absolute_filepath/tmp/wrap/link_${j}.txt)\n\n`
    + `${text(60 + WRAP_STEP_CHARS)} /absolute_filepath/tmp/wrap/path_${j}.txt`;
});

// The artifacts feature's page scripts, as the server renders them: Jinja comments are dropped, and each include
// resolves from web/templates, then from the feature's templates. The chat page fixture carries none of them.
const FEATURE_TEMPLATE_ROOTS = [
  path.join(WEB_DIR, 'templates'),
  path.join(WEB_DIR, 'features', 'artifacts', 'templates'),
];
function includeTemplate(name) {
  const file = FEATURE_TEMPLATE_ROOTS.map((root) => path.join(root, name))
    .find((candidate) => fs.existsSync(candidate));
  if (!file) throw new Error(`template include not found: ${name}`);
  return fs.readFileSync(file, 'utf8');
}
const ARTIFACT_PAGE_SCRIPTS = fs.readFileSync(
    path.join(WEB_DIR, 'features', 'artifacts', 'templates', 'artifacts', 'page_scripts.html'), 'utf8')
    .replace(/\{#[\s\S]*?-#\}/g, '')
    .replace(/\{% include '([^']+)' %\}/g, (_, name) => includeTemplate(name));
// The page's file-links script is the module at its own URL (ownStaticFile), as the fixture served it before it inlined
// the template copy. The document also carries the file-links loader inline, at the end.
const FILE_LINKS_LOADER = fs.readFileSync(path.join(WEB_DIR, 'templates', 'js', 'chat', 'file-links.js'), 'utf8');
const FILE_LINKS_INLINE = `<script>${FILE_LINKS_LOADER}</script>`;

function withArtifactScripts(html) {
  if (!html.includes('</body>')) throw new Error('the chat page has no </body>');
  if (!html.includes(FILE_LINKS_INLINE)) throw new Error('the chat page does not carry the file-links loader');
  return html.replace(FILE_LINKS_INLINE, '<script src="/static/js/chat/file-links.js"></script>')
    .replace('</body>', `${FILE_LINKS_INLINE}\n${ARTIFACT_PAGE_SCRIPTS}\n</body>`);
}

// The file a request for a feature's static asset names: /static/features/<feature>/<file> is
// web/features/<feature>/static/<file>. The module the loader fetches for file links is static/js's copy.
function ownStaticFile(pathname) {
  if (pathname === '/static/js/chat/file-links.js') return path.join(WEB_DIR, 'static', 'js', 'chat', 'file-links.js');
  const m = /^\/static\/features\/([^/]+)\/(.+)$/.exec(pathname);
  if (!m) return null;
  const root = path.join(WEB_DIR, 'features', m[1], 'static');
  const file = path.normalize(path.join(root, m[2]));
  return file.startsWith(root + path.sep) && fs.existsSync(file) ? file : null;
}

// A forced-order open holds the answer to the artifact-cards module until the open releases it, so the module arrives
// after the first-row frame. Only one open holds it at a time.
let holdingArtifactCards = false;
let heldArtifactCards = null;
// A stalled-panel open answers no request for the plans panel's script, so its loadPlansPanel never returns.
let stallingPlanPanel = false;

function serveStaticFile(file, res) {
  const type = file.endsWith('.css') ? 'text/css; charset=utf-8' : 'text/javascript; charset=utf-8';
  // The page checks each script's release header before it runs the script, so the server names the page's release.
  res.writeHead(200, {'Content-Type': type, 'X-Asset-Version': STATIC_ASSET_VERSION});
  res.end(fs.readFileSync(file));
}

// Answers the held artifact-cards request: the module arrives and its arrival sweep runs.
function releaseArtifactCards() {
  heldArtifactCards();
  heldArtifactCards = null;
  holdingArtifactCards = false;
}

// A file-link probe is a HEAD of a path under the file-server prefix. The file server answers a missing file with 404,
// which is the answer that marks the link. While the gate holds, the answer waits in gate.held until the gate releases.
function answerProbe(gate, res) {
  const respond = () => {
    res.writeHead(404);
    res.end();
  };
  if (gate.holding) gate.held.push(respond);
  else respond();
}

// The server answers the chat page of the store's session, its page files and the feature assets. A page answer carries
// the artifact scripts. The gate holds the file-link probes of a late-marker open (see answerProbe).
function answer(store, gate, req, res) {
  const pathname = new URL(req.url, 'http://127.0.0.1').pathname;
  if (req.method === 'HEAD' && pathname.startsWith(FILE_SERVER_PATH)) {
    answerProbe(gate, res);
    return;
  }
  const file = ownStaticFile(pathname);
  if (file !== null) {
    if (stallingPlanPanel && pathname === PLAN_PANEL_PATH) return;
    if (holdingArtifactCards && pathname === ARTIFACT_CARDS_PATH) {
      heldArtifactCards = () => serveStaticFile(file, res);
      return;
    }
    serveStaticFile(file, res);
    return;
  }
  let status = 200;
  let headers = {};
  const wrapped = {
    writeHead(code, h) {
      status = code;
      headers = h;
    },
    end(body) {
      const isPage = String(headers['Content-Type'] || '').startsWith('text/html');
      res.writeHead(status, headers);
      res.end(isPage ? withArtifactScripts(String(body)) : body);
    },
  };
  if (new URL(req.url, 'http://127.0.0.1').pathname.endsWith('/plans')) {
    setTimeout(() => answerChatRequest(req, wrapped, store), PLANS_ANSWER_DELAY_MS);
    return;
  }
  if (!answerChatRequest(req, wrapped, store)) {
    res.writeHead(404);
    res.end();
  }
}

// Installed before the page's scripts run. Each frame from the page's #messages and composer records the innerHeight
// and the #messages geometry, and the top and height of each visible row by its data id. The sampler runs for sampleMs
// from the first frame that shows a row: the harness resizes once it has seen that row, so the window must still be
// open then. A row's "Show full text" control, when it has one, adds its box height and its top margin. Each sample is
// read after its frame has painted: a window resize and a ResizeObserver callback run after the frame's animation-frame
// callbacks, so a read inside the callback would show the frame before the page's own work in it. The function is
// serialized into the page, so it has no closure. holdAfterFirstRow: a number N holds the sampler after the sample that
// is N-1 samples after the first row's sample, until the caller calls resumeSampling. The next sample, N after the
// first row's, is the first frame after the caller's change, whatever its latency. null samples without a hold.
function recordRowsPerFrame(sampleMs, holdAfterFirstRow) {
  window.rowSamples = [];
  window.rowSamplingDone = false;
  window.rowSamplingError = null;
  window.samplingHeld = false;
  window.resumeSampling = null;
  let started = null;
  let firstIndex = -1;
  const afterPaint = (fn) => requestAnimationFrame(() => setTimeout(() => fn(performance.now()), 0));
  const frame = (now) => {
    try {
      const messages = document.getElementById('messages');
      if (messages === null || document.getElementById('input-area') === null) {
        afterPaint(frame);
        return;
      }
      const rows = Array.from(messages.querySelectorAll('[data-message-role]'))
        .filter((el) => el.getClientRects().length > 0)
        .map((el) => {
          const r = el.getBoundingClientRect();
          const more = el.querySelector('.user-msg-more');
          const plan = el.querySelector('[data-plan-card-plan]');
          return {id: el.getAttribute('data-message-id'), top: r.top, height: r.height,
            card: el.querySelector('.html-artifact') !== null,
            plan: plan === null ? null
              : `${plan.getAttribute('data-plan-card-plan')}.v${plan.getAttribute('data-plan-card-version')}`,
            more: more === null ? null : {height: more.getBoundingClientRect().height,
              marginTop: parseFloat(getComputedStyle(more).marginTop)}};
        });
      if (started === null && rows.length > 0) {
        started = now;
        firstIndex = window.rowSamples.length;
      }
      const list = messages.getBoundingClientRect();
      window.rowSamples.push({innerHeight: window.innerHeight, scrollTop: messages.scrollTop,
        scrollHeight: messages.scrollHeight, clientHeight: messages.clientHeight,
        list: {top: list.top, bottom: list.bottom},
        cardCode: Boolean(window.Chat && window.Chat.embedLinkedHtmlArtifacts), rows});
      if (holdAfterFirstRow !== null && firstIndex >= 0
          && window.rowSamples.length === firstIndex + holdAfterFirstRow) {
        window.samplingHeld = true;
        window.resumeSampling = () => {
          window.samplingHeld = false;
          afterPaint(frame);
        };
        return;
      }
      if (started === null || now - started < sampleMs) {
        afterPaint(frame);
      } else {
        window.rowSamplingDone = true;
      }
    } catch (err) {
      window.rowSamplingError = String(err);
      window.rowSamplingDone = true;
    }
  };
  afterPaint(frame);
}

// The plans panel's loader, replaced before the page's scripts run: loadPlansPanel is a function that never returns and
// counts its calls. The page's own assignment of loadPlansPanel reaches the setter, which keeps the stalled function.
function stallPlansPanel() {
  const stalled = () => {
    window.plansPanelCalls += 1;
    return new Promise(() => {});
  };
  window.plansPanelCalls = 0;
  Object.defineProperty(window, 'loadPlansPanel', {configurable: true, get: () => stalled, set: () => {}});
}

// holdModule: the artifact-cards module arrives only after the first-row frame. The open releases its answer right
// after that frame, once the request has reached the server. resize: the viewport shrinks by RESIZE_PX after the first
// row. act: runs once the module has arrived, and the sampler records through it. sampleMs: the sampler's window, which
// the late-card cases extend past SAMPLE_MS so their steps fall inside it. stallPanel: loadPlansPanel never returns.
// gate: the server's file-link probe gate of this store. The open holds the probes until its first row has painted,
// then releases them and waits for every marker and three frames, so each marker arrives before the resize.
// arrivalWithResize: the sampler holds REPLAY_LEAD_FRAMES samples after the first row's. The viewport then shrinks and
// the held module releases in that gap, so the resize is the sample REPLAY_LEAD_FRAMES after the first row (the failing
// open's order). growRow: the resize also grows the last row that lies whole inside the list.
async function openPage(chrome, {base, handler}, chatSessionId, {holdModule = false, resize = true, act = null,
  sampleMs = SAMPLE_MS, stallPanel = false, gate = null, markers = LINK_FILES.size,
  arrivalWithResize = false, growRow = false, size = SIZE} = {}) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  try {
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await serveOverCdp(chrome, page, base, handler);
    await page.send('Emulation.setDeviceMetricsOverride',
      {width: size.width, height: size.height, deviceScaleFactor: 1, mobile: size.touch});
    await page.send('Emulation.setTouchEmulationEnabled', {enabled: true, maxTouchPoints: 5});
    await page.send('Page.addScriptToEvaluateOnNewDocument',
      {source: `(${recordRowsPerFrame.toString()})(${sampleMs}, ${arrivalWithResize ? REPLAY_LEAD_FRAMES : 'null'});`});
    if (stallPanel) {
      await page.send('Page.addScriptToEvaluateOnNewDocument', {source: `(${stallPlansPanel.toString()})();`});
    }
    holdingArtifactCards = holdModule;
    stallingPlanPanel = stallPanel;
    if (gate !== null) gate.holding = true;
    await page.send('Page.navigate', {url: `${base}/?session=${encodeURIComponent(chatSessionId)}`});
    await until(() => page.evaluate('window.rowSamples.some((s) => s.rows.length > 0)'), 'the first row to paint',
      SAMPLE_MS + 30000);
    if (gate !== null) {
      assert.equal(await page.evaluate(MARKER_COUNT), 0, 'the first row paints before any marker arrives');
      gate.holding = false;
      gate.held.splice(0).forEach((respond) => respond());
      await until(() => page.evaluate(`${MARKER_COUNT} === ${markers}`), 'the late markers to arrive',
        SAMPLE_MS + 30000);
      await page.evaluate(THREE_FRAMES);
    }
    if (holdModule) {
      await until(() => heldArtifactCards !== null, 'the artifact-cards module request to reach the server',
        SAMPLE_MS + 30000);
      if (!arrivalWithResize) releaseArtifactCards();
    }
    if (act) await act(page);
    if (resize) {
      if (arrivalWithResize) {
        await until(() => page.evaluate('window.samplingHeld === true'), 'the sampler to hold at the resize lead',
          SAMPLE_MS + 30000);
      }
      await page.send('Emulation.setDeviceMetricsOverride',
        {width: size.width, height: size.height - RESIZE_PX, deviceScaleFactor: 1, mobile: size.touch});
      if (arrivalWithResize) releaseArtifactCards();
      if (growRow) await page.evaluate(`(${growVisibleRow})()`);
      if (arrivalWithResize) await page.evaluate('window.resumeSampling()');
    }
    await until(() => page.evaluate('window.rowSamplingDone === true'), 'the row sampling to finish',
      sampleMs + 30000);
    assert.equal(await page.evaluate('window.rowSamplingError'), null, 'the row sampler ran');
    return await page.evaluate('window.rowSamples');
  } finally {
    holdingArtifactCards = false;
    heldArtifactCards = null;
    stallingPlanPanel = false;
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
}

const onScreen = (rec, innerHeight) => rec.top + rec.height > 0 && rec.top < innerHeight;

// The first frame whose viewport height differs from the frame before it, or -1 when the harness did not resize.
function resizeFrame(samples) {
  return samples.findIndex((s, i) => i > 0 && s.innerHeight !== samples[i - 1].innerHeight);
}

// Every row that moves in the viewport after the first frame with a row and before the resize, and whose box meets
// the viewport in the frame before or the frame after the move. shifts maps a frame to the move the reader's own scroll
// makes in it, which every row takes; a frame without an entry must move no row. bothFrames: a row counts only when
// it meets the viewport in both frames. A row that a scroll carries out of the viewport moves in the frame it leaves,
// and nothing of it is on screen after that frame.
function viewportSteps(samples, {shifts = new Map(), bothFrames = false} = {}) {
  const first = samples.findIndex((s) => s.rows.length > 0);
  const resize = resizeFrame(samples);
  const end = resize < 0 ? samples.length : resize;
  const steps = [];
  for (let i = first + 1; i < end; i += 1) {
    const prev = samples[i - 1];
    const cur = samples[i];
    const shift = shifts.get(i) ?? 0;
    const curById = new Map(cur.rows.map((rec) => [rec.id, rec]));
    for (const p of prev.rows) {
      const c = curById.get(p.id);
      if (c === undefined || Math.abs(c.top - p.top - shift) <= HALF_PX) continue;
      const seen = [onScreen(p, prev.innerHeight), onScreen(c, cur.innerHeight)];
      if (bothFrames ? seen[0] && seen[1] : seen[0] || seen[1]) {
        steps.push({frame: i, row: INDEX_OF_ID.get(p.id), before: p.top, after: c.top});
      }
    }
  }
  return {first, steps};
}

// A row meets the list's viewport: its box overlaps the list's box in a frame. The window's edges do not count here.
const inList = (rec, list) => rec.top + rec.height > list.top && rec.top < list.bottom;

// The resize judgment, from the resize frame on. A bottom-pinned reader keeps each row in view at its place against the
// list's bottom edge: a row inside the list's viewport in a frame and in the frame before it keeps its distance from the
// list's bottom (the bottom minus the row's top) within HALF_PX, and keeps its height within HALF_PX. The page-bottom gap
// of each frame stays within SLACK_PX. Scroll range that a card adds above the viewport moves no row in view, so it is
// not a step. Returns the steps and the frames whose page-bottom gap is over SLACK_PX.
function resizeSteps(samples) {
  const frame = resizeFrame(samples);
  const steps = [];
  for (let i = frame; i < samples.length; i += 1) {
    const prev = samples[i - 1];
    const cur = samples[i];
    const curById = new Map(cur.rows.map((rec) => [rec.id, rec]));
    for (const p of prev.rows) {
      const c = curById.get(p.id);
      if (c === undefined || !inList(p, prev.list) || !inList(c, cur.list)) continue;
      const row = INDEX_OF_ID.get(p.id);
      const distanceBefore = prev.list.bottom - p.top;
      const distanceAfter = cur.list.bottom - c.top;
      if (Math.abs(distanceAfter - distanceBefore) > HALF_PX) {
        steps.push({frame: i, row, kind: 'moved', before: distanceBefore, after: distanceAfter});
      }
      if (Math.abs(c.height - p.height) > HALF_PX) {
        steps.push({frame: i, row, kind: 'resized', before: p.height, after: c.height});
      }
    }
  }
  const gaps = [];
  for (let i = frame; i < samples.length; i += 1) {
    const s = samples[i];
    const gap = s.scrollHeight - s.clientHeight - s.scrollTop;
    if (gap > SLACK_PX) gaps.push({frame: i, gap});
  }
  return {frame, steps, gaps};
}

// One line per step of resizeSteps: the distance to the list's bottom, or the height, before and after.
function resizeStepLines(steps) {
  return steps.map((s) => (s.kind === 'moved'
    ? `  frame ${s.frame}, row ${s.row}: distance to the list's bottom ${s.before.toFixed(1)} -> ${s.after.toFixed(1)}`
    : `  frame ${s.frame}, row ${s.row}: height ${s.before.toFixed(1)} -> ${s.after.toFixed(1)}`)).join('\n');
}

// The failures of a resize judgment: a page-bottom gap over SLACK_PX in a frame, and each row change in the viewport.
function resizeFailures(open, samples, resize) {
  const failures = [];
  if (resize.gaps.length > 0) {
    failures.push(`open ${open}: the page-bottom gap is over ${SLACK_PX} px after the resize at frame ${resize.frame}: `
      + resize.gaps.map((g) => `frame ${g.frame} ${g.gap.toFixed(1)} px`).join(', '));
  }
  if (resize.steps.length > 0) {
    failures.push(`open ${open}: ${resize.steps.length} row changes in the list's viewport after the resize at `
      + `frame ${resize.frame}\n${resizeStepLines(resize.steps)}\n${describeFrames(samples, resize.steps)}`);
  }
  return failures;
}

// Each frame's measures for the replay log: the window, the list's box and scroll, and each row's top, height and card.
function replayFrames(samples) {
  return samples.map((s, i) => ({frame: i, innerHeight: s.innerHeight, scrollTop: s.scrollTop,
    scrollHeight: s.scrollHeight, clientHeight: s.clientHeight, list: [s.list.top, s.list.bottom],
    rows: s.rows.map((r) => [INDEX_OF_ID.get(r.id), r.top, r.height, r.card ? 1 : 0])}));
}

// Appends one open's frames to the file ROW_SHIFT_FRAMES_FILE names, one JSON line each. Unset, nothing is written, so
// the test log carries no frames.
function writeReplayFrames(label, open, samples) {
  const file = process.env.ROW_SHIFT_FRAMES_FILE;
  if (!file) return;
  fs.appendFileSync(file, `${JSON.stringify({label, open, frames: replayFrames(samples)})}\n`);
}

// The first-row frame's gap to the list's real bottom: the scroll range that the frame's scrollTop leaves unused.
// A pinned open places the list at its bottom, so the gap is at most SLACK_PX.
function firstRowGap(samples) {
  const first = samples.findIndex((s) => s.rows.length > 0);
  const s = samples[first];
  return {first, gap: s.scrollHeight - s.clientHeight - s.scrollTop, scrollTop: s.scrollTop,
    scrollHeight: s.scrollHeight, clientHeight: s.clientHeight};
}

// The rows whose height changes between two frames, with the box of their "Show full text" control when they have one.
function changedRows(prev, cur) {
  const curById = new Map(cur.rows.map((rec) => [rec.id, rec]));
  return prev.rows.flatMap((p) => {
    const c = curById.get(p.id);
    if (c === undefined || Math.abs(c.height - p.height) <= HALF_PX) return [];
    const control = p.more && c.more
      ? `, control box ${p.more.height.toFixed(1)} -> ${c.more.height.toFixed(1)} px, margin-top ${c.more.marginTop} px`
      : '';
    return [`  row ${INDEX_OF_ID.get(p.id)}: height ${p.height.toFixed(1)} -> ${c.height.toFixed(1)}${control}`];
  });
}

// The moved frames, each with its frame before: the scroll position, every row's top, and the rows that changed height.
function describeFrames(samples, steps) {
  const tops = (sample) => sample.rows.map((rec) => `${INDEX_OF_ID.get(rec.id)}:${rec.top.toFixed(1)}`).join(' ');
  return [...new Set(steps.map((s) => s.frame))].map((frame) => {
    const prev = samples[frame - 1];
    const cur = samples[frame];
    const resized = changedRows(prev, cur);
    return `  frame ${frame - 1}: scrollTop ${prev.scrollTop} scrollHeight ${prev.scrollHeight} rows ${tops(prev)}\n`
      + `  frame ${frame}: scrollTop ${cur.scrollTop} scrollHeight ${cur.scrollHeight} rows ${tops(cur)}`
      + (resized.length > 0 ? `\n  heights changed in frame ${frame}:\n${resized.join('\n')}` : '');
  }).join('\n');
}

// The failure of a list move after the first-row frame: each move, then the frames the moves fall in.
function viewportMoveFailure(open, samples, first, steps) {
  const moves = steps.map((s) =>
    `  frame ${s.frame}, row ${s.row}: top ${s.before.toFixed(1)} -> ${s.after.toFixed(1)}`);
  return `open ${open}: ${steps.length} on-screen row moves after the first-row frame ${first}\n`
    + `${moves.join('\n')}\n${describeFrames(samples, steps)}`;
}

// One server per store: each answers its session's page and the files both pages share. Its gate holds the file-link
// probes of a late-marker open (see answerProbe).
async function listen(store) {
  const gate = {holding: false, held: []};
  const handler = (req, res) => answer(store, gate, req, res);
  const server = http.createServer(handler);
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return {server, handler, base: `http://127.0.0.1:${server.address().port}`, gate};
}

let everything = null;
let forYou = null;
let wrapping = null;

before(async () => {
  everything = await listen(STORE);
  forYou = await listen(FOR_YOU_STORE);
  wrapping = await listen(WRAP_STORE);
});

after(() => {
  for (const {server} of [everything, forYou, wrapping]) {
    server.closeAllConnections();
    server.close();
  }
});

// Records the first-row frame's gap to the list's bottom in the diagnostics, and a failure when it exceeds the slack.
function checkFirstRowGap(t, open, samples, slack, failures) {
  const gap = firstRowGap(samples);
  t.diagnostic(`open ${open}: first-row frame ${gap.first} gap ${gap.gap.toFixed(1)} px`
    + ` (scrollTop ${gap.scrollTop}, scrollHeight ${gap.scrollHeight}, clientHeight ${gap.clientHeight}),`
    + ` load1 ${os.loadavg()[0].toFixed(2)}`);
  if (gap.gap > slack) {
    failures.push(`open ${open}: the first-row frame ${gap.first} leaves ${gap.gap.toFixed(1)} px of scroll range `
      + `unused (scrollTop ${gap.scrollTop}, scrollHeight ${gap.scrollHeight}, clientHeight ${gap.clientHeight})`);
  }
}

test('no row in view moves after the first row paints or on a resize (954x730 touch)', async (t) => {
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'row-shift-'));
  const chrome = await launchChrome(profileDir, '1280,900');
  const failures = [];
  try {
    for (let open = 1; open <= OPENS; open += 1) {
      const samples = await openPage(chrome, everything, SESSION_ID);
      const {first, steps} = viewportSteps(samples);
      // A failed open is recorded, not thrown, so the failures of every open print with the test's failure.
      if (first < 0) {
        failures.push(`open ${open}: no row was rendered in ${samples.length} frames`);
        continue;
      }
      checkFirstRowGap(t, open, samples, SLACK_PX, failures);
      if (steps.length > 0) failures.push(viewportMoveFailure(open, samples, first, steps));
      if (resizeFrame(samples) < 0) {
        failures.push(`open ${open}: the viewport did not resize in ${samples.length} frames`);
        continue;
      }
      const resize = resizeSteps(samples);
      const before = samples[resize.frame - 1];
      const after = samples[resize.frame];
      const last = samples[samples.length - 1];
      t.diagnostic(`open ${open}: resize at frame ${resize.frame}, clientHeight ${before.clientHeight} -> `
        + `${after.clientHeight}, scrollTop ${before.scrollTop} -> ${last.scrollTop} at the last frame, `
        + `bottom gap ${(last.scrollHeight - last.clientHeight - last.scrollTop).toFixed(1)} px, `
        + `scroll range change ${after.scrollHeight - before.scrollHeight} px`);
      // Reports, for the reader of the log, the links outside the viewport at the last frame that show no card.
      const offScreenBare = last.rows.filter((r) => LINK_FILES.has(INDEX_OF_ID.get(r.id)) && !r.card
        && !onScreen(r, last.innerHeight)).map((r) => INDEX_OF_ID.get(r.id));
      t.diagnostic(`open ${open}: card code ${last.cardCode ? 'loaded' : 'not loaded'} at the last frame; `
        + `links outside the viewport without a card: ${offScreenBare.join(', ') || 'none'}`);
      failures.push(...resizeFailures(open, samples, resize));
    }
  } finally {
    await stopChrome(chrome);
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
  assert.equal(failures.length, 0, failures.join('\n\n'));
});

// The late-marker case: each marker arrives after the first row paints, and before the resize the other case checks.
test('a file-link marker that arrives after the first row paints does not move the open list (954x730 touch)',
  async () => {
    const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'row-shift-'));
    const chrome = await launchChrome(profileDir, '1280,900');
    const failures = [];
    try {
      for (let open = 1; open <= FORCED_OPENS; open += 1) {
        const samples = await openPage(chrome, everything, SESSION_ID, {gate: everything.gate});
        const {first, steps} = viewportSteps(samples);
        if (first < 0) {
          failures.push(`open ${open}: no row was rendered in ${samples.length} frames`);
          continue;
        }
        if (steps.length > 0) failures.push(viewportMoveFailure(open, samples, first, steps));
      }
    } finally {
      await stopChrome(chrome);
      fs.rmSync(profileDir, {recursive: true, force: true});
    }
    assert.equal(failures.length, 0, failures.join('\n\n'));
  });

// A mark on a link in wrapping text takes no width: no row moves or changes height when the marks arrive.
for (const size of [{width: 411, height: 830, touch: true}, {width: 954, height: 730, touch: true}]) {
  test(`marks on wrapping links and paths move no line (${size.width}x${size.height})`, async () => {
    const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'row-shift-'));
    const chrome = await launchChrome(profileDir, '1280,900');
    try {
      const samples = await openPage(chrome, wrapping, WRAP_SESSION_ID,
        {gate: wrapping.gate, markers: WRAP_LINKS, resize: false, size});
      const {first, steps} = viewportSteps(samples);
      assert.ok(first >= 0, 'a row rendered');
      assert.equal(steps.length, 0, viewportMoveFailure(1, samples, first, steps));
    } finally {
      await stopChrome(chrome);
      fs.rmSync(profileDir, {recursive: true, force: true});
    }
  });
}

// The forced order: the artifact-cards module arrives after the first-row frame. A row that a late card moves fails it.
// The open does not resize: a resize ends the viewport check at its frame, which is where the late cards land.
test('no row moves when the artifact-cards module arrives after the first-row frame (954x730 touch)', async (t) => {
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'row-shift-'));
  const chrome = await launchChrome(profileDir, '1280,900');
  const failures = [];
  try {
    for (let open = 1; open <= FORCED_OPENS; open += 1) {
      const samples = await openPage(chrome, everything, SESSION_ID, {holdModule: true, resize: false});
      const {first, steps} = viewportSteps(samples);
      if (first < 0) {
        failures.push(`open ${open}: no row was rendered in ${samples.length} frames`);
        continue;
      }
      t.diagnostic(`open ${open}: the module was held past the first-row frame ${first}, `
        + `load1 ${os.loadavg()[0].toFixed(2)}`);
      if (steps.length > 0) failures.push(viewportMoveFailure(open, samples, first, steps));
    }
  } finally {
    await stopChrome(chrome);
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
  assert.equal(failures.length, 0, failures.join('\n\n'));
});

// Grows the last row that lies whole inside #messages by 40 px of bottom padding, as a resize that reflows its text does.
// The function is serialized into the page, so it has no closure.
function growVisibleRow() {
  const messages = document.getElementById('messages');
  const list = messages.getBoundingClientRect();
  const whole = Array.from(messages.querySelectorAll('[data-message-role]')).filter((row) => {
    const box = row.getBoundingClientRect();
    return box.top >= list.top && box.bottom <= list.bottom;
  });
  const row = whole[whole.length - 1];
  row.style.paddingBottom = `${parseFloat(getComputedStyle(row).paddingBottom) + 40}px`;
}

// The failing open's order (open 10 of run 50087287740): the first row paints its links, and REPLAY_LEAD_FRAMES samples
// later the viewport shrinks and the card module releases. The cards of the links above the viewport add their scroll
// range in the resize frame or the frame after it. The judgment must pass: no row in view moves, and the page stays
// pinned to the bottom. The frames of each open are written to ROW_SHIFT_FRAMES_FILE when it is set.
test('a card arrival that lands with the viewport resize moves no row in view (954x730 touch)', async (t) => {
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'row-shift-'));
  const chrome = await launchChrome(profileDir, '1280,900');
  const failures = [];
  try {
    for (let open = 1; open <= FORCED_OPENS; open += 1) {
      const samples = await openPage(chrome, everything, SESSION_ID, {holdModule: true, arrivalWithResize: true});
      const first = samples.findIndex((s) => s.rows.length > 0);
      if (first < 0) {
        failures.push(`open ${open}: no row was rendered in ${samples.length} frames`);
        continue;
      }
      const {steps: early} = viewportSteps(samples);
      if (resizeFrame(samples) < 0) {
        failures.push(`open ${open}: the viewport did not resize in ${samples.length} frames`);
        continue;
      }
      const resize = resizeSteps(samples);
      const before = samples[resize.frame - 1];
      const last = samples[samples.length - 1];
      t.diagnostic(`replay open ${open}: first row at frame ${first}, resize at frame ${resize.frame}, lead `
        + `${resize.frame - first}, scroll range change ${last.scrollHeight - before.scrollHeight} px after it`);
      writeReplayFrames('replay', open, samples);
      checkFirstRowGap(t, open, samples, SLACK_PX, failures);
      if (early.length > 0) failures.push(viewportMoveFailure(open, samples, first, early));
      if (last.scrollHeight <= before.scrollHeight) {
        failures.push(`open ${open}: the replay added no card above the viewport (scroll range `
          + `${before.scrollHeight} -> ${last.scrollHeight})`);
      }
      failures.push(...resizeFailures(open, samples, resize));
    }
  } finally {
    await stopChrome(chrome);
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
  assert.equal(failures.length, 0, failures.join('\n\n'));
});

// A resize that grows a row inside the viewport changes that row's height in view: the judgment must report it.
test('a resize that grows a row inside the viewport is reported by the resize judgment (954x730 touch)', async (t) => {
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'row-shift-'));
  const chrome = await launchChrome(profileDir, '1280,900');
  const failures = [];
  try {
    for (let open = 1; open <= FORCED_OPENS; open += 1) {
      const samples = await openPage(chrome, everything, SESSION_ID, {growRow: true});
      if (resizeFrame(samples) < 0) {
        failures.push(`open ${open}: the viewport did not resize in ${samples.length} frames`);
        continue;
      }
      const resize = resizeSteps(samples);
      const grown = resize.steps.filter((s) => s.kind === 'resized');
      t.diagnostic(`grow open ${open}: ${grown.length} grown row(s) reported at frame(s) `
        + `${[...new Set(grown.map((s) => s.frame))].join(', ') || 'none'}`);
      writeReplayFrames('grow', open, samples);
      if (grown.length === 0) failures.push(`open ${open}: the grown row inside the viewport was not reported`);
    }
  } finally {
    await stopChrome(chrome);
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
  assert.equal(failures.length, 0, failures.join('\n\n'));
});

// The late-card cases. Each holds the artifact-cards module past the first-row frame, so the links are on screen when
// their cards arrive. The page-side functions below are serialized into the page, so they have no closure.
// The late-card cases act for longer than SAMPLE_MS, so their sampler window is longer.
const LATE_SAMPLE_MS = 8000;
const PLAN_HREF = /\/artifacts\/plan_\d+\.html/;
const CARD_RENDERED = 'document.querySelectorAll(\'[data-message-role] .html-artifact\').length > 0';

// The rows of #messages that meet the viewport and carry an artifact link, each with whether it shows its card.
function linkedRowsInView() {
  const messages = document.getElementById('messages');
  return Array.from(messages.querySelectorAll('[data-message-role]')).flatMap((row) => {
    const box = row.getBoundingClientRect();
    if (!(box.bottom > 0 && box.top < window.innerHeight)) return [];
    if (row.querySelector('a[href*="/artifacts/"]') === null) return [];
    return [{id: row.getAttribute('data-message-id'), card: row.querySelector('.html-artifact') !== null}];
  });
}

// The artifact links whose first line's centre is inside #messages and the window: each with its row's id, whether
// the row shows its card, the link's href, its target and the centre of its first line.
function linksInView() {
  const messages = document.getElementById('messages');
  const list = messages.getBoundingClientRect();
  return Array.from(messages.querySelectorAll('[data-message-role]')).flatMap((row) => {
    const anchor = row.querySelector('a[href*="/artifacts/"]');
    const line = anchor === null ? undefined : anchor.getClientRects()[0];
    if (line === undefined) return [];
    const x = line.left + line.width / 2;
    const y = line.top + line.height / 2;
    const top = Math.max(0, list.top);
    const bottom = Math.min(window.innerHeight, list.bottom);
    if (!(y > top && y < bottom && x > 0 && x < window.innerWidth)) return [];
    return [{id: row.getAttribute('data-message-id'), card: row.querySelector('.html-artifact') !== null,
      href: anchor.href, target: anchor.target, x, y}];
  });
}

// The top of the row with the id, the window height, and whether the row shows its card.
function rowBox(id) {
  const row = Array.from(document.querySelectorAll('[data-message-role]'))
    .find((el) => el.getAttribute('data-message-id') === id);
  return {top: row.getBoundingClientRect().top, innerHeight: window.innerHeight,
    card: row.querySelector('.html-artifact') !== null};
}

// Scrolls #messages by change px. Returns the frame that records the move and the shift every row's viewport top
// takes.
function scrollListBy(change) {
  const messages = document.getElementById('messages');
  const before = messages.scrollTop;
  messages.scrollTop = before + change;
  return {frame: window.rowSamples.length, shift: before - messages.scrollTop};
}

// Appends an assistant message through the turn engine. Returns the frame that records the append.
function appendNewMessage(eventIndex) {
  const frame = window.rowSamples.length;
  Chat.activeTurnEngineFor(document.getElementById('messages')).appendMessage({id: 'row-shift-appended',
    role: 'assistant', content: 'A message that lands while the reader is up the list.', event_index: eventIndex,
    timestamp: null, input_mode: null, uploaded_files: null});
  return frame;
}

// Resolves after count animation frames of the page.
async function waitFrames(page, count) {
  await page.evaluate(`new Promise((resolve) => {
    let seen = 0;
    const tick = () => { seen += 1; if (seen >= ${count}) resolve(); else requestAnimationFrame(tick); };
    requestAnimationFrame(tick);
  })`);
}

// A left click at the point, as a pointer sends it.
async function clickAt(page, point) {
  const at = {x: point.x, y: point.y, button: 'left', clickCount: 1};
  await page.send('Input.dispatchMouseEvent', {type: 'mousePressed', ...at});
  await page.send('Input.dispatchMouseEvent', {type: 'mouseReleased', ...at});
}

// The file a link's href names.
function fileOf(href) {
  return new URL(href).pathname.split('/').pop();
}

// Waits until a page tab's URL names the file.
function waitForTabOf(chrome, file) {
  return until(async () => {
    const {targetInfos} = await chrome.cdp.send('Target.getTargets');
    return targetInfos.some((info) => info.type === 'page' && info.url.includes(file));
  }, `a tab of ${file}`, SAMPLE_MS + 30000);
}

function moveMessage(samples, steps) {
  const moves = steps.map((s) => `  frame ${s.frame}, row ${s.row}: top ${s.before.toFixed(1)} -> ` +
    `${s.after.toFixed(1)}`);
  return `${steps.length} on-screen row moves\n${moves.join('\n')}\n${describeFrames(samples, steps)}`;
}

test('a new message moves no visible row, and each link in view keeps its link (954x730 touch)', async (t) => {
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'row-shift-'));
  const chrome = await launchChrome(profileDir, '1280,900');
  try {
    const shifts = new Map();
    let heldIds = [];
    let appendFrame = -1;
    const samples = await openPage(chrome, everything, SESSION_ID, {holdModule: true, resize: false,
      sampleMs: LATE_SAMPLE_MS,
      act: async (page) => {
        await until(() => page.evaluate(CARD_RENDERED), 'an off-screen card to render', SAMPLE_MS);
        const up = await page.evaluate(`(${scrollListBy})(-60)`);
        shifts.set(up.frame, up.shift);
        await waitFrames(page, 2);
        heldIds = (await page.evaluate(`(${linkedRowsInView})()`)).filter((r) => !r.card).map((r) => r.id);
        appendFrame = await page.evaluate(`(${appendNewMessage})(${FIXTURE.rows.length})`);
        await waitFrames(page, 3);
      }});
    const last = samples[samples.length - 1];
    t.diagnostic(`links in view when the message landed (rows): `
      + `${heldIds.map((id) => INDEX_OF_ID.get(id)).join(', ') || 'none'}; the message landed at frame ${appendFrame}`);
    assert.ok(last.rows.some((r) => r.id === 'row-shift-appended'), 'the appended message is in the list');
    assert.ok(heldIds.length > 0, 'a linked row in view still showed its link when the message landed');
    const carded = new Set(last.rows.filter((r) => r.card).map((r) => r.id));
    const swapped = heldIds.filter((id) => carded.has(id)).map((id) => INDEX_OF_ID.get(id));
    assert.deepEqual(swapped, [], `the linked rows ${swapped.join(', ')} in view took their cards at the new message`);
    const {steps} = viewportSteps(samples, {shifts});
    assert.equal(steps.length, 0, moveMessage(samples, steps));
  } finally {
    await stopChrome(chrome);
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
});

test('a row scrolled out of view and back shows its card, and no visible row moves (954x730 touch)', async (t) => {
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'row-shift-'));
  const chrome = await launchChrome(profileDir, '1280,900');
  try {
    const shifts = new Map();
    let target = null;
    const samples = await openPage(chrome, everything, SESSION_ID, {holdModule: true, resize: false,
      sampleMs: LATE_SAMPLE_MS,
      act: async (page) => {
        await until(() => page.evaluate(CARD_RENDERED), 'an off-screen card to render', SAMPLE_MS);
        const held = (await page.evaluate(`(${linkedRowsInView})()`)).filter((r) => !r.card);
        assert.ok(held.length > 0, 'a linked row in view still showed its link before the scroll');
        target = held[held.length - 1].id;
        // Scrolls the list up until the target's top is below the window's bottom edge.
        const before = await page.evaluate(`(${rowBox})(${JSON.stringify(target)})`);
        const out = await page.evaluate(`(${scrollListBy})(${-(before.innerHeight + 4 - before.top)})`);
        shifts.set(out.frame, out.shift);
        await until(async () => (await page.evaluate(`(${rowBox})(${JSON.stringify(target)})`)).card,
          'the scrolled-out row to show its card', SAMPLE_MS);
        const back = await page.evaluate(`(${scrollListBy})(${Number.MAX_SAFE_INTEGER})`);
        shifts.set(back.frame, back.shift);
        await waitFrames(page, 3);
      }});
    const last = samples[samples.length - 1];
    t.diagnostic(`the scrolled-out row is ${INDEX_OF_ID.get(target)}; the list moved by ` +
      `${[...shifts.values()].join(', ')} px`);
    const carded = last.rows.find((r) => r.id === target);
    assert.ok(carded && carded.card, `row ${INDEX_OF_ID.get(target)} shows its card after the scroll back`);
    const {steps} = viewportSteps(samples, {shifts, bothFrames: true});
    assert.equal(steps.length, 0, moveMessage(samples, steps));
  } finally {
    await stopChrome(chrome);
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
});

test('a visible artifact link opens its plan, in the link state and in the card state (954x730 touch)',
  async (t) => {
    const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'row-shift-'));
    const chrome = await launchChrome(profileDir, '1280,900');
    try {
      await openPage(chrome, everything, SESSION_ID, {holdModule: true, resize: false,
      sampleMs: LATE_SAMPLE_MS,
        act: async (page) => {
          await until(() => page.evaluate(CARD_RENDERED), 'an off-screen card to render', SAMPLE_MS);
          const linkState = (await page.evaluate(`(${linksInView})()`)).find((l) => !l.card && PLAN_HREF.test(l.href));
          assert.ok(linkState, 'a plan link in view shows its link before the card code runs');
          t.diagnostic(`link state: row ${INDEX_OF_ID.get(linkState.id)}, target "${linkState.target}"`);
          await clickAt(page, linkState);
          await waitForTabOf(chrome, fileOf(linkState.href));
          // A click that opens a tab hides this page, and a hidden page runs no animation frame: bring it back.
          await page.send('Page.bringToFront');
          // Scrolling the row out of view gives it its card; scrolling back shows the card in view.
          await page.evaluate(`(${scrollListBy})(${-1e6})`);
          await waitFrames(page, 2);
          await page.evaluate(`(${scrollListBy})(${1e6})`);
          await waitFrames(page, 2);
          const seen = await page.evaluate(`(${linksInView})()`);
          const cardState = seen.find((l) => l.id === linkState.id);
          assert.ok(cardState && cardState.card,
            `the row shows its card once it is back in view: ${JSON.stringify(seen)}`);
          // The card keeps the row's link in place, so the link still opens the plan in the card state.
          await clickAt(page, cardState);
          await waitForTabOf(chrome, fileOf(cardState.href));
          await page.send('Page.bringToFront');
        }});
    } finally {
      await stopChrome(chrome);
      fs.rmSync(profileDir, {recursive: true, force: true});
    }
  });

// The stalled-panel opens: loadPlansPanel never returns, and the artifact-cards module arrives after the first-row
// frame. Rule A: the first-row frame shows each link as a link; a link on screen keeps its link once the card code
// loads; no row moves; a row painted after the card code loads takes its plan card.
test('with loadPlansPanel never returning, a link visible at first paint stays a link, no row moves, '
  + 'and a row painted after the card code loads takes its plan card (954x730 touch)', async (t) => {
    const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'row-shift-'));
    const chrome = await launchChrome(profileDir, '1280,900');
    const failures = [];
    const APPENDED_ID = 'row-shift-plan-appended';
    // The link of the appended row names the first plan file, and the card that file's registration shows.
    const appendedHref = `/absolute_filepath${SESSION_DIR}/${LINK_FILES.get(3)}`;
    const appendedCard = REGISTERED_CARD.get(path.basename(LINK_FILES.get(3)));
    // Appends an assistant message whose text links a file. Returns the frame that records the append.
    function appendLinkMessage(id, href, eventIndex) {
      const frame = window.rowSamples.length;
      Chat.activeTurnEngineFor(document.getElementById('messages')).appendMessage({id, role: 'assistant',
        content: `A plan that lands while the reader is up the list: [artifact](${href})`, event_index: eventIndex,
        timestamp: null, input_mode: null, uploaded_files: null});
      return frame;
    }
    try {
      for (let open = 1; open <= FORCED_OPENS; open += 1) {
        const shifts = new Map();
        const samples = await openPage(chrome, everything, SESSION_ID, {holdModule: true, resize: false,
          sampleMs: LATE_SAMPLE_MS, stallPanel: true,
          act: async (page) => {
            // An off-screen link shows its card once the arrival sweep has run. The reader then scrolls up, so the
            // message appended at the list's end moves no visible row, and its link renders after the code arrived.
            await until(() => page.evaluate(CARD_RENDERED), 'an off-screen card to render', SAMPLE_MS);
            const up = await page.evaluate(`(${scrollListBy})(-60)`);
            shifts.set(up.frame, up.shift);
            await waitFrames(page, 2);
            await page.evaluate(`(${appendLinkMessage})(${JSON.stringify(APPENDED_ID)}, `
              + `${JSON.stringify(appendedHref)}, ${FIXTURE.rows.length})`);
            await waitFrames(page, 3);
          }});
        const first = samples.findIndex((s) => s.rows.length > 0);
        if (first < 0) {
          failures.push(`open ${open}: no row was rendered in ${samples.length} frames`);
          continue;
        }
        const arrival = samples.findIndex((s) => s.cardCode);
        if (arrival <= first) {
          failures.push(`open ${open}: the card code did not arrive after the first-row frame ${first} `
            + `(arrival frame ${arrival})`);
          continue;
        }
        // Rule A (1): a link on screen at the first-row frame stays a link while its row stays on screen.
        const frame = samples[first];
        const held = new Set(frame.rows.filter((r) => LINK_FILES.has(INDEX_OF_ID.get(r.id))
          && onScreen(r, frame.innerHeight)).map((r) => r.id));
        if (held.size === 0) failures.push(`open ${open}: no link is on screen at the first-row frame ${first}`);
        const swapped = new Map();
        samples.forEach((s, i) => {
          if (i < first) return;
          for (const r of s.rows) {
            if (held.has(r.id) && onScreen(r, s.innerHeight) && (r.card || r.plan !== null) && !swapped.has(r.id)) {
              swapped.set(r.id, i);
            }
          }
        });
        if (swapped.size > 0) {
          failures.push(`open ${open}: links on screen took their cards: ${[...swapped]
            .map(([id, i]) => `row ${INDEX_OF_ID.get(id)} at frame ${i}`).join(', ')}`);
        }
        // Rule A (2): no row moves from the first-row frame on, apart from the list's own scroll.
        const {steps} = viewportSteps(samples, {shifts});
        if (steps.length > 0) failures.push(viewportMoveFailure(open, samples, first, steps));
        // Rule A (3): the appended row is painted after the card code arrived, and takes its plan card at that paint.
        const paintedAt = samples.findIndex((s) => s.rows.some((r) => r.id === APPENDED_ID));
        if (paintedAt <= arrival) {
          failures.push(`open ${open}: the appended row first painted at frame ${paintedAt}, not after the card code `
            + `arrived at frame ${arrival}`);
        }
        const rec = paintedAt < 0 ? undefined : samples[paintedAt].rows.find((r) => r.id === APPENDED_ID);
        const shown = rec === undefined ? 'no row' : rec.plan ?? (rec.card ? 'an artifact card' : 'its link');
        if (shown !== appendedCard) {
          failures.push(`open ${open}: the appended row shows ${shown} at its first paint (frame ${paintedAt}), `
            + `want its plan card ${appendedCard}`);
        }
        t.diagnostic(`open ${open}: first-row frame ${first}, card code arrived at frame ${arrival}, links on screen `
          + `at the first-row frame: rows ${[...held].map((id) => INDEX_OF_ID.get(id)).join(', ') || 'none'}; `
          + `appended row painted at frame ${paintedAt}, shows ${shown}`);
      }
    } finally {
      await stopChrome(chrome);
      fs.rmSync(profileDir, {recursive: true, force: true});
    }
    assert.equal(failures.length, 0, failures.join('\n\n'));
  });

test('a session that opens in For you ends its first-row frame at the list bottom (954x730 touch)', async (t) => {
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'row-shift-'));
  const chrome = await launchChrome(profileDir, '1280,900');
  const failures = [];
  try {
    for (let open = 1; open <= OPENS; open += 1) {
      const samples = await openPage(chrome, forYou, FOR_YOU_SESSION_ID);
      const rendered = samples.some((s) => s.rows.length > 0);
      assert.ok(rendered, `open ${open}: no row was rendered in ${samples.length} frames`);
      checkFirstRowGap(t, open, samples, FOR_YOU_SLACK_PX, failures);
    }
  } finally {
    await stopChrome(chrome);
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
  assert.equal(failures.length, 0, failures.join('\n\n'));
});
