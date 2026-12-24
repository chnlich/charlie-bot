const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const {
  ELEMENT_NODE,
  FakeElement,
  fakeEngineNode,
  makeEngineTimers,
  installEngineTimers,
  installScrollTopClamp,
  scrollTo,
  settle,
  eMsg,
} = require('./turn_engine_harness');
const {
  readPackageStatic, chatModules, runStaticModules, loadScripts, createVmContext,
} = require('./lib/static_sources');
const {jsonResponse} = require('./lib/fetch_mock');

// ---------------------------------------------------------------------------
// The For-you projection of the turn engine, on the same fake DOM as the
// Everything suites. Rows are read back by role, so a case asserts structure,
// not wording. The page's markdown-renderer.js loads with a stub marked, which
// its load never calls.
// ---------------------------------------------------------------------------

// The page's script order for these modules: markdown-renderer.js first, then
// the chat modules. The message rows render through its prose rules.
function loadPageModules(context) {
  createVmContext(context, ['markdown-renderer.js']);
  // The page loads utils.js ahead of every chat module; the chat's time label is utils.js formatTimeLabel.
  loadScripts(context, ['utils.js']);
  runStaticModules(context, chatModules());
}

// A click on a round button. A button whose markup names an inline handler runs it. The explain button names none: its
// click reaches the document's delegated click listeners, which find the button by its class (`.class` selectors only).
function pressButton(rig, button) {
  if (button.onclick) return button.onclick();
  const target = {closest: (selector) => (button.className.split(/\s+/).includes(selector.slice(1)) ? button : null)};
  for (const listener of rig.documentListeners.get('click') || []) listener({target});
  return undefined;
}

function appendButtonMarkup(parent, html, context) {
  const buttons = /<button\b([^>]*)>([\s\S]*?)<\/button>/g;
  let match;
  while ((match = buttons.exec(html))) {
    const button = new FakeElement('BUTTON');
    const attributes = /([a-zA-Z_:][\w:.-]*)="([^"]*)"/g;
    let attribute;
    let onclick = null;
    while ((attribute = attributes.exec(match[1]))) {
      const [, name, value] = attribute;
      button.setAttribute(name, value);
      if (name === 'class') button.className = value;
      if (name.startsWith('data-')) {
        button.dataset[name.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase())] = value;
      }
      if (name === 'onclick') onclick = value;
    }
    button.innerHTML = match[2];
    if (onclick) button.onclick = () => vm.runInContext(onclick, context);
    parent.appendChild(button);
  }
}

function installButtonHtmlParser(context) {
  const createElement = context.document.createElement;
  context.document.createElement = (tag) => {
    const element = createElement(tag);
    let html = element.innerHTML;
    Object.defineProperty(element, 'innerHTML', {
      get() { return html; },
      set(value) {
        html = String(value);
        if (element.classList.contains('separator-line') || element.classList.contains('round-buttons')) {
          appendButtonMarkup(element, html, context);
        }
      },
    });
    return element;
  };
}

function loadRoundActionModules(context, wsHandlers) {
  context.Sidebar = {wire: (globals) => Object.assign(context, globals)};
  context.registerSidebarControl = () => {};
  context.registerWsMessageHandler = (type, handler) => wsHandlers.set(type, handler);
  context.BACKEND_OPTIONS = {test: 'Test backend'};
  context.BACKEND_PICKER_ENTRIES = [{id: 'test', label: 'Test backend'}];
  context.JSON_HEADERS = {'Content-Type': 'application/json'};
  context.getActiveBackendId = () => 'test';
  context.getDefaultBackendId = () => 'test';
  context.location = {};
  context.alert = () => {};
  loadScripts(context, ['sidebar/modals.js']);
  // The page's document carries the loader in place of the module; it registers the separator line's
  // Clone and Elon-e buttons at load, and the module's copy leaves that registration to it.
  context.Sidebar.deferSidebarInteractions = () => {};
  vm.runInContext(
    fs.readFileSync(path.join(__dirname, '..', 'templates', 'js', 'sidebar', 'modals.js'), 'utf8'),
    context, {filename: 'templates/js/sidebar/modals.js'});
  context.AbortController = AbortController;
  loadScripts(context, ['view-requests.js']);
  vm.runInContext(readPackageStatic('features', 'explain', 'explain-button.js'), context,
    {filename: 'explain-button.js'});
  vm.runInContext(readPackageStatic('features', 'explain', 'explain.js'), context, {filename: 'explain.js'});
}

function forYouRig(
    messages,
    {
      view = 'foryou', clientHeight = 900, profile = null, workerSummary = null, hasMore = false, forYouHead,
      onForYouFirstRow = null, clampScrollTop = false,
    } = {}) {
  const root = new FakeElement('DIV', {id: 'messages', className: 'space-y-3'});
  root.clientHeight = clientHeight;
  if (clampScrollTop) installScrollTopClamp(root);
  const sentinel = hasMore ? new FakeElement('DIV', {id: 'load-more-sentinel'}) : null;
  if (sentinel) root.appendChild(sentinel);
  const stream = new FakeElement('DIV', {id: 'streaming-msg'});
  root.appendChild(stream);
  const modalElements = new Map([
    'session-action-modal-overlay',
    'session-action-modal-title',
    'session-action-modal-body',
    'session-action-modal-confirm',
    'session-action-backend',
  ].map((id) => [id, new FakeElement(id === 'session-action-backend' ? 'SELECT' : 'DIV', {id})]));
  modalElements.get('session-action-modal-overlay').className = 'hidden';
  const wsHandlers = new Map();
  const fetchCalls = [];
  const timers = makeEngineTimers();
  const documentListeners = new Map();
  const context = {
    CSS: {escape: (value) => String(value)},
    SESSION_ID: 'sess-fy',
    // index.html's host fact; the displayed-session module restates it in the tab title.
    PAGE_HOSTNAME: 'localhost:8000',
    SESSION_NAME: 'Session sess-fy',
    masterThinking: false,
    console: {error() {}, log() {}},
    marked: {Renderer: function Renderer() {}, use() {}},
    window: {addEventListener() {}},
    platform: {isMobile: false, onChange() {}},
    fetch: async (url, options = {}) => {
      fetchCalls.push({url, options});
      if (String(url).includes('/explain?upto=')) return new Promise(() => {});
      return {ok: true, status: 200, json: async () => ({id: 'new-session', round_ratings: {}})};
    },
    document: {
      addEventListener: (type, listener) => documentListeners.set(type, [...(documentListeners.get(type) || []), listener]),
      createElement: (tag) => new FakeElement(tag),
      createTreeWalker: () => ({}),
      querySelector: (selector) => root.querySelector(selector),
      querySelectorAll: (selector) => root.querySelectorAll(selector),
      getElementById(id) {
        if (id === 'messages') return root;
        if (id === 'streaming-msg') return stream;
        if (id === 'load-more-sentinel') return sentinel && sentinel.parentElement ? sentinel : null;
        return modalElements.get(id) || null;
      },
    },
  };
  loadPageModules(context);
  loadRoundActionModules(context, wsHandlers);
  installButtonHtmlParser(context);
  if (profile) context.Chat.ForYou.setSession({profile});
  if (workerSummary) context.Chat.applyWorkerSummary(workerSummary);
  installEngineTimers(context, timers);
  context.Chat.buildTurnEngineMessageNode = (msg, sessionId) => {
    const node = fakeEngineNode(msg);
    if (msg.role === 'separator') {
      if (msg.event_index != null) node.dataset.eventIndex = String(msg.event_index);
      // The Everything separator's inner markup (rendering.js renderMessage's
      // separator row): a hairline, the round's button group when the round
      // carries buttons, a second hairline, and no label.
      node.appendChild(new FakeElement('DIV', {className: 'flex-1 border-t border-slate-600/40 separator-hairline'}));
      if (msg.kind !== 'run_end') {
        const group = context.Chat.buildRoundButtonGroup(sessionId, msg);
        if (group.children.length) node.appendChild(group);
      }
      node.appendChild(new FakeElement('DIV', {className: 'flex-1 border-t border-slate-600/40 separator-hairline'}));
    }
    return node;
  };
  const engine = context.Chat.TurnEngine.mountIfAvailable(root, messages, 'sess-fy', {view, forYouHead, onForYouFirstRow});
  assert.ok(engine && engine.alive, 'the engine mounts the chat container');
  // A worker page hands its sentinel to the engine after the mount, as
  // session-view.js renderSessionView does.
  if (sentinel && profile === 'worker') engine.holdWorkerSentinel(sentinel);
  return {context, root, stream, sentinel, timers, engine, modalElements, wsHandlers, fetchCalls, documentListeners};
}

// An open worker's summary: it takes a message while running or idle.
const OPEN_WORKER_SUMMARY = {task_state: 'open', runs: [], closing: {work: null, review: null}, links: {}};

test('worker For you holds the summary card and Chao\'s messages, and no agent or empty-state row', () => {
  const rig = forYouRig(fixture(), {
    profile: 'worker',
    hasMore: true,
    workerSummary: OPEN_WORKER_SUMMARY,
  });
  const contentNodes = rig.root.children.filter((child) => child !== rig.engine.forYouHolderNode());

  assert.match(contentNodes[0].className, /worker-summary/);
  assert.equal(contentNodes[0].classList.contains('for-you-empty'), false);
  const rows = contentNodes.filter((child) => child.dataset.messageRole).map((child) => child.dataset.messageRole);
  assert.deepEqual(rows, ['user', 'user'], 'only the two user messages show under the card');
  assert.equal(rig.root.children.includes(rig.sentinel), false);

  rig.engine.setView('everything');
  assert.equal(rig.root.children[0], rig.sentinel, 'Everything restores the older-message sentinel');
});

// One row per child of the list: the role of a message, `empty` for the empty-state
// row, and `holder` and `sentinel` for the structural rows. A row no case expects
// reads as undefined.
function rowsOf(root) {
  return root.children.map((el) => {
    if (el.classList.contains('for-you-empty')) return 'empty';
    if (el.classList.contains('hidden')) return 'holder';
    if (el.id === 'load-more-sentinel') return 'sentinel';
    return el.dataset.messageRole;
  });
}

