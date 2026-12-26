// ---------------------------------------------------------------------------
// voice-events.js startup tests: the click requests the microphone immediately,
// the module loads concurrently, and the recording waits until both are ready.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic} = require('./lib/static_sources');
const {createElement} = require('./lib/dom_vm');

const VOICE_EVENTS_JS = readPackageStatic('features', 'voice', 'voice-events.js');

function buildHarness() {
  const ran = [];
  const calls = [];
  const toasts = [];
  const loads = [];
  const scriptLoads = [];
  const idleCallbacks = [];
  const documentListeners = new Map();
  const overflow = createElement({id: 'overflow-menu'});
  const button = createElement({id: 'voice-btn'});
  let stoppedTracks = 0;
  const stream = {getTracks: () => [{stop() { stoppedTracks += 1; }}]};
  const audioContexts = [];
  class FakeAudioContext {
    constructor() {
      this.state = 'running';
      this.sampleRate = 48000;
      audioContexts.push(this);
    }
    addEventListener() {}
    removeEventListener() {}
    resume() { calls.push('resume'); return Promise.resolve(); }
    close() { this.closed = true; return Promise.resolve(); }
  }
  const sandbox = {
    setTimeout: (callback, delay) => setTimeout(callback, delay).unref(),
    clearTimeout,
    console: {error: () => {}, warn: () => {}},
    localStorage: {getItem: () => null},
    SESSION_ID: 'synthetic-session',
    VOICE_BACKENDS: [{id: 'batch', label: 'Batch backend', livePartials: false, unavailableReason: null}],
    VOICE_DEFAULT_BACKEND: 'batch',
    VOICE_CONFIG_FILE: 'config.yaml',
    Chat: {registerInputMode() {}},
    // The page defines cbIcon (chat_scripts.html's icons.js) before the package scripts slot this file loads in;
    // the badge registration calls it at load time.
    cbIcon: () => '<svg class="cb-icon"></svg>',
    navigator: {mediaDevices: {getUserMedia: () => {
      calls.push('getUserMedia');
      return Promise.resolve(stream);
    }}},
    performance: {now: () => Date.now()},
    document: {
      getElementById: (id) => (id === 'overflow-menu' ? overflow : id === 'voice-btn' ? button : null),
      createElement: () => createElement(),
      addEventListener: (name, callback) => documentListeners.set(name, callback),
    },
    window: {
      AudioContext: FakeAudioContext,
      addEventListener: (name, callback) => { if (name === 'load') loads.push(callback); },
      requestIdleCallback: (callback) => idleCallbacks.push(callback),
    },
    showToast: (message, isError) => toasts.push({message, isError}),
    loadPageStyles: () => { calls.push('styles'); return Promise.resolve(); },
    // The modules land after a delay and define their functions on the global scope.
    loadPageScripts: (key, files) => new Promise((resolve) => setTimeout(() => {
      scriptLoads.push({key, files: [...files]});
      calls.push('module-loaded');
      sandbox.toggleVoice = (request) => {
        ran.push('toggleVoice');
        sandbox.startRequest = request;
        return Promise.resolve();
      };
      sandbox.toggleVoiceBackendMenu = () => ran.push('toggleVoiceBackendMenu');
      sandbox.openVoiceBackendMenu = () => ran.push('openVoiceBackendMenu');
      resolve();
    }, 5)),
  };
  vm.createContext(sandbox);
  vm.runInContext(VOICE_EVENTS_JS, sandbox, {filename: 'voice-events.js'});
  return {
    sandbox,
    overflow,
    button,
    ran,
    calls,
    toasts,
    loads,
    scriptLoads,
    idleCallbacks,
    stream,
    audioContexts,
    stoppedTracks: () => stoppedTracks,
    teardownSession: () => documentListeners.get('charliebot:session-view-teardown')(),
  };
}

