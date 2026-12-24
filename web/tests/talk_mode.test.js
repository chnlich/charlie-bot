// ---------------------------------------------------------------------------
// The Talk tab on the session page: the registration shape, the `talk=1` mode flag, the configured default session's
// cold entry, the entry gestures and the automatic start, the hide/show pause composition, and the start screen's
// chief row. The page part's inline script is checked for the boot rewrite, the loader list and the configuration
// gate; the adapter runs against a recording controller, since talk_page.test.js owns the controller's own contract.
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
  'talk-readback.js',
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

test('the page sets window.TALK_TABLE and window.TALK_SESSION once and loads no pending-send copy', () => {
  const scripts = readPackageStatic('features', 'talk', 'page_scripts.html');
  assert.equal(scripts.match(/window\.TALK_TABLE\s*=/g).length, 1);
  assert.equal(scripts.match(/window\.TALK_SESSION\s*=/g).length, 1);
  assert.doesNotMatch(scripts, /pending-send/);
  // The session page already carries pending-send.js; a second copy would redeclare its consts.
  const chatScripts = fs.readFileSync(path.join(WEB, 'templates', 'partials', 'chat_scripts.html'), 'utf8');
  assert.match(chatScripts, /chat\/pending-send\.js/);
});

// ---------------------------------------------------------------------------
// The tab button part: the tap entry and the audio unlock's one owner.
// ---------------------------------------------------------------------------

test('the button calls talkTabTap and the audio unlock is defined once, beside the button', () => {
  const buttons = readPackageStatic('features', 'talk', 'page_tab_buttons.html');
  assert.match(buttons, /onclick="talkTabTap\('tab'\)"/);
  assert.match(buttons, /globalThis\.talkTabTap = function/);
  assert.match(buttons, /globalThis\.unlockTalkAudio = function/);
  // The handler's script runs before the button is parsed, so no painted button lacks it.
  assert.ok(buttons.indexOf('<script>') < buttons.indexOf('id="btn-talk"'),
    'the tap handler is defined before the button element');
  const scripts = readPackageStatic('features', 'talk', 'page_scripts.html');
  const body = scripts.match(/<script>([\s\S]*)<\/script>/)[1];
  assert.doesNotMatch(body, /function unlockTalkAudio/);
  assert.match(body, /unlockTalkAudio\(\)/);
});

// Runs the early script of page_tab_buttons.html against a small DOM: the button, the Chat button and the tab row
// the delegated listener sits on. `readyState` is the document's at run time; `tap` fires a click on a tab button.
function loadButtonsScript({readyState = 'loading'} = {}) {
  const html = readPackageStatic('features', 'talk', 'page_tab_buttons.html');
  const body = html.match(/<script>([\s\S]*)<\/script>/)[1];
  const button = fakeElement('btn-talk');
  button._classes.add('tab-btn', 'text-slate-400');
  const chat = fakeElement('btn-chat');
  chat._classes.add('tab-btn', 'bg-blue-600/20', 'text-blue-300');
  const tabButtons = fakeElement('tab-buttons');
  const elements = new Map([['btn-talk', button], ['btn-chat', chat], ['tab-buttons', tabButtons]]);
  const document = {
    readyState,
    getElementById: (id) => elements.get(id) || null,
  };
  const opened = [];
  const audio = [];
  class FakeAudioContext {
    constructor() {
      this.state = 'suspended';
      audio.push(this);
    }

    resume() {
      this.state = 'running';
      return Promise.resolve();
    }
  }
  const context = {
    console,
    Promise,
    document,
    AudioContext: FakeAudioContext,
    Element: Object,
    openTalkTab: (source) => opened.push(source),
  };
  context.window = context;
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(body, context, {filename: 'page_tab_buttons.html'});
  const tap = (el) => {
    el.closest = (sel) => (sel === 'button.tab-btn' ? el : null);
    tabButtons._fire('click', {target: el});
  };
  return {context, button, chat, opened, audio, tap};
}

test('a tap while the document parses keeps the entry, marks the button and unlocks the audio in the tap', () => {
  const page = loadButtonsScript();

  page.context.talkTabTap('tab');

  assert.equal(page.context.talkKeptTap.source, 'tab');
  assert.equal(page.context.talkEntryCancelled, false);
  assert.equal(page.opened.length, 0);
  assert.ok(page.button._classes.has('bg-blue-600/20'));
  assert.ok(page.button._classes.has('text-blue-300'));
  assert.ok(!page.button._classes.has('text-slate-400'));
  assert.equal(page.audio.length, 1);
  assert.equal(page.audio[0].state, 'running');
});