// The fixture the cases read: a first turn with a web reply mid-steps, a notice
// after it, a second turn with a status block. After that come an error row, a
// plain system line and a child report behind the last separator.
function fixture() {
  return [
    eMsg('user', 'u1', 'first question'),
    eMsg('assistant', 'a1', 'looking into it'),
    eMsg('web_reply', 'r1', 'Found the cause.'),
    eMsg('assistant', 'a2', 'writing the fix'),
    eMsg('separator', 's1', '', {thinking_seconds: 30, event_index: 101}),
    eMsg('web_reply_notice', 'n1', 'No reply was posted for this message.'),
    eMsg('user', 'u2', 'second question'),
    eMsg('assistant', 'a3', '**Goal**: fix it\n**Now**: patching the parser\n**Waiting on you**: nothing yet'),
    eMsg('system', 'e1', 'Error: backend refused the launch'),
    eMsg('system', 'o1', 'Backend switched: one to two'),
    eMsg('child_report', 'c1', 'child finished'),
    eMsg('separator', 's2', '', {thinking_seconds: 9, event_index: 102}),
  ];
}

// The shown rows of the fixture: the user's messages, the reply, the notice and the error row.
const FIXTURE_ROWS = ['user', 'web_reply', 'web_reply_notice', 'user', 'system', 'holder'];

test('For you shows only the user, web reply, notice and error rows, in order', () => {
  const rig = forYouRig(fixture());
  assert.deepEqual(rowsOf(rig.root), FIXTURE_ROWS);
});

// The page draws no model switch row: the view row's line names the last switch. A notice without the model names says
// that a message waits, so it stays a row, in For you and in Everything.
const WAITING_NOTICE = 'Auto is out of quota. This message waits and runs at 2030-01-01 00:00 UTC.';
const SWITCH = {configured_model: 'old-model', served_models: ['new-model']};
const WORKER = {profile: 'worker', workerSummary: OPEN_WORKER_SUMMARY};
const PAGES = [{}, {view: 'everything'}, WORKER, {...WORKER, view: 'everything'}];

function noticeRows(root) {
  return root.querySelectorAll('[data-message-role="model_fallback_notice"]');
}

test('a switch is no row on load or live, and a waiting notice is a grey row', () => {
  const messages = [
    eMsg('user', 'fu', 'question'),
    eMsg('model_fallback_notice', 'fm', 'switched', SWITCH),
    eMsg('model_fallback_notice', 'fsub', 'subagent switched', {...SWITCH, subagent: true}),
    eMsg('model_fallback_notice', 'fw', WAITING_NOTICE),
    eMsg('assistant', 'fa', 'working'),
    eMsg('separator', 'fs', '', {event_index: 801}),
  ];
  for (const options of PAGES) {
    for (const loaded of [messages.length, 1]) {
      const rig = forYouRig(messages.slice(0, loaded), options);
      messages.slice(loaded).forEach((msg) => rig.engine.appendMessage(msg));
      settle(rig.timers);
      const notices = noticeRows(rig.root);
      assert.equal(notices.length, 1, `${JSON.stringify(options)} with ${loaded} loaded`);
      assert.ok(notices[0].textContent.includes(WAITING_NOTICE));
    }
  }
});

test('an older page and the bootstrap\'s older For-you rows bring no switch row', () => {
  const rig = forYouRig([eMsg('user', 'late', 'later')], {
    hasMore: true,
    forYouHead: [eMsg('model_fallback_notice', 'head-switch', 'switched', SWITCH)],
  });
  rig.engine.prependMessages([eMsg('model_fallback_notice', 'old-switch', 'switched', SWITCH)]);
  settle(rig.timers);
  assert.equal(noticeRows(rig.root).length, 0);
});

// One worker Run's block: its header, one reply and the separator that ends it.
function workerRunMessages(n) {
  return [
    eMsg('system', 'h' + n, '', {kind: 'run_header'}),
    eMsg('assistant', 'a' + n, 'working ' + n),
    eMsg('separator', 's' + n, '', {event_index: 900 + n}),
  ];
}

test('Everything keeps a waiting notice outside the folded turns', () => {
  const messages = [
    ...workerRunMessages(1),
    eMsg('user', 'wu', 'question'),
    eMsg('assistant', 'wa1', 'working'),
    eMsg('model_fallback_notice', 'wait', WAITING_NOTICE),
    eMsg('assistant', 'wa2', 'done'),
    eMsg('separator', 'ws', '', {event_index: 950}),
  ];
  const rig = forYouRig(messages, {view: 'everything'});
  settle(rig.timers);
  assert.equal(noticeRows(rig.root).length, 1);
});

function replyRound() {
  return [
    eMsg('user', 'round-u', 'question'),
    eMsg('assistant', 'round-a1', 'working'),
    eMsg('web_reply', 'round-r1', 'first reply'),
    eMsg('assistant', 'round-a2', 'more work'),
    eMsg('web_reply', 'round-r2', 'last reply'),
    eMsg('separator', 'round-s', '', {thinking_seconds: 4, event_index: 701}),
  ];
}

// The one round-button group of a round, by the round marker: For you hosts it
// in the last reply's bubble time row, Everything on the round's separator.
function roundGroupFor(root, eventIndex) {
  return root.querySelectorAll('.round-buttons')
    .find((el) => el.dataset.roundEventIndex === String(eventIndex)) || null;
}

// The reply bubble a For-you group hangs in: the group's message ancestor.
function replyOfGroup(group) {
  for (let node = group; node; node = node.parentElement) {
    if (node.dataset && node.dataset.messageId) return node;
  }
  return null;
}

function separatorLineFor(root, eventIndex) {
  return root.querySelectorAll('.separator-line').find((el) => el.dataset.eventIndex === String(eventIndex)) || null;
}

// The buttons a group or a row that hosts one carries.
function buttonsOf(host) {
  const group = host.classList.contains('round-buttons') ? host : host.querySelector('.round-buttons');
  return (group || host).children.filter((el) => el.tagName === 'BUTTON');
}

function buttonInventory(group) {
  return {
    roundEventIndex: group.dataset.roundEventIndex,
    roundId: group.dataset.roundId,
    buttons: buttonsOf(group).filter((button) => !button.classList.contains('turn-collapse')).map((button) => ({
      title: button.getAttribute('title'),
      className: button.className,
      onclick: button.getAttribute('onclick'),
      rating: button.dataset.roundRating || null,
      ratingSession: button.dataset.roundRatingSession || null,
      ratingEvent: button.dataset.roundRatingEvent || null,
    })),
  };
}

test('For you renders no separator line', () => {
  const rig = forYouRig(fixture());
  assert.equal(rig.root.querySelectorAll('.separator-line').length, 0);
});

test('one finished round puts its button group in the last reply bubble of that round', () => {
  const rig = forYouRig(replyRound());
  assert.deepEqual(rowsOf(rig.root), ['user', 'web_reply', 'web_reply', 'holder']);

  const group = roundGroupFor(rig.root, 701);
  assert.ok(group, 'the finished round carries its button group');
  assert.equal(group.dataset.roundId, 'round-s');
  assert.equal(replyOfGroup(group).dataset.messageId, 'round-r2', 'the group rides the last reply');
  assert.ok(group.parentElement.classList.contains('bubble-time-row'), 'the group sits in the time row');
  assert.equal(buttonsOf(group).length, 5);

  // The first reply of the round carries no group: one round, one group, on the last reply.
  const firstReply = rig.root.querySelector('[data-message-id="round-r1"]');
  assert.equal(firstReply.querySelectorAll('.round-buttons').length, 0);
  assert.equal(rig.root.querySelectorAll('.round-buttons').length, 1, 'one group per round');
});

test('a live separator adds the button group to the last reply bubble when the round closes', () => {
  const messages = replyRound().slice(0, -1);
  const rig = forYouRig(messages);
  assert.equal(roundGroupFor(rig.root, 701), null, 'the running round has no button group');

  rig.engine.appendMessage(replyRound().at(-1), false);
  settle(rig.timers);

  const group = roundGroupFor(rig.root, 701);
  assert.ok(group, 'the closed round carries its button group');
  assert.equal(replyOfGroup(group).dataset.messageId, 'round-r2');
});

test('rounds without a reply and run_end rounds add no group, and worker For you stays a summary', () => {
  const noReply = forYouRig([
    eMsg('user', 'no-reply-u', 'question'),
    eMsg('assistant', 'no-reply-a', 'working'),
    eMsg('separator', 'no-reply-s', '', {event_index: 702}),
  ]);
  assert.equal(roundGroupFor(noReply.root, 702), null);

  const runEnd = forYouRig([
    eMsg('web_reply', 'run-end-r', 'reply'),
    eMsg('separator', 'run-end-s', '', {kind: 'run_end', event_index: 703}),
  ]);
  assert.equal(runEnd.root.querySelectorAll('.round-buttons').length, 0);

  const worker = forYouRig(replyRound(), {
    profile: 'worker',
    workerSummary: {task_state: 'open', runs: [], closing: {work: null, review: null}, links: {}},
  });
  assert.equal(worker.root.querySelectorAll('.round-buttons').length, 0);
  assert.equal(worker.root.children.filter((child) => child.classList.contains('worker-summary')).length, 1);
});

