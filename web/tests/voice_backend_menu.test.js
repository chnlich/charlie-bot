// ---------------------------------------------------------------------------
// voice-backend-menu.js tests: the caret's dropdown over the template-rendered
// VOICE_BACKENDS. Drives selection, dismissal, listener cleanup, disabled
// entries, localStorage persistence, and the default fallback in a fresh vm per test.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {iconTable, readPackageStatic, runIconModule} = require('./read_static');

// A row's check mark: the done icon's Lucide shapes, read from the icon table the page loads.
const CHECK_SHAPES = iconTable().done.shapes;
const DISCLOSURE_SHAPES = iconTable().disclosure.shapes;
const DISCLOSURE_OPEN_SHAPES = iconTable()['disclosure-open'].shapes;
const checkMark = (row) => (row.children[0].innerHTML.includes(CHECK_SHAPES) ? '✓' : '');
const caretGlyph = (caret) => {
  if (caret.innerHTML.includes(DISCLOSURE_OPEN_SHAPES)) return 'open';
  if (caret.innerHTML.includes(DISCLOSURE_SHAPES)) return 'closed';
  return 'none';
};

const VOICE_EVENTS_JS = readPackageStatic('features', 'voice', 'voice-events.js');
const VOICE_BACKEND_MENU_JS = readPackageStatic('features', 'voice', 'voice-backend-menu.js');
const VOICE_INPUT_JS = readPackageStatic('features', 'voice', 'voice-input.js');

const BACKENDS = [
  {id: 'batch', label: 'Batch backend', livePartials: false, unavailableReason: null},
  {id: 'gemini', label: 'Gemini 3.5 Transcribe Live', livePartials: true, unavailableReason: null},
  {id: 'muse', label: 'Muse Voice Transcribe', livePartials: true, unavailableReason: 'needs meta.model_api_key'},
];

function makeEl() {
  const kids = [];
  const classes = new Set();
  const el = {
    id: '', textContent: '', innerHTML: '', title: '', type: '', disabled: false, style: {}, dataset: {},
    classList: {
      contains: (name) => classes.has(name),
      add: (...names) => names.forEach((n) => classes.add(n)),
      remove: (...names) => names.forEach((n) => classes.delete(n)),
      toggle: (name) => (classes.has(name) ? classes.delete(name) : classes.add(name)),
    },
  };
  // className and classList agree, as they do on a real element.
  Object.defineProperty(el, 'className', {
    get: () => Array.from(classes).join(' '),
    set: (value) => {
      classes.clear();
      value.split(/\s+/).filter(Boolean).forEach((name) => classes.add(name));
    },
  });
  el.children = kids;
  el.appendChild = (child) => {
    kids.push(child);
    child.parentElement = el;
    return child;
  };
  el.contains = (target) => target === el || kids.some((child) =>
    child === target || (typeof child.contains === 'function' && child.contains(target)));
  el.remove = () => {
    if (!el.parentElement) return;
    const index = el.parentElement.children.indexOf(el);
    if (index >= 0) el.parentElement.children.splice(index, 1);
    el.parentElement = null;
  };
  el.setAttribute = (name, value) => {
    el.dataset[name] = value;
  };
  el.getBoundingClientRect = () => ({left: 0, right: 0, top: 0, bottom: 0, width: 0, height: 0});
  return el;
}

function listenerTarget() {
  const listeners = [];
  const captureOf = (options) => options === true || (options && options.capture === true);
  return {
    listeners,
    addEventListener(type, handler, options = false) {
      listeners.push({type, handler, capture: captureOf(options)});
    },
    removeEventListener(type, handler, options = false) {
      const capture = captureOf(options);
      const index = listeners.findIndex((listener) =>
        listener.type === type && listener.handler === handler && listener.capture === capture);
      if (index >= 0) listeners.splice(index, 1);
    },
    dispatch(type, event, capture = false) {
      for (const listener of [...listeners]) {
        if (listener.type === type && listener.capture === capture) listener.handler(event);
      }
    },
  };
}