test('a tap after the document is ready opens directly and marks nothing', () => {
  const page = loadButtonsScript({readyState: 'interactive'});

  page.context.talkTabTap('tab');

  assert.deepEqual(page.opened, ['tab']);
  assert.equal(page.context.talkKeptTap, undefined);
  assert.ok(!page.button._classes.has('bg-blue-600/20'));
});

test('a tap on another tab while the entry waits cancels it and drops the taken style', () => {
  const page = loadButtonsScript();
  page.context.talkTabTap('tab');

  page.tap(page.chat);

  assert.equal(page.context.talkEntryCancelled, true);
  assert.ok(!page.button._classes.has('bg-blue-600/20'));
  assert.ok(page.button._classes.has('text-slate-400'));
});

test('a tap on another tab with no entry pending changes nothing', () => {
  const page = loadButtonsScript();

  page.tap(page.chat);

  assert.equal(page.context.talkEntryCancelled, undefined);
  assert.equal(page.context.talkEntryFlying, undefined);
});

test('a tap on the Talk button itself never cancels the entry', () => {
  const page = loadButtonsScript();
  page.context.talkTabTap('tab');

  page.tap(page.button);

  assert.equal(page.context.talkEntryCancelled, false);
});

test('a kept entry in flight also yields to a tap on another tab', () => {
  const page = loadButtonsScript({readyState: 'interactive'});
  page.context.talkEntryFlying = true;

  page.tap(page.chat);

  assert.equal(page.context.talkEntryCancelled, true);
});

test('a new Talk tap after a cancel re-arms the kept entry', () => {
  const page = loadButtonsScript();
  page.context.talkTabTap('tab');
  page.tap(page.chat);

  page.context.talkTabTap('tab');

  assert.equal(page.context.talkKeptTap.source, 'tab');
  assert.equal(page.context.talkEntryCancelled, false);
  assert.ok(page.button._classes.has('bg-blue-600/20'));
});

// ---------------------------------------------------------------------------
// The inline boot/entry script of page_scripts.html.
// ---------------------------------------------------------------------------

// The script body with its Jinja resolved: the gate is asserted above, the table and session literals are fixtures.
function pageScriptSource() {
  const html = readPackageStatic('features', 'talk', 'page_scripts.html');
  const body = html.match(/<script>([\s\S]*)<\/script>/)[1];
  return body
      // Without a voice.talk.trial block the trial's lines are not served.
      .replace(/\{%-?\s*if talk_trial\(\)\s*-?%\}[\s\S]*?\{%-?\s*endif\s*-?%\}/g, '')
      .replace(/\{%-?\s*if talk_enabled\(\)\s*-?%\}/, '')
      .replace(/\{%-?\s*endif\s*-?%\}/, '')
      .replace(/\{\{\s*talk_table\(\)\s*\|\s*tojson\s*\}\}/, JSON.stringify({code: 'en'}))
      .replace(/\{\{\s*talk_session\(\)\s*\|\s*tojson\s*\}\}/, JSON.stringify(CHIEF));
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
    'talk-mic-status', 'talk-chief-name', 'talk-chief-text', 'talk-chief-status',
    'talk-title', 'talk-parked-note', 'talk-chief-label', 'header-session-name',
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
// `scriptGate`, when given, is the promise loadPageScripts answers with, so a test can hold the entry's module
// load and act while it is in flight.
function loadPageScript({url = '/?session=s1', stored = {}, tabPanel = true, scriptGate = null} = {}) {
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
  const unlocks = [];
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
      return scriptGate ? scriptGate.promise : Promise.resolve();
    },
    switchTab: (id) => tabSwitches.push(id),
    talkEnter: (source) => entries.push(source),
    // The entry's audio unlock lives beside the button (page_tab_buttons.html); this page's script only calls it.
    unlockTalkAudio: () => unlocks.push(1),
  };
  context.window = context;
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(pageScriptSource(), context, {filename: 'page_scripts.html'});
  return {context, document, elements, localStorage, location, historyCalls, styleLoads, scriptLoads, tabSwitches, entries, unlocks};
}

async function fireBoot(page) {
  page.document._fire('DOMContentLoaded');
  await drain();
}

// ---------------------------------------------------------------------------
// The inline script: boot, entries and the configured default session.
// ---------------------------------------------------------------------------