test('For-you and Everything use the same round buttons and action boundaries', async () => {
  const messages = replyRound();
  const forYou = forYouRig(messages);
  const forYouGroup = roundGroupFor(forYou.root, 701);
  const separatorMessage = messages[messages.length - 1];

  forYou.engine.setView('everything');
  settle(forYou.timers);
  const separatorLine = separatorLineFor(forYou.root, separatorMessage.event_index);
  const separatorGroup = separatorLine.querySelector('.round-buttons');
  assert.ok(separatorGroup, 'the Everything separator hosts the round group');
  assert.deepEqual(buttonInventory(forYouGroup), buttonInventory(separatorGroup));
  assert.equal(buttonsOf(separatorGroup).length, 5);
  assert.deepEqual(buttonsOf(separatorGroup).slice(-2).map((button) => button.dataset.roundRatingEvent), [
    'round-s', 'round-s',
  ]);

  async function actionRequest(view, title) {
    const rig = forYouRig(messages, {view});
    settle(rig.timers);
    const group = view === 'foryou'
      ? roundGroupFor(rig.root, 701)
      : separatorLineFor(rig.root, separatorMessage.event_index).querySelector('.round-buttons');
    const button = buttonsOf(group).find((candidate) => candidate.getAttribute('title') === title);
    assert.ok(button, `${title} exists in ${view}`);
    pressButton(rig, button);
    assert.equal(rig.modalElements.get('session-action-modal-overlay').classList.contains('flex'), true);
    const firstRequest = rig.fetchCalls.length;
    await rig.context.submitSessionActionModal();
    const post = rig.fetchCalls.slice(firstRequest).find((request) => request.options.method === 'POST');
    assert.ok(post, `${title} confirms through its session action request`);
    return {
      url: post.url,
      body: JSON.parse(post.options.body),
    };
  }

  for (const title of ['Clone to here', 'Elon-e: retry with a fresh perspective', 'Explain this round with a chosen model']) {
    assert.deepEqual(await actionRequest('foryou', title), await actionRequest('everything', title));
  }
});

test('Everything separator HTML carries the round group and no label', () => {
  const rig = forYouRig([]);
  const html = rig.context.renderMessage(eMsg('separator', 'round-s', '', {
    thinking_seconds: 4,
    event_index: 701,
  }), 'sess-fy');
  const hash = crypto.createHash('sha256').update(html).digest('hex');

  // The hash moves with the explain button's markup: it names its round in data attributes, and its click is delegated.
  assert.equal(hash, '54e62f66acbdcc428ed917afdb02ad453bb9764cbf4500b9f4d9704a19926f06');
  assert.doesNotMatch(html, /response complete/);
  assert.doesNotMatch(html, /separator-label/);
  assert.equal((html.match(/\bseparator-hairline\b/g) || []).length, 2, 'both hairlines stay');
  assert.match(html, /data-round-event-index="701"/);
  assert.match(html, /data-round-id="round-s"/);
});

// An element as it serializes: its class, its data attributes in the order the
// builder sets them, and its inner markup.
function serializedGroup(el) {
  const attrs = Object.entries(el.dataset)
      .map(([key, value]) => ` data-${key.replace(/[A-Z]/g, (c) => `-${c.toLowerCase()}`)}="${value}"`);
  return `<div class="${el.className}"${attrs.join('')}>${el.innerHTML}</div>`;
}

test('a For-you bubble group is the Everything separator group', () => {
  const messages = replyRound();
  const rig = forYouRig(messages);
  const group = roundGroupFor(rig.root, 701);
  const separatorGroup = rig.context.Chat.buildRoundButtonGroup('sess-fy', messages[messages.length - 1]);

  assert.equal(serializedGroup(group), serializedGroup(separatorGroup));
});

// The Everything separator markup for the shapes the run-end row must leave unchanged: a Run's
// end keeps its exact markup. A round without an event index and a round without thinking
// seconds lose the label with the text.
test('run_end separator HTML is unchanged; ordinary shapes drop only the label', () => {
  const rig = forYouRig([]);
  const shapes = [
    // The run-end row's visible markup is byte-identical to the shape before the
    // change; the hash moves only because the plan deletes the row's unread
    // data-thinking-seconds attribute with its readers.
    [eMsg('separator', 'end-s', '', {kind: 'run_end', thinking_seconds: 65, event_index: 703}),
      '1244e816f399c551fc1dfc1b81668b21fb409b146f66c32bb3c7dfbdb2f712dc'],
    [eMsg('separator', 'noidx-s', '', {thinking_seconds: 4}),
      '1c538b99203e41f01e23b06ea3bf2315842dcbe9c4cf5783e9a89b78fba3b972'],
    // The explain button's markup, as above, is the only change in this shape.
    [eMsg('separator', 'nosec-s', '', {event_index: 705}),
      '2559971d6c87bc7635cc0714d555e60200734d6ac526930eb9aac485c441db6d'],
  ];
  for (const [msg, expected] of shapes) {
    const html = rig.context.renderMessage(msg, 'sess-fy');
    assert.equal(crypto.createHash('sha256').update(html).digest('hex'), expected, msg.id);
  }
});

test('For you shows an error row with every line of its text', () => {
  const text = 'Error: Agent error: Usage: charlie-code [OPTIONS]\n'
      + 'Try \'charlie-code --help\' for help.\n\n'
      + 'Error: Invalid value: --image: \'/tmp/example.jpg\' is 5000000 bytes';
  const rig = forYouRig([eMsg('user', 'u1', 'attach the photo'), eMsg('system', 'e2', text)]);
  const row = rig.root.children.find((el) => el.dataset.messageRole === 'system');
  assert.ok(row, 'the error row is shown');
  assert.equal(row.textContent, text, 'the row keeps the whole text, line breaks included');
});

// A chat thread's reply shows under the badge of its platform, with the reply's own text. The summon that started the
// thread shows too, under its platform badge. A nudge wakes a thread the session already joined, so For you omits it.
// A reply that predates the thread_reply role keeps its `Posted to <Platform>:` system line, which reads the same.
test('For you shows thread replies and the summons that started them, each under its platform', () => {
  const summon = eMsg('agent_message', 'sum1', 'What drives the LIST traffic?',
      {slack: {channel_id: 'C1', thread_ts: '1.5'}});
  const slackReply = eMsg('thread_reply', 'tr1', 'The cause is the poll loop.', {platform: 'slack'});
  const nudge = eMsg('agent_message', 'nudge1', 'the same question again',
      {slack: {channel_id: 'C1', nudge_of: 'sum1'}});
  const legacy = eMsg('system', 'legacy1', 'Posted to Discord: Channel update posted.');
  const feishuReply = eMsg('thread_reply', 'tr2', 'Shared with the Feishu team.', {platform: 'feishu'});
  const rig = forYouRig([summon, slackReply, nudge, legacy, feishuReply]);
  // The markdown body is the renderer's business; this case reads the badge, the label and the reply's text.
  rig.context.renderProseMarkdown = (text) => String(text);
  // The row mock keeps each message's role and identity; the nudge is left out of For you.
  const rows = rig.root.children.filter((el) => el.dataset.messageRole);
  assert.deepEqual(rows.map((el) => el.dataset.messageRole),
      ['agent_message', 'thread_reply', 'system', 'thread_reply']);

  // The rendered bubble carries the platform badge, the label and the reply's own text.
  const html = (msg) => rig.context.renderMessage(msg, 'sess-fy');
  const summonHtml = html(summon);
  assert.match(summonHtml, />Slack<\/span>/);
  assert.match(summonHtml, /<span>@mention<\/span>/, 'a summon from an unlistened place is a mention');
  assert.doesNotMatch(summonHtml, /Thread summon/);
  assert.match(summonHtml, /What drives the LIST traffic\?/);
  const slackHtml = html(slackReply);
  assert.match(slackHtml, />Slack<\/span>/, 'the reply carries the Slack badge');
  assert.match(slackHtml, /The cause is the poll loop\./);
  const legacyHtml = html(legacy);
  assert.match(legacyHtml, />Discord<\/span>/, 'the legacy line carries the Discord badge');
  assert.match(legacyHtml, /Channel update posted\./);
  assert.doesNotMatch(legacyHtml, /Posted to Discord:/, 'the legacy prefix is read, not shown');
  assert.match(html(feishuReply), />Feishu<\/span>/, 'the reply carries the Feishu badge');
});

test('an inbound platform message is labelled by its arrival: a mention, channel update or thread update', () => {
  const mention = eMsg('agent_message', 'lm', 'Can you check the run?',
      {slack: {channel_id: 'C1', place: 'C1', listener_arrival: 'mention'}});
  const channel = eMsg('agent_message', 'lc', 'Idle GPUs are wasting time.',
      {slack: {channel_id: 'C1', place: 'C1', listener_arrival: 'channel', bot_id: 'B1'}});
  const thread = eMsg('agent_message', 'lt', 'A reply in the thread.',
      {slack: {channel_id: 'C1', place: 'C1.5', listener_arrival: 'thread'}});
  const earlier = eMsg('agent_message', 'le', 'A post stored before arrivals named their kind.',
      {slack: {channel_id: 'C1', place: 'C1'}});
  const rig = forYouRig([mention, channel, thread, earlier]);
  const label = (msg) => rig.context.renderMessage(msg, 'sess-fy');
  assert.match(label(mention), /<span>@mention<\/span>/);
  assert.match(label(channel), /<span>Channel update<\/span>/);
  assert.doesNotMatch(label(channel), /read-only/i, 'a channel update carries no read-only mark');
  assert.match(label(thread), /<span>Thread update<\/span>/);
  assert.match(label(earlier), /<span>Channel update<\/span>/);
  // A GitHub message takes the GitHub badge and label, and its text stays data.
  const pull = label(eMsg('agent_message', 'gh', '**Comment**: <img src=x> `a.rs`',
      {from_session_name: 'colleague', github: {place: 'acme.widgets.7', sender_role: 'other'}}));
  assert.match(pull, />GitHub<\/span>/);
  assert.match(pull, /<span>PR update<\/span>/);
  assert.match(pull, /&lt;img src=x&gt;/);
});

