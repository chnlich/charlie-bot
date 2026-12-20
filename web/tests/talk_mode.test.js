// ---------------------------------------------------------------------------
// The Talk tab on the session page: the registration shape, the `talk=1` mode flag, the stored-chief cold entry,
// the entry gestures and the automatic start, the hide/show pause composition, and the start screen's chief row.
// The page part's inline script is checked for the boot rewrite, the loader list and the configuration gate; the
// adapter runs against a recording controller, since talk_page.test.js owns the controller's own contract.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic} = require('./lib/static_sources');

const WEB = path.join(__dirname, '..');
const TALK_PARTS = ['page_tab_buttons.html', 'page_tab_panels.html', 'page_scripts.html'];
const TALK_SCRIPTS = [
  'talk-text.js',
  'talk-approval.js',
  'talk-message.js',
  'talk-replies.js',
  'talk-api.js',
  'talk-send.js',
  'talk-live.js',
  'talk-audio.js',
  'talk-sessions.js',
  'talk-controller.js',
  'talk-page.js',
];
const CHIEF = 'session-chief';

function settle() {
  return new Promise((resolve) => setImmediate(resolve));
}

// Lets chained promises and the adapter's async entry checks run out.
async function drain() {
  for (let i = 0; i < 10; i++) await settle();
}

function json(body, status = 200) {
  return {ok: status < 400, status, json: async () => body};
}

// ---------------------------------------------------------------------------
// The page parts' template gates and the one TALK_TABLE.
// ---------------------------------------------------------------------------

for (const part of TALK_PARTS) {
  test(`${part} renders only behind the voice.talk gate`, () => {
    const source = readPackageStatic('features', 'talk', part);
    assert.match(source, /\{%-?\s*if talk_enabled\(\)\s*-?%\}/);
    assert.match(source, /\{%-?\s*endif\s*-?%\}/);
  });
}

test('the page sets window.TALK_TABLE once and loads no pending-send copy', () => {
  const scripts = readPackageStatic('features', 'talk', 'page_scripts.html');
  assert.equal(scripts.match(/window\.TALK_TABLE\s*=/g).length, 1);
  assert.doesNotMatch(scripts, /pending-send/);
  // The session page already carries pending-send.js; a second copy would redeclare its consts.
  const chatScripts = fs.readFileSync(path.join(WEB, 'templates', 'partials', 'chat_scripts.html'), 'utf8');
  assert.match(chatScripts, /chat\/pending-send\.js/);
});

// ---------------------------------------------------------------------------
// The inline boot/entry script of page_scripts.html.
// ---------------------------------------------------------------------------

// The script body with its Jinja resolved: the gate is asserted above, the table literal is a fixture here.
function pageScriptSource() {
  const html = readPackageStatic('features', 'talk', 'page_scripts.html');
  const body = html.match(/<script>([\s\S]*)<\/script>/)[1];
  return body
      .replace(/\{%-?\s*if talk_enabled\(\)\s*-?%\}/, '')
      .replace(/\{%-?\s*endif\s*-?%\}/, '')
      .replace(/\{\{\s*talk_table\(\)\s*\|\s*tojson\s*\}\}/, JSON.stringify({code: 'en'}));
}

function fakeElement(id) {
  const classes = new Set();
  const listeners = new Map();
  const element = {
    id,
    hidden: false,
    disabled: false,
    checked: false,
    textContent: '',
    value: '',
    dataset: {},
    style: {},
    children: [],
    classList: {
      add: (...names) => names.forEach((name) => classes.add(name)),
      remove: (...names) => names.forEach((name) => classes.delete(name)),
      contains: (name) => classes.has(name),
      toggle: (name, force) => {
        const on = force === undefined ? !classes.has(name) : force;
        if (on) classes.add(name); else classes.delete(name);
      },
    },
    _classes: classes,
    addEventListener: (type, fn) => listeners.set(type, [...(listeners.get(type) || []), fn]),
    append: (...nodes) => nodes.forEach((node) => element.children.push(node)),
    appendChild: (node) => element.children.push(node),
    replaceChildren: () => { element.children.length = 0; },
    scrollIntoView: () => {},
    closest: () => null,
    _listeners: listeners,
    _fire: (type, event = {}) => (listeners.get(type) || []).forEach((fn) => fn(event)),
  };
  return element;
}

