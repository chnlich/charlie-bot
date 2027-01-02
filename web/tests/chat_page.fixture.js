// ---------------------------------------------------------------------------
// The session's chat page in a headless Chrome, served beside a sending page on the same origin, for the tests of a
// tab closed right after Send (comment_post_leave.integration.test.js, artifact_picks.integration.test.js). The page
// is web/templates/index.html's header and chat column, its constants rendered for one session, and each script the
// page loads in document order (indexScriptPaths), those index.html writes above the header ahead of it. A name with a template copy is inlined from web/templates/js, as the
// page's include inlines it, and every static path is served from web/static, as the app's static route serves it.
//
// The history is a store the sending fixture appends to: a POST the server takes becomes a user message that carries
// its request_id, as the server's bootstrap carries it. The page reads the store when it is served, so a chat tab
// opened after a send renders what the server then held.
//
// openChatPage counts the page's charliebot:session-rendered events in window.sessionRendered, so a test reads the
// composer only after the render has run the pending-send reconciliation.
// ---------------------------------------------------------------------------
const fs = require('node:fs');
const path = require('node:path');

const {FOR_YOU_RULE, LOADER_PREREQUISITES, iconTableScript, indexScriptPaths} = require('./lib/static_sources');
const {bootstrapPayload} = require('./session_context_stub');
const {section, renderJinja, until} = require('./session_page_fixture');

const WEB_DIR = path.join(__dirname, '..');
const INDEX_HTML = fs.readFileSync(path.join(WEB_DIR, 'templates', 'index.html'), 'utf8');
const SESSION_NAME = 'Chat page under test';
const BACKEND_ID = 'claude-opus-4.6';

// Recovery resumes in the lock query's promise handlers. The next browser task runs after those handlers.
const TRACK_SESSION_RENDER = `
  window.sessionRendered = 0;
  window.lockQueries = [];
  const queryLocks = navigator.locks.query.bind(navigator.locks);
  navigator.locks.query = () => {
    const query = queryLocks();
    window.lockQueries.push(query);
    return query;
  };
  document.addEventListener('charliebot:session-rendered', () => { window.sessionRendered += 1; });
`;

// A session's history as the server holds it: the user messages it took, in arrival order. The profile is the
// session's profile in its bootstrap: 'manager' and 'worker' open in For you, and null opens in Everything. The plan
// registry is in the shape of GET /api/sessions/{id}/plans.
function createChatStore(sessionId) {
  return {sessionId, profile: null, messages: [], planRegistry: {plans: [], errors: []}};
}

// Adds a message the server took: a user message with the request id the POST carried.
function acceptChatPost(store, body) {
  store.messages.push({
    role: 'user', content: body.content, request_id: body.request_id, event_index: store.messages.length,
    timestamp: null, input_mode: null, uploaded_files: null,
  });
}

// A value as a JavaScript literal inside a script tag: `<` is escaped so no string can end the tag.
const literal = (value) => JSON.stringify(value).replace(/</g, '\\u003c');

// The session's first screen as the server answers it — the bootstrap the page embeds and the one a session
// switch's /api/sessions/<id>/bootstrap request returns.
function sessionBootstrap(store) {
  const bootstrap = bootstrapPayload(store.sessionId, 0, false);
  bootstrap.session.name = SESSION_NAME;
  bootstrap.session.profile = store.profile;
  if (store.workerSummary) bootstrap.worker_summary = store.workerSummary;
  bootstrap.messages = store.messages;
  if (store.roundRatings) bootstrap.session.round_ratings = store.roundRatings;
  if (store.olderForYou) bootstrap.older_for_you = store.olderForYou;
  if (store.mentionNames) bootstrap.mention_names = store.mentionNames;
  if (store.operatorMentionNames) bootstrap.operator_mention_names = store.operatorMentionNames;
  bootstrap.event_count = store.messages.length;
  bootstrap.plan_registry = store.planRegistry;
  // A returning reader's open: the stored read position, the server's count of new rows after it, and older pages left
  // to load. A store that leaves the field undefined opens as a session with no stored position and no older page.
  if (store.returning !== undefined) {
    bootstrap.session.last_seen_seq = store.returning.lastSeenSeq;
    bootstrap.new_since_seen_count = store.returning.newCount;
    bootstrap.has_more = true;
  }
  // The cursor of the oldest event the first screen holds, where a suite serves older pages.
  if (store.oldestOrdinal !== undefined) bootstrap.oldest_message_ordinal = store.oldestOrdinal;
  // The pending triggers the bootstrap carries. A store that leaves the field undefined ships no key, as a page without
  // the field does.
  if (store.bootstrapTriggers !== undefined) bootstrap.pending_triggers = store.bootstrapTriggers;
  return bootstrap;
}