test('talk=1 opens the tab at boot with its from source and loads the modules once', async () => {
  const page = loadPageScript({url: '/?session=s1&talk=1&from=tab'});

  // The table literal is built inside the vm realm, so its prototype is not this realm's.
  assert.deepEqual(JSON.parse(JSON.stringify(page.context.TALK_TABLE)), {code: 'en'});
  await fireBoot(page);

  assert.equal(page.scriptLoads.length, 1);
  assert.equal(page.scriptLoads[0][0], 'talk');
  // The script list is a vm-realm array, so compare it through JSON.
  assert.deepEqual(JSON.parse(JSON.stringify(page.scriptLoads[0][1].map((p) => p.split('/').pop()))), TALK_SCRIPTS);
  assert.deepEqual(JSON.parse(JSON.stringify(page.styleLoads)), [['talk', ['/static/features/talk/talk.css']]]);
  assert.deepEqual(page.tabSwitches, ['talk']);
  assert.deepEqual(page.entries, ['tab']);
});

test('without talk=1 the boot loads nothing', async () => {
  const page = loadPageScript({url: '/?session=s1'});
  await fireBoot(page);
  assert.equal(page.scriptLoads.length, 0);
  assert.equal(page.tabSwitches.length, 0);
});

test("the header tab's tap opens the tab in place with the tab source", async () => {
  const page = loadPageScript({url: '/?session=s1'});
  page.context.openTalkTab('tab');
  await drain();
  assert.deepEqual(page.tabSwitches, ['talk']);
  assert.deepEqual(page.entries, ['tab']);
});

test('the welcome view without the panel loads scripts but switches nowhere', async () => {
  const page = loadPageScript({url: '/?session=s1&talk=1', tabPanel: false});
  await fireBoot(page);
  assert.equal(page.scriptLoads.length, 1);
  assert.equal(page.tabSwitches.length, 0);
  assert.equal(page.entries.length, 0);
});

test('a shell boot with talk=1 fills the empty session from the configured default, not browser storage', () => {
  const page = loadPageScript({
    url: '/?session=&talk=1&from=tab',
    stored: {'charliebot-talk-chief': 'session-stored-chief'},
  });
  const rewritten = new URL(page.historyCalls[0], 'https://app.test');
  assert.equal(rewritten.searchParams.get('session'), CHIEF);
  assert.equal(rewritten.searchParams.get('talk'), '1');
  assert.equal(rewritten.searchParams.get('from'), 'tab');
  // The stored value is never read as a target: it stays untouched in storage.
  assert.equal(page.localStorage.getItem('charliebot-talk-chief'), 'session-stored-chief');
});

test('a shell boot with talk=1 fills the empty session even with nothing stored', () => {
  const page = loadPageScript({url: '/?session=&talk=1'});
  const rewritten = new URL(page.historyCalls[0], 'https://app.test');
  assert.equal(rewritten.searchParams.get('session'), CHIEF);
});

test('a named session is never rewritten', () => {
  const page = loadPageScript({url: '/?session=other&talk=1'});
  assert.equal(page.historyCalls.length, 0);
});

test('a shell boot without talk=1 leaves the session empty', () => {
  const page = loadPageScript({url: '/?session='});
  assert.equal(page.historyCalls.length, 0);
});

// A tap kept while the document parsed fires at the boot through the same opener a later tap calls.
test('a kept early tap opens the tab at boot with its source and clears the kept entry', async () => {
  const page = loadPageScript({url: '/?session=s1'});
  page.context.talkKeptTap = {source: 'tab'};

  await fireBoot(page);

  assert.equal(page.scriptLoads.length, 1);
  assert.deepEqual(page.tabSwitches, ['talk']);
  assert.deepEqual(page.entries, ['tab']);
  assert.equal(page.unlocks.length, 1);
  assert.equal(page.context.talkKeptTap, null);
  assert.equal(page.context.talkEntryFlying, false);
  assert.equal(page.context.talkEntryCancelled, false);
});

test('a kept tap cancelled by a later tab pick never opens', async () => {
  const page = loadPageScript({url: '/?session=s1'});
  page.context.talkKeptTap = {source: 'tab'};
  page.context.talkEntryCancelled = true;

  await fireBoot(page);

  assert.equal(page.scriptLoads.length, 0);
  assert.equal(page.tabSwitches.length, 0);
  assert.equal(page.entries.length, 0);
  assert.equal(page.context.talkKeptTap, null);
  assert.equal(page.context.talkEntryCancelled, false);
});