// A session-page DOM: every id the adapter reads exists, `tab-talk` starts hidden as the markup ships it.
function pageDom({missing = []} = {}) {
  const elements = new Map();
  const docListeners = new Map();
  const ids = [
    'tab-talk', 'talk-state', 'talk-log', 'talk-notice', 'talk-retry', 'talk-toggle', 'talk-start', 'talk-main',
    'talk-pending', 'talk-pending-text', 'talk-pending-who', 'talk-pending-rule', 'talk-mic-title', 'talk-mic-text',
    'talk-mic-status', 'talk-parked-title', 'talk-parked-status', 'talk-chief-name', 'talk-chief-text',
    'talk-chief-status', 'talk-parked', 'talk-title', 'talk-parked-note', 'talk-parked-label', 'talk-chief-label',
    'header-session-name',
  ];
  for (const id of ids) {
    if (missing.includes(id)) continue;
    const el = fakeElement(id);
    if (id === 'tab-talk') el._classes.add('hidden');
    elements.set(id, el);
  }
  const document = {
    visibilityState: 'visible',
    getElementById: (id) => elements.get(id) || null,
    createElement: (tag) => fakeElement(tag),
    addEventListener: (type, fn) => docListeners.set(type, [...(docListeners.get(type) || []), fn]),
    removeEventListener: (type, fn) => docListeners.set(type, (docListeners.get(type) || []).filter((f) => f !== fn)),
    _fire: (type, event = {}) => (docListeners.get(type) || []).forEach((fn) => fn(event)),
    _listeners: docListeners,
  };
  return {document, elements};
}

function memoryStorage(initial = {}) {
  const store = new Map(Object.entries(initial));
  return {
    store,
    getItem: (key) => (store.has(key) ? store.get(key) : null),
    setItem: (key, value) => store.set(key, String(value)),
    removeItem: (key) => store.delete(key),
  };
}

// Runs the inline script of page_scripts.html against a fresh page. `url` is the location's search+pathname form.
function loadPageScript({url = '/?session=s1', stored = {}, tabPanel = true} = {}) {
  const {document, elements} = pageDom({missing: tabPanel ? [] : ['tab-talk']});
  const localStorage = memoryStorage(stored);
  const historyCalls = [];
  const location = {href: `https://app.test${url}`, search: url.includes('?') ? url.slice(url.indexOf('?')) : '', pathname: '/'};
  const history = {
    state: null,
    replaceState: (state, title, next) => {
      historyCalls.push(next);
      location.href = new URL(next, location.href).href;
      const at = location.href.indexOf('?');
      location.search = at < 0 ? '' : location.href.slice(at);
    },
  };
  const styleLoads = [];
  const scriptLoads = [];
  const tabSwitches = [];
  const entries = [];
  const context = {
    console,
    URL,
    URLSearchParams,
    Promise,
    document,
    localStorage,
    location,
    history,
    loadPageStyles: (key, paths) => {
      styleLoads.push([key, paths]);
      return Promise.resolve();
    },
    loadPageScripts: (key, paths) => {
      scriptLoads.push([key, paths]);
      return Promise.resolve();
    },
    switchTab: (id) => tabSwitches.push(id),
    talkEnter: (source) => entries.push(source),
  };
  context.window = context;
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(pageScriptSource(), context, {filename: 'page_scripts.html'});
  return {context, document, elements, localStorage, location, historyCalls, styleLoads, scriptLoads, tabSwitches, entries};
}

async function fireBoot(page) {
  page.document._fire('DOMContentLoaded');
  await drain();
}

// ---------------------------------------------------------------------------
// The inline script: boot, entries, the stored chief and the loader.
// ---------------------------------------------------------------------------