// An inbound platform message shows its writer's name between the platform badge and the arrival label, for a person, the
// operator and a bot alike. The name is escaped. A summon stored before writers' names were kept holds the platform's
// label as its stored name, so it shows the id its block holds.
test('an inbound platform message shows its writer between the platform badge and the arrival label', () => {
  const rig = forYouRig([]);
  const card = (msg) => rig.context.renderMessage(msg, 'sess-fy');
  const thread = {channel_id: 'C1', place: 'C1.5', listener_arrival: 'thread'};

  const person = card(eMsg('agent_message', 'p1', 'Can we add this to the readme?',
      {from_session_name: 'Dana Park', slack: {...thread, sender_user_id: 'U1', sender_role: 'other'}}));
  const badgeAt = person.indexOf('>Slack</span>');
  const nameAt = person.indexOf('Dana Park');
  const labelAt = person.indexOf('Thread update');
  assert.ok(badgeAt >= 0 && badgeAt < nameAt && nameAt < labelAt, person);

  const operator = card(eMsg('agent_message', 'o1', 'Please check the run.',
      {from_session_name: 'Alex Morgan', slack: {channel_id: 'C1', place: 'C1', listener_arrival: 'mention',
        sender_user_id: 'U0', sender_role: 'operator'}}));
  assert.match(operator, /Alex Morgan/, 'the operator\'s own message shows the operator\'s name');

  const bot = card(eMsg('agent_message', 'b1', 'Build passed.',
      {from_session_name: 'Build Bot', slack: {channel_id: 'C1', place: 'C1', listener_arrival: 'channel',
        bot_id: 'B1', sender_role: 'bot'}}));
  assert.match(bot, /Build Bot/, 'a bot\'s post shows the bot\'s name');

  const hostile = card(eMsg('agent_message', 'h1', 'hello',
      {from_session_name: '<img src=x onerror="alert(1)">', slack: {...thread, sender_user_id: 'U1'}}));
  assert.doesNotMatch(hostile, /<img src=x/, 'a name is escaped, never markup');
  assert.match(hostile, /&lt;img src=x/);

  const legacy = card(eMsg('agent_message', 'l1', 'What drives the LIST traffic?',
      {from_session_name: 'Slack', slack: {channel_id: 'C1', thread_ts: '1.5', sender_user_id: 'U1'}}));
  assert.match(legacy, /U1/, 'a summon stored before writers\' names were kept shows its id');
});

// A thread-bound manager's bootstrap head carries its thread rows before the first screen, and the same rows arriving as
// live updates show in For you too. The rule's thread entry decides both, so the two paths show the same rows, and the
// nudge that a live update carries stays out of both.
test('a thread-bound manager shows its thread rows from the bootstrap head and from live updates alike', () => {
  const summon = eMsg('agent_message', 'th-sum', 'What drives the LIST traffic?',
      {slack: {channel_id: 'C1', thread_ts: '1.5'}});
  const reply = eMsg('thread_reply', 'th-reply', 'The cause is the poll loop.', {platform: 'slack'});
  const legacy = eMsg('system', 'th-legacy', 'Posted to Discord: Channel update posted.');
  const nudge = eMsg('agent_message', 'th-nudge', 'the same question again',
      {slack: {channel_id: 'C1', thread_ts: '1.5', nudge_of: 'th-sum'}});
  const shownRows = (rig) => rig.root.children.filter((el) => el.dataset.messageRole)
      .map((el) => [el.dataset.messageRole, el.dataset.messageId]);

  const boot = forYouRig([], {forYouHead: [summon, reply, legacy]});
  const live = forYouRig([]);
  // The markdown body is the renderer's business; this case reads the badge that each path's bubble carries.
  for (const rig of [boot, live]) rig.context.renderProseMarkdown = (text) => String(text);
  for (const msg of [summon, reply, nudge, legacy]) live.context.appendMessageObject(msg, 'sess-fy', false);
  settle(live.timers);

  const expected = [['agent_message', 'th-sum'], ['thread_reply', 'th-reply'], ['system', 'th-legacy']];
  assert.deepEqual(shownRows(boot), expected, 'the bootstrap head paints the thread rows');
  assert.deepEqual(shownRows(live), expected, 'a live update shows the same rows and hides the nudge');
  assert.match(boot.context.renderMessage(reply, 'sess-fy'), />Slack<\/span>/);
  assert.match(live.context.renderMessage(reply, 'sess-fy'), />Slack<\/span>/);
});

test('a web reply mid-turn shows in For you and sits inside the folded steps in Everything', () => {
  const rig = forYouRig(fixture());
  assert.ok(rowsOf(rig.root).includes('web_reply'), 'For you shows the reply');

  const everything = forYouRig(fixture(), {view: 'everything'});
  everything.engine.setOverride('u1|a2|s1', true);
  settle(everything.timers);
  const reply = everything.root.querySelectorAll('[data-message-id="r1"]');
  assert.equal(reply.length, 1, 'the reply is in the Everything DOM');
  const steps = reply[0].parentElement;
  assert.ok(steps.classList.contains('turn-fold-content'), 'the reply sits in the steps region');
  assert.ok(steps.classList.contains('hidden'), 'the steps region is folded');
});

test('no fold row shows for any mix of entries', () => {
  const work = [
    eMsg('assistant', 'x1', 'looking'),
    eMsg('separator', 'x2', '', {thinking_seconds: 4, event_index: 201}),
  ];
  const status = [
    eMsg('web_status', 'x3', 'Status updated: Now'),
    eMsg('child_report', 'x4', 'child finished'),
  ];
  const notes = [
    eMsg('system', 'x5', 'Backend switched: one to two'),
    eMsg('assistant', 'x6', 'more'),
  ];
  const turn = [
    eMsg('user', 'x7', 'hi'),
    eMsg('assistant', 'x8', 'working'),
    eMsg('separator', 'x9', '', {thinking_seconds: 2, event_index: 202}),
    eMsg('web_reply', 'x10', 'done'),
  ];
  assert.deepEqual(rowsOf(forYouRig(work).root), ['empty', 'holder']);
  assert.deepEqual(rowsOf(forYouRig(status).root), ['empty', 'holder']);
  assert.deepEqual(rowsOf(forYouRig(notes).root), ['empty', 'holder']);
  assert.deepEqual(rowsOf(forYouRig(turn).root), ['user', 'web_reply', 'holder']);
  assert.deepEqual(rowsOf(forYouRig([...work, ...turn, ...status]).root), ['user', 'web_reply', 'holder']);
});

test('the empty state is one button row when no message shows', () => {
  const rig = forYouRig([
    eMsg('assistant', 'a1', 'only work'),
    eMsg('separator', 's1', '', {thinking_seconds: 3, event_index: 1}),
  ]);
  assert.deepEqual(rowsOf(rig.root), ['empty', 'holder']);
  assert.equal(rig.root.children[0].children[0].tagName, 'BUTTON');
});

test('a session with no message names the composer instead of opening Everything', () => {
  const rig = forYouRig([]);
  assert.deepEqual(rowsOf(rig.root), ['empty', 'holder']);
  const row = rig.root.children[0];
  assert.equal(row.children.length, 1);
  assert.equal(row.children[0].tagName, 'P');
  assert.match(row.textContent, /send one below/);
});

test('a session that gains only hidden messages turns the row into the Everything button', () => {
  const rig = forYouRig([]);
  const row = rig.root.children[0];
  assert.equal(row.children[0].tagName, 'P');

  rig.engine.prependMessages([eMsg('assistant', 'a1', 'only work')]);
  settle(rig.timers);

  assert.deepEqual(rowsOf(rig.root), ['empty', 'holder']);
  assert.equal(rig.root.children[0], row, 'the engine keeps the row node it was handed');
  assert.equal(row.children[0].tagName, 'BUTTON');
});

test('a click on the empty-state row switches to Everything, and the switch holds', () => {
  const rig = forYouRig([eMsg('assistant', 'a1', 'only work')]);
  rig.root.children[0].children[0].onclick();
  assert.equal(rig.engine.view, 'everything');
  assert.equal(rig.context.Chat.ForYou.viewFor({id: 'sess-fy'}), 'everything');
});

test('an older page lands above the shown rows', () => {
  const rig = forYouRig(fixture());
  rig.engine.prependMessages([
    eMsg('user', 'p0', 'older question'),
    eMsg('assistant', 'pa', '**Goal**: old\n**Now**: ancient\n**Waiting on you**: none'),
    eMsg('separator', 'ps', '', {thinking_seconds: 5, event_index: 99}),
  ]);
  settle(rig.timers);
  assert.deepEqual(rowsOf(rig.root), [
    'user', 'user', 'web_reply', 'web_reply_notice', 'user', 'system', 'holder',
  ]);
});

test('a web status message adds no row to For you', () => {
  const rig = forYouRig(fixture());
  rig.context.appendMessageObject(eMsg('web_status', 'w1', 'Status updated: Now'), 'sess-fy', false);
  settle(rig.timers);
  assert.deepEqual(rowsOf(rig.root), FIXTURE_ROWS);
});

test('a Status-view round trip keeps the For-you list where the reader left it', () => {
  const rig = forYouRig(fixture(), {clientHeight: 60});
  installScrollTopClamp(rig.root);
  scrollTo(rig.timers, rig.root, 0);
  const place = rig.root.scrollTop;
  assert.equal(rig.engine.pinnedIntent, false, 'an upward scroll unpins the reader');
  const rows = [...rig.root.children];

  // The Status view hides the list: it reads 0 px high, and the engine writes nothing.
  rig.root.clientHeight = 0;
  rig.engine.handleResize();
  settle(rig.timers);
  assert.equal(rig.root.scrollTop, place, 'the hidden list takes no scroll write');
  assert.ok(rows.every((el, i) => el === rig.root.children[i]), 'the hidden list takes no node write');

  rig.root.clientHeight = 60;
  rig.engine.handleResize();
  settle(rig.timers);
  assert.equal(rig.root.scrollTop, place, 'the return shows the list where it was');
  assert.deepEqual(rowsOf(rig.root), FIXTURE_ROWS);
});

