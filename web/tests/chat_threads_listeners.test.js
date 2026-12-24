// ---------------------------------------------------------------------------
// The session listener's web controls (chat_threads): the Save request that attaches a place and moves it from the
// session that holds it, the header pill as the page's events draw it, the sidebar line, the dialog's link preview
// and its close rules, and the transcript line of a place that moved. Each value comes from the server's fields. The
// harness loads the scripts into a vm context with the page helpers they call, and delivers the page's events to the
// listeners the feature registers.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic} = require('./lib/static_sources');
const {createElement} = require('./lib/dom_vm');
const {jsonResponse} = require('./lib/fetch_mock');

const LISTENER_UI_JS = readPackageStatic('features', 'chat_threads', 'listener-ui.js');
const LISTENERS_JS = readPackageStatic('features', 'chat_threads', 'listeners.js');
const CHANNEL_BINDING_JS = readPackageStatic('features', 'chat_threads', 'channel-binding.js');

const DIALOG_IDS = [
  'listener-modal', 'listener-modal-title', 'listener-modal-session', 'listener-current', 'listener-label-add',
  'listener-label-edit', 'listener-link', 'listener-error', 'listener-save-btn', 'listener-preview',
];

const PLATFORM_LABELS = {slack: 'Slack', discord: 'Discord', feishu: 'Feishu', github: 'GitHub'};