test('talk=1 opens the tab at boot with its from source and loads the modules once', async () => {
  const page = loadPageScript({url: '/?session=s1&talk=1&from=home'});

  // The table literal is built inside the vm realm, so its prototype is not this realm's.
  assert.deepEqual(JSON.parse(JSON.stringify(page.context.TALK_TABLE)), {code: 'en'});
  await fireBoot(page);

  assert.equal(page.scriptLoads.length, 1);
  assert.equal(page.scriptLoads[0][0], 'talk');
  // The script list is a vm-realm array, so compare it through JSON.
  assert.deepEqual(JSON.parse(JSON.stringify(page.scriptLoads[0][1].map((p) => p.split('/').pop()))), TALK_SCRIPTS);
  assert.deepEqual(JSON.parse(JSON.stringify(page.styleLoads)), [['talk', ['/static/features/talk/talk.css']]]);
  assert.deepEqual(page.tabSwitches, ['talk']);
  assert.deepEqual(page.entries, ['home']);
});

test('without talk=1 the boot loads nothing', async () => {
  const page = loadPageScript({url: '/?session=s1'});
  await fireBoot(page);
  assert.equal(page.scriptLoads.length, 0);
  assert.equal(page.tabSwitches.length, 0);
});

test('the sidebar link click opens the tab in place; modified clicks keep the href', async () => {
  const page = loadPageScript({url: '/?session=s1'});
  const link = {closest: (sel) => (sel === '#sidebar-talk' ? {id: 'sidebar-talk'} : null)};
  const prevented = [];
  page.document._fire('click', {target: link, button: 0, preventDefault: () => prevented.push(true)});
  await drain();
  assert.deepEqual(prevented, [true]);
  assert.deepEqual(page.tabSwitches, ['talk']);
  assert.deepEqual(page.entries, ['sidebar']);

  const page2 = loadPageScript({url: '/?session=s1'});
  page2.document._fire('click', {target: link, button: 0, metaKey: true, preventDefault: () => {}});
  await drain();
  assert.equal(page2.scriptLoads.length, 0);
});

test('a click off the sidebar link does not open the tab', async () => {
  const page = loadPageScript({url: '/?session=s1'});
  page.document._fire('click', {target: {closest: () => null}, button: 0, preventDefault: () => {}});
  await drain();
  assert.equal(page.scriptLoads.length, 0);
});

test('the sidebar link on the welcome view keeps its href: no tab panel, so nothing opens in place', async () => {
  const page = loadPageScript({url: '/?session=', tabPanel: false});
  const link = {closest: (sel) => (sel === '#sidebar-talk' ? {id: 'sidebar-talk'} : null)};
  const prevented = [];
  page.document._fire('click', {target: link, button: 0, preventDefault: () => prevented.push(true)});
  await drain();
  assert.deepEqual(prevented, []);
  assert.equal(page.scriptLoads.length, 0);
});

test('the welcome view without the panel loads scripts but switches nowhere', async () => {
  const page = loadPageScript({url: '/?session=s1&talk=1', tabPanel: false});
  await fireBoot(page);
  assert.equal(page.scriptLoads.length, 1);
  assert.equal(page.tabSwitches.length, 0);
  assert.equal(page.entries.length, 0);
});

test('a shell boot with talk=1 fills the empty session from the stored chief', () => {
  const page = loadPageScript({
    url: '/?session=&talk=1&from=home',
    stored: {'charliebot-talk-chief': CHIEF},
  });
  const rewritten = new URL(page.historyCalls[0], 'https://app.test');
  assert.equal(rewritten.searchParams.get('session'), CHIEF);
  assert.equal(rewritten.searchParams.get('talk'), '1');
  assert.equal(rewritten.searchParams.get('from'), 'home');
});

test('a shell boot with no stored chief leaves the session empty', () => {
  const page = loadPageScript({url: '/?session=&talk=1'});
  assert.equal(page.historyCalls.length, 0);
});

test('a named session is never rewritten by the stored chief', () => {
  const page = loadPageScript({
    url: '/?session=other&talk=1',
    stored: {'charliebot-talk-chief': CHIEF},
  });
  assert.equal(page.historyCalls.length, 0);
});