test('a reader scrolled into history keeps their message in place when an older page lands', () => {
  const rig = forYouRig(fixture(), {clientHeight: 60});
  installScrollTopClamp(rig.root);
  scrollTo(rig.timers, rig.root, 0);
  assert.equal(rig.engine.pinnedIntent, false, 'an upward scroll unpins the reader');
  const placeOf = (id) => {
    const el = rig.root.querySelector(`[data-message-id="${id}"]`);
    return el.getBoundingClientRect().top - rig.root.getBoundingClientRect().top;
  };
  const before = placeOf('u1');

  rig.engine.prependMessages([
    eMsg('user', 'p0', 'older question'),
    eMsg('assistant', 'pa', 'older answer'),
    eMsg('separator', 'ps', '', {thinking_seconds: 5, event_index: 99}),
  ]);
  settle(rig.timers);
  assert.equal(placeOf('u1'), before, 'u1 keeps its place in the viewport');
});

test('a reader at the bottom follows a new web reply', () => {
  const rig = forYouRig(fixture(), {clientHeight: 60});
  installScrollTopClamp(rig.root);
  rig.context.appendMessageObject(eMsg('web_reply', 'r2', 'Deployed.'), 'sess-fy', false);
  settle(rig.timers);
  assert.equal(rig.engine.pinnedIntent, true);
  assert.equal(rig.root.scrollHeight - rig.root.scrollTop - rig.root.clientHeight <= 1, true,
      'the view sits at the bottom, where the reply is');
});

test('a live web reply lands at the bottom of For you', () => {
  const rig = forYouRig(fixture());
  rig.context.appendMessageObject(eMsg('web_reply', 'r2', 'Deployed.'), 'sess-fy', false);
  settle(rig.timers);
  assert.deepEqual(rowsOf(rig.root).slice(-3), ['system', 'web_reply', 'holder']);
});

// --- A message a later turn receives, in For you --------------------------------
// The page load and the live feed give For you the same order. The live feed gets the message at its arrival and
// its receipt later, as a replacement; the page log holds it at its receipt, past turn A's separator.
function forYouIdsOf(root) {
  return root.children.filter((el) => el.dataset.messageRole).map((el) => el.dataset.messageId);
}

function withoutReceipt(msg) {
  const {received_index: _receipt, ...rest} = msg;
  return rest;
}

function assertForYouSameOrder(pageLog, liveSteps, expected, label) {
  const byId = new Map(pageLog.map((msg) => [msg.id, msg]));
  const page = forYouRig(pageLog);
  settle(page.timers);
  const live = forYouRig([]);
  liveSteps.forEach((step) => {
    if (step.startsWith('!')) live.engine.replaceMessage(Object.assign({}, byId.get(step.slice(1))));
    else if (step.startsWith('>')) live.engine.moveMessage(step.slice(1));
    else live.engine.appendMessage(withoutReceipt(byId.get(step)), false);
  });
  settle(live.timers);
  assert.deepEqual(forYouIdsOf(page.root), expected, label + ': page load');
  assert.deepEqual(forYouIdsOf(live.root), expected, label + ': live feed');
}

test('For you draws a message that arrives before turn A\'s first output at its receipt, in turn B', () => {
  const pageLog = [
    eMsg('user', 'u0', 'ask zero', {event_index: 0}),
    eMsg('user', 'u1', 'arrived before the first output', {event_index: 1, received_index: 6}),
    eMsg('assistant', 's1', 'step one', {event_index: 2}),
    eMsg('web_reply', 'r1', 'the first answer', {event_index: 3}),
    eMsg('separator', 'sepA', '', {thinking_seconds: 42, event_index: 4}),
    eMsg('assistant', 's3', 'step three', {event_index: 5}),
    eMsg('web_reply', 'r2', 'the second answer', {event_index: 8}),
    eMsg('separator', 'sepB', '', {thinking_seconds: 9, event_index: 9}),
  ];
  assertForYouSameOrder(pageLog, ['u0', 'u1', 's1', 'r1', 'sepA', 's3', '!u1', 'r2', 'sepB'],
      ['u0', 'r1', 'u1', 'r2'], 'before first output, later turn');
});

test('For you draws a message that arrives after turn A\'s first output at its receipt, in turn B', () => {
  const pageLog = [
    eMsg('user', 'u0', 'ask zero', {event_index: 0}),
    eMsg('assistant', 's1', 'step one', {event_index: 1}),
    eMsg('user', 'u1', 'arrived after the first output', {event_index: 2, received_index: 6}),
    eMsg('assistant', 's2', 'step two', {event_index: 3}),
    eMsg('web_reply', 'r1', 'the first answer', {event_index: 4}),
    eMsg('separator', 'sepA', '', {thinking_seconds: 42, event_index: 5}),
    eMsg('assistant', 's3', 'step three', {event_index: 7}),
    eMsg('web_reply', 'r2', 'the second answer', {event_index: 8}),
    eMsg('separator', 'sepB', '', {thinking_seconds: 9, event_index: 9}),
  ];
  assertForYouSameOrder(pageLog, ['u0', 's1', 'u1', 's2', 'r1', 'sepA', 's3', '!u1', 'r2', 'sepB'],
      ['u0', 'r1', 'u1', 'r2'], 'after first output, later turn');
});

test('For you draws a message no turn receives after its turn on both paths', () => {
  const pageLog = [
    eMsg('assistant', 's1', 'step one', {event_index: 1}),
    eMsg('web_reply', 'r1', 'the answer', {event_index: 2}),
    eMsg('separator', 'sepA', '', {thinking_seconds: 42, event_index: 3}),
    eMsg('user', 'u1', 'arrived before the first output', {event_index: 0}),
  ];
  assertForYouSameOrder(pageLog, ['u1', 's1', 'r1', 'sepA', '>u1'], ['r1', 'u1'],
      'arrived before the first output, received by no turn');
});

test('For you keeps two messages that opened a turn at its head when no delivery row names them', () => {
  const pageLog = [
    eMsg('user', 'u0', 'ask zero', {event_index: 0}),
    eMsg('user', 'u1', 'the second ask', {event_index: 1}),
    eMsg('assistant', 's1', 'step one', {event_index: 2}),
    eMsg('web_reply', 'r1', 'the answer', {event_index: 3}),
    eMsg('separator', 'sepA', '', {thinking_seconds: 42, event_index: 4}),
  ];
  assertForYouSameOrder(pageLog, ['u0', 'u1', 's1', 'r1', 'sepA'], ['u0', 'u1', 'r1'],
      'two opening messages, no delivery row');
});

test('For you moves a third message that arrives before the first output after its turn, and keeps the two at its head', () => {
  const pageLog = [
    eMsg('user', 'u0', 'ask zero', {event_index: 0}),
    eMsg('user', 'u1', 'the second ask', {event_index: 1}),
    eMsg('assistant', 's1', 'step one', {event_index: 3}),
    eMsg('web_reply', 'r1', 'the answer', {event_index: 4}),
    eMsg('separator', 'sepA', '', {thinking_seconds: 42, event_index: 5}),
    eMsg('user', 'u2', 'arrived before the first output', {event_index: 2}),
  ];
  assertForYouSameOrder(pageLog, ['u0', 'u1', 'u2', 's1', 'r1', 'sepA', '>u2'], ['u0', 'u1', 'r1', 'u2'],
      'third message, no delivery row');
});

test('no Working row shows while a turn runs, and the stream output stays in the hidden holder', () => {
  const rig = forYouRig(fixture());
  rig.context.masterThinking = true;
  rig.context.appendMessageObject(eMsg('assistant', 'a4', 'still going'), 'sess-fy', false);
  settle(rig.timers);
  assert.deepEqual(rowsOf(rig.root), FIXTURE_ROWS, 'the running turn adds no row');
  const holder = rig.root.children[rig.root.children.length - 1];
  assert.equal(rig.stream.parentElement, holder, 'the stream output sits in the hidden holder');
});

test('a reprojection with nothing to move keeps every row element', () => {
  const rig = forYouRig(fixture());
  const before = rig.root.children.slice();
  assert.ok(roundGroupFor(rig.root, 101), 'the finished reply carries its cached round group');
  rig.engine.reproject('resize');
  const after = rig.root.children;
  assert.equal(after.length, before.length);
  after.forEach((el, i) => assert.equal(el, before[i], `row ${i} is the same element`));
});

// Counts the writes the list and its rows make from now on. A write that moves, removes or re-adds a node of the paint,
// or that changes the children of a painted row, rewrites a message node. A new node added to the list is an insert.
function countRowWrites(root) {
  const painted = new Set();
  const collect = (node) => {
    painted.add(node);
    (node.childNodes || []).forEach(collect);
  };
  root.childNodes.forEach(collect);
  const writes = {rewrites: 0, inserts: 0};
  [root, ...painted].filter((node) => typeof node.appendChild === 'function').forEach((parent) => {
    ['appendChild', 'insertBefore', 'removeChild'].forEach((name) => {
      const original = parent[name];
      parent[name] = function countedWrite(child, ...rest) {
        if (painted.has(child) || (parent !== root && painted.has(parent))) writes.rewrites++;
        else writes.inserts++;
        return original.call(this, child, ...rest);
      };
    });
  });
  return writes;
}

test('a For-you reprojection with nothing new rewrites no row and moves no scroll position', () => {
  const rig = forYouRig(fixture(), {clampScrollTop: true});
  const writes = countRowWrites(rig.root);
  const top = rig.root.scrollTop;
  rig.engine.reproject('resize');
  rig.engine.reproject('jump');
  assert.deepEqual(writes, {rewrites: 0, inserts: 0}, 'no node of the paint is written');
  assert.equal(rig.root.scrollTop, top, 'the reader stays where the paint put them');
});