function buildContext() {
  lastRendered = {};
  const elements = new Map();
  for (const id of DIALOG_IDS) elements.set(id, createElement());
  const documentListeners = new Map();
  const requests = [];
  const toasts = [];
  const repaints = {count: 0};
  const displayed = {id: 'sd', name: 'Displayed session'};
  const registrations = {notes: [], menus: [], roles: {}, headerSlots: [], taskContext: []};
  const context = {
    console,
    document: {
      getElementById: (id) => elements.get(id) || null,
      addEventListener: (type, handler) => {
        if (!documentListeners.has(type)) documentListeners.set(type, []);
        documentListeners.get(type).push(handler);
      },
    },
    escapeHtml: (value) => String(value).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;'),
    escapeHtmlAttr: (value) => String(value).replace(/&/g, '&amp;').replace(/"/g, '&quot;'),
    formatBubbleTime: (iso) => `at ${iso}`,
    cbIcon: (key, size, cls = '') => `<svg class="cb-icon ${cls}" data-icon="${key}" width="${size}"></svg>`,
    JSON_HEADERS: {'Content-Type': 'application/json'},
    URLSearchParams,
    refusalDetail: async (res, label) => `${label}: ${res.status}`,
    refetchSessionList: () => {},
    showToast: (text, isError) => toasts.push({text, isError}),
    Sidebar: {
      invalidateWorkspaceMemory: () => {},
      taskContextField: (label, html) => label + ': ' + html,
    },
    formatTimeLabel: (iso) => iso,
    registerTaskContextSection: (load) => registrations.taskContext.push(load),
    composerTargetSession: () => ({id: displayed.id, name: displayed.name}),
    repaintDisplayedSessionHeader: () => { repaints.count += 1; },
    registerHeaderSlot: (render) => registrations.headerSlots.push(render),
    registerSessionRowNote: (render) => registrations.notes.push(render),
    registerSessionMenuItems: (source) => registrations.menus.push(source),
    Chat: {
      platformLabel: (platform) => PLATFORM_LABELS[platform],
      platformBadgeHtml: (platform) => `<b class="pbadge ${platform}">${PLATFORM_LABELS[platform]}</b>`,
      registerMessageRoleRenderer: (role, render) => { registrations.roles[role] = render; },
      openMessageWrapper: (layout) => `<div class="${layout}">`,
    },
    fetch: async (url, options) => {
      requests.push({url, options});
      return jsonResponse(lastRendered);
    },
  };
  vm.createContext(context);
  vm.runInContext(LISTENER_UI_JS, context, {filename: 'listener-ui.js'});
  vm.runInContext(LISTENERS_JS, context, {filename: 'listeners.js'});
  vm.runInContext(CHANNEL_BINDING_JS, context, {filename: 'channel-binding.js'});
  return {context, elements, requests, registrations, documentListeners, toasts, displayed, repaints};
}

// Delivers a page event to the listeners the feature registered for it, as the page's own dispatch does.
function dispatch(documentListeners, type, detail) {
  for (const handler of documentListeners.get(type) ?? []) handler({type, detail});
}

// The session the page renders: its history landed beside the composer, with the session object it loaded.
// The session the page last rendered. A read of the displayed session answers with it, as the detail route does.
let lastRendered = {};

function renderSession(documentListeners, session) {
  lastRendered = session;
  dispatch(documentListeners, 'charliebot:session-header-seed', {session});
  dispatch(documentListeners, 'charliebot:session-rendered', {sessionId: session.id, messages: [], session});
}

// The header slot's HTML: the first renderer that answers, as the displayed-session module paints it.
function headerHtml(registrations) {
  return registrations.headerSlots.map((render) => render()).find((html) => html) ?? '';
}

// The text a rendered fragment shows: its tags and attributes removed.
function visibleText(html) {
  return html.replace(/<[^>]*>/g, ' ').replace(/\s+/g, ' ').trim();
}

// A plain copy of a value built in the vm context, so deepEqual compares structure across realms.
const plain = (value) => JSON.parse(JSON.stringify(value));

const settle = () => new Promise((resolve) => setImmediate(resolve));

const SLACK_CHANNEL_LISTENER = {platform: 'slack', place: 'T1-C1', label: 'Slack #synthetic-training-alerts',
  scope: 'channel'};
const SLACK_THREAD_LISTENER = {platform: 'slack', place: 'T1-C1-1796031704.834899',
  label: 'Slack #synthetic-training-alerts thread 1796031704.834899', scope: 'thread'};
const DISCORD_LISTENER = {platform: 'discord', place: 'G1-P1', label: 'Discord #synthetic-ops', scope: 'channel'};
const THREE_LISTENERS = [SLACK_CHANNEL_LISTENER, SLACK_THREAD_LISTENER, DISCORD_LISTENER];
const PULL_LISTENER = {platform: 'github', place: 'acme.widgets.7', label: 'GitHub acme/widgets#7',
  scope: 'pull_request'};

test('Save sends the link with move set, so a place another session holds moves here', async () => {
  const {context, elements, requests} = buildContext();
  context.openListenerDialog({id: 's1', name: 'Synthetic session', listeners: [], archived: false});
  assert.equal(elements.get('listener-save-btn').disabled, true);
  elements.get('listener-link').value = ' https://example.slack.com/archives/C0SYNTH ';
  context.updateListenerPreview();
  assert.equal(elements.get('listener-save-btn').disabled, false);
  await context.saveListenerDialog();
  assert.equal(requests.length, 1);
  assert.equal(requests[0].url, '/api/sessions/s1/listener');
  assert.equal(requests[0].options.method, 'PUT');
  assert.deepEqual(JSON.parse(requests[0].options.body),
    {link: 'https://example.slack.com/archives/C0SYNTH', move: true});
});

test('a refused Save keeps the dialog open with the server reason', async () => {
  const {context, elements, requests} = buildContext();
  context.openListenerDialog({id: 's1', name: 'Synthetic session', listeners: [], archived: false});
  elements.get('listener-link').value = 'https://example.slack.com/archives/C0SYNTH';
  context.updateListenerPreview();
  context.fetch = async (url, options) => {
    requests.push({url, options});
    return {ok: false, status: 409, json: async () => ({})};
  };
  await context.saveListenerDialog();
  assert.equal(elements.get('listener-modal').classList.contains('hidden'), false);
  assert.match(elements.get('listener-error').textContent, /Save failed: 409/);
});

test('Remove on the current listener card deletes the listener and then closes the dialog', async () => {
  const {context, elements, requests} = buildContext();
  context.openListenerDialog({id: 's1', name: 'Synthetic session', listeners: [SLACK_CHANNEL_LISTENER], archived: false});
  assert.equal(elements.get('listener-current').classList.contains('hidden'), false);
  await context.removeListenerDialog(0);
  assert.equal(requests[0].url, '/api/sessions/s1/listener?platform=slack&place=T1-C1');
  assert.equal(requests[0].options.method, 'DELETE');
  assert.equal(elements.get('listener-modal').classList.contains('hidden'), true);
});

test('the link preview names the platform and scope of each link form, and says nothing for an empty link', () => {
  const {context} = buildContext();
  const parse = (raw) => plain(context.parseListenerLinkClient(raw));
  assert.deepEqual(parse('  '), {kind: 'idle'});
  assert.deepEqual(parse('https://ws.slack.com/archives/C0BAGK46DKK'),
    {kind: 'ok', platform: 'slack', scope: 'channel'});
  assert.deepEqual(parse('https://ws.slack.com/archives/C0BAGK46DKK/p1796031704834899'),
    {kind: 'ok', platform: 'slack', scope: 'thread'});
  assert.deepEqual(parse('https://ws.slack.com/archives/C0BAGK46DKK?thread_ts=1796031704.834899'),
    {kind: 'ok', platform: 'slack', scope: 'thread'});
  assert.deepEqual(parse('https://discord.com/channels/111/222/333'),
    {kind: 'ok', platform: 'discord', scope: 'channel'});
  assert.deepEqual(parse('https://example.larksuite.com/messenger/oc_abc123'),
    {kind: 'ok', platform: 'feishu', scope: 'channel'});
  assert.deepEqual(parse('https://example.feishu.cn/messenger/oc_abc123/om_def456'),
    {kind: 'ok', platform: 'feishu', scope: 'thread'});
  assert.deepEqual(parse('https://example.larkoffice.com/messenger/oc_abc123'),
    {kind: 'ok', platform: 'feishu', scope: 'channel'});
  assert.deepEqual(parse('https://larkoffice.com:8443/messenger/oc_abc123/om_def456'),
    {kind: 'ok', platform: 'feishu', scope: 'thread'});
  assert.deepEqual(parse('https://example.com/archives/C0BAGK46DKK'), {kind: 'err'});
  assert.deepEqual(parse('https://ws.slack.com/archives/C0BAGK46DKK/p17960317'), {kind: 'err'});
  assert.deepEqual(parse('https://example.feishu.cn/messenger/'), {kind: 'err'});
  assert.deepEqual(parse('https://notfeishu.cn/messenger/oc_abc123'), {kind: 'err'});
});

test('the header slot draws a listening displayed session as a clickable pill, and an unbound one as nothing', () => {
  const {registrations, documentListeners} = buildContext();
  assert.equal(registrations.headerSlots.length, 1, 'the listener registers one header slot');
  assert.equal(headerHtml(registrations), '', 'nothing draws before a session renders');

  renderSession(documentListeners, {id: 'sd', name: 'Displayed session', listeners: [SLACK_CHANNEL_LISTENER],
    status: 'active'});
  const pill = headerHtml(registrations);
  assert.match(pill, /<button type="button" class="listener-pill"/);
  assert.match(pill, /onclick="openDisplayedListenerDialog\(\)"/);
  assert.match(pill, /data-icon="listener"/);
  assert.match(pill, /<span class="lp-scope">all of<\/span><span class="lp-label">#synthetic-training-alerts<\/span><\/button>$/,
    'the scope words come before the name, and nothing trails the name');
  assert.match(pill, /title="The whole channel reaches the session\. Slack #synthetic-training-alerts · Listening \(click to edit\)"/,
    'the title says the scope as one sentence, then the full label');
  assert.doesNotMatch(pill, /lp-label">Slack/, 'the badge names the platform, so the label does not repeat it');
  assert.doesNotMatch(pill, /lp-pause/);

  renderSession(documentListeners, {id: 'sd', name: 'Displayed session', status: 'active'});
  assert.equal(headerHtml(registrations), '', 'a session with no listener key shows no listener control');
});

test('the header slot draws nothing for a listener of a session that is not the displayed one', () => {
  const {registrations, documentListeners} = buildContext();
  renderSession(documentListeners, {id: 'other', name: 'Other', listeners: [SLACK_CHANNEL_LISTENER], status: 'active'});
  assert.equal(headerHtml(registrations), '');
});

test('a thread listener\'s pill names one thread before the channel name, without the thread id or a trailing tag', () => {
  const {registrations, documentListeners} = buildContext();
  renderSession(documentListeners, {id: 'sd', name: 'Displayed session', listeners: [SLACK_THREAD_LISTENER],
    status: 'active'});
  const pill = headerHtml(registrations);
  assert.equal(visibleText(pill), 'Slack 1 thread in #synthetic-training-alerts');
  assert.match(pill, /<span class="lp-scope">1 thread in<\/span><span class="lp-label">#synthetic-training-alerts<\/span><\/button>$/);
  assert.match(pill, /title="Only new messages of this one thread reach the session\. Slack #synthetic-training-alerts thread 1796031704\.834899 · Listening \(click to edit\)"/,
    'the full label, thread id included, stays in the title');
});

test('an archived listening session shows the pause icon with no text, the scope words, and a paused title', () => {
  const {registrations, documentListeners} = buildContext();
  // A session read names its archive in `archived`; its `status` stays the work state.
  renderSession(documentListeners, {id: 'sd', name: 'Displayed session', listeners: [SLACK_THREAD_LISTENER],
    status: 'active', archived: true});
  const pill = headerHtml(registrations);
  assert.match(pill, /class="listener-pill paused"/);
  assert.match(pill, /<span class="lp-pause" title="Archived: listener paused until reopened">/);
  assert.match(pill, /data-icon="listener-paused"/);
  assert.doesNotMatch(visibleText(pill), /paused/i, 'the archived pill shows the icon, not a text');
  assert.equal(visibleText(pill), 'Slack 1 thread in #synthetic-training-alerts');
});

test('Discord and Feishu places read the same way: the platform, the scope words, then the name', () => {
  const cases = [
    {platform: 'discord', label: 'Discord #synthetic-ops', scope: 'channel', text: 'Discord all of #synthetic-ops'},
    {platform: 'discord', label: 'Discord thread synthetic-standup', scope: 'thread',
      text: 'Discord 1 thread in synthetic-standup'},
    {platform: 'feishu', label: 'Feishu Synthetic Team', scope: 'channel', text: 'Feishu all of Synthetic Team'},
    {platform: 'feishu', label: 'Feishu Synthetic Team topic om_synth1', scope: 'thread',
      text: 'Feishu 1 thread in Synthetic Team'},
  ];
  for (const {platform, label, scope, text} of cases) {
    const {registrations, documentListeners} = buildContext();
    renderSession(documentListeners, {id: 'sd', name: 'Displayed session', listeners: [{platform, label, scope}],
      status: 'active'});
    assert.equal(visibleText(headerHtml(registrations)), text, label);
  }
});

test('unarchiving in this tab turns the displayed pill back to the live icon at once', () => {
  const {registrations, documentListeners, requests} = buildContext();
  renderSession(documentListeners, {id: 'sd', name: 'Displayed session', listeners: [SLACK_THREAD_LISTENER],
    status: 'active', archived: true});
  assert.match(headerHtml(registrations), /class="listener-pill paused"/);
  const readsBefore = requests.length;
  dispatch(documentListeners, 'charliebot:session-unarchived', {sessionId: 'sd'});
  assert.doesNotMatch(headerHtml(registrations), /paused/);
  assert.equal(requests.length, readsBefore, 'the unarchive in this tab reads nothing');
});

test('a page load whose rendered session names no archive paints the paused pill once the session read lands', async () => {
  const {context, registrations, documentListeners} = buildContext();
  // The rendered session carries the place but not the archive; the session read names the archive.
  context.fetch = async () => ({ok: true, status: 200, json: async () => ({
    id: 'sd', name: 'Displayed session', listeners: [SLACK_THREAD_LISTENER], status: 'active', archived: true,
  })});
  renderSession(documentListeners, {id: 'sd', name: 'Displayed session', listeners: [SLACK_THREAD_LISTENER],
    status: 'active'});
  await settle();
  const pill = headerHtml(registrations);
  assert.match(pill, /class="listener-pill paused"/);
  assert.match(pill, /data-icon="listener-paused"/);
});

test('the Task & context section names a listened place, its scope and the paused note of an archived session', async () => {
  const {context, registrations} = buildContext();
  assert.equal(registrations.taskContext.length, 1, 'the channel binding section registers its loader');
  context.fetch = async () => ({ok: true, status: 200, json: async () => ({
    id: 'sd', status: 'active', archived: true, listeners: [SLACK_CHANNEL_LISTENER],
  })});
  const html = await context.loadChannelBindingSection('sd');
  assert.match(html, /Platform: Slack/);
  assert.match(html, /Place: Slack #synthetic-training-alerts/);
  assert.match(html, /Scope: whole channel/);
  assert.match(html, /Archived: listener paused until reopened\. /);
});

test('archiving in this tab turns the displayed pill to the paused icon at once, with no re-read', () => {
  const {registrations, documentListeners, requests, repaints} = buildContext();
  renderSession(documentListeners, {id: 'sd', name: 'Displayed session', listeners: [SLACK_CHANNEL_LISTENER],
    status: 'active'});
  const readsAtRender = requests.length;
  dispatch(documentListeners, 'charliebot:session-archived', {sessionId: 'other'});
  assert.doesNotMatch(headerHtml(registrations), /paused/);
  const before = repaints.count;
  dispatch(documentListeners, 'charliebot:session-archived', {sessionId: 'sd'});
  assert.match(headerHtml(registrations), /class="listener-pill paused"/);
  assert.equal(repaints.count, before + 1);
  assert.equal(requests.length, readsAtRender, 'the archive in this tab reads nothing');
});

test('a listener event in the displayed stream re-reads the session and paints its pill', async () => {
  const {context, registrations, documentListeners, requests} = buildContext();
  context.fetch = async (url) => {
    requests.push({url});
    return {ok: true, status: 200, json: async () => ({id: 'sd', name: 'Displayed session', status: 'active',
      listeners: [SLACK_CHANNEL_LISTENER]})};
  };
  renderSession(documentListeners, {id: 'sd', name: 'Displayed session', status: 'active'});
  await settle();
  requests.length = 0;
  dispatch(documentListeners, 'charliebot:message-received', {role: 'agent_message'});
  await settle();
  assert.equal(requests.length, 0);
  dispatch(documentListeners, 'charliebot:message-received', {role: 'listener', kind: 'attached'});
  await settle();
  assert.deepEqual(requests.map((request) => request.url), ['/api/sessions/sd']);
  assert.match(headerHtml(registrations), /class="listener-pill"/);
});

test('a refresh of a session that is not displayed reads nothing', async () => {
  const {context, requests} = buildContext();
  await context.refreshDisplayedListener('other');
  assert.equal(requests.length, 0);
});

test('the displayed header pill opens the dialog for that session with its place and archived note', () => {
  const {context, elements, documentListeners} = buildContext();
  renderSession(documentListeners, {id: 'sd', name: 'Displayed session', listeners: [SLACK_THREAD_LISTENER],
    status: 'active', archived: true});
  context.openDisplayedListenerDialog();
  assert.equal(elements.get('listener-modal-session').textContent, 'Displayed session');
  const cards = elements.get('listener-current').innerHTML;
  assert.match(cards, /thread 1796031704\.834899</);
  assert.match(cards, /Archived: listener paused until reopened/);
  assert.equal(elements.get('listener-modal').classList.contains('hidden'), false);
});

test('the dialog takes its session from the open call and closes on Escape and on a backdrop click', () => {
  const {context, elements, documentListeners} = buildContext();
  context.openListenerDialog({id: 's9', name: 'A session opened from the header', listeners: [], archived: false});
  assert.equal(elements.get('listener-modal-session').textContent, 'A session opened from the header');
  assert.equal(elements.get('listener-modal').classList.contains('hidden'), false);

  documentListeners.get('keydown')[0]({key: 'Escape'});
  assert.equal(elements.get('listener-modal').classList.contains('hidden'), true);

  context.openListenerDialog({id: 's9', name: 'A session', listeners: [], archived: false});
  context.closeListenerDialogOnBackdrop({target: 'inner', currentTarget: 'inner'});
  assert.equal(elements.get('listener-modal').classList.contains('hidden'), true);
  context.openListenerDialog({id: 's9', name: 'A session', listeners: [], archived: false});
  context.closeListenerDialogOnBackdrop({target: 'card', currentTarget: 'overlay'});
  assert.equal(elements.get('listener-modal').classList.contains('hidden'), false, 'a click inside the box stays open');
});

test('the sidebar row draws its scope words before the name on one line, and an archived row draws the pause icon with no text', () => {
  const {registrations} = buildContext();
  const [note] = registrations.notes;
  const listening = note({listeners: [SLACK_CHANNEL_LISTENER], status: 'active'}, 'all');
  assert.match(listening, /class="listener-note"/);
  assert.match(listening, /data-icon="listener"/);
  assert.match(listening, /<svg class="cb-icon ln-dot slack" data-icon="dot"/);
  assert.match(listening, /<span class="ln-scope">all of<\/span><span class="ln-text">#synthetic-training-alerts<\/span><\/span>$/);
  assert.equal(visibleText(listening), 'all of #synthetic-training-alerts');
  assert.match(listening, /title="The whole channel reaches the session\. Slack #synthetic-training-alerts · Listening"/);

  const thread = note({listeners: [SLACK_THREAD_LISTENER], status: 'active'}, 'all');
  assert.equal(visibleText(thread), '1 thread in #synthetic-training-alerts');

  const archived = note({listeners: [SLACK_THREAD_LISTENER], status: 'archived'}, 'archived');
  assert.match(archived, /class="listener-note paused"/);
  assert.match(archived, /<span class="ln-pause"><svg[^>]*data-icon="listener-paused"/);
  assert.match(archived, /title="Only new messages of this one thread reach the session\. Slack #synthetic-training-alerts thread 1796031704\.834899 · Archived: listener paused until reopened"/);
  assert.equal(visibleText(archived), '1 thread in #synthetic-training-alerts',
    'the archived row shows the scope words and the name, with the icon and no paused text');
});

test('the Threads view draws no listener line on any row, and a row that listens to no place draws none', () => {
  const {registrations} = buildContext();
  const [note] = registrations.notes;
  assert.equal(note({listeners: [SLACK_CHANNEL_LISTENER], status: 'active'}, 'threads'), '');
  assert.equal(note({listeners: [SLACK_THREAD_LISTENER], status: 'archived'}, 'threads'), '');
  assert.equal(note({status: 'active'}, 'all'), '');
});

test('the Settings menu item names Edit listener for a listening row and carries its name and archived state', () => {
  const {context, registrations} = buildContext();
  const [source] = registrations.menus;
  const attrs = plain(source.rowAttrs({name: 'Row', status: 'archived', listeners: [SLACK_THREAD_LISTENER]}));
  assert.deepEqual([attrs.listenerSessionName, attrs.listenerArchived], ['Row', 'true']);
  assert.deepEqual(JSON.parse(attrs.listenerPlaces), [SLACK_THREAD_LISTENER]);
  const [edit] = source.items(attrs, 's7');
  assert.equal(edit.label, 'Edit listener…');
  edit.onSelect();
  assert.equal(context.document.getElementById('listener-modal-session').textContent, 'Row');
  const dataset = context.document.getElementById('listener-modal').dataset;
  dataset.platforms = 'Slack';
  const [add] = source.items({listenerSessionName: 'Row', listenerArchived: 'false'}, 's8');
  assert.equal(add.label, 'Add listener…');
  // With no chat platform configured the dialog still takes a pull request link.
  dataset.platforms = '';
  assert.equal(source.items({listenerSessionName: 'Row', listenerArchived: 'false'}, 's8').length, 1);
});

test('several places draw a count with one dot per platform, a pill with the others, and a card with Remove each', async () => {
  const {context, registrations, documentListeners, elements, requests} = buildContext();
  const [note] = registrations.notes;
  const line = note({listeners: THREE_LISTENERS, status: 'active'}, 'all');
  assert.equal(visibleText(line), '3');
  assert.equal(line.match(/ln-dot slack/g).length, 1);
  assert.equal(line.match(/ln-dot discord/g).length, 1);
  const titles = line.match(/title="([^"]*)"/)[1].split('\n');
  assert.equal(titles.length, 3);

  renderSession(documentListeners, {id: 'sd', name: 'Displayed session', listeners: THREE_LISTENERS, status: 'active'});
  const pill = headerHtml(registrations);
  assert.match(pill, /<span class="lp-label">#synthetic-training-alerts<\/span><span class="lp-more">\+2<\/span><\/button>$/);
  assert.equal(pill.match(/title="([^"]*)"/)[1].split('\n').length, 3);

  context.openDisplayedListenerDialog();
  assert.equal(elements.get('listener-modal-title').textContent, 'Edit listeners');
  assert.equal(elements.get('listener-current').innerHTML.match(/removeListenerDialog\(\d\)/g).length, 3);
  requests.length = 0;
  await context.removeListenerDialog(2);
  assert.equal(requests[0].url, '/api/sessions/sd/listener?platform=discord&place=G1-P1');
});

test('pull requests draw no pill and no sidebar line, and each has a dialog card with its Remove', async () => {
  const {context, registrations, documentListeners, elements, requests} = buildContext();
  const [note] = registrations.notes;
  assert.equal(note({listeners: [PULL_LISTENER], status: 'active'}, 'all'), '');
  renderSession(documentListeners, {id: 'sd', listeners: [PULL_LISTENER], status: 'active'});
  assert.equal(headerHtml(registrations), '');

  renderSession(documentListeners,
      {id: 'sd', listeners: [PULL_LISTENER, SLACK_THREAD_LISTENER], status: 'active'});
  assert.match(headerHtml(registrations), /class="pbadge slack"/);
  assert.doesNotMatch(headerHtml(registrations), /lp-more|widgets/);

  context.openDisplayedListenerDialog();
  const cards = elements.get('listener-current').innerHTML;
  assert.match(cards, /GitHub acme\/widgets#7/);
  assert.equal(cards.match(/removeListenerDialog\(\d\)/g).length, 2);
  requests.length = 0;
  await context.removeListenerDialog(0);
  assert.equal(requests[0].url, '/api/sessions/sd/listener?platform=github&place=acme.widgets.7');
});

test('a moved-away event links to the session the place went to and names it', () => {
  const {registrations} = buildContext();
  const html = registrations.roles.listener({
    kind: 'moved_away', label: 'Slack #alerts 2026-11-30 01:55', scope: 'thread', count: 0,
    other_session_id: 's2', other_session_name: 'Synthetic session B', timestamp: '2026-12-03T18:52:00Z',
  });
  assert.match(html, /href="\/\?session=s2"/);
  assert.match(html, />Synthetic session B</);
  assert.match(html, /0 waiting messages moved with it/);
});