// ---------------------------------------------------------------------------
// The adapter: tab registration, mode flag, entries, pause composition.
// ---------------------------------------------------------------------------

// The controller stub keeps the real one's mode rule: pause acts only while listening, resume only while paused,
// so the adapter's hide/show composition is what the assertions measure.
function fakeController() {
  const calls = [];
  const controller = {
    calls,
    proposal: null,
    mode: 'idle',
    async start(chief) { calls.push(['start', chief]); controller.mode = 'listening'; },
    stop() { calls.push(['stop']); controller.mode = 'idle'; },
    pause() {
      if (controller.mode !== 'listening') return;
      calls.push(['pause']);
      controller.mode = 'paused';
    },
    async resume() {
      if (controller.mode !== 'paused') return;
      calls.push(['resume']);
      controller.mode = 'listening';
    },
    tick() { calls.push(['tick']); },
    async retry() { calls.push(['retry']); },
    state() {
      return {mode: controller.mode, chief: CHIEF, proposal: controller.proposal, queued: 0, reading: null, connected: true};
    },
  };
  return controller;
}

// Loads the modules the adapter's load-time and entry paths touch: the screen text, the request helpers the session
// walk uses, the session walk itself and the adapter, with the page's own globals stubbed.
function loadAdapter({
  sessionId = CHIEF,
  url = '/?session=' + CHIEF,
  stored = {},
  visibility = 'visible',
  micState = 'granted',
  treeRows = [{id: CHIEF, name: 'Chief session', task_state: 'open', has_unread: false, child_count: 0}],
} = {}) {
  const {document, elements} = pageDom();
  document.visibilityState = visibility;
  const localStorage = memoryStorage(stored);
  const historyCalls = [];
  const location = {href: `https://app.test${url}`, search: url.includes('?') ? url.slice(url.indexOf('?')) : '', pathname: '/'};
  const history = {
    state: null,
    replaceState: (state, title, next) => {
      historyCalls.push(next);
      location.href = new URL(next, location.href).href;
      const at = location.href.indexOf('?');
      location.search = at < 0 ? '' : location.href.slice(at);
    },
  };
  const tabs = [];
  const controllers = [];
  const controllerDeps = [];
  const intervals = [];
  const fetches = [];
  const context = {
    console,
    URL,
    URLSearchParams,
    Promise,
    JSON,
    document,
    localStorage,
    location,
    history,
    performance: {now: () => 0},
    Date,
    setInterval: (fn, ms) => {
      intervals.push([fn, ms]);
      return intervals.length;
    },
    clearInterval: () => {},
    setTimeout: (fn) => 0,
    navigator: {
      mediaDevices: {},
      wakeLock: {request: () => Promise.resolve({release: () => Promise.resolve()})},
      permissions: {query: async () => ({state: micState})},
    },
    AudioContext: function AudioContext() {
      return {
        currentTime: 0,
        destination: {},
        createOscillator: () => ({frequency: {value: 0}, connect: () => ({connect: () => {}}), start: () => {}, stop: () => {}}),
        createGain: () => ({gain: {value: 0}, connect: () => ({})}),
      };
    },
    TALK_OUT_RATE: 24000,
    ACCESS_KEY_NAME: 'charliebot_access_key',
    SESSION_ID: sessionId,
    registerTab: (tab) => tabs.push(tab),
    fetch: async (path) => {
      fetches.push(path);
      if (String(path).startsWith('/api/sessions/tree')) {
        return json({items: treeRows, next_cursor: null});
      }
      throw new Error(`unexpected fetch ${path}`);
    },
    createTalkController: (deps) => {
      const controller = fakeController();
      controllers.push(controller);
      controllerDeps.push(deps);
      return controller;
    },
    talkMic: () => ({start: async () => {}, stop: () => {}}),
    talkPlayback: () => ({stop: () => {}, busy: () => false}),
    talkRelayUrl: () => 'wss://relay.test/talk',
    TALK_TABLE: {code: 'en'},
  };
  context.window = context;
  context.globalThis = context;
  vm.createContext(context);
  for (const name of ['talk-text.js', 'talk-api.js', 'talk-sessions.js', 'talk-page.js']) {
    vm.runInContext(readPackageStatic('features', 'talk', name), context, {filename: name});
  }
  return {context, document, elements, localStorage, location, historyCalls, tabs, controllers, controllerDeps, intervals, fetches};
}