function buildHarness({stored = null, defaultBackend = 'batch', backends = BACKENDS, open = true} = {}) {
  const elements = new Map();
  const voiceBtn = makeEl();
  voiceBtn.id = 'voice-btn';
  const caret = makeEl();
  caret.id = 'voice-backend-btn';
  const micGroup = makeEl(); // the template's mic + caret wrapper; the menu anchors here
  caret.parentElement = micGroup;
  elements.set('voice-btn', voiceBtn);
  elements.set('voice-backend-btn', caret);
  const overflow = makeEl(); // the composer's ⋯ menu; the entry joins it at load
  overflow.id = 'overflow-menu';
  elements.set('overflow-menu', overflow);

  const storage = {};
  if (stored !== null) storage['charliebot-voice-backend'] = stored;

  const documentTarget = listenerTarget();
  const windowTarget = listenerTarget();
  const sandbox = {
    console,
    localStorage: {
      getItem: (key) => (key in storage ? storage[key] : null),
      setItem: (key, value) => {
        storage[key] = String(value);
      },
      removeItem: (key) => {
        delete storage[key];
      },
    },
    document: Object.assign({
      getElementById: (id) => elements.get(id) || null,
      createElement: () => makeEl(),
    }, documentTarget),
    Chat: {registerInputMode() {}, setInputMode() {}},
    VOICE_BACKENDS: backends,
    VOICE_DEFAULT_BACKEND: defaultBackend,
    // The page's loaders: the harness has already run the recording module, so
    // a lazy click resolves without fetching.
    loadPageStyles: () => Promise.resolve(),
    loadPageScripts: () => Promise.resolve(),
    autoResize() {},
    saveDraft() {},
    showToast() {},
    window: Object.assign({innerWidth: 1024, location: {href: ''}}, windowTarget),
  };
  vm.createContext(sandbox);
  runIconModule(sandbox);
  // Page order: the voice-events part registers the badge, the mic title and
  // the ⋯ entry; the backend menu and recording modules load after it.
  vm.runInContext(VOICE_EVENTS_JS, sandbox, {filename: 'voice-events.js'});
  vm.runInContext(VOICE_BACKEND_MENU_JS, sandbox, {filename: 'voice-backend-menu.js'});
  vm.runInContext(VOICE_INPUT_JS, sandbox, {filename: 'voice-input.js'});

  if (open) sandbox.toggleVoiceBackendMenu();
  const menu = micGroup.children[0];
  const rows = menu ? menu.children.slice(1) : [];
  const counts = () => ({
    pointerdown: documentTarget.listeners.filter((listener) =>
      listener.type === 'pointerdown' && listener.capture).length,
    keydown: documentTarget.listeners.filter((listener) => listener.type === 'keydown' && listener.capture).length,
    resize: windowTarget.listeners.filter((listener) => listener.type === 'resize').length,
  });
  return {
    sandbox,
    storage,
    voiceBtn,
    caret,
    overflow,
    menu,
    rows,
    counts,
    pointerdown: (target) => documentTarget.dispatch('pointerdown', {target}, true),
    keydown: (key) => documentTarget.dispatch('keydown', {key}, true),
    resize: () => windowTarget.dispatch('resize', {}),
    teardownSession: () => documentTarget.dispatch('charliebot:session-view-teardown', {}),
  };
}

function assertMenuListenersAttached(harness) {
  assert.deepEqual(harness.counts(), {pointerdown: 1, keydown: 1, resize: 1});
}

function assertMenuListenersDetached(harness) {
  assert.deepEqual(harness.counts(), {pointerdown: 0, keydown: 0, resize: 0});
}

function assertMenuOpen(harness) {
  assert.ok(!harness.menu.classList.contains('hidden'));
  assert.equal(caretGlyph(harness.caret), 'open');
  assertMenuListenersAttached(harness);
}

function assertMenuClosed(harness) {
  assert.ok(harness.menu.classList.contains('hidden'));
  assert.equal(caretGlyph(harness.caret), 'closed');
  assertMenuListenersDetached(harness);
}

