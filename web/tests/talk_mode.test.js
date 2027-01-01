// ---------------------------------------------------------------------------
// The Talk tab on the session page: the entry gestures, the boot and `talk=1` entries, the `talk=1` mode flag, the
// entry's open of the trial session, and the microphone's late stop. The page part's inline script is checked for the
// boot rewrite and the loader list; talk_trial.test.js owns the talk itself.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic} = require('./lib/static_sources');

const TALK_SCRIPTS = [
  'talk-address.js',
  'talk-api.js',
  'talk-audio.js',
  'talk-trial-capture.js',
  'talk-trial-ears.js',
  'talk-trial-pause.js',
  'talk-trial-frames.js',
  'talk-trial-telling.js',
  'talk-trial-drop.js',
  'talk-trial-outbox.js',
  'talk-trial-replies.js',
  'talk-trial-client.js',
  'talk-trial-follow.js',
  'talk-trial-side.js',
  'talk-trial-window.js',
  'talk-trial-page.js',
];
const TRIAL = 'session-trial';

function settle() {
  return new Promise((resolve) => setImmediate(resolve));
}

// Lets chained promises and the adapter's async entry checks run out.
async function drain() {
  for (let i = 0; i < 10; i++) await settle();
}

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
function loadButtonsScript({readyState = 'loading', userAgent = 'Desktop'} = {}) {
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
    navigator: {userAgent},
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

test('an Android tap makes no audio context and still keeps or opens the entry', () => {
  const userAgent = 'Mozilla/5.0 (Linux; Android 14; Pixel 8)';
  const parsing = loadButtonsScript({userAgent});
  parsing.context.talkTabTap('tab');
  assert.equal(parsing.context.talkKeptTap.source, 'tab');
  const ready = loadButtonsScript({readyState: 'complete', userAgent});
  ready.context.talkTabTap('tab');
  assert.deepEqual(ready.opened, ['tab']);
  assert.equal(parsing.audio.length + ready.audio.length, 0);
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

// The script body with its Jinja resolved; the server's session literal is a fixture.
function pageScriptSource() {
  const html = readPackageStatic('features', 'talk', 'page_scripts.html');
  const body = html.match(/<script>([\s\S]*)<\/script>/)[1];
  return body.replace(/\{\{\s*talk_trial\(\)\s*\|\s*tojson\s*\}\}/, JSON.stringify(TRIAL));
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
    'tab-talk', 'talk-trial', 'talk-trial-state', 'talk-trial-hint', 'talk-trial-log', 'talk-trial-notice',
    'talk-trial-toggle', 'talk-trial-parked',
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
// The inline script: boot and entries.
// ---------------------------------------------------------------------------

test('talk=1 opens the tab at boot with its from source and loads the modules once', async () => {
  const page = loadPageScript({url: '/?session=s1&talk=1&from=tab'});

  assert.equal(page.context.TALK_TRIAL_SESSION, TRIAL);
  await fireBoot(page);

  assert.equal(page.scriptLoads.length, 1);
  assert.equal(page.scriptLoads[0][0], 'talk');
  // The script list is a vm-realm array, so compare it through JSON.
  assert.deepEqual(JSON.parse(JSON.stringify(page.scriptLoads[0][1].map((p) => p.split('/').pop()))), TALK_SCRIPTS);
  assert.deepEqual(JSON.parse(JSON.stringify(page.styleLoads)), [
    ['talk', ['/static/features/talk/talk.css']],
    ['talk-trial', ['/static/features/talk/talk-trial.css']],
  ]);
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

test('a shell boot with talk=1 fills the empty session with the trial session', () => {
  const page = loadPageScript({
    url: '/?session=&talk=1&from=tab',
  });
  const rewritten = new URL(page.historyCalls[0], 'https://app.test');
  assert.equal(rewritten.searchParams.get('session'), TRIAL);
  assert.equal(rewritten.searchParams.get('talk'), '1');
  assert.equal(rewritten.searchParams.get('from'), 'tab');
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
// The screen's adapter: the mode flag and the entry's open of the trial session.
// ---------------------------------------------------------------------------

// Loads the screen's adapter and the address writer, with the page's own globals stubbed. `sessionId` is the session
// on screen; `switches` records the opens the adapter asked for.
function loadAdapter({sessionId = TRIAL, url = '/?session=' + TRIAL} = {}) {
  const {document, elements} = pageDom();
  const location = {href: `https://app.test${url}`};
  const history = {state: null, replaceState: (state, title, next) => { location.href = new URL(next, location.href).href; }};
  const tabs = [];
  const switches = [];
  const context = {
    console,
    URL,
    Promise,
    document,
    location,
    history,
    navigator: {userAgent: ''},
    SESSION_ID: sessionId,
    TALK_TRIAL_SESSION: TRIAL,
    loadPageStyles: () => Promise.resolve(),
    switchSession: (id) => {
      switches.push(id);
      return new Promise(() => {});
    },
    registerTab: (tab) => tabs.push(tab),
  };
  context.window = context;
  context.globalThis = context;
  vm.createContext(context);
  for (const name of ['talk-address.js', 'talk-trial-window.js', 'talk-trial-page.js']) {
    vm.runInContext(readPackageStatic('features', 'talk', name), context, {filename: name});
  }
  return {context, document, elements, location, tab: tabs[0], switches};
}

const talkParam = (adapter) => new URL(adapter.location.href).searchParams.get('talk');

test('showing the tab writes talk=1, hiding it removes the flag, and a session switch restores it', () => {
  const adapter = loadAdapter();

  adapter.tab.onShow();
  assert.equal(talkParam(adapter), '1');
  assert.equal(adapter.elements.get('tab-talk')._classes.has('hidden'), false);

  // A session switch rewrites the address without the flag; the listener puts it back while the tab shows.
  adapter.location.href = 'https://app.test/?session=' + TRIAL;
  adapter.document._fire('charliebot:session-switched');
  assert.equal(talkParam(adapter), '1');

  adapter.tab.onHide();
  assert.equal(talkParam(adapter), null);
  assert.equal(adapter.elements.get('tab-talk')._classes.has('hidden'), true);
  adapter.document._fire('charliebot:session-switched');
  assert.equal(talkParam(adapter), null, 'a switch while another tab shows leaves the flag off');
});

test('entries from another session open the trial session once while the open is in flight', () => {
  const adapter = loadAdapter({sessionId: 'session-other', url: '/?session=session-other'});
  adapter.context.talkEnter(null);
  adapter.context.talkEnter(null);
  assert.deepEqual(adapter.switches, [TRIAL]);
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