function tabOf(adapter) {
  assert.equal(adapter.tabs.length, 1);
  return adapter.tabs[0];
}

function searchParams(adapter) {
  return new URL(adapter.location.href).searchParams;
}

// ---------------------------------------------------------------------------
// Registration and the start screen.
// ---------------------------------------------------------------------------

test('the adapter registers the talk tab that keeps the session and hides the chat', () => {
  const adapter = loadAdapter();
  const tab = tabOf(adapter);
  assert.equal(tab.id, 'talk');
  assert.equal(tab.showsChat, false);
  assert.equal(tab.fullScreenOnMobile, false);
  assert.equal(tab.keepOnSessionSwitch, true);
  assert.equal(typeof tab.onShow, 'function');
  assert.equal(typeof tab.onHide, 'function');
});

test('the start screen names the open session and fills the parked memory', async () => {
  const adapter = loadAdapter({stored: {'charliebot-talk-parked-confirmed': '1'}});
  tabOf(adapter).onShow();
  await drain();
  const el = adapter.elements;
  assert.equal(el.get('talk-title').textContent, 'Talk to the chief');
  assert.equal(el.get('talk-chief-name').textContent, CHIEF);
  assert.equal(el.get('talk-parked').checked, true);
  assert.equal(el.get('talk-toggle').textContent, 'Start talking');
  assert.equal(el.get('talk-toggle').disabled, false);
});

test('the setup cards fill their states: microphone permission, parked test and chief', async () => {
  const adapter = loadAdapter();
  tabOf(adapter).onShow();
  await drain();
  const el = adapter.elements;
  assert.equal(el.get('talk-mic-title').textContent, 'Microphone access');
  assert.equal(el.get('talk-mic-text').textContent.includes('microphone'), true);
  assert.equal(el.get('talk-mic-status').textContent, 'Allowed');
  assert.equal(el.get('talk-parked-title').textContent, 'Parked test');
  assert.equal(el.get('talk-parked-status').textContent, 'Required');
  assert.equal(el.get('talk-chief-text').textContent, 'Inherited from the session you are already in.');
  assert.equal(el.get('talk-chief-status').textContent, 'Current session');
  assert.equal(el.get('talk-pending-rule').textContent, 'Say yes to send. Anything else keeps it unsent.');

  // Checking the parked test flips its pill to the confirmed state.
  el.get('talk-parked').checked = true;
  el.get('talk-parked')._fire('change');
  assert.equal(el.get('talk-parked-status').textContent, 'Confirmed');
});

test('the microphone card reports the permission state honestly', async () => {
  for (const [micState, label] of [['granted', 'Allowed'], ['denied', 'Blocked'], ['prompt', 'Asked on start']]) {
    const adapter = loadAdapter({micState});
    await drain();
    assert.equal(adapter.elements.get('talk-mic-status').textContent, label, micState);
  }
});

test('with no session open the chief row asks for one and start is unavailable', () => {
  const adapter = loadAdapter({sessionId: null, url: '/?session='});
  const el = adapter.elements;
  assert.equal(el.get('talk-chief-name').textContent, 'Choose the chief session');
  assert.equal(el.get('talk-chief-status').textContent, 'No session');
  assert.equal(el.get('talk-chief-text').textContent, 'Open a session in the sidebar, then come back here.');
  assert.equal(el.get('talk-toggle').disabled, true);
});

// ---------------------------------------------------------------------------
// The mode flag and the hide/show composition.
// ---------------------------------------------------------------------------