const settle = () => new Promise((resolve) => setImmediate(resolve));

test('first paint names the effective backend on the mic tooltip', () => {
  const {voiceBtn} = buildHarness();
  assert.equal(voiceBtn.title, 'Voice input · Batch backend');
});

test('the menu lists every backend, checks the selection, and disables the unconfigured one', () => {
  const {menu, rows} = buildHarness();

  assert.equal(menu.children[0].textContent, 'Voice backend');
  assert.deepEqual(
      rows.map((row) => row.children[1].textContent),
      ['Batch backend', 'Gemini 3.5 Transcribe Live', 'Muse Voice Transcribe · needs meta.model_api_key']);
  assert.deepEqual(rows.map(checkMark), ['✓', '', '']);
  assert.deepEqual(rows.map((row) => row.disabled), [false, false, true]);
  assert.equal(rows[2].title, 'needs meta.model_api_key'); // the missing key is named, never its value
});

test('picking a backend persists it, moves the check, and retitles the mic', () => {
  const {storage, voiceBtn, menu, rows} = buildHarness();

  rows[1].onclick();

  assert.equal(storage['charliebot-voice-backend'], 'gemini');
  assert.deepEqual(rows.map(checkMark), ['', '✓', '']);
  assert.equal(voiceBtn.title, 'Voice input · Gemini 3.5 Transcribe Live');
  assert.ok(menu.classList.contains('hidden')); // the menu closed with the pick
});

test('a stored id the page does not know falls back to the server default', () => {
  const {voiceBtn, rows} = buildHarness({stored: 'geminii'});

  assert.equal(voiceBtn.title, 'Voice input · Batch backend');
  assert.deepEqual(rows.map(checkMark), ['✓', '', '']);
});

test('a stored backend that lost its credential falls back until the key arrives', () => {
  const {voiceBtn, rows} = buildHarness({stored: 'muse'});

  // The default serves, while the stored entry stays visible and unselectable.
  assert.equal(voiceBtn.title, 'Voice input · Batch backend');
  assert.deepEqual(rows.map(checkMark), ['✓', '', '']);
  assert.equal(rows[2].disabled, true);
});

test('the stored choice wins again once it is configured', () => {
  const {voiceBtn, rows} = buildHarness({stored: 'gemini'});

  assert.equal(voiceBtn.title, 'Voice input · Gemini 3.5 Transcribe Live');
  assert.deepEqual(rows.map(checkMark), ['', '✓', '']);
});

test('the caret toggles the menu open and closed', () => {
  const {sandbox, menu} = buildHarness();

  assert.ok(!menu.classList.contains('hidden')); // the harness's open
  sandbox.toggleVoiceBackendMenu();
  assert.ok(menu.classList.contains('hidden'));
  sandbox.toggleVoiceBackendMenu();
  assert.ok(!menu.classList.contains('hidden'));
});

test('the ⋯ menu entry opens the same backend menu and a tap picks a backend', async () => {
  const {overflow, menu, rows, storage} = buildHarness();
  const entry = overflow.children.find((child) => child.id === 'voice-backend-menu-entry');
  assert.equal(entry.textContent, 'Voice backend');

  menu.classList.add('hidden');
  overflow.classList.add('show');
  entry.onclick();
  // The entry loads the overlay stylesheet and then the recording module before opening.
  await settle();

  assert.ok(!menu.classList.contains('hidden'));
  assert.ok(!overflow.classList.contains('show'));

  rows[1].onclick();
  assert.equal(storage['charliebot-voice-backend'], 'gemini');
  assert.ok(menu.classList.contains('hidden'));
});