// The page's constants block for one session, as index.html renders it: the session's bootstrap carries its history.
function constantsScript(store) {
  const bootstrap = sessionBootstrap(store);
  // The artifacts page part carries the seed that renderSessionView sets. This page carries no
  // artifacts scripts unless a suite adds them (row_shift_first_paint does), so the seed is a no-op
  // here, and the part's own definition replaces it.
  return `
window.seedPlanRegistry = () => {};
let SESSION_ID = ${literal(store.sessionId)};
let DRAFT_KEY = 'charliebot-draft-' + SESSION_ID;
let THINKING_SINCE = null;
let eventCursor = ${store.messages.length};
const WEB_PROTOCOL = 2;
const STATIC_ASSET_VERSION = ${literal(STATIC_ASSET_VERSION)};
const SESSION_NAME = ${literal(SESSION_NAME)};
const SESSION_PROFILE = 'manager';
const PAGE_HOSTNAME = 'chat-page-fixture';
const SESSION_BOOTSTRAP = ${literal(bootstrap)};
const INITIAL_SESSIONS = [];
const FOR_YOU_RULE = ${literal(FOR_YOU_RULE)};
const INITIAL_LOAD_ERRORS = [];
const BACKEND_OPTIONS = {};
const BACKEND_TYPES = {};
const BACKEND_COMPACT = false;
const BACKEND_POOLS = [];
const BACKEND_LABELS = {};
const BACKEND_PICKER_ENTRIES = [];
globalThis.ACTIVE_SESSION_BACKEND = ${literal(BACKEND_ID)};
globalThis.ACTIVE_POOL_MEMBER = null;
globalThis.ACTIVE_NATIVE_MODEL = null;
const DEFAULT_BACKEND_ID = ${literal(BACKEND_ID)};
globalThis.ACTIVE_BACKEND_ID = ${literal(BACKEND_ID)};
const AUTH_ENABLED = false;
window.SESSIONS_ROOT = '/tmp';
`;
}

// The Rendered Markdown window a Render button opens: index.html's #text-modal-overlay, its close control written as a
// plain button because the template's icon macro does not render here.
const TEXT_MODAL = '<div id="text-modal-overlay" class="diff-modal-overlay" style="display:none"'
  + ' onclick="closeTextModal()">'
  + '<div class="diff-modal" style="max-width:700px" onclick="event.stopPropagation()">'
  + '<div class="diff-modal-header">'
  + '<span id="text-modal-title" class="text-sm font-semibold text-slate-200">Rendered Markdown</span>'
  + '<button type="button" onclick="closeTextModal()">Close</button></div>'
  + '<div class="diff-modal-body p-4">'
  + '<div id="text-modal-content" class="text-sm text-slate-300 whitespace-pre-wrap break-words"></div>'
  + '</div></div></div>';