test('showing the tab writes talk=1, hiding it removes the flag, and a session switch restores it', async () => {
  const adapter = loadAdapter({url: '/?session=' + CHIEF});
  const tab = tabOf(adapter);

  tab.onShow();
  assert.equal(searchParams(adapter).get('talk'), '1');
  assert.equal(adapter.elements.get('tab-talk')._classes.has('hidden'), false);

  // A session switch rewrites the address without the flag; the listener puts it back while the tab shows.
  adapter.location.href = 'https://app.test/?session=other';
  adapter.location.search = '?session=other';
  adapter.document._fire('charliebot:session-switched');
  assert.equal(searchParams(adapter).get('talk'), '1');

  tab.onHide();
  assert.equal(searchParams(adapter).get('talk'), null);
  assert.equal(adapter.elements.get('tab-talk')._classes.has('hidden'), true);
});

test('a session switch while another tab shows leaves the flag off', async () => {
  const adapter = loadAdapter({url: '/?session=' + CHIEF + '&talk=1'});
  const tab = tabOf(adapter);
  tab.onShow();
  tab.onHide();
  adapter.location.href = 'https://app.test/?session=other';
  adapter.location.search = '?session=other';
  adapter.document._fire('charliebot:session-switched');
  assert.equal(searchParams(adapter).get('talk'), null);
});

// ---------------------------------------------------------------------------
// Entries and the automatic start.
// ---------------------------------------------------------------------------

// The person taps the tab, which shows the start screen and reads the open session, then taps Start.
async function startViaToggle(adapter) {
  tabOf(adapter).onShow();
  await drain();
  adapter.elements.get('talk-parked').checked = true;
  adapter.elements.get('talk-toggle')._fire('click');
  await drain();
}

test('a start sends to the session open at that moment and holds it while the page browses on', async () => {
  const adapter = loadAdapter();
  await startViaToggle(adapter);
  assert.deepEqual(adapter.controllers[0].calls[0], ['start', CHIEF]);
  assert.equal(adapter.context.SESSION_ID, CHIEF);
  // The open session moves on; the running talk keeps its chief.
  adapter.context.SESSION_ID = 'session-other';
  assert.equal(adapter.controllers[0].calls.filter((c) => c[0] === 'start').length, 1);
});

test('a repeated entry while a talk runs builds no second controller', async () => {
  const adapter = loadAdapter();
  const tab = tabOf(adapter);
  tab.onShow();
  adapter.context.talkEnter('tab');
  await drain();
  await startViaToggle(adapter);
  adapter.context.talkEnter('sidebar');
  await drain();
  assert.equal(adapter.controllers.length, 1);
});

test('an entry gesture auto-starts only with the parked test and a granted microphone', async () => {
  const ready = loadAdapter({stored: {'charliebot-talk-parked-confirmed': '1'}});
  tabOf(ready).onShow();
  ready.context.talkEnter('tab');
  await drain();
  assert.equal(ready.controllers.length, 1);
  assert.deepEqual(ready.controllers[0].calls[0], ['start', CHIEF]);

  for (const [name, options] of [
    ['no parked memory', {stored: {}}],
    ['microphone not granted', {stored: {'charliebot-talk-parked-confirmed': '1'}, micState: 'prompt'}],
    ['an unknown source', {stored: {'charliebot-talk-parked-confirmed': '1'}, source: 'bogus'}],
  ]) {
    const adapter = loadAdapter(options);
    tabOf(adapter).onShow();
    adapter.context.talkEnter(options.source || 'tab');
    await drain();
    assert.equal(adapter.controllers.length, 0, name);
  }
});

test('an entry without a gesture does not auto-start', async () => {
  const adapter = loadAdapter({stored: {'charliebot-talk-parked-confirmed': '1'}});
  adapter.context.talkEnter(null);
  adapter.context.talkEnter('share');
  await drain();
  assert.equal(adapter.controllers.length, 0);
});