// While the kept entry's modules load, a tap on another tab cancels the landing: the entry ends before the switch.
test('a tab picked while the kept entry loads leaves the switch and the microphone alone', async () => {
  let releaseScripts;
  const gate = {promise: new Promise((resolve) => { releaseScripts = resolve; })};
  const page = loadPageScript({url: '/?session=s1', scriptGate: gate});
  page.context.talkKeptTap = {source: 'tab'};

  page.document._fire('DOMContentLoaded');
  await drain();
  assert.equal(page.scriptLoads.length, 1);
  assert.equal(page.context.talkEntryFlying, true);

  page.context.talkEntryCancelled = true;
  releaseScripts();
  await drain();

  assert.equal(page.tabSwitches.length, 0);
  assert.equal(page.entries.length, 0);
  assert.equal(page.context.talkEntryFlying, false);
  assert.equal(page.context.talkEntryCancelled, false);
});

// ---------------------------------------------------------------------------
// The adapter: tab registration, mode flag, entries, pause composition.
// ---------------------------------------------------------------------------

// The controller stub keeps the real one's mode rule: pause acts only while listening, resume only while paused,
// so the adapter's hide/show composition is what the assertions measure. `startResult` is the microphone's answer:
// true once listening, false when it refused, and a function for a start the test releases itself. A pause or an
// end during the wait answers null, as the real controller does.
function fakeController(startResult = true) {
  const calls = [];
  const controller = {
    calls,
    proposal: null,
    mode: 'idle',
    async start(chief) {
      calls.push(['start', chief]);
      controller.mode = 'listening';
      const result = typeof startResult === 'function' ? await startResult() : startResult;
      if (controller.mode !== 'listening') return null;
      controller.mode = result === true ? 'listening' : 'idle';
      return result === true;
    },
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

// Loads the modules the adapter's load-time and entry paths touch: the screen text, the session walk the controller
// keeps for reply polling, and the adapter, with the page's own globals stubbed. `talkSession` is the server's
// configured default; `displayed` is what composerTargetSession reports as the session on screen.
function loadAdapter({
  sessionId = CHIEF,
  sessionName = 'Chief session',
  url = '/?session=' + CHIEF,
  stored = {},
  visibility = 'visible',
  micState = 'granted',
  talkSession = CHIEF,
  startResult = true,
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
  const switches = [];
  const switchesPending = [];
  const opens = [];
  const opensPending = [];
  const displayed = {id: sessionId, name: sessionName};
  // An open of `id` that settles when the test lands it or fails it (the page stays on the session it had). A landing
  // and a failure fire the events session-open.js fires for them.
  const settledOpen = (id, started, pending) => new Promise((resolve) => {
    started.push(id);
    pending.push({
      land: () => {
        context.SESSION_ID = id;
        document._fire('charliebot:active-session-changed');
        document._fire('charliebot:session-switched');
        resolve();
      },
      fail: () => {
        document._fire('charliebot:session-open-failed', {detail: {sessionId: id}});
        resolve();
      },
    });
  });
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
        resume: () => Promise.resolve(),
        createOscillator: () => ({frequency: {value: 0}, connect: () => ({connect: () => {}}), start: () => {}, stop: () => {}}),
        createGain: () => ({gain: {value: 0}, connect: () => ({})}),
      };
    },
    TALK_OUT_RATE: 24000,
    ACCESS_KEY_NAME: 'charliebot_access_key',
    SESSION_ID: sessionId,
    TALK_SESSION: talkSession,
    // The page's switch takes the welcome view's route when no session is open: as session-open.js does, it navigates
    // to the session's URL and opens nothing in place, so the talk mode in the address is lost.
    switchSession: (id) => {
      if (!context.SESSION_ID) {
        location.href = '/?session=' + id;
        return undefined;
      }
      return settledOpen(id, switches, switchesPending);
    },
    // The open the shell's boot and a talk entry use when no session is open: it lands in place.
    openSession: (id) => settledOpen(id, opens, opensPending),
    composerTargetSession: () => displayed,
    registerTab: (tab) => tabs.push(tab),
    fetch: async (path) => {
      throw new Error(`unexpected fetch ${path}`);
    },
    createTalkController: (deps) => {
      const controller = fakeController(startResult);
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
  return {
    context, document, elements, localStorage, location, historyCalls, tabs, controllers, controllerDeps,
    intervals, switches, switchesPending, opens, opensPending, displayed,
  };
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

test('the start screen names the configured session', async () => {
  const adapter = loadAdapter();
  tabOf(adapter).onShow();
  await drain();
  const el = adapter.elements;
  assert.equal(el.get('talk-title').textContent, 'Talk to the chief');
  assert.equal(el.get('talk-chief-name').textContent, 'Chief session');
  assert.equal(el.get('talk-toggle').textContent, 'Start talking');
  assert.equal(el.get('talk-toggle').disabled, false);
});

test('the chief row falls back to the configured id while its name is not on screen', async () => {
  const adapter = loadAdapter({sessionName: null});
  tabOf(adapter).onShow();
  await drain();
  assert.equal(adapter.elements.get('talk-chief-name').textContent, CHIEF);
});

test('the setup cards fill their states: microphone permission and chief', async () => {
  const adapter = loadAdapter();
  tabOf(adapter).onShow();
  await drain();
  const el = adapter.elements;
  assert.equal(el.get('talk-mic-title').textContent, 'Microphone access');
  assert.equal(el.get('talk-mic-text').textContent.includes('microphone'), true);
  assert.equal(el.get('talk-mic-status').textContent, 'Allowed');
  assert.equal(el.get('talk-chief-text').textContent, 'The server\'s default session.');
  assert.equal(el.get('talk-chief-status').textContent, 'Default session');
  assert.equal(el.get('talk-pending-rule').textContent, 'Say yes to send. Anything else keeps it unsent.');
});

test('the microphone card reports the permission state honestly', async () => {
  for (const [micState, label] of [['granted', 'Allowed'], ['denied', 'Blocked'], ['prompt', 'Asked on start']]) {
    const adapter = loadAdapter({micState});
    await drain();
    assert.equal(adapter.elements.get('talk-mic-status').textContent, label, micState);
  }
});

test('with no session open the chief row still names the configured session', () => {
  const adapter = loadAdapter({sessionId: null, sessionName: null, url: '/?session='});
  const el = adapter.elements;
  assert.equal(el.get('talk-chief-name').textContent, CHIEF);
  assert.equal(el.get('talk-chief-status').textContent, 'Default session');
  assert.equal(el.get('talk-toggle').disabled, false);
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

test("the trial's screen ends today's talk that a session switch carried onto its session", async () => {
  const adapter = loadAdapter();
  const stage = {hidden: false};
  for (const id of ['talk-trial', 'talk-trial-state', 'talk-trial-hint', 'talk-trial-log', 'talk-trial-notice',
    'talk-trial-toggle', 'talk-trial-parked']) {
    adapter.elements.set(id, adapter.document.createElement('div'));
  }
  adapter.elements.get('talk-trial').previousElementSibling = stage;
  adapter.context.TALK_TRIAL_SESSION = 'session-trial';
  adapter.context.loadPageStyles = async () => {};
  vm.runInContext(readPackageStatic('features', 'talk', 'talk-trial-page.js'), adapter.context);
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  await drain();
  assert.equal(adapter.controllers[0].mode, 'listening');

  adapter.context.SESSION_ID = 'session-trial';
  adapter.document._fire('charliebot:session-switched');
  assert.equal(stage.hidden, true);
  assert.equal(adapter.controllers[0].mode, 'idle');
});

// ---------------------------------------------------------------------------
// Entries and the automatic start.
// ---------------------------------------------------------------------------

// The person taps the tab, which shows the start screen and reads the open session, then taps Start.
async function startViaToggle(adapter) {
  tabOf(adapter).onShow();
  await drain();
  adapter.elements.get('talk-toggle')._fire('click');
  await drain();
}

test('a start sends to the configured session and holds it while the page browses on', async () => {
  const adapter = loadAdapter({sessionId: 'session-other', sessionName: 'Other', url: '/?session=session-other'});
  await startViaToggle(adapter);
  assert.deepEqual(adapter.controllers[0].calls[0], ['start', CHIEF]);
  // The open session moves on; the running talk keeps its chief.
  adapter.context.SESSION_ID = 'session-third';
  assert.equal(adapter.controllers[0].calls.filter((c) => c[0] === 'start').length, 1);
});

test('a repeated entry while a talk runs builds no second controller and opens nothing', async () => {
  const adapter = loadAdapter();
  const tab = tabOf(adapter);
  tab.onShow();
  adapter.context.talkEnter('tab');
  await drain();
  assert.equal(adapter.controllers.length, 1, 'the entry started the talk');
  adapter.context.talkEnter('tab');
  await drain();
  assert.equal(adapter.controllers.length, 1);
  assert.deepEqual(adapter.switches, []);
});

test('an entry from another session opens the configured session before the talk can start', async () => {
  const adapter = loadAdapter({
    sessionId: 'session-other',
    sessionName: 'Other session',
    url: '/?session=session-other',
  });
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  await drain();
  // The entry opened the configured session through the page's own path; nothing started before it landed.
  assert.deepEqual(adapter.switches, [CHIEF]);
  assert.equal(adapter.controllers.length, 0);
  // The open lands: the session id is set, the switched event fires, and the switch settles.
  adapter.displayed.id = CHIEF;
  adapter.displayed.name = 'Chief session';
  adapter.switchesPending[0].land();
  await drain();
  assert.equal(adapter.controllers.length, 1);
  assert.deepEqual(adapter.controllers[0].calls[0], ['start', CHIEF]);
  assert.equal(adapter.elements.get('talk-chief-name').textContent, 'Chief session');
});

test('a repeated entry while the configured open is in flight stacks no second switch', async () => {
  const adapter = loadAdapter({
    sessionId: 'session-other',
    url: '/?session=session-other',
  });
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  adapter.context.talkEnter('tab');
  await drain();
  assert.deepEqual(adapter.switches, [CHIEF]);
  adapter.switchesPending[0].land();
  await drain();
  assert.equal(adapter.controllers.length, 1);
});

test('an entry whose open fails starts no talk when the person opens the configured session later', async () => {
  const adapter = loadAdapter({
    sessionId: 'session-other',
    sessionName: 'Other session',
    url: '/?session=session-other',
  });
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  await drain();
  // The open fails: the switch settles with the page still on the other session.
  adapter.switchesPending[0].fail();
  await drain();
  assert.equal(adapter.controllers.length, 0);
  // A later pick of the configured session is not an entry gesture: the start screen waits for the person.
  adapter.displayed.id = CHIEF;
  adapter.displayed.name = 'Chief session';
  adapter.context.SESSION_ID = CHIEF;
  adapter.document._fire('charliebot:session-switched');
  await drain();
  assert.equal(adapter.controllers.length, 0);
});

// Whether the start screen shows a notice line: the gate tests name the state, not the copy.
function noticeShown(adapter) {
  const notice = adapter.elements.get('talk-notice');
  return !notice.hidden && notice.textContent !== '';
}

test('a failed open of the configured session refuses Start: no controller, the notice shows', async () => {
  const adapter = loadAdapter({
    sessionId: 'session-other',
    sessionName: 'Other session',
    url: '/?session=session-other',
  });
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  await drain();
  adapter.switchesPending[0].fail();
  await drain();
  assert.equal(noticeShown(adapter), true);
  // The person's own Start is refused rather than sent to the session whose open is known to have failed.
  adapter.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.equal(adapter.controllers.length, 0);
});

test('a configured session whose paint throws refuses the entry and Start; its later paint clears the refusal', async () => {
  const adapter = loadAdapter({
    sessionId: 'session-other',
    sessionName: 'Other session',
    url: '/?session=session-other',
  });
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  await drain();
  // The page has the configured session open when its paint throws: the switch settles with SESSION_ID set, and the
  // page reports the failed open.
  adapter.context.SESSION_ID = CHIEF;
  adapter.switchesPending[0].fail();
  await drain();
  assert.equal(adapter.controllers.length, 0, 'the entry starts no talk on a session whose paint failed');
  assert.equal(noticeShown(adapter), true);
  // The retry's paint lands the session: the refusal ends and Start sends to it.
  adapter.document._fire('charliebot:session-rendered', {detail: {sessionId: CHIEF}});
  await drain();
  assert.equal(noticeShown(adapter), false);
  adapter.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.deepEqual(adapter.controllers[0].calls[0], ['start', CHIEF]);
});

test('a configured session that opens after a failure clears the refusal and Start sends to it', async () => {
  const adapter = loadAdapter({sessionId: 'session-other', sessionName: 'Other session', url: '/?session=session-other'});
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  await drain();
  adapter.switchesPending[0].fail();
  await drain();
  adapter.context.talkEnter('tab');
  await drain();
  adapter.switchesPending[1].land();
  await drain();
  assert.equal(noticeShown(adapter), false);
  adapter.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.deepEqual(adapter.controllers[0].calls[0], ['start', CHIEF]);
});

test('a failed open of another session leaves the configured session startable', async () => {
  const adapter = loadAdapter();
  tabOf(adapter).onShow();
  await drain();
  adapter.document._fire('charliebot:session-open-failed', {detail: {sessionId: 'session-other'}});
  await drain();
  assert.equal(noticeShown(adapter), false);
  adapter.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.deepEqual(adapter.controllers[0].calls[0], ['start', CHIEF]);
});

test('an entry on the shell navigates to the configured session before any start', async () => {
  const adapter = loadAdapter({
    sessionId: null,
    sessionName: null,
    url: '/?session=',
  });
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  await drain();
  const target = new URL(adapter.location.href, 'https://app.test');
  assert.equal(target.searchParams.get('session'), CHIEF);
  assert.equal(target.searchParams.get('talk'), '1');
  assert.equal(target.searchParams.get('from'), 'tab');
  assert.equal(adapter.switches.length, 0);
  assert.equal(adapter.opens.length, 0);
  assert.equal(adapter.controllers.length, 0);
});

test('an entry gesture auto-starts the talk with no further tap, whether the microphone is granted or undecided', async () => {
  for (const micState of ['granted', 'prompt']) {
    const adapter = loadAdapter({micState});
    tabOf(adapter).onShow();
    adapter.context.talkEnter('tab');
    await drain();
    assert.equal(adapter.controllers.length, 1, micState);
    assert.deepEqual(adapter.controllers[0].calls[0], ['start', CHIEF], micState);
  }

  // A source that is no entry gesture opens the session but waits for the person.
  const adapter = loadAdapter();
  tabOf(adapter).onShow();
  adapter.context.talkEnter('bogus');
  await drain();
  assert.equal(adapter.controllers.length, 0);
});

test('an entry with a denied microphone starts nothing: the notice and the one button wait on the start screen', async () => {
  const adapter = loadAdapter({micState: 'denied'});
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  await drain();
  assert.equal(adapter.controllers.length, 0);
  assert.equal(noticeShown(adapter), true);
  assert.equal(adapter.elements.get('talk-toggle').textContent, 'Start talking');
  // The same button stays live: the press starts the talk, and the microphone's own refusal would land it back.
  adapter.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.equal(adapter.controllers.length, 1);
});

test('a refused microphone prompt leaves no running talk: the start screen takes the one button back', async () => {
  const adapter = loadAdapter({startResult: false});
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  await drain();
  assert.equal(adapter.controllers.length, 1);
  assert.deepEqual(adapter.controllers[0].calls.map((c) => c[0]), ['start', 'stop']);
  const el = adapter.elements;
  assert.equal(el.get('talk-main').hidden, true);
  assert.equal(el.get('talk-start').hidden, false);
  assert.equal(el.get('talk-toggle').textContent, 'Start talking');
  // And the page does not start again by itself.
  await drain();
  assert.equal(adapter.controllers.length, 1);
});

test('ending a talk leaves the page idle: it does not restart by itself', async () => {
  const adapter = loadAdapter();
  await startViaToggle(adapter);
  assert.equal(adapter.controllers.length, 1);
  adapter.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.deepEqual(adapter.controllers[0].calls.map((c) => c[0]), ['start', 'stop']);
  assert.equal(adapter.controllers.length, 1);
  assert.equal(adapter.elements.get('talk-toggle').textContent, 'Start talking');
});

test('a double entry tap starts one talk', async () => {
  const adapter = loadAdapter();
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  adapter.context.talkEnter('tab');
  await drain();
  assert.equal(adapter.controllers.length, 1);
  assert.deepEqual(adapter.controllers[0].calls.filter((c) => c[0] === 'start'), [['start', CHIEF]]);
});

test('a Chat tap during the microphone wait keeps the microphone off', async () => {
  let release;
  const gate = new Promise((resolve) => { release = resolve; });
  const adapter = loadAdapter({startResult: () => gate});
  const tab = tabOf(adapter);
  tab.onShow();
  adapter.context.talkEnter('tab');
  await drain();
  assert.equal(adapter.controllers.length, 1, 'the start reached the microphone wait');
  // The person taps Chat while the microphone's answer is pending: the tab hides and the controller pauses.
  tab.onHide();
  release(true);
  await drain();
  assert.deepEqual(adapter.controllers[0].calls.map((c) => c[0]), ['start', 'pause']);
  assert.equal(adapter.controllers[0].mode, 'paused');
});

test('an entry without a gesture opens the configured session but does not auto-start', async () => {
  const adapter = loadAdapter({
    sessionId: 'session-other',
    url: '/?session=session-other',
  });
  // `sidebar` and `home` arrive on addresses people already hold.
  for (const source of [null, 'share', 'sidebar', 'home']) adapter.context.talkEnter(source);
  await drain();
  assert.deepEqual(adapter.switches, [CHIEF]);
  assert.equal(adapter.controllers.length, 0);
});

test('an auto-start on a shell whose URL names the configured session opens it, then starts', async () => {
  // The shell boot filled session= from the configured default and its open is still in flight, so no session is open
  // yet: the entry takes that open with openSession, which lands in place. The welcome view's switch would navigate
  // away and drop the talk mode.
  const adapter = loadAdapter({
    sessionId: null,
    sessionName: null,
    url: '/?session=' + CHIEF,
  });
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  await drain();
  assert.deepEqual(adapter.opens, [CHIEF]);
  assert.deepEqual(adapter.switches, []);
  // No navigation: the talk mode flag the tab wrote is still in the address.
  assert.equal(searchParams(adapter).get('talk'), '1');
  assert.equal(adapter.controllers.length, 0);
  // The open lands: the session id is set, then the switched event fires.
  adapter.opensPending[0].land();
  await drain();
  assert.equal(adapter.controllers.length, 1);
  assert.deepEqual(adapter.controllers[0].calls[0], ['start', CHIEF]);
});

test('a failed open on a shell leaves no wait: a later pick of the configured session starts no talk', async () => {
  const adapter = loadAdapter({
    sessionId: null,
    sessionName: null,
    url: '/?session=' + CHIEF,
  });
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  await drain();
  adapter.opensPending[0].fail();
  await drain();
  assert.equal(adapter.controllers.length, 0);
  assert.equal(noticeShown(adapter), true);
  adapter.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.equal(adapter.controllers.length, 0);
  // The Talk tab stays shown through a session switch; the person opens the configured session later.
  adapter.displayed.id = CHIEF;
  adapter.displayed.name = 'Chief session';
  adapter.context.SESSION_ID = CHIEF;
  adapter.document._fire('charliebot:session-switched');
  await drain();
  assert.equal(adapter.controllers.length, 0);
});

test('a Chat tap during the auto-start wait keeps the microphone off: no controller starts on a hidden tab', async () => {
  const adapter = loadAdapter();
  const tab = tabOf(adapter);
  tab.onShow();
  adapter.context.talkEnter('tab');
  // The person taps Chat before the microphone permission check resolves: the tab hides with no controller yet.
  tab.onHide();
  await drain();
  assert.equal(adapter.controllers.length, 0);
});

test('a tab shown again during the auto-start wait still auto-starts the talk', async () => {
  const adapter = loadAdapter();
  const tab = tabOf(adapter);
  tab.onShow();
  adapter.context.talkEnter('tab');
  tab.onHide();
  tab.onShow();
  await drain();
  assert.equal(adapter.controllers.length, 1);
  assert.deepEqual(adapter.controllers[0].calls[0], ['start', CHIEF]);
});

test('the start sends to the configured session even with no session open', async () => {
  const noSession = loadAdapter({sessionId: null, sessionName: null, url: '/?session='});
  tabOf(noSession).onShow();
  noSession.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.deepEqual(noSession.controllers[0].calls[0], ['start', CHIEF]);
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

test('the chief row keeps the configured session while the page browses another', async () => {
  const adapter = loadAdapter({sessionId: 'session-other', sessionName: 'Other session', url: '/?session=session-other'});
  tabOf(adapter).onShow();
  await drain();
  // The configured id shows while its name is not on screen; the send target never moved.
  assert.equal(adapter.elements.get('talk-chief-name').textContent, CHIEF);
  adapter.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.deepEqual(adapter.controllers[0].calls[0], ['start', CHIEF]);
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

test('a start from the button clears the notice an earlier blocked microphone left', async () => {
  const adapter = loadAdapter({micState: 'denied'});
  tabOf(adapter).onShow();
  adapter.context.talkEnter('tab');
  await drain();
  assert.equal(noticeShown(adapter), true);
  // The person allows the microphone in the browser settings and presses the button.
  adapter.elements.get('talk-toggle')._fire('click');
  await drain();
  assert.equal(adapter.controllers.length, 1);
  assert.equal(noticeShown(adapter), false);
});

test('a microphone opened after a stop is closed and never replaces the later start\'s stream', async () => {
  const context = vm.createContext({console});
  vm.runInContext(readPackageStatic('features', 'talk', 'talk-audio.js'), context);
  const pending = [];
  const streams = [];
  const mic = context.talkMic(
    {getUserMedia: () => new Promise((resolve) => pending.push(resolve))},
    () => ({
      state: 'running',
      sampleRate: 48000,
      destination: {},
      resume: () => Promise.resolve(),
      close: () => Promise.resolve(),
      createMediaStreamSource: () => ({connect: () => {}}),
      createScriptProcessor: () => ({connect: () => {}, disconnect: () => {}}),
    }),
  );
  const open = () => {
    const track = {live: true, stop: () => { track.live = false; }};
    streams.push(track);
    return {getTracks: () => [track]};
  };
  // Start, pause and resume while the permission prompt still waits.
  const first = mic.start(() => {});
  mic.stop();
  const second = mic.start(() => {});
  for (const resolve of pending) resolve(open());
  await Promise.all([first, second]);
  assert.deepEqual(streams.map((track) => track.live), [false, true]);
  mic.stop();
  assert.deepEqual(streams.map((track) => track.live), [false, false]);
});