// The page's document: the header and chat column of index.html, the constants, and the page's scripts in order.
// `parts` carries rendered page_parts HTML for the slots a suite needs — tab_buttons and tab_panels splice where
// index.html's loops sit, header_scripts insert ahead of the header, and scripts insert ahead of app.js, the page's
// own order. As on the page, the header paints right after its markup.
function chatPageHtml(store, parts = {}) {
  const styles = fs.readFileSync(path.join(WEB_DIR, 'static', 'css', 'styles.css'), 'utf8');
  const splice = (markup, slot) => {
    if (!parts[slot]) return markup;
    const marker = `{% for part in page_parts('${slot}') %}{% include part %}{% endfor %}`;
    if (!markup.includes(marker)) throw new Error(`index.html has no ${slot} parts loop`);
    return markup.replace(marker, () => parts[slot]);
  };
  const header = renderJinja(splice(section(INDEX_HTML, '<header data-session-header class="flex items-center border-b',
    '</header>'), 'tab_buttons'));
  const column = renderJinja(splice(section(INDEX_HTML, '<div class="flex-1 flex min-h-0">',
    '<!-- end tab content wrapper -->'), 'tab_panels'));
  const headerNames = headerScriptNames();
  const headerScripts = [...headerNames.map(pageScriptTag), parts.header_scripts || ''].join('\n');
  // index.html names the paint right after the header. A checkout without it (the base run of dev/web-bug-proof.mjs)
  // paints with its page scripts alone.
  const paint = 'session-header-paint.js';
  const headerPaint = INDEX_HTML.includes(paint) ? pageScriptTag(paint) : '';
  const names = pageScriptNames().filter((name) => !headerNames.includes(name) && name !== paint);
  // What keeps the tabs unpainted until the header's paint has run: the rule ahead of the header and the marker
  // after the paint. A checkout without them (the same base run) has neither.
  const tabHold = INDEX_HTML.match(/<style>main > header[^\n]*<\/style>/)?.[0] ?? '';
  const painted = INDEX_HTML.match(/<span data-header-painted hidden><\/span>/)?.[0] ?? '';
  const scripts = names.flatMap((name) => name === 'app.js' && parts.scripts
    ? [parts.scripts, pageScriptTag(name)]
    : [pageScriptTag(name)]).join('\n');
  return `<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<style>${styles}</style>
<link rel="stylesheet" href="/static/css/chat-page.css">
<link rel="stylesheet" href="/static/css/tailwind.css">
</head>
<body class="chat-page dark bg-slate-900 text-slate-100 overflow-hidden" style="height:var(--app-h,100dvh)">
<!-- The sidebar's rows are not in this page. Its resize hook (sidebar/modals.js) binds the two elements it reads. -->
<div id="sidebar" style="display:none"></div>
<div id="resize-handle" style="display:none"></div>
<script>${constantsScript(store)}</script>
<script>${iconTableScript()}</script>
<div class="flex" style="height:var(--app-h,100dvh)">
<main class="flex-1 flex flex-col min-w-0">
${headerScripts}
${tabHold}
${header}
${headerPaint}
${painted}
${column}
</main>
</div>
${TEXT_MODAL}
<script src="/static/vendor/marked-15.0.12.min.js"></script>
${scripts}
</body></html>`;
}

// The scripts the page loads, in order. The tag of icons.js sits behind the icon_script() call, which the derived list
// does not read, so it leads the list. A module the page loads on demand runs its prerequisites first, as its loader
// does (LOADER_PREREQUISITES).
function pageScriptNames() {
  return ['icons.js', ...indexScriptPaths().flatMap((name) => [...(LOADER_PREREQUISITES[name] || []), name])];
}

// The scripts index.html writes above the header, which the header's first paint runs on.
function headerScriptNames() {
  const above = section(INDEX_HTML, '<main ', '<header data-session-header');
  return pageScriptNames().filter((name) => above.includes(`include '${'js/'}${name}'`));
}

// The file a static path names under web/static or a page package's static/, or null when none is there. A path
// that leaves its root names no file. The app serves web/static below /static/ and each package's static/ below
// /static/<kind>/<name>/, so a loader's download of its module reaches the module.
function staticFile(pathname) {
  if (!pathname.startsWith('/static/')) return null;
  const rel = pathname.slice('/static/'.length).split('/');
  // /static/features/<name>/<file> and /static/backends/<name>/<file> are page packages' static files.
  const packageRoot = rel.length > 2 && (rel[0] === 'features' || rel[0] === 'backends')
    ? path.join(WEB_DIR, rel[0], rel[1], 'static') + path.sep
    : null;
  const root = packageRoot || path.join(WEB_DIR, 'static') + path.sep;
  const file = path.normalize(path.join(root, ...(packageRoot ? rel.slice(2) : rel)));
  return file.startsWith(root) && fs.existsSync(file) ? file : null;
}