test('an auto-start that arrives before the session its URL names opens waits for that open', async () => {
  // The shell boot filled session= from the stored chief, and that open is still in flight.
  const adapter = loadAdapter({
    sessionId: null,
    url: '/?session=' + CHIEF,
    stored: {'charliebot-talk-parked-confirmed': '1'},
  });
  tabOf(adapter).onShow();
  adapter.context.talkEnter('home');
  await drain();
  assert.equal(adapter.controllers.length, 0);
  // The boot's open lands: the session id is set, then the rendered event fires.
  adapter.context.SESSION_ID = CHIEF;
  adapter.document._fire('charliebot:session-rendered');
  await drain();
  assert.equal(adapter.controllers.length, 1);
  assert.deepEqual(adapter.controllers[0].calls[0], ['start', CHIEF]);
});

test('an entry with no session named does not start when a session is picked later', async () => {
  const adapter = loadAdapter({
    sessionId: null,
    url: '/?session=',
    stored: {'charliebot-talk-parked-confirmed': '1'},
  });
  tabOf(adapter).onShow();
  adapter.context.talkEnter('sidebar');
  await drain();
  // The person picks a session in the sidebar: the open lands and both events fire. No gesture starts the talk.
  adapter.context.SESSION_ID = CHIEF;
  adapter.document._fire('charliebot:session-switched');
  adapter.document._fire('charliebot:session-rendered');
  await drain();
  assert.equal(adapter.controllers.length, 0);
});

test('a Chat tap during the auto-start wait keeps the microphone off: no controller starts on a hidden tab', async () => {
  const adapter = loadAdapter({stored: {'charliebot-talk-parked-confirmed': '1'}});
  const tab = tabOf(adapter);
  tab.onShow();
  adapter.context.talkEnter('tab');
  // The person taps Chat before the microphone permission check resolves: the tab hides with no controller yet.
  tab.onHide();
  await drain();
  assert.equal(adapter.controllers.length, 0);
});

test('a tab shown again during the auto-start wait still auto-starts the talk', async () => {
  const adapter = loadAdapter({stored: {'charliebot-talk-parked-confirmed': '1'}});
  const tab = tabOf(adapter);
  tab.onShow();
  adapter.context.talkEnter('tab');
  tab.onHide();
  tab.onShow();
  await drain();
  assert.equal(adapter.controllers.length, 1);
  assert.deepEqual(adapter.controllers[0].calls[0], ['start', CHIEF]);
});

test('the start gates show their notices on the start screen', async () => {
  const noSession = loadAdapter({sessionId: null, url: '/?session='});
  noSession.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.equal(noSession.elements.get('talk-notice').hidden, false);
  assert.match(noSession.elements.get('talk-notice').textContent, /chief session/);

  const noParked = loadAdapter();
  tabOf(noParked).onShow();
  await drain();
  noParked.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.match(noParked.elements.get('talk-notice').textContent, /parked test/);
  assert.equal(noParked.controllers.length, 0);
});

// ---------------------------------------------------------------------------
// Pause composition and the pending card.
// ---------------------------------------------------------------------------

test('hiding the tab pauses the controller; showing it resumes only on a visible page', async () => {
  const adapter = loadAdapter();
  const tab = tabOf(adapter);
  await startViaToggle(adapter);
  const controller = adapter.controllers[0];

  tab.onHide();
  assert.deepEqual(controller.calls.filter((c) => c[0] === 'pause'), [['pause']]);

  // Browser hidden while the tab is away: the visibility rule stays paused.
  adapter.document.visibilityState = 'hidden';
  adapter.document._fire('visibilitychange');
  adapter.document.visibilityState = 'visible';
  adapter.document._fire('visibilitychange');
  assert.equal(controller.calls.filter((c) => c[0] === 'resume').length, 0);

  // Back on the tab with the page visible: resume runs.
  tab.onShow();
  await drain();
  assert.deepEqual(controller.calls.filter((c) => c[0] === 'resume'), [['resume']]);
});

test('the browser visibility rule pauses and resumes only while the tab shows', async () => {
  const adapter = loadAdapter();
  const tab = tabOf(adapter);
  await startViaToggle(adapter);
  const controller = adapter.controllers[0];
  tab.onShow();

  adapter.document.visibilityState = 'hidden';
  adapter.document._fire('visibilitychange');
  assert.deepEqual(controller.calls.filter((c) => c[0] === 'pause').length, 1);

  adapter.document.visibilityState = 'visible';
  adapter.document._fire('visibilitychange');
  await drain();
  assert.deepEqual(controller.calls.filter((c) => c[0] === 'resume'), [['resume']]);
});