test('a rating repaint of the open session writes no rating button whose state is unchanged', () => {
  const rig = forYouRig(fixture(), {clampScrollTop: true});
  const ratingButtons = rig.root.querySelectorAll('.round-buttons')
    .flatMap((group) => buttonsOf(group))
    .filter((button) => button.dataset.roundRating);
  assert.ok(ratingButtons.length > 0, 'the fixture paints rating buttons');
  const writes = [];
  ratingButtons.forEach((button) => {
    const setAttribute = button.setAttribute.bind(button);
    button.setAttribute = (...args) => {
      writes.push('setAttribute');
      return setAttribute(...args);
    };
    ['add', 'remove', 'toggle'].forEach((name) => {
      const original = button.classList[name].bind(button.classList);
      button.classList[name] = (...args) => {
        writes.push(name);
        return original(...args);
      };
    });
  });
  // The open session's poll repaints every round button the page holds with the ratings the server answered.
  rig.context.Chat.refreshAllRoundRatingButtons({querySelectorAll: () => ratingButtons});
  assert.deepEqual(writes, [], 'a repaint with the same ratings writes no rating button');
});

test('a For-you live round adds only its rows, and a reader at the bottom ends there', () => {
  const rig = forYouRig(fixture(), {clampScrollTop: true});
  const writes = countRowWrites(rig.root);
  rig.engine.appendMessage(eMsg('user', 'n-u', 'a newer question'));
  rig.engine.appendMessage(eMsg('web_reply', 'n-r', 'a newer reply'));
  rig.engine.appendMessage(eMsg('separator', 'n-s', '', {thinking_seconds: 4, event_index: 103}));
  assert.equal(writes.rewrites, 0, 'no node of the paint is written');
  assert.ok(writes.inserts > 0, 'the new rows arrive');
  assert.equal(rig.root.scrollHeight - rig.root.scrollTop - rig.root.clientHeight <= 1, true,
      'the reader is at the bottom');
});

test('rating and Explain state repaint the round group each view places', async () => {
  const messages = replyRound();
  const rig = forYouRig(messages, {view: 'everything'});
  settle(rig.timers);
  const key = 'round-u|round-a2|round-s';
  const cachedSeparator = separatorLineFor(rig.root, 701);
  assert.ok(cachedSeparator, 'Everything rendered the separator before the fold');

  rig.engine.setOverride(key, false);
  settle(rig.timers);
  assert.equal(separatorLineFor(rig.root, 701), null, 'the folded turn hides its separator');
  rig.engine.setView('foryou');
  settle(rig.timers);
  const group = roundGroupFor(rig.root, 701);

  let ratings = {};
  rig.context.fetch = async (url, options = {}) => {
    const body = JSON.parse(options.body);
    ratings = Object.assign({}, ratings, {'round-s': body.rating});
    if (body.rating === null) delete ratings['round-s'];
    return jsonResponse({round_ratings: ratings});
  };
  await rig.context.rateRound('sess-fy', 'round-s', 'thumbs_down');
  assert.equal(buttonsOf(group).find((button) => button.dataset.roundRating === 'thumbs_down')
      .classList.contains('text-red-400'), true);
  rig.wsHandlers.get('explain_status')({upto: 701, state: 'ready', backend: 'test'});
  assert.equal(buttonsOf(group).find((button) => button.classList.contains('explain-toggle')).dataset.explainState, 'ready');

  rig.engine.setView('everything');
  settle(rig.timers);
  rig.engine.setOverride(key, true);
  settle(rig.timers);
  const reopenedSeparator = separatorLineFor(rig.root, 701);
  assert.equal(reopenedSeparator, cachedSeparator, 'the fold restores the cached separator node');
  assert.equal(buttonsOf(reopenedSeparator).find((button) => button.dataset.roundRating === 'thumbs_down')
      .classList.contains('text-red-400'), true);
  assert.equal(buttonsOf(reopenedSeparator).find((button) => button.classList.contains('explain-toggle')).dataset.explainState, 'ready');

  await rig.context.rateRound('sess-fy', 'round-s', 'thumbs_up');
  rig.wsHandlers.get('explain_status')({upto: 701, state: 'pending', backend: 'test'});
  assert.equal(buttonsOf(reopenedSeparator).find((button) => button.dataset.roundRating === 'thumbs_up')
      .classList.contains('text-green-400'), true);

  rig.engine.setView('foryou');
  settle(rig.timers);
  const regrouped = roundGroupFor(rig.root, 701);
  assert.notEqual(regrouped, group, 'For you rebuilds the group it places');
  assert.equal(buttonsOf(regrouped).find((button) => button.dataset.roundRating === 'thumbs_up')
      .classList.contains('text-green-400'), true);
  assert.equal(buttonsOf(regrouped).find((button) => button.classList.contains('explain-toggle')).dataset.explainState, 'pending');
});

test('a refused round rating shows the server refusal above the composer and leaves the rating unchanged', async () => {
  const rig = forYouRig(replyRound());
  const group = roundGroupFor(rig.root, 701);
  const toasts = [];
  rig.context.showToast = (msg, isError, options) => toasts.push({msg, isError, options});
  rig.context.fetch = async () => ({
    ok: false,
    status: 500,
    json: async () => {
      throw new Error('not json');
    },
  });

  await rig.context.rateRound('sess-fy', 'round-s', 'thumbs_up');

  assert.equal(toasts.length, 1, 'the refusal shows one toast');
  assert.equal(toasts[0].msg, 'Rate round failed: 500');
  assert.equal(toasts[0].isError, true);
  assert.equal(toasts[0].options.aboveComposer, true, 'the toast sits above the composer');
  assert.equal(buttonsOf(group).find((button) => button.dataset.roundRating === 'thumbs_up')
      .classList.contains('text-green-400'), false);
});

test('an Explain click in For you opens the panel below the bubble and marks the bubble button pending', async () => {
  const rig = forYouRig(replyRound());
  const group = roundGroupFor(rig.root, 701);
  const replyNode = replyOfGroup(group);
  const explain = buttonsOf(group).find((button) => button.classList.contains('explain-toggle'));
  pressButton(rig, explain);
  await rig.context.submitSessionActionModal();
  rig.wsHandlers.get('explain_status')({upto: 701, state: 'pending', backend: 'test'});

  const slot = replyNode.nextElementSibling;
  assert.ok(slot && slot.classList.contains('for-you-panel-slot'), 'the panel slot follows the reply');
  assert.equal(slot.previousElementSibling, replyNode, 'the panel lays out below the bubble');
  const panel = slot.querySelector('.explain-panel');
  assert.ok(panel, 'the slot holds the open panel');
  assert.equal(buttonsOf(group).find((button) => button.classList.contains('explain-toggle')).dataset.explainState,
      'pending', 'the pending state paints on the bubble button');
});

test('a For-you panel survives the Everything round trip, and closing it drops the slot', async () => {
  const rig = forYouRig(replyRound());
  const group = roundGroupFor(rig.root, 701);
  const replyNode = replyOfGroup(group);
  pressButton(rig, buttonsOf(group).find((button) => button.classList.contains('explain-toggle')));
  await rig.context.submitSessionActionModal();
  const slot = replyNode.nextElementSibling;
  assert.ok(slot && slot.classList.contains('for-you-panel-slot'));

  rig.engine.setView('everything');
  settle(rig.timers);
  assert.equal(rig.root.querySelectorAll('.for-you-panel-slot').length, 0,
      'Everything shows no For-you panel slot');
  assert.ok(separatorLineFor(rig.root, 701).querySelector('.round-buttons'),
      'the separator keeps its own group');
  assert.equal(rig.root.querySelectorAll('.round-buttons').length, 1,
      'the round keeps one group in Everything, and the bubble carries none');

  rig.engine.setView('foryou');
  settle(rig.timers);
  assert.equal(rig.root.querySelectorAll('.round-buttons').length, 1,
      'the return puts the one group back, in the bubble');
  assert.equal(replyOfGroup(roundGroupFor(rig.root, 701)), replyNode,
      'the group rides the reply bubble again');
  const slotBack = replyNode.nextElementSibling;
  assert.equal(slotBack, slot, 'the cached slot returns with the reply');
  assert.ok(slotBack.querySelector('.explain-panel'), 'the panel is still open');

  // A second confirm on the open panel re-fetches in place; the slot holds one
  // panel and no empty slot takes a row gap.
  pressButton(rig, buttonsOf(roundGroupFor(rig.root, 701)).find((button) => button.classList.contains('explain-toggle')));
  await rig.context.submitSessionActionModal();
  assert.equal(replyNode.nextElementSibling.querySelectorAll('.explain-panel').length, 1);

  // Dropping the slot (the panel-close path) removes it from the list and the
  // cache, so later projections place no gap.
  rig.engine.dropForYouPanelSlot('round-s');
  assert.ok(replyNode.nextElementSibling.classList.contains('hidden'),
      'the dropped slot leaves the list, the hidden holder following the reply');
  rig.engine.reproject('resize');
  settle(rig.timers);
  assert.equal(rig.root.querySelectorAll('.for-you-panel-slot').length, 0, 'the dropped slot stays dropped');
});

test('a generation that completes while Everything is shown reads ready on the bubble button', () => {
  const rig = forYouRig(replyRound());
  rig.engine.setView('everything');
  settle(rig.timers);
  rig.wsHandlers.get('explain_status')({upto: 701, state: 'ready', backend: 'test'});
  assert.equal(buttonsOf(separatorLineFor(rig.root, 701).querySelector('.round-buttons'))
      .find((button) => button.classList.contains('explain-toggle')).dataset.explainState, 'ready');

  rig.engine.setView('foryou');
  settle(rig.timers);
  const group = roundGroupFor(rig.root, 701);
  assert.equal(buttonsOf(group).find((button) => button.classList.contains('explain-toggle')).dataset.explainState,
      'ready', 'the group For you places reads the current Explain state');
});

test('an older page can supply the reply for a separator already loaded', () => {
  const rig = forYouRig([
    eMsg('assistant', 'loaded-a', 'working'),
    eMsg('separator', 'loaded-s', '', {event_index: 704}),
  ]);
  assert.equal(roundGroupFor(rig.root, 704), null);

  rig.engine.prependMessages([
    eMsg('user', 'older-u', 'question'),
    eMsg('web_reply', 'older-r1', 'opening reply'),
    eMsg('assistant', 'older-a', 'more work'),
    eMsg('web_reply', 'older-r2', 'last reply'),
  ]);
  settle(rig.timers);

  const group = roundGroupFor(rig.root, 704);
  assert.ok(group, 'the prepended reply carries the group');
  assert.equal(replyOfGroup(group).dataset.messageId, 'older-r2');
});