// The tag of one page script. A name with a template copy is the page's own include: the template engine inlines the
// template, as the page does, and the static copy stays at its URL for the loader's download.
function pageScriptTag(name) {
  const template = path.join(WEB_DIR, 'templates', 'js', name);
  if (fs.existsSync(template)) return `<script>${fs.readFileSync(template, 'utf8')}</script>`;
  return `<script src="/static/js/${name}"></script>`;
}

// Answers a GET for the chat page of the store's session, or for one of its files. Returns false when the request is
// not the chat page's, so the caller answers it.
function answerChatRequest(req, res, store) {
  if (req.method !== 'GET') return false;
  const url = new URL(req.url, 'http://127.0.0.1');
  if (url.pathname === '/' && url.searchParams.get('session') === store.sessionId) {
    res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
    res.end(chatPageHtml(store));
    return true;
  }
  if (url.pathname === `/api/sessions/${encodeURIComponent(store.sessionId)}/plans`) {
    res.writeHead(200, {'Content-Type': 'application/json'});
    res.end(JSON.stringify(store.planRegistry));
    return true;
  }
  // The newest events, which the page reads before it puts an unsent text back (chat/input.js dropTakenSends). An older
  // page is the suite's own to answer.
  if (url.pathname === `/api/sessions/${encodeURIComponent(store.sessionId)}/events`
      && url.searchParams.get('before') === String(Number.MAX_SAFE_INTEGER)) {
    res.writeHead(200, {'Content-Type': 'application/json'});
    res.end(JSON.stringify({messages: store.messages, has_more: false, next_before: 0}));
    return true;
  }
  const file = staticFile(url.pathname);
  if (!file) return false;
  const type = file.endsWith('.css') ? 'text/css; charset=utf-8' : 'text/javascript; charset=utf-8';
  res.writeHead(200, {'Content-Type': type, 'X-Asset-Version': STATIC_ASSET_VERSION});
  res.end(fs.readFileSync(file));
  return true;
}

// Opens the chat page of the store's session at `base` in a new tab of the browser at `cdp`, and waits for its
// session render and pending-send reconciliation. The tab's viewport is the desktop size the sending fixtures use.
async function openChatPage(cdp, base, sessionId) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId: cdpSessionId} = await cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(cdp, cdpSessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Emulation.setDeviceMetricsOverride',
    {width: 1280, height: 900, deviceScaleFactor: 1, mobile: false});
  await page.send('Page.addScriptToEvaluateOnNewDocument', {source: TRACK_SESSION_RENDER});
  await page.send('Page.navigate', {url: `${base}/?session=${encodeURIComponent(sessionId)}`});
  await until(() => page.evaluate('window.sessionRendered >= 1'), 'the chat page to render its session');
  await page.evaluate('Promise.all(window.lockQueries).then(() => undefined)');
  return {page, targetId};
}

// What an open chat page shows of `text`: the composer's value and whether the history holds the text. Read it after
// openChatPage, which waits for the session render.
async function chatPageState(page, text) {
  return {
    composer: await page.evaluate('document.getElementById("msg-input").value'),
    inHistory: await page.evaluate(`document.getElementById("messages").textContent.includes(${literal(text)})`),
  };
}

// Waits until the chat page's history shows `text`. The history paints after the session render event that the
// composer's reconciliation runs on, so a test that expects the message in the history waits for it.
async function waitForHistory(page, text) {
  await until(() => page.evaluate(`document.getElementById("messages").textContent.includes(${literal(text)})`),
    'the chat history to show the message');
}

// Waits until the chat page's composer holds `text`. A stored send's return to the composer runs behind the
// browser's lock answer after the session render (chat/input.js recoverPendingSends), so a test that expects the
// text waits for it here instead of reading at the render.
async function waitForComposer(page, text) {
  await until(() => page.evaluate(`document.getElementById("msg-input").value.includes(${literal(text)})`),
    'the chat composer to hold the text');
}

// The release the page runs. Its scripts answer with this X-Asset-Version, as the server does.
const STATIC_ASSET_VERSION = 'chat-page-fixture';

module.exports = {
  createChatStore,
  acceptChatPost,
  sessionBootstrap,
  answerChatRequest,
  chatPageHtml,
  chatPageState,
  openChatPage,
  STATIC_ASSET_VERSION,
  waitForComposer,
  waitForHistory,
};