test('the pending card shows the waiting words and hides when the wait ends', async () => {
  const adapter = loadAdapter();
  await startViaToggle(adapter);
  const {ui} = adapter.controllerDeps[0];
  const controller = adapter.controllers[0];
  controller.proposal = {text: 'Move the meeting to Friday', requestId: 'r1'};

  ui.showState('Waiting for your yes', 'waiting');
  assert.equal(adapter.elements.get('talk-pending').hidden, false);
  assert.equal(adapter.elements.get('talk-pending-text').textContent, 'Move the meeting to Friday');

  ui.showState('Listening', 'listening');
  assert.equal(adapter.elements.get('talk-pending').hidden, true);
});

test('the stored chief is forgotten when the session tree no longer lists it', async () => {
  const dead = loadAdapter({
    stored: {'charliebot-talk-chief': 'session-dead'},
    treeRows: [{id: CHIEF, name: 'Chief session', task_state: 'open', has_unread: false, child_count: 0}],
  });
  tabOf(dead).onShow();
  await drain();
  assert.equal(dead.localStorage.getItem('charliebot-talk-chief'), null);

  const live = loadAdapter({
    stored: {'charliebot-talk-chief': CHIEF},
    treeRows: [{id: CHIEF, name: 'Chief session', task_state: 'open', has_unread: false, child_count: 0}],
  });
  tabOf(live).onShow();
  await drain();
  assert.equal(live.localStorage.getItem('charliebot-talk-chief'), CHIEF);
});

test('a session on screen that the tree does not list as open is no send target', async () => {
  const adapter = loadAdapter({
    sessionId: 'session-closed',
    url: '/?session=session-closed',
    stored: {'charliebot-talk-parked-confirmed': '1'},
  });
  tabOf(adapter).onShow();
  await drain();
  assert.equal(adapter.elements.get('talk-chief-name').textContent, 'Choose the chief session');
  assert.equal(adapter.elements.get('talk-toggle').disabled, true);

  adapter.elements.get('talk-parked').checked = true;
  adapter.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.equal(adapter.controllers.length, 0);
  assert.match(adapter.elements.get('talk-notice').textContent, /chief session/);

  adapter.context.talkEnter('tab');
  await drain();
  assert.equal(adapter.controllers.length, 0);
  assert.equal(adapter.localStorage.getItem('charliebot-talk-chief'), null);
});

test('a session switch under the start screen moves the chief to the session now open', async () => {
  const adapter = loadAdapter({
    treeRows: [
      {id: CHIEF, name: 'Chief session', task_state: 'open', has_unread: false, child_count: 0},
      {id: 'session-two', name: 'Second', task_state: 'open', has_unread: false, child_count: 0},
    ],
  });
  tabOf(adapter).onShow();
  await drain();
  adapter.context.SESSION_ID = 'session-two';
  adapter.document._fire('charliebot:session-switched');
  await drain();
  assert.equal(adapter.elements.get('talk-chief-name').textContent, 'session-two');
  adapter.elements.get('talk-parked').checked = true;
  adapter.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.deepEqual(adapter.controllers[0].calls[0], ['start', 'session-two']);
});

test('the welcome reset ends a running talk: the microphone stops with its surface', async () => {
  const adapter = loadAdapter();
  await startViaToggle(adapter);
  const controller = adapter.controllers[0];
  adapter.context.SESSION_ID = null;
  adapter.document._fire('charliebot:active-session-changed');
  assert.deepEqual(controller.calls.filter((c) => c[0] === 'stop'), [['stop']]);

  // The page is back on the welcome view: a return to the visible page does not restart the talk.
  adapter.document._fire('visibilitychange');
  await drain();
  assert.equal(controller.calls.filter((c) => c[0] === 'resume').length, 0);
  assert.equal(adapter.controllers.length, 1);
});