test('the backend menu moves right when right alignment would cross the left screen edge', () => {
  const {sandbox, menu} = buildHarness();
  // A 320 px screen whose mic group ends at 100 px: right-aligned, the 256 px menu starts at -156 px.
  // The layout is modelled: a right offset moves the menu's right edge left of the group's edge.
  sandbox.window.innerWidth = 320;
  menu.getBoundingClientRect = () => {
    const right = 100 - parseFloat(menu.style.right || '0');
    return {left: right - 256, right, top: 0, bottom: 0, width: 256, height: 0};
  };
  // Close, then reopen so the menu is positioned for this screen.
  sandbox.toggleVoiceBackendMenu();
  sandbox.toggleVoiceBackendMenu();
  const rect = menu.getBoundingClientRect();
  assert.ok(rect.left >= 8, `the menu's left edge ${rect.left} crosses the left screen edge`);
  assert.ok(rect.right <= 312, `the menu's right edge ${rect.right} crosses the right screen edge`);
});

test('neither the backend menu nor the ⋯ menu carries a Recent recordings entry', () => {
  const {overflow, menu} = buildHarness();
  for (const child of menu.children) {
    assert.notEqual(child.textContent, 'Recent recordings');
  }
  for (const child of overflow.children) {
    assert.notEqual(child.textContent, 'Recent recordings');
  }
});

test('an outside pointerdown closes the menu, resets the caret, and detaches its listeners', () => {
  const harness = buildHarness();
  assertMenuOpen(harness);

  harness.pointerdown(makeEl());

  assertMenuClosed(harness);
});

test('a pointerdown inside the menu leaves it open with its listeners attached', () => {
  const harness = buildHarness();
  const labelInsideRow = harness.rows[1].children[1];

  harness.pointerdown(labelInsideRow);

  assertMenuOpen(harness);
});

test('a pointerdown on the caret or its child lets the caret click close the open menu once', () => {
  const harness = buildHarness();

  harness.pointerdown(harness.caret);
  assertMenuOpen(harness);
  harness.sandbox.toggleVoiceBackendMenu();
  assertMenuClosed(harness);

  harness.sandbox.toggleVoiceBackendMenu();
  assertMenuOpen(harness);
  const caretChild = makeEl();
  harness.caret.appendChild(caretChild);
  harness.pointerdown(caretChild);
  assertMenuOpen(harness);
  harness.sandbox.toggleVoiceBackendMenu();
  assertMenuClosed(harness);
});

test('Escape closes the menu and detaches its listeners; another key leaves it open', () => {
  const harness = buildHarness();

  harness.keydown('a');
  assertMenuOpen(harness);
  harness.keydown('Escape');

  assertMenuClosed(harness);
});

test('window resize closes the menu and detaches its listeners', () => {
  const harness = buildHarness();

  harness.resize();

  assertMenuClosed(harness);
});

test('session teardown closes the menu and detaches its listeners', () => {
  const harness = buildHarness();

  harness.teardownSession();

  assertMenuClosed(harness);
});

test('desktop and mobile reopen paths attach one listener set after an outside close', async () => {
  const harness = buildHarness();
  harness.pointerdown(makeEl());
  assertMenuClosed(harness);

  harness.sandbox.toggleVoiceBackend();
  await settle();
  assertMenuOpen(harness);
  harness.sandbox.openVoiceBackendMenu();
  harness.sandbox.openVoiceBackendMenu();
  assertMenuListenersAttached(harness);

  harness.pointerdown(makeEl());
  assertMenuClosed(harness);
  const entry = harness.overflow.children.find((child) => child.id === 'voice-backend-menu-entry');
  entry.onclick();
  await settle();
  assertMenuOpen(harness);
  harness.sandbox.openVoiceBackendMenu();
  assertMenuListenersAttached(harness);
});

test('closing before the menu exists is a safe no-op', () => {
  const harness = buildHarness({open: false});

  assert.doesNotThrow(() => harness.sandbox.closeVoiceBackendMenu());
  assert.equal(harness.menu, undefined);
  assertMenuListenersDetached(harness);
});

test('an unavailable backend with an empty or blank label renders its reason without a leading separator', () => {
  for (const label of ['', '   ']) {
    const {rows} = buildHarness({
      backends: [
        BACKENDS[0],
        {id: 'unlabelled', label, livePartials: true, unavailableReason: 'needs test.backend_key'},
      ],
    });

    assert.equal(rows[1].children[1].textContent, 'needs test.backend_key');
  }
});