test('Everything is unchanged after a For you round trip', () => {
  const rig = forYouRig(fixture(), {view: 'everything'});
  rig.engine.setOverride('u1|a2|s1', true);
  rig.context.appendMessageObject(eMsg('web_status', 'w1', 'Status updated: Now'), 'sess-fy', false);
  settle(rig.timers);
  const snapshot = () => domSnapshot(rig.root);
  const registry = () => JSON.stringify([...rig.engine.registry].map(([key, state]) => [
    key, state.override, state.nStepsExpanded,
  ]));
  const before = snapshot();
  const registryBefore = registry();

  rig.engine.setView('foryou');
  settle(rig.timers);
  assert.deepEqual(rowsOf(rig.root), FIXTURE_ROWS);
  rig.engine.setView('everything');
  settle(rig.timers);

  assert.equal(snapshot(), before, 'the Everything DOM is the same');
  assert.equal(registry(), registryBefore, 'the turn-fold state is the same');
});

// One synthetic turn: a user message, its reply and the separator that closes it.
function userTurn(tag) {
  return [
    eMsg('user', `${tag}-u`, `question ${tag}`),
    eMsg('assistant', `${tag}-a`, `answer ${tag}`),
    eMsg('separator', `${tag}-s`, '', {thinking_seconds: 4}),
  ];
}

// The user messages a projection shows, in document order.
function userIdsIn(el) {
  const ids = [];
  (function walk(node) {
    node.children.forEach((child) => {
      if (child.dataset && child.dataset.messageRole === 'user') ids.push(child.dataset.messageId);
      walk(child);
    });
  })(el);
  return ids;
}

// The message ids the list shows, in document order.
function shownIds(el) {
  return el.querySelectorAll('[data-message-id]').map((node) => node.dataset.messageId);
}

// The rendered user rows must read in server order. Everything shows messages
// inside turns, so every turn opens before that read; For you renders the rows
// it shows directly.
function assertTimeOrder(rig, expected) {
  if (rig.engine.view === 'everything') {
    rig.engine.segments.forEach((seg) => {
      if (seg.kind === 'turn') rig.engine.setOverride(seg.key, true);
    });
    settle(rig.timers);
  }
  const expectedUsers = expected.filter((id) => id.endsWith('-u'));
  assert.deepEqual(userIdsIn(rig.root), expectedUsers, `the ${rig.engine.view} rows read in server order`);
}

function turnMessageIds(tags) {
  return tags.flatMap((tag) => [`${tag}-u`, `${tag}-a`, `${tag}-s`]);
}

test('one older page prepended in For you keeps user rows in time order across a round trip', () => {
  const rig = forYouRig([...userTurn('n1'), ...userTurn('n2')]);
  rig.engine.prependMessages(userTurn('p1'));
  settle(rig.timers);
  const order = turnMessageIds(['p1', 'n1', 'n2']);
  assertTimeOrder(rig, order);

  rig.engine.setView('everything');
  settle(rig.timers);
  assertTimeOrder(rig, order);

  rig.engine.setView('foryou');
  settle(rig.timers);
  assertTimeOrder(rig, order);
});

test('three older pages prepended in For you leave the newest messages last in Everything', () => {
  const rig = forYouRig([...userTurn('n1'), ...userTurn('n2')]);
  rig.engine.prependMessages(userTurn('p1'));
  rig.engine.prependMessages(userTurn('p2'));
  rig.engine.prependMessages(userTurn('p3'));
  settle(rig.timers);
  const order = turnMessageIds(['p3', 'p2', 'p1', 'n1', 'n2']);
  assertTimeOrder(rig, order);

  rig.engine.setView('everything');
  settle(rig.timers);
  assertTimeOrder(rig, order);

  rig.engine.setView('foryou');
  settle(rig.timers);
  assertTimeOrder(rig, order);
});

test('a live turn appended after the view switches lands last in both views', () => {
  const rig = forYouRig([...userTurn('n1'), ...userTurn('n2')]);
  rig.engine.prependMessages(userTurn('p1'));
  rig.engine.setView('everything');
  rig.engine.setView('foryou');
  settle(rig.timers);
  userTurn('live').forEach((msg) => rig.context.appendMessageObject(msg, 'sess-fy', false));
  settle(rig.timers);
  const order = turnMessageIds(['p1', 'n1', 'n2', 'live']);
  assertTimeOrder(rig, order);

  rig.engine.setView('everything');
  settle(rig.timers);
  assertTimeOrder(rig, order);
});

// A turn whose user message arrives after the turn's first assistant message
// and before a later web reply. The shared span rule carries that input into
// the next turn, but the server sent it above the reply. For you reads the
// store's server order, so the reply never rises above it.
function midTurnMessages() {
  return [
    eMsg('user', 'u1', 'first question'),
    eMsg('assistant', 'a1', 'looking into it'),
    eMsg('user', 'mid', 'also check the logs'),
    eMsg('web_reply', 'r1', 'Found the cause.'),
    eMsg('assistant', 'a2', 'writing the fix'),
  ];
}

function midTurnSeparator() {
  return eMsg('separator', 's1', '', {thinking_seconds: 30, event_index: 101});
}

// Server order: the mid-turn input sits above the web reply that followed it.
const MID_TURN_ROWS = ['u1', 'mid', 'r1'];

test('a mid-turn input shows above the later web reply after mount', () => {
  const rig = forYouRig([...midTurnMessages(), midTurnSeparator()]);
  assert.deepEqual(shownIds(rig.root), MID_TURN_ROWS);
});

test('a mid-turn input stays above the later web reply when the running turn closes live', () => {
  const rig = forYouRig(midTurnMessages());
  assert.deepEqual(shownIds(rig.root), MID_TURN_ROWS, 'the pending turn shows server order');
  rig.engine.appendMessage(midTurnSeparator(), false);
  settle(rig.timers);
  assert.deepEqual(shownIds(rig.root), MID_TURN_ROWS, 'closing the turn keeps server order');
});

test('a mid-turn input stays above the later web reply when a later turn closes behind it', () => {
  const rig = forYouRig([...midTurnMessages(), midTurnSeparator()]);
  rig.engine.appendMessage(eMsg('assistant', 'a3', 'handling it'), false);
  rig.engine.appendMessage(eMsg('assistant', 'a4', 'handled'), false);
  rig.engine.appendMessage(eMsg('separator', 's2', '', {thinking_seconds: 5, event_index: 102}), false);
  settle(rig.timers);
  assert.deepEqual(shownIds(rig.root), MID_TURN_ROWS);
});

// A first screen cut inside its turn: the cursor is the turn's reply, so the turn's question sits on the older page.
// The older page is the server's events before that cursor, so the two pages join with no gap and no duplicate.
function midCursorFirstScreen() {
  return [
    eMsg('assistant', 'a4', 'the reply begins', {event_index: 4}),
    eMsg('web_reply', 'r5', 'Found the cause.', {event_index: 5}),
    eMsg('assistant', 'a6', 'writing the fix', {event_index: 6}),
    eMsg('separator', 's7', '', {thinking_seconds: 30, event_index: 7}),
  ];
}

function midCursorOlderPage() {
  return [
    eMsg('user', 'u0', 'first question', {event_index: 0}),
    eMsg('assistant', 'a1', 'first answer', {event_index: 1}),
    eMsg('separator', 's2', '', {thinking_seconds: 5, event_index: 2}),
    eMsg('user', 'u3', 'the turn question', {event_index: 3}),
  ];
}

// Opens every turn of Everything, so each message the engine holds reaches the DOM.
function expandEverything(rig) {
  rig.engine.segments.forEach((seg) => {
    if (seg.kind === 'turn') rig.engine.setOverride(seg.key, true);
  });
  settle(rig.timers);
}

test('an older page from a mid-turn cursor joins the cut turn in For you without a gap or a duplicate', () => {
  const rig = forYouRig(midCursorFirstScreen());
  rig.engine.prependMessages(midCursorOlderPage());
  settle(rig.timers);
  assert.deepEqual(shownIds(rig.root), ['u0', 'u3', 'r5'], 'For you shows each row it shows once, in server order');
});

test('an older page from a mid-turn cursor joins the cut turn in Everything without a gap or a duplicate', () => {
  const rig = forYouRig(midCursorFirstScreen(), {view: 'everything'});
  rig.engine.prependMessages(midCursorOlderPage());
  settle(rig.timers);
  expandEverything(rig);
  assert.deepEqual(
    shownIds(rig.root),
    ['u0', 'a1', 's2', 'u3', 'a4', 'r5', 'a6', 's7'],
    'Everything shows every message once, in server order',
  );
});

// The subtree's tags, classes, data attributes, text and spacer heights in order:
// two equal snapshots mean two equal DOMs for the cases above.
function domSnapshot(el) {
  const kids = el.childNodes.map((node) => (node.nodeType === ELEMENT_NODE
    ? domSnapshot(node)
    : `#text(${node.textContent})`));
  const style = el.style && el.style.height ? ` h=${el.style.height}` : '';
  return `<${el.tagName} class="${el.className}" data=${JSON.stringify(el.dataset)}${style}>${kids.join('')}`
    + `</${el.tagName}>`;
}

// The For-you rows the bootstrap carries before the first screen. They show above the store's rows, Everything never
// shows them, and an older page that carries one moves its row into the store with the row's node.
test('older For-you rows show above the store rows and stay out of Everything', () => {
  const head = [eMsg('user', 'h1', 'older question'), eMsg('web_reply', 'hr1', 'older reply')];
  const rig = forYouRig(fixture(), {forYouHead: head});
  assert.deepEqual(rowsOf(rig.root), ['user', 'web_reply', ...FIXTURE_ROWS]);

  const plain = forYouRig(fixture(), {view: 'everything'});
  rig.engine.setView('everything');
  assert.deepEqual(rowsOf(rig.root), rowsOf(plain.root), 'Everything shows the store alone');
});