test('first click requests the microphone immediately and waits for the module', async () => {
  const {sandbox, button, ran, calls, stream} = buildHarness();
  assert.doesNotThrow(() => sandbox.openVoiceInput());
  assert.deepEqual(calls, ['resume', 'getUserMedia', 'styles']);
  assert.equal(button.dataset.state, 'starting');
  assert.equal(button.title, 'Preparing microphone…');
  assert.ok(button.classList.contains('bg-amber-600'));

  await new Promise((resolve) => setTimeout(resolve, 30));
  assert.deepEqual(ran, ['toggleVoice']);
  assert.equal(sandbox.startRequest.sessionId, 'synthetic-session');
  assert.equal(sandbox.startRequest.stream, stream);
  assert.ok(sandbox.startRequest.audioContext);
  assert.ok(sandbox.startRequest.clickedAt <= Date.now());
  assert.ok(calls.indexOf('getUserMedia') < calls.indexOf('module-loaded'));
});

test('first click with no default backend opens no microphone and shows one error', () => {
  const {sandbox, calls, toasts} = buildHarness();
  sandbox.VOICE_DEFAULT_BACKEND = null;
  assert.doesNotThrow(() => sandbox.openVoiceInput());
  assert.deepEqual(calls, []);
  assert.equal(toasts.length, 1);
  assert.equal(toasts[0].isError, true);
});

test('both missing-backend reasons name the configuration file the page was served with', () => {
  for (const defaultBackend of [null, 'openai_realtime']) {
    const {sandbox, toasts} = buildHarness();
    sandbox.VOICE_CONFIG_FILE = 'config.star';
    sandbox.VOICE_DEFAULT_BACKEND = defaultBackend;
    sandbox.openVoiceInput();
    assert.ok(toasts[0].message.endsWith(' in config.star'), toasts[0].message);
  }
});

test('first click with a default backend this host did not configure opens no microphone and shows one error', () => {
  const {sandbox, calls, toasts} = buildHarness();
  sandbox.VOICE_DEFAULT_BACKEND = 'openai_realtime';
  assert.doesNotThrow(() => sandbox.openVoiceInput());
  assert.deepEqual(calls, []);
  assert.equal(toasts.length, 1);
  assert.equal(toasts[0].isError, true);
});

test('first click with a stored id this host did not configure fails instead of using the default', () => {
  const {sandbox, calls, toasts} = buildHarness();
  sandbox.localStorage = {getItem: () => 'openai_realtime'};
  assert.doesNotThrow(() => sandbox.openVoiceInput());
  assert.deepEqual(calls, []);
  assert.equal(toasts.length, 1);
  assert.equal(toasts[0].isError, true);
});

test('idle preload starts only after the page load event', () => {
  const {loads, idleCallbacks, calls} = buildHarness();
  assert.equal(loads.length, 1);
  assert.deepEqual(calls, []);
  loads[0]();
  assert.equal(idleCallbacks.length, 1);
  assert.deepEqual(calls, []);
  idleCallbacks[0]();
  assert.deepEqual(calls, ['styles']);
});

test('session teardown cancels a first click while the voice module is loading', async () => {
  const {sandbox, ran, audioContexts, stoppedTracks, teardownSession} = buildHarness();
  sandbox.openVoiceInput();
  teardownSession();

  await new Promise((resolve) => setTimeout(resolve, 30));

  assert.deepEqual(ran, []);
  assert.equal(stoppedTracks(), 1); // the mic resolves after the teardown
  assert.equal(audioContexts[0].closed, true);
});

test('first click on the backend caret loads the menu before the recording module', async () => {
  const {sandbox, ran, scriptLoads} = buildHarness();
  assert.doesNotThrow(() => sandbox.toggleVoiceBackend());
  await new Promise((resolve) => setTimeout(resolve, 30));
  assert.deepEqual(ran, ['toggleVoiceBackendMenu']);
  assert.deepEqual(scriptLoads, [{
    key: 'voice',
    files: [
      '/static/features/voice/voice-backend-menu.js',
      '/static/features/voice/voice-input.js',
      '/static/features/voice/voice-transport.js',
      '/static/features/voice/voice-overlay.js',
    ],
  }]);
});

test('first click on the overflow entry defers module functions until the voice modules land', async () => {
  const {overflow, ran} = buildHarness();
  const entry = overflow.children.find((child) => child.id === 'voice-backend-menu-entry');
  assert.ok(entry, 'voice-backend-menu-entry was not added to the overflow menu');
  overflow.classList.add('show');
  assert.doesNotThrow(() => entry.onclick());
  assert.equal(overflow.classList.contains('show'), false);
  await new Promise((resolve) => setTimeout(resolve, 30));
  assert.deepEqual(ran, ['openVoiceBackendMenu']);
});