// The bootstrap sends an older reply with the separator that closes its round. The reply draws its round's button group
// at first load, from the head alone, and the separator itself shows no row.
test('an older head reply carries its round end, and its button group draws at first load', () => {
  const head = [
    eMsg('user', 'h1', 'older question'),
    eMsg('web_reply', 'hr1', 'older reply'),
    eMsg('separator', 'hs1', '', {thinking_seconds: 4, event_index: 701}),
  ];
  const rig = forYouRig(fixture(), {forYouHead: head});
  assert.deepEqual(rowsOf(rig.root), ['user', 'web_reply', ...FIXTURE_ROWS]);

  const group = roundGroupFor(rig.root, 701);
  assert.ok(group, 'the older reply draws its round group at first load');
  assert.equal(replyOfGroup(group).dataset.messageId, 'hr1', 'the group rides the older reply');
  assert.equal(buttonsOf(group).length, 5);
  const plain = forYouRig(fixture());
  assert.equal(rig.root.querySelectorAll('.round-buttons').length,
    plain.root.querySelectorAll('.round-buttons').length + 1, 'the head round adds one group');
});

// A stored first screen from before older_for_you carries no field, and the page passes the field as undefined. The view
// paints the rows the copy holds, the same as an empty head.
test('a copy with no older_for_you field paints the rows it holds, as an empty head', () => {
  const absent = forYouRig(fixture());
  const empty = forYouRig(fixture(), {forYouHead: []});
  assert.deepEqual(rowsOf(absent.root), FIXTURE_ROWS);
  assert.deepEqual(rowsOf(absent.root), rowsOf(empty.root));
});

test('an older page that carries a For-you row moves its node into the store, and the row shows once', () => {
  const head = [eMsg('user', 'h1', 'older question'), eMsg('web_reply', 'hr1', 'older reply')];
  const rig = forYouRig(fixture(), {forYouHead: head});
  const before = rowsOf(rig.root);
  const replyNode = rig.root.children.find((el) => el.dataset.messageId === 'hr1');
  assert.ok(replyNode, 'the newest head row has a node');

  // The page holds the newest head row and one message the store lacks.
  rig.engine.prependMessages([eMsg('web_reply', 'hr1', 'older reply'), eMsg('assistant', 'ha', 'older answer')]);

  assert.deepEqual(rowsOf(rig.root), before, 'For you lists the same rows, the moved one once');
  assert.equal(rig.engine.forYouHead.length, 1, 'the older head row waits for its own page');
  assert.ok(rig.root.children.includes(replyNode), 'the moved row keeps its node');
});

// The switch's timing reads the first For-you row the view paints, once per mounted view.
test('the first For-you row reports once to the mount, and an empty For you reports nothing', () => {
  let reports = 0;
  forYouRig([eMsg('assistant', 'a0', 'hidden only')], {onForYouFirstRow: () => { reports++; }});
  assert.equal(reports, 0, 'a For you with no row paints nothing to report');

  const rig = forYouRig(fixture(), {onForYouFirstRow: () => { reports++; }});
  assert.equal(reports, 1);
  rig.engine.setView('everything');
  rig.engine.setView('foryou');
  assert.equal(reports, 1, 'a later projection reports nothing new');
});

// ---------------------------------------------------------------------------
// A refused send through the page's send path (chat/input.js) on the mounted engine. The bubble, the failure line and
// the reason line show in For you, a worker's included, and the bubble reads Failed in every view.
// ---------------------------------------------------------------------------
const REFUSAL_REASON = 'worker task w-done has finished (completed) and takes no new messages; '
    + 'new work goes through its parent manager session';
const FINISHED_WORKER_SUMMARY = {task_state: 'cancelled', runs: [], closing: {work: null, review: null}, links: {}};

// The page globals the send path reads that these rigs do not load: the thinking indicator, the in-flight set, the
// draft key, the browser's storage and event constructor, and the retry delays.
function loadSendPath(rig) {
  const {context} = rig;
  loadScripts(context, ['file-upload.js']);
  let sequence = 0;
  Object.assign(context, {
    startThinking() {},
    stopThinking() {},
    DRAFT_KEY: null,
    PAGE_REQUEST_RETRY_BASE_MS: 1000,
    PAGE_REQUEST_RETRY_MAX_MS: 8000,
    pendingUserRequestIds: new Set(),
    localStorage: {getItem: () => null, setItem() {}, removeItem() {}},
    CustomEvent: class {
      constructor(type, init) {
        this.type = type;
        this.detail = init && init.detail;
      }
    },
    crypto: {randomUUID: () => `request-${++sequence}`},
  });
  context.document.dispatchEvent = () => true;
  // The user bubble's delivery marker, as renderUserMessageBubble writes it. The fake node carries none.
  const build = context.Chat.buildTurnEngineMessageNode;
  context.Chat.buildTurnEngineMessageNode = (msg, sessionId) => {
    const node = build(msg, sessionId);
    if (msg.role === 'user') {
      const marker = new FakeElement('SPAN', {id: 'message-delivery-' + msg.request_id});
      marker.textContent = msg.delivery_status;
      node.appendChild(marker);
    }
    return node;
  };
}

// Sends the composer's text through sendMessage; the POST answers with the given status and body.
async function sendThrough(rig, text, status, body) {
  const input = new FakeElement('TEXTAREA', {id: 'msg-input'});
  input.style = {};
  input.value = text;
  const lookUp = rig.context.document.getElementById;
  rig.context.document.getElementById = (id) => (id === 'msg-input' ? input : lookUp(id));
  rig.context.fetch = async () => jsonResponse(body, status);
  await rig.context.sendMessage();
  settle(rig.timers);
}

// The rows For you paints from the store and the send path: the message rows, in order.
function messageRows(rig) {
  return rig.root.children.filter((el) => el.dataset.messageRole);
}

test('a worker For you shows a refused send under its summary card: bubble, failure line and reason line', async () => {
  const rig = forYouRig([], {profile: 'worker', workerSummary: FINISHED_WORKER_SUMMARY});
  loadSendPath(rig);
  await sendThrough(rig, 'sent to a finished worker', 403, {detail: REFUSAL_REASON});

  assert.ok(rig.root.children.some((el) => /worker-summary/.test(el.className)), 'the summary card stays');
  const [bubble, failure, reason] = messageRows(rig);
  assert.deepEqual(messageRows(rig).map((el) => el.dataset.messageRole), ['user', 'system', 'system']);
  assert.match(bubble.textContent, /sent to a finished worker/);
  assert.equal(failure.textContent, 'Failed to send message');
  assert.equal(reason.textContent, REFUSAL_REASON);
  assert.equal(rig.root.querySelector('[id="message-delivery-request-1"]').textContent, 'Failed');
});

test('a refused bubble reads Failed in Everything, not the Sending label it was rendered with', async () => {
  const rig = forYouRig([], {profile: 'worker', workerSummary: FINISHED_WORKER_SUMMARY});
  loadSendPath(rig);
  await sendThrough(rig, 'sent to a finished worker', 403, {detail: REFUSAL_REASON});

  rig.engine.setView('everything');
  settle(rig.timers);

  assert.equal(rig.root.querySelector('[id="message-delivery-request-1"]').textContent, 'Failed');
  assert.match(rig.root.textContent, /Failed to send message/);
  assert.ok(rig.root.textContent.includes(REFUSAL_REASON), 'Everything keeps the reason line');
});

test('a manager For you shows a refused send the same way, and Everything reads Failed', async () => {
  const rig = forYouRig([], {profile: 'manager'});
  loadSendPath(rig);
  await sendThrough(rig, 'sent to a stopped manager', 403, {detail: REFUSAL_REASON});

  assert.deepEqual(messageRows(rig).map((el) => el.dataset.messageRole), ['user', 'system', 'system']);
  assert.equal(messageRows(rig)[2].textContent, REFUSAL_REASON);
  assert.equal(rig.root.querySelector('[id="message-delivery-request-1"]').textContent, 'Failed');
  rig.engine.setView('everything');
  settle(rig.timers);
  assert.equal(rig.root.querySelector('[id="message-delivery-request-1"]').textContent, 'Failed');
});

test('a refusal without a reason body shows the failure line under the bubble and no reason line', async () => {
  const rig = forYouRig([], {profile: 'worker', workerSummary: FINISHED_WORKER_SUMMARY});
  loadSendPath(rig);
  await sendThrough(rig, 'refused without a reason', 409, {});

  assert.deepEqual(messageRows(rig).map((el) => el.dataset.messageRole), ['user', 'system']);
  assert.equal(messageRows(rig)[1].textContent, 'Failed to send message');
});

test('an accepted send to a worker shows under its summary card, marked Sent', async () => {
  const rig = forYouRig([], {profile: 'worker', workerSummary: OPEN_WORKER_SUMMARY});
  loadSendPath(rig);
  await sendThrough(rig, 'accepted message', 202, {});

  assert.deepEqual(messageRows(rig).map((el) => el.dataset.messageRole), ['user']);
  assert.equal(rig.root.querySelector('[id="message-delivery-request-1"]').textContent, 'Sent');
  assert.ok(rig.root.children.some((el) => /worker-summary/.test(el.className)), 'the summary card stays');
});

test('a message Chao sent to a worker is still in its For you after a reload', async () => {
  const rig = forYouRig([], {profile: 'worker', workerSummary: OPEN_WORKER_SUMMARY});
  loadSendPath(rig);
  await sendThrough(rig, 'message kept across reload', 202, {});

  const reloaded = forYouRig([eMsg('user', 'sent-1', 'message kept across reload')],
      {profile: 'worker', workerSummary: OPEN_WORKER_SUMMARY});
  assert.deepEqual(messageRows(reloaded).map((el) => el.textContent), ['message kept across reload']);
  assert.ok(reloaded.root.children.some((el) => /worker-summary/.test(el.className)), 'the summary card stays');
});
