// ---------------------------------------------------------------------------
// voice-input.js record-then-upload tests. Each recording is one run object
// owned through the module-level slot. These tests drive toggleVoice() against
// fake mic/XHR/worklet/WebSocket doubles, and assert the click-cadence, upload,
// stop-state, guard, backend-menu and preview-relay contracts from the inside.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic, readVoiceInputStatic, loadScripts} = require('./lib/static_sources');

const tick = () => new Promise((resolve) => setImmediate(resolve));

const RATE = 16000;
const FIVE_SECONDS = 5 * RATE;
const MAX_SAMPLES = 5 * 60 * RATE;
const UPLOAD_TIMEOUT_MS = 60 * 1000;

// The devices object the fake mic and fake device list produce: the five keys
// the end frame and the upload form carry, exactly as the server logs them.
const FAKE_DEVICES = {
  input_device: 'Fake Mic',
  capture_settings: {echoCancellation: true, noiseSuppression: true, autoGainControl: true, sampleRate: 48000},
  output_device: 'Fake Speakers',
  communications_output_device: 'Fake Comms Headset',
  device_error: null,
};

function buildHarness({sessionId = 'session-a', micError = null} = {}) {
  const state = {
    toasts: [],
    micCalls: 0,
    streams: [],
    deviceList: [
      {kind: 'audioinput', deviceId: 'mic-device', label: 'Fake Mic'},
      {kind: 'audiooutput', deviceId: 'default', label: 'Fake Speakers'},
      {kind: 'audiooutput', deviceId: 'communications', label: 'Fake Comms Headset'},
    ],
    enumerateCalls: 0,
    enumerateError: null,
    enumeratePending: null,
    xhrs: [],
    workletNodes: [],
    sockets: [],
    timers: [],
    audioContexts: [],
    audioContextStartState: 'running', // the state a new AudioContext opens in
    audioContextResumeStarts: 1, // the 1-based resume() call that starts the engine
    audioContextResumeHangs: false, // every resume() stays pending and the engine stays suspended
    audioContextResumePendingCalls: new Set(), // selected resume() calls stay pending, even if the engine starts
    addModuleCalls: 0,
    moduleError: null,
    modulePending: null,
    micPending: null,
    input: {value: '', focus() {}, addEventListener() {}},
    chatFlags: [],
    buttonClasses: new Set(['bg-slate-800', 'border-slate-600']),
    overlayMap: new Map(),
    beforeunloadCount: 0,
    pagehideHandlers: [],
    fetches: [],
    nowMs: 1000,
    consoleErrors: [],
    consoleWarnings: [],
    permissionState: 'granted',
    idleCallbacks: [],
    permissionQueries: 0,
    fetchResponse: null,
    sendLockOpens: 0,
    sendLockSettles: 0,
    caret: {disabled: false},
    storage: {},
  };

  class FakeStream {
    constructor() {
      this.stopped = false;
      this.tracks = [{
        label: 'Fake Mic',
        readyState: 'live',
        muted: false,
        getSettings: () => ({echoCancellation: true, noiseSuppression: true, autoGainControl: true, sampleRate: 48000}),
        stop: () => { this.stopped = true; },
      }];
      state.streams.push(this);
    }
    getTracks() { return this.tracks; }
    getAudioTracks() { return this.tracks; }
  }

  class FakeXHR {
    constructor() {
      this.status = 0;
      this.response = null;
      this.upload = {};
      this.aborted = false;
      this.sentBody = null;
      this.headers = {};
      this.onload = this.onerror = this.onabort = null;
      state.xhrs.push(this);
    }
    open(method, url) { this.method = method; this.url = url; }
    setRequestHeader(name, value) { this.headers[name] = value; }
    send(body) { this.sentBody = body; }
    abort() { this.aborted = true; if (this.onabort) this.onabort(); }
    // Test-side stand-ins for the browser's async events.
    completeUpload() { if (this.upload.onload) this.upload.onload(); }
    respond(status, response) { this.status = status; this.response = response; if (this.onload) this.onload(); }
    failNetwork() { if (this.onerror) this.onerror(); }
  }

  class FakeAudioContext {
    constructor() {
      this.sampleRate = 48000;
      this.state = state.audioContextStartState;
      this.closed = false;
      this.resumeCalls = 0;
      this.stateChangeListeners = new Set();
      state.audioContexts.push(this);
    }
    addEventListener(type, listener) {
      if (type === 'statechange') this.stateChangeListeners.add(listener);
    }
    removeEventListener(type, listener) {
      if (type === 'statechange') this.stateChangeListeners.delete(listener);
    }
    resume() {
      this.resumeCalls += 1;
      if (!state.audioContextResumeHangs && this.resumeCalls === state.audioContextResumeStarts) {
        const wasRunning = this.state === 'running';
        this.state = 'running';
        if (!wasRunning) this.stateChangeListeners.forEach((listener) => listener({target: this}));
      }
      if (state.audioContextResumeHangs || state.audioContextResumePendingCalls.has(this.resumeCalls)) {
        return new Promise(() => {});
      }
      return Promise.resolve();
    }
    get audioWorklet() {
      return {
        addModule: () => {
          state.addModuleCalls += 1;
          if (state.moduleError) return Promise.reject(state.moduleError);
          if (state.modulePending) return state.modulePending;
          return Promise.resolve();
        },
      };
    }
    createMediaStreamSource() {
      return {connect() {}, disconnect() {}};
    }
    close() {
      this.closed = true;
      return Promise.resolve();
    }
  }

  class FakeAudioWorkletNode {
    constructor(_ctx, _name, _options) {
      this.disconnected = false;
      this.postMessageCalls = [];
      this.port = {
        onmessage: null,
        postMessage: (data) => this.postMessageCalls.push(data),
      };
      state.workletNodes.push(this);
    }
    disconnect() { this.disconnected = true; }
    // Test-side stand-in for the worklet thread: emit PCM built from real sample
    // values so the level math sees them.
    emitPcm(samples) {
      const copy = new Int16Array(samples); // a private buffer, like the worklet's transfer
      this.emitPcmBuffer(copy.buffer);
    }
    emitPcmCount(count, amplitude = 8000) {
      const samples = new Int16Array(count);
      samples.fill(amplitude);
      this.emitPcmBuffer(samples.buffer);
    }
    emitPcmBuffer(buffer) {
      if (this.port.onmessage) {
        this.port.onmessage({data: {type: 'pcm', buffer}});
      }
    }
    replyFlushed(id) {
      if (this.port.onmessage) this.port.onmessage({data: {type: 'flushed', id}});
    }
  }

  class FakeWebSocket {
    constructor(url) {
      this.url = url;
      this.readyState = 0; // CONNECTING until the test opens it
      this.sentFrames = [];
      this.closed = false;
      this.onopen = this.onmessage = this.onerror = this.onclose = null;
      state.sockets.push(this);
    }
    send(data) {
      if (this.readyState !== 1) throw new Error('WebSocket is not open');
      this.sentFrames.push(data);
    }
    close() {
      this.closed = true;
      this.readyState = 3;
    }
    // Test-side stand-ins for the browser's socket events.
    openSocket() {
      this.readyState = 1;
      if (this.onopen) this.onopen();
    }
    receiveMessage(payload) {
      if (this.onmessage) this.onmessage({data: JSON.stringify(payload)});
    }
    dropSocket() {
      this.readyState = 3;
      if (this.onclose) this.onclose();
    }
    sentText() {
      return this.sentFrames.filter((frame) => typeof frame === 'string');
    }
  }

  // children mimics a real HTMLCollection: index + length only, none of the
  // array prototype methods, so code under test must go through Array.from.
  const makeEl = () => {
    const kids = [];
    const el = {id: '', className: '', textContent: '', style: {}, scrollTop: 0, scrollHeight: 0, removed: false};
    const sync = () => {
      const collection = {length: kids.length};
      for (let i = 0; i < kids.length; i++) collection[i] = kids[i];
      el.children = collection;
    };
    sync();
    el.appendChild = (child) => {
      child.parentNode = el;
      kids.push(child);
      sync();
    };
    el.remove = () => {
      el.removed = true;
      if (el.id) state.overlayMap.delete(el.id);
    };
    return el;
  };
  const findByClass = (root, name) => {
    for (let i = 0; i < root.children.length; i++) {
      if (root.children[i].className === name) return root.children[i];
    }
    return null;
  };

  const button = {
    dataset: {},
    title: '',
    attributes: {},
    classList: {
      add: (...names) => names.forEach((n) => state.buttonClasses.add(n)),
      remove: (...names) => names.forEach((n) => state.buttonClasses.delete(n)),
    },
    setAttribute: (name, value) => { button.attributes[name] = value; },
  };
  const sandbox = {
    SESSION_ID: sessionId,
    console: {
      log: console.log,
      info: console.info,
      debug: console.debug,
      warn: (...args) => state.consoleWarnings.push(args),
      error: (...args) => state.consoleErrors.push(args),
    },
    performance: {now: () => state.nowMs},
    fetch: (url, opts) => {
      state.fetches.push({url, opts});
      return Promise.resolve(state.fetchResponse || {ok: true, status: 200});
    },
    JSON_HEADERS: {'Content-Type': 'application/json'},
    setTimeout: (fn, ms) => {
      state.timers.push({fn, ms, cleared: false});
      return state.timers.length - 1;
    },
    clearTimeout: (id) => {
      if (state.timers[id]) state.timers[id].cleared = true;
    },
    Blob: require('node:buffer').Blob,
    URL: {createObjectURL: () => 'blob:voice-worklet', revokeObjectURL() {}},
    XMLHttpRequest: FakeXHR,
    WebSocket: FakeWebSocket,
    FormData: FormData,
    localStorage: {
      getItem: (key) => (key in state.storage ? state.storage[key] : null),
      setItem: (key, value) => {
        state.storage[key] = String(value);
      },
      removeItem: (key) => {
        delete state.storage[key];
      },
    },
    wsUrlWithToken: (path) => `ws://test-host${path}${path.includes('?') ? '&' : '?'}token=test-token`,
    VOICE_BACKENDS: [
      {id: 'batch', label: 'Batch backend', livePartials: false, unavailableReason: null},
      {id: 'gemini', label: 'Gemini 3.5 Transcribe Live', livePartials: true, unavailableReason: null},
      {id: 'muse', label: 'Muse Voice Transcribe', livePartials: true, unavailableReason: 'needs meta.model_api_key'},
    ],
    VOICE_DEFAULT_BACKEND: 'batch',
    VOICE_CONFIG_FILE: 'config.yaml',
    navigator: {
      userAgent: 'TestAgent/1.0',
      permissions: {
        query: () => {
          state.permissionQueries += 1;
          state.permissionStatus = {state: state.permissionState};
          return Promise.resolve(state.permissionStatus);
        },
      },
      mediaDevices: {
        getUserMedia: () => {
          state.micCalls += 1;
          if (state.micPending) return state.micPending;
          if (micError) return Promise.reject(micError);
          return Promise.resolve(new FakeStream());
        },
        enumerateDevices: () => {
          state.enumerateCalls += 1;
          if (state.enumeratePending) return state.enumeratePending;
          if (state.enumerateError) return Promise.reject(state.enumerateError);
          return Promise.resolve(state.deviceList);
        },
      },
    },
    window: {
      AudioContext: FakeAudioContext,
      addEventListener: (type, handler) => {
        if (type === 'beforeunload') state.beforeunloadCount += 1;
        if (type === 'pagehide') state.pagehideHandlers.push(handler);
      },
      removeEventListener: (type) => {
        if (type === 'beforeunload') state.beforeunloadCount -= 1;
      },
      requestIdleCallback: (callback) => state.idleCallbacks.push(callback),
    },
    AudioWorkletNode: FakeAudioWorkletNode,
    document: {
      getElementById: (id) => {
        if (id === 'msg-input') return state.input;
        if (id === 'voice-btn') return button;
        if (id === 'voice-backend-btn') return state.caret;
        return state.overlayMap.get(id) || null;
      },
      createElement: () => makeEl(),
      addEventListener() {},
    },
    showToast: (message, isError) => state.toasts.push({msg: message, isError: !!isError}),
    accessTokenAuthorization: () => null,
    Chat: {
      setInputMode: (mode) => state.chatFlags.push(mode),
      registerInputMode() {},
    },
    // The page defines cbIcon (chat_scripts.html's icons.js) before the package scripts slot this file loads in;
    // the badge registration calls it at load time.
    cbIcon: () => '<svg class="cb-icon"></svg>',
    autoResize() {},
    saveDraft() {},
    loadPageStyles: () => Promise.resolve(),
    loadPageScripts: () => Promise.resolve(),
  };
  state.input.parentElement = {
    children: [],
    appendChild: (el) => {
      state.input.parentElement.children.push(el);
      if (el.id) state.overlayMap.set(el.id, el);
    },
  };

  const context = vm.createContext(sandbox);
  // Page order: file-upload.js lands before the voice parts and owns the
  // send-button lock the transcription windows report to; the voice-events
  // part registers the badge and the mic title before the recording module.
  loadScripts(context, ['file-upload.js']);
  vm.runInContext(readPackageStatic('features', 'voice', 'voice-events.js'), context, {filename: 'voice-events.js'});
  vm.runInContext(readPackageStatic('features', 'voice', 'voice-backend-menu.js'), context,
      {filename: 'voice-backend-menu.js'});
  vm.runInContext(readVoiceInputStatic(), context, {filename: 'voice-input.js'});

  // Wrap the lock's open/close so tests can assert a path never engaged it
  // while the real counting behavior stays live for every other path.
  const realStarted = context.inputWorkStarted;
  const realSettled = context.inputWorkSettled;
  context.inputWorkStarted = (message) => {
    state.sendLockOpens += 1;
    realStarted(message);
  };
  context.inputWorkSettled = (message) => {
    state.sendLockSettles += 1;
    realSettled(message);
  };

  const moduleToggleVoice = context.toggleVoice;
  context.toggleVoice = (request) => {
    const active = vm.runInContext('activeVoiceRun !== null', context);
    if (!request && !active) {
      context.openVoiceInput();
      return tick().then(() => tick()).then(() => tick());
    }
    return moduleToggleVoice(request);
  };

  // Click once and drive the page startup through the mic request and worklet graph.
  const arm = async () => {
    context.toggleVoice();
    await tick();
    await tick();
    await tick();
    return state.workletNodes[state.workletNodes.length - 1];
  };

  // Click stop and complete the flush handshake the worklet would run; the
  // upload XHR exists once the flush resolves.
  const stopWithFlush = async () => {
    context.toggleVoice();
    const worklet = state.workletNodes[state.workletNodes.length - 1];
    const flush = worklet.postMessageCalls[worklet.postMessageCalls.length - 1];
    assert.equal(flush.type, 'flush');
    worklet.replyFlushed(flush.id);
    await tick();
    await tick();
    return state.xhrs[state.xhrs.length - 1];
  };

  // Click stop and complete the flush handshake without expecting an upload:
  // a live stop waits for the relay's final or lands in the stop state.
  const stopLive = async () => {
    context.toggleVoice();
    const worklet = state.workletNodes[state.workletNodes.length - 1];
    const flush = worklet.postMessageCalls[worklet.postMessageCalls.length - 1];
    assert.equal(flush.type, 'flush');
    worklet.replyFlushed(flush.id);
    await tick();
    await tick();
  };

  // The overlay's indicator elements, found through the fake DOM tree.
  state.voiceUi = () => {
    const overlay = state.overlayMap.get('voice-partial-overlay');
    if (!overlay) return null;
    const bar = findByClass(overlay, 'voice-level-bar');
    const meta = findByClass(overlay, 'voice-meta');
    return {
      partial: findByClass(overlay, 'voice-partial-text text-sm text-slate-400 whitespace-pre-wrap break-words max-h-28 overflow-y-auto'),
      fill: bar ? findByClass(bar, 'voice-level-fill') : null,
      timer: meta ? findByClass(meta, 'voice-timer') : null,
      hint: meta ? findByClass(meta, 'voice-hint') : null,
    };
  };

  // A pending timer by its delay, the way the code under test set it.
  state.timerByMs = (ms) => state.timers.find((timer) => timer.ms === ms && !timer.cleared);
  state.arm = arm;
  state.stopWithFlush = stopWithFlush;
  state.stopLive = stopLive;
  state.FakeStream = FakeStream;
  state.advance = (ms) => { state.nowMs += ms; };
  state.firePageHide = () => state.pagehideHandlers.forEach((handler) => handler());
  // Every startup POST the page made, with its parsed JSON body.
  state.startupReports = () => state.fetches
    .filter((call) => call.url.endsWith('/startup'))
    .map((call) => ({url: call.url, opts: call.opts, body: JSON.parse(call.opts.body)}));

  return {context, state};
}

// The upload's WAV rides the multipart form's audio part.
async function sentWavBytes(xhr) {
  const body = xhr.sentBody;
  return body instanceof FormData ? body.get('audio').arrayBuffer() : body;
}

function parseWavHeader(buffer) {
  const view = new DataView(buffer);
  const text = (offset, length) => {
    let out = '';
    for (let i = 0; i < length; i++) out += String.fromCharCode(view.getUint8(offset + i));
    return out;
  };
  return {
    riff: text(0, 4),
    wave: text(8, 4),
    pcm: view.getUint16(20, true),
    channels: view.getUint16(22, true),
    sampleRate: view.getUint32(24, true),
    bits: view.getUint16(34, true),
    dataBytes: view.getUint32(40, true),
    totalBytes: buffer.byteLength,
  };
}

// The opening a measured placeholder microphone delivers, as 16 kHz samples:
// `leadMs` of digital zero, 600 ms where one 128-sample (8 ms) fragment repeats
// and fades, `gapMs` of digital zero, then `soundMs` of a steady square wave.
// Chunked at 2048 samples it lands mid-chunk the way the recordings did.
function placeholderSoundStream({leadMs = 50, gapMs = 160, soundMs = 512} = {}) {
  const FRAGMENT = 128;
  const REPEATS = 75; // 600 ms of 8 ms repeats
  const stream = new Int16Array((leadMs + 600 + gapMs + soundMs) * 16);
  const fragmentStart = leadMs * 16;
  const fragmentEnd = fragmentStart + FRAGMENT * REPEATS;
  for (let rep = 0; rep < REPEATS; rep++) {
    const level = Math.round(6000 * (1 - rep / REPEATS));
    for (let i = 0; i < FRAGMENT; i++) {
      stream[fragmentStart + rep * FRAGMENT + i] = (i % 2 === 0 ? 1 : -1) * level;
    }
  }
  const soundStart = fragmentEnd + gapMs * 16;
  for (let i = soundStart; i < stream.length; i++) {
    stream[i] = i % 2 === 0 ? 8000 : -8000;
  }
  return stream;
}

// The stream as the worklet delivers it: 2048-sample chunks, the last one short.
function chunksOf(stream, size = 2048) {
  const chunks = [];
  for (let offset = 0; offset < stream.length; offset += size) {
    chunks.push(stream.subarray(offset, Math.min(offset + size, stream.length)));
  }
  return chunks;
}

// The capture worklet's resampler runs as its own script inside the module.
// These tests run that script for real, in a context that stands in for the
// worklet thread's globals.
function captureProcessor() {
  const {context} = buildHarness();
  const source = vm.runInContext('VOICE_WORKLET_SOURCE', context);
  let Processor = null;
  const workletContext = vm.createContext({
    AudioWorkletProcessor: class {
      constructor() {
        this.port = {onmessage: null, postMessage: () => {}};
      }
    },
    registerProcessor: (name, processor) => { Processor = processor; },
  });
  vm.runInContext(source, workletContext, {filename: 'voice-capture-worklet.js'});
  assert.ok(Processor, 'the worklet registers its capture processor');
  const messages = [];
  const processor = new Processor({processorOptions: {inputSampleRate: 48000, chunkSamples: 2048}});
  processor.port.postMessage = (data) => messages.push(data);
  return {
    messages,
    process(channel) { processor.process([[channel]]); },
    flush() { processor.port.onmessage({data: {type: 'flush', id: 1}}); },
  };
}

test('the capture worklet keeps the true 16 kHz rate across input quanta', () => {
  const worklet = captureProcessor();
  // One second of 48 kHz input as 375 whole 128-sample quanta.
  const quantum = new Float32Array(128);
  for (let index = 0; index < 375; index++) {
    quantum.fill(index % 2 === 0 ? 0.25 : -0.25);
    worklet.process(quantum);
  }
  worklet.flush();
  const produced = worklet.messages
    .filter((message) => message.type === 'pcm')
    .reduce((total, message) => total + new Int16Array(message.buffer).length, 0);
  assert.equal(produced, 16000);
});

test('the capture worklet never stretches a longer stream', () => {
  const worklet = captureProcessor();
  const quantum = new Float32Array(128);
  quantum.fill(0.25);
  // Ten whole seconds: 3,750 quanta. A per-quantum rounding error compounds.
  for (let index = 0; index < 3750; index++) worklet.process(quantum);
  worklet.flush();
  const produced = worklet.messages
    .filter((message) => message.type === 'pcm')
    .reduce((total, message) => total + new Int16Array(message.buffer).length, 0);
  assert.equal(produced, 160000);
});

test('arming claims the slot, lights the starting state, and paints the zeroed indicator', async () => {
  const {context, state} = buildHarness();

  const worklet = await state.arm();

  assert.deepEqual([...state.buttonClasses].sort(), ['bg-amber-600', 'border-amber-500']);
  assert.equal(state.micCalls, 1);
  assert.equal(state.enumerateCalls, 1); // device collection starts at recording start
  const ui = state.voiceUi();
  assert.equal(ui.fill.style.width, undefined); // no chunk yet: level untouched
  assert.equal(ui.timer.textContent, '0:00');
  assert.equal(ui.hint.textContent, 'Preparing microphone…');
  assert.equal(worklet.postMessageCalls.length, 0);
});

test('the click lights the starting state and launches both startup branches at once', async () => {
  const {context, state} = buildHarness();
  let releaseMic;
  state.micPending = new Promise((resolve) => { releaseMic = resolve; });

  context.toggleVoice(); // no await: the starting state is synchronous with the click

  assert.deepEqual([...state.buttonClasses].sort(), ['bg-amber-600', 'border-amber-500']);
  await tick();
  await tick();
  assert.equal(state.voiceUi().hint.textContent, 'Preparing microphone…');
  // The mic branch is still open, yet the graph branch already launched too.
  assert.equal(state.micCalls, 1);
  assert.equal(state.audioContexts.length, 1);
  assert.equal(state.addModuleCalls, 1);

  releaseMic(new state.FakeStream());
  await tick();
  await tick();
  assert.equal(state.workletNodes.length, 1); // both branches settled: connected
  assert.equal(state.voiceUi().hint.textContent, 'Preparing microphone…');
});

test('the mic branch launches while the worklet module branch is still open', async () => {
  const {context, state} = buildHarness();
  let releaseModule;
  state.modulePending = new Promise((resolve) => { releaseModule = resolve; });

  context.toggleVoice();
  await tick(); // the mic resolves: the module load is still pending

  assert.equal(state.micCalls, 1);
  assert.equal(state.streams.length, 1);
  assert.equal(state.addModuleCalls, 1);
  assert.equal(state.workletNodes.length, 0); // no graph before both branches settle

  releaseModule();
  await tick();
  await tick();
  assert.equal(state.workletNodes.length, 1);
});

test('all-zero chunks keep the button in the starting state', async () => {
  const {state} = buildHarness();
  const worklet = await state.arm();

  worklet.emitPcmCount(RATE, 0);
  worklet.emitPcmCount(RATE, 0);

  assert.deepEqual([...state.buttonClasses].sort(), ['bg-amber-600', 'border-amber-500']);
  assert.equal(state.voiceUi().hint.textContent, 'Preparing microphone…');
});

test('mic silence skips startup chunks, resets on all-zero PCM, then stops after 16 quiet chunks', async () => {
  const {state} = buildHarness();
  const {worklet, socket} = await armLive(state);
  socket.openSocket();
  for (let index = 0; index < 7; index += 1) worklet.emitPcmCount(2048, 8000); // the ready count
  socket.receiveMessage({type: 'partial', text: '\u4f60\u597d', samples: 2048});
  worklet.emitPcmCount(2048, 1); // two post-ready chunks are warmup
  worklet.emitPcmCount(2048, 1);
  for (let index = 0; index < 8; index += 1) worklet.emitPcmCount(2048, 1);
  worklet.emitPcmCount(2048, 0); // an all-zero chunk breaks the quiet run
  for (let index = 0; index < 15; index += 1) worklet.emitPcmCount(2048, 1);
  assert.equal(worklet.postMessageCalls.length, 0);
  worklet.emitPcmCount(2048, 1);

  const flush = worklet.postMessageCalls.at(-1);
  assert.equal(flush.type, 'flush');
  assert.deepEqual(state.toasts, [{msg: 'Microphone went silent for 2 s, recording stopped', isError: true}]);
  assert.equal(state.voiceUi().hint.textContent, 'Microphone went silent for 2 s, recording stopped');
  worklet.replyFlushed(flush.id);
  await tick();
  await tick();
  socket.receiveMessage({type: 'final', text: '\u597d'});
  await tick();
  await tick();

  assert.equal(state.input.value, '\u4f60\u597d');
  const [report] = state.startupReports();
  assert.equal(report.body.end, 'mic_silent');
  assert.ok(report.body.stop_ms !== null);
  assert.ok(report.body.text_ms !== null);
});

test('real sound from the first sample lights the recording state at the chunk that completes 800 ms', async () => {
  const {state} = buildHarness();
  const worklet = await state.arm();

  for (let index = 0; index < 6; index += 1) worklet.emitPcmCount(2048, 8000);
  assert.deepEqual([...state.buttonClasses].sort(), ['bg-amber-600', 'border-amber-500']); // 768 ms: still counting
  assert.equal(state.voiceUi().hint.textContent, 'Preparing microphone…');

  worklet.emitPcmCount(2048, 8000); // 896 ms of sound: the ready gate holds
  assert.deepEqual([...state.buttonClasses].sort(), ['bg-red-600', 'border-red-500']);
  assert.equal(state.voiceUi().hint.textContent, 'Speak now');

  worklet.emitPcmCount(RATE, 0); // later silence leaves the state alone
  assert.deepEqual([...state.buttonClasses].sort(), ['bg-red-600', 'border-red-500']);
});

test('the measured microphone placeholder holds the button amber until real sound streams past the ready count', async () => {
  const {state} = buildHarness();
  const worklet = await state.arm();
  const chunks = chunksOf(placeholderSoundStream());

  // Chunks 0-5 cover the 50 ms lead-in, the fading fragment and the zero
  // gap's start; the button stays amber through all of them.
  for (let index = 0; index < 6; index += 1) {
    worklet.emitPcm(chunks[index]);
    assert.deepEqual([...state.buttonClasses].sort(), ['bg-amber-600', 'border-amber-500'], `chunk ${index}`);
    assert.equal(state.voiceUi().hint.textContent, 'Preparing microphone…');
  }

  // Chunk 6 holds the gap's end and the first real sound: the count from the
  // first non-zero sample passes 800 ms and the chunk ends in sound, so red.
  worklet.emitPcm(chunks[6]);
  assert.deepEqual([...state.buttonClasses].sort(), ['bg-red-600', 'border-red-500']);
  assert.equal(state.voiceUi().hint.textContent, 'Speak now');
});

test('a placeholder whose zero gap runs at the ready count stays amber until a chunk ends in sound', async () => {
  const {state} = buildHarness();
  const worklet = await state.arm();
  // The gap runs to 10400 + 400 ms of samples, past the 800 ms count point
  // (first non-zero at 800 + 12800 = 13600): chunks 6 and 7 satisfy the count
  // but end inside the gap, so the button stays amber.
  const chunks = chunksOf(placeholderSoundStream({gapMs: 400}));

  for (let index = 0; index < 8; index += 1) {
    worklet.emitPcm(chunks[index]);
    assert.deepEqual([...state.buttonClasses].sort(), ['bg-amber-600', 'border-amber-500'], `chunk ${index}`);
    assert.equal(state.voiceUi().hint.textContent, 'Preparing microphone…');
  }

  worklet.emitPcm(chunks[8]); // the first chunk that ends in sound
  assert.deepEqual([...state.buttonClasses].sort(), ['bg-red-600', 'border-red-500']);
  assert.equal(state.voiceUi().hint.textContent, 'Speak now');
});

test('the recording keeps the chunks that arrived before the ready signal', async () => {
  const {state} = buildHarness();
  const worklet = await state.arm();

  worklet.emitPcmCount(2 * RATE, 0); // 2 s of digital zero before the sound
  worklet.emitPcmCount(RATE); // this chunk lights the recording state

  const upload = await state.stopWithFlush();
  const header = parseWavHeader(await sentWavBytes(upload));
  assert.equal(header.dataBytes, 3 * RATE * 2); // the silent prefix rides the WAV

  upload.respond(200, {text: 'ok'});
  await tick();
  await tick();
});

test('chunks update the level bar and the elapsed timer client-side', async () => {
  const {context, state} = buildHarness();
  const worklet = await state.arm();

  worklet.emitPcmCount(RATE, 12000); // 1 s of loud audio
  let ui = state.voiceUi();
  assert.equal(ui.fill.style.width, '100%');
  assert.equal(ui.timer.textContent, '0:01');

  worklet.emitPcmCount(RATE, 0); // 1 s of silence: the bar decays, the timer climbs
  ui = state.voiceUi();
  assert.equal(ui.fill.style.width, '80%');
  assert.equal(ui.timer.textContent, '0:02');
});

test('no request goes out while a recording runs past 5 s', async () => {
  const {state} = buildHarness();
  const worklet = await state.arm();

  worklet.emitPcmCount(FIVE_SECONDS + RATE);
  await tick();
  await tick();

  assert.equal(state.xhrs.length, 0); // the recording waits for its release
  assert.equal(state.input.value, '');
});

test('release assembles one 16 kHz PCM16 mono WAV and walks Uploading -> Decoding -> text', async () => {
  const {context, state} = buildHarness();
  const worklet = await state.arm();
  worklet.emitPcmCount(3 * RATE);
  worklet.emitPcmCount(FIVE_SECONDS, 0);

  const upload = await state.stopWithFlush();

  assert.equal(upload.url, '/api/voice/session-a');
  assert.equal(state.voiceUi().hint.textContent, 'Uploading...');
  assert.equal(upload.method, 'POST');
  const header = parseWavHeader(await sentWavBytes(upload));
  assert.equal(header.riff, 'RIFF');
  assert.equal(header.wave, 'WAVE');
  assert.equal(header.pcm, 1);
  assert.equal(header.channels, 1);
  assert.equal(header.sampleRate, RATE);
  assert.equal(header.bits, 16);
  assert.equal(header.dataBytes, (3 * RATE + FIVE_SECONDS) * 2);
  assert.equal(header.totalBytes, 44 + header.dataBytes);

  upload.completeUpload();
  assert.equal(state.voiceUi().hint.textContent, 'Decoding...');

  upload.respond(200, {text: '你好今天天气不错'});
  await tick();
  await tick();
  assert.equal(state.input.value, '你好今天天气不错');
  assert.deepEqual(state.chatFlags, ['voice']); // the upload's words are marked as voice input
  assert.equal(state.beforeunloadCount, 0); // idle again
  assert.deepEqual([...state.buttonClasses].sort(), ['bg-slate-800', 'border-slate-600']);

  context.toggleVoice();
  await tick();
  assert.equal(state.micCalls, 2); // success discarded the buffer: the next click re-arms
});

test('an HTTP error keeps the buffer and the next click retries the same audio', async () => {
  const {context, state} = buildHarness();
  const worklet = await state.arm();
  worklet.emitPcmCount(FIVE_SECONDS);

  const upload = await state.stopWithFlush();
  upload.respond(500, {error: 'speech inference failed: boom'});
  await tick();
  await tick();

  assert.deepEqual(state.toasts, [{msg: 'speech inference failed: boom', isError: true}]);
  assert.equal(state.voiceUi().hint.textContent, 'Upload failed — click to retry');
  assert.equal(state.beforeunloadCount, 0);

  context.toggleVoice(); // retry — startUpload awaits the settled devices first
  await tick();
  await tick();
  const retry = state.xhrs[state.xhrs.length - 1];
  assert.notEqual(retry, upload);
  assert.equal(retry.url, '/api/voice/session-a');
  assert.deepEqual(await sentWavBytes(retry), await sentWavBytes(upload)); // the same buffered audio re-uploads

  retry.respond(200, {text: '你好今天'});
  await tick();
  await tick();
  assert.equal(state.input.value, '你好今天');
});

test('a network error and a 60 s upload timeout both land in the retry state', async () => {
  const {context, state} = buildHarness();
  let worklet = await state.arm();
  worklet.emitPcmCount(FIVE_SECONDS);

  let upload = await state.stopWithFlush();
  upload.failNetwork();
  await tick();
  await tick();
  assert.deepEqual(state.toasts, [{msg: 'Voice request failed: network error', isError: true}]);
  assert.equal(state.voiceUi().hint.textContent, 'Upload failed — click to retry');

  context.toggleVoice(); // retry — startUpload awaits the settled devices first
  await tick();
  await tick();
  upload = state.xhrs[state.xhrs.length - 1];
  const timeoutTimer = state.timers.find((timer) => timer.ms === UPLOAD_TIMEOUT_MS && !timer.cleared);
  assert.ok(timeoutTimer, 'the upload arms a 60 s timeout');
  timeoutTimer.fn();
  await tick();
  await tick();
  assert.ok(upload.aborted);
  assert.deepEqual(state.toasts.slice(-1), [{msg: 'Voice upload timed out', isError: true}]);
  assert.equal(state.voiceUi().hint.textContent, 'Upload failed — click to retry');
});

test('a server 400 or 503 on the upload lands in the retry state with the server text', async () => {
  const {context, state} = buildHarness();
  const worklet = await state.arm();
  worklet.emitPcmCount(FIVE_SECONDS);

  const first = await state.stopWithFlush();
  first.respond(400, {error: 'voice recording exceeds the 300s limit'});
  await tick();
  await tick();
  assert.deepEqual(state.toasts.slice(-1), [{msg: 'voice recording exceeds the 300s limit', isError: true}]);
  assert.equal(state.voiceUi().hint.textContent, 'Upload failed — click to retry');
  assert.equal(state.beforeunloadCount, 0);

  context.toggleVoice(); // retry with the same buffer — the settled devices await first
  await tick();
  await tick();
  const second = state.xhrs[state.xhrs.length - 1];
  second.respond(503, {error: 'speech models are still downloading'});
  await tick();
  await tick();
  assert.deepEqual(state.toasts.slice(-1), [{msg: 'speech models are still downloading', isError: true}]);
  assert.equal(state.voiceUi().hint.textContent, 'Upload failed — click to retry');
  assert.equal(state.beforeunloadCount, 0);
});

test('a click while the upload is in flight cancels it and drops the buffer', async () => {
  const {context, state} = buildHarness();
  const worklet = await state.arm();
  worklet.emitPcmCount(FIVE_SECONDS);

  const upload = await state.stopWithFlush();
  assert.equal(state.beforeunloadCount, 1); // request in flight

  context.toggleVoice();
  assert.ok(upload.aborted);
  assert.deepEqual(state.toasts, [{msg: 'Voice upload canceled', isError: true}]);
  assert.equal(state.beforeunloadCount, 0);

  context.toggleVoice();
  await tick();
  assert.equal(state.micCalls, 2); // buffer discarded: the next click re-arms
});

test('the beforeunload guard engages while recording and disengages when idle', async () => {
  const {context, state} = buildHarness();
  const worklet = await state.arm();
  assert.equal(state.beforeunloadCount, 1);

  const upload = await state.stopWithFlush();
  assert.equal(state.beforeunloadCount, 1); // still in flight

  upload.respond(200, {text: 'done'});
  await tick();
  await tick();
  assert.equal(state.beforeunloadCount, 0);
});

test('recording auto-stops at the 5-minute cap and the upload trims to it', async () => {
  const {context, state} = buildHarness();
  const worklet = await state.arm();

  worklet.emitPcmCount(MAX_SAMPLES / 2);
  worklet.emitPcmCount(MAX_SAMPLES / 2);
  await tick();
  await tick();

  const upload = await state.stopWithFlush();
  const header = parseWavHeader(await sentWavBytes(upload));
  assert.equal(header.dataBytes, MAX_SAMPLES * 2); // trimmed to the server's cap

  upload.respond(200, {text: 'long dictation'});
  await tick();
  await tick();
  assert.equal(state.input.value, 'long dictation');
  assert.equal(state.beforeunloadCount, 0);
});

test('teardown aborts an in-flight upload and frees the slot', async () => {
  const {context, state} = buildHarness();
  const worklet = await state.arm();
  worklet.emitPcmCount(FIVE_SECONDS);

  const upload = await state.stopWithFlush();
  context.resetVoiceState();

  assert.ok(upload.aborted);
  assert.equal(state.streams[0].stopped, true);
  assert.equal(state.beforeunloadCount, 0);
  assert.deepEqual([...state.buttonClasses].sort(), ['bg-slate-800', 'border-slate-600']);
  assert.equal(state.voiceUi(), null);
  assert.deepEqual(state.chatFlags, [null]);

  upload.respond(200, {text: 'late'});
  await tick();
  await tick();
  assert.equal(state.input.value, ''); // released runs never touch the input
});

test('arming failure toasts the error, unlights the button, and frees the slot', async () => {
  const {context, state} = buildHarness({micError: new Error('boom')});

  await context.toggleVoice();
  assert.deepEqual(state.toasts, [{msg: 'Voice input failed: boom', isError: true}]);
  assert.equal(state.audioContexts.length, 1);
  assert.equal(state.audioContexts[0].closed, true); // the failed arm closes its context
  assert.deepEqual([...state.buttonClasses].sort(), ['bg-slate-800', 'border-slate-600']);
  assert.equal(state.voiceUi(), null);
  assert.equal(state.beforeunloadCount, 0);

  context.toggleVoice();
  await tick();
  assert.equal(state.micCalls, 2);
});

test('a worklet module failure stops the opened mic tracks and frees the slot', async () => {
  const {context, state} = buildHarness();
  state.moduleError = new Error('no module');

  await context.toggleVoice();
  assert.deepEqual(state.toasts, [{msg: 'Voice input failed: no module', isError: true}]);
  assert.equal(state.streams.length, 1); // the mic resolved while the module failed
  assert.equal(state.streams[0].stopped, true);
  assert.equal(state.audioContexts[0].closed, true);
  assert.deepEqual([...state.buttonClasses].sort(), ['bg-slate-800', 'border-slate-600']);

  state.moduleError = null;
  context.toggleVoice();
  await tick();
  assert.equal(state.micCalls, 2); // the slot is free for the next run
});

test('validation failure keeps the wording, slot empty, and button unlit', async () => {
  const {context, state} = buildHarness({sessionId: ''});

  await context.toggleVoice();
  assert.deepEqual(state.toasts, [{msg: 'Open a session before recording voice input', isError: true}]);
  assert.equal(state.micCalls, 0);
  assert.deepEqual([...state.buttonClasses].sort(), ['bg-slate-800', 'border-slate-600']);
});

// --- Live-preview backends ---------------------------------------------------

async function armLive(state, backendId = 'gemini') {
  state.storage['charliebot-voice-backend'] = backendId;
  const worklet = await state.arm();
  const socket = state.sockets[state.sockets.length - 1];
  return {worklet, socket};
}

test('a live backend opens the relay at recording start and replays pre-open chunks', async () => {
  const {context, state} = buildHarness();
  const {worklet, socket} = await armLive(state);

  assert.match(socket.url, /^ws:\/\/test-host\/ws\/voice\/session-a\?backend=gemini&run_id=[0-9a-f]{8}&token=test-token$/);
  assert.equal(socket.readyState, 0); // still connecting while arming
  worklet.emitPcmCount(RATE); // captured before the socket opens
  assert.deepEqual(socket.sentFrames, []); // nothing sent yet: it rides the open replay

  socket.openSocket();
  assert.equal(socket.sentFrames.length, 1);
  assert.equal(socket.sentFrames[0].byteLength, RATE * 2); // one binary PCM16 frame

  worklet.emitPcmCount(RATE, 4000);
  assert.equal(socket.sentFrames.length, 2); // later chunks stream as they arrive
});

test('live partials render in the scrolling grey region and preserve the ready cue', async () => {
  const {state} = buildHarness();
  const {worklet, socket} = await armLive(state);
  socket.openSocket();

  worklet.emitPcmCount(RATE); // the ready chunk: the hint names the backend
  assert.equal(state.voiceUi().hint.textContent, 'Speak now');
  state.voiceUi().partial.scrollHeight = 240;
  socket.receiveMessage({type: 'partial', text: '\u4f60\u597d', samples: 16000});
  assert.equal(state.voiceUi().partial.textContent, '\u4f60\u597d');
  assert.equal(state.voiceUi().partial.scrollTop, 240);
  assert.equal(state.voiceUi().partial.parentNode, state.overlayMap.get('voice-partial-overlay'));
  assert.equal(state.voiceUi().hint.parentNode.parentNode, state.voiceUi().partial.parentNode);
  assert.notEqual(state.voiceUi().hint.parentNode, state.voiceUi().partial.parentNode);
  assert.equal(state.input.value, ''); // partials never touch the input box
  state.firePageHide();
  const [report] = state.startupReports();
  assert.equal(report.body.partial_shown_ms.length, 1);
  assert.deepEqual(report.body.partial_samples, [16000]);
  assert.equal(report.body.chunk_sent_ms.length, 1);
});

test('chunks captured before the red light ride the WAV and the relay, and first_sound_ms keeps the first non-zero chunk', async () => {
  const {context, state} = buildHarness();
  const {worklet, socket} = await armLive(state);
  socket.openSocket();

  state.advance(10);
  worklet.emitPcmCount(2048, 0); // digital zero: the first frame, no sound yet
  state.advance(20);
  const stream = placeholderSoundStream();
  const chunks = chunksOf(stream);
  for (const chunk of chunks) worklet.emitPcm(chunk); // placeholder, gap, then sound through red
  assert.equal(state.voiceUi().hint.textContent, 'Speak now');

  const emittedSamples = 2048 + stream.length;
  const binaryFrames = socket.sentFrames.filter((frame) => typeof frame !== 'string');
  assert.equal(binaryFrames.length, 1 + chunks.length); // every chunk reached the relay
  assert.equal(binaryFrames.reduce((total, frame) => total + frame.byteLength, 0), emittedSamples * 2);

  await state.stopLive();
  const budgetMs = 2000 + (20 * emittedSamples) / RATE;
  state.timerByMs(budgetMs).fn(); // the budget expires into the stop state
  await tick();
  await tick();
  context.toggleVoice(); // the stop state's click starts the upload
  await tick();
  await tick();

  const upload = state.xhrs[state.xhrs.length - 1];
  const header = parseWavHeader(await sentWavBytes(upload));
  assert.equal(header.dataBytes, emittedSamples * 2); // the pre-red chunks ride the WAV

  upload.respond(200, {text: 'done'});
  await tick();
  await tick();

  const [report] = state.startupReports();
  assert.equal(report.body.reached, 'ready');
  assert.equal(report.body.first_frame_ms, 10);
  assert.equal(report.body.first_sound_ms, 30); // the first non-zero chunk's time
});

test('preview merge restores only preview-only spans and lets final rewrites win', () => {
  const {context} = buildHarness();
  assert.equal(context.mergeVoiceText('the old file', 'the file'), 'the old file');
  assert.equal(context.mergeVoiceText('I saw a bird', 'I saw the bird'), 'I saw the bird');
  assert.equal(context.mergeVoiceText('\u4eca\u5929\u597d\u4e86\u3002', '\u4eca\u5929\u597d\u3002'), '\u4eca\u5929\u597d\u4e86\u3002');
  assert.equal(context.mergeVoiceText('', '\u6700\u7ec8'), '\u6700\u7ec8');
});

test('the end frame waits for the device enumeration without delaying recording start', async () => {
  const {context, state} = buildHarness();
  let releaseEnumeration;
  state.enumeratePending = new Promise((resolve) => { releaseEnumeration = resolve; });
  const {worklet, socket} = await armLive(state);

  assert.equal(state.enumerateCalls, 1); // collection started at recording start
  assert.equal(state.voiceUi().hint.textContent, 'Preparing microphone…'); // already recording

  socket.openSocket();
  worklet.emitPcmCount(RATE);
  assert.equal(state.voiceUi().hint.textContent, 'Speak now'); // the ready chunk
  context.toggleVoice();
  const flush = worklet.postMessageCalls[worklet.postMessageCalls.length - 1];
  worklet.replyFlushed(flush.id);
  await tick();
  await tick();
  assert.deepEqual(socket.sentText(), []); // the enumeration is pending: no end frame yet

  releaseEnumeration(state.deviceList);
  await tick();
  await tick();
  assert.deepEqual(socket.sentText().map((frame) => JSON.parse(frame).type), ['end']);
});

test('an enumerateDevices rejection rides the end frame and the recording still completes', async () => {
  const {context, state} = buildHarness();
  state.enumerateError = new Error('permission denied');
  const {worklet, socket} = await armLive(state);
  socket.openSocket();
  worklet.emitPcmCount(2 * RATE);

  context.toggleVoice();
  const flush = worklet.postMessageCalls[worklet.postMessageCalls.length - 1];
  worklet.replyFlushed(flush.id);
  await tick();
  await tick();

  assert.deepEqual(socket.sentText().map((frame) => JSON.parse(frame)), [{
    type: 'end',
    devices: {
      input_device: 'Fake Mic', // the mic facts survive the enumeration failure
      capture_settings: FAKE_DEVICES.capture_settings,
      output_device: null,
      communications_output_device: null,
      device_error: 'permission denied',
    },
  }]);

  socket.receiveMessage({type: 'final', text: '\u5b8c\u6210'});
  await tick();
  await tick();
  assert.equal(state.input.value, '\u5b8c\u6210'); // the recording still completes
  assert.equal(state.xhrs.length, 0); // the relay archived it; no upload
});

test('a final inside the budget inserts once and ends the run with no upload', async () => {
  const {context, state} = buildHarness();
  const {worklet, socket} = await armLive(state);
  socket.openSocket();
  worklet.emitPcmCount(2 * RATE);
  socket.receiveMessage({type: 'partial', text: '\u4f60\u597d\u4e16', samples: 32000});

  context.toggleVoice();
  const flush = worklet.postMessageCalls[worklet.postMessageCalls.length - 1];
  worklet.replyFlushed(flush.id);
  await tick();
  await tick();
  assert.deepEqual(socket.sentText().map((frame) => JSON.parse(frame)), [
    {type: 'end', devices: FAKE_DEVICES},
  ]); // the relay is sealed, the devices ride the end frame
  assert.equal(state.xhrs.length, 0); // the recording waits for the final
  assert.equal(state.beforeunloadCount, 1); // the guard stays engaged through the wait

  socket.receiveMessage({type: 'final', text: '\u4f60\u597d\u4e16\u754c'});
  await tick();
  await tick();
  assert.ok(socket.closed); // the relay is done the moment the final lands
  assert.equal(state.input.value, '\u4f60\u597d\u4e16\u754c'); // inserted once
  assert.equal(state.voiceUi(), null); // the overlay is gone with the run
  assert.equal(state.xhrs.length, 0); // no upload: the relay archived the recording
  assert.equal(state.sendLockOpens, 0); // the send lock never engaged
  assert.equal(state.sendLockSettles, 0);
  assert.equal(state.beforeunloadCount, 0);

  await state.arm(); // the slot is free: the next click starts a new recording
  assert.equal(state.micCalls, 2);
});

test('an empty final inside the budget toasts and inserts nothing', async () => {
  const {context, state} = buildHarness();
  const {worklet, socket} = await armLive(state);
  socket.openSocket();
  worklet.emitPcmCount(RATE);

  context.toggleVoice();
  const flush = worklet.postMessageCalls[worklet.postMessageCalls.length - 1];
  worklet.replyFlushed(flush.id);
  await tick();
  await tick();

  socket.receiveMessage({type: 'final', text: ''});
  await tick();
  await tick();
  assert.ok(socket.closed);
  assert.equal(state.input.value, ''); // nothing inserted
  assert.equal(state.xhrs.length, 0); // no upload: the relay archived the recording
  assert.deepEqual(state.toasts, [{msg: 'No speech detected', isError: false}]);
  assert.equal(state.sendLockOpens, 0);

  await state.arm(); // the slot is free for a new recording
  assert.equal(state.micCalls, 2);
});

test('the relay final budget scales with the recording length', async () => {
  // Base 2000 ms plus 20 ms per recorded second, at the measured points and
  // at the cap (the 300 s recording auto-stops itself).
  for (const [seconds, budgetMs] of [[12.5, 2250], [201.6, 6032], [300, 8000]]) {
    const {context, state} = buildHarness();
    const {worklet, socket} = await armLive(state);
    socket.openSocket();
    worklet.emitPcmCount(seconds * RATE);

    const lastFrame = worklet.postMessageCalls[worklet.postMessageCalls.length - 1];
    if (!lastFrame || lastFrame.type !== 'flush') context.toggleVoice(); // the cap already stopped
    const flush = worklet.postMessageCalls[worklet.postMessageCalls.length - 1];
    assert.equal(flush.type, 'flush');
    worklet.replyFlushed(flush.id);
    await tick();
    await tick();

    const expiry = state.timerByMs(budgetMs);
    assert.ok(expiry, 'the budget for ' + seconds + ' s is ' + budgetMs + ' ms');
    expiry.fn(); // the expiry enters the stop state; no upload may start from it
    await tick();
    await tick();
    assert.equal(state.xhrs.length, 0);
  }
});

test('a 201.6 s live recording finalizes through the relay inside its scaled budget', async () => {
  const {state} = buildHarness();
  const {worklet, socket} = await armLive(state);
  socket.openSocket();
  worklet.emitPcmCount(201.6 * RATE);

  await state.stopLive();
  const expiry = state.timerByMs(6032);
  assert.ok(expiry, 'the budget grew with the recording');
  assert.equal(state.xhrs.length, 0); // the run waits for the final, no upload
  assert.equal(state.beforeunloadCount, 1); // the guard holds through the wait

  socket.receiveMessage({type: 'final', text: '\u4f60\u597d\u4e16\u754c'}); // the measured 2130 ms
  await tick();
  await tick();
  assert.equal(state.input.value, '\u4f60\u597d\u4e16\u754c'); // the relay's final owns the words
  assert.equal(state.xhrs.length, 0); // zero upload requests
  assert.ok(socket.closed);
  assert.equal(state.beforeunloadCount, 0);
  assert.equal(state.sendLockOpens, 0);
});

test('an error frame mid-recording stops visibly and one click uploads the recording', async () => {
  const {context, state} = buildHarness();
  const {worklet, socket} = await armLive(state);
  socket.openSocket();
  worklet.emitPcmCount(RATE);
  socket.receiveMessage({type: 'partial', text: '\u4f60\u597d', samples: 16000});

  socket.receiveMessage({type: 'error', message: 'backend exploded'});
  await tick();
  assert.ok(socket.closed); // the failed relay is done
  assert.equal(state.voiceUi().partial.textContent, '\u4f60\u597d'); // a relay failure leaves visible words available for merge
  const hint = state.voiceUi().hint.textContent;
  assert.ok(hint.includes('Gemini 3.5 Transcribe Live'), hint);
  assert.ok(hint.includes('backend exploded'), hint);
  assert.equal(state.xhrs.length, 0); // the failure never uploads by itself
  assert.equal(state.beforeunloadCount, 1); // still recording
  worklet.emitPcmCount(RATE); // capture keeps running

  await state.stopLive(); // at stop with a failed relay: the stop state at once
  assert.equal(state.xhrs.length, 0); // still no upload
  assert.ok(state.voiceUi().hint.textContent.includes('backend exploded'));
  assert.equal(state.beforeunloadCount, 1); // the guard stays engaged

  context.toggleVoice(); // one click
  await tick();
  await tick();
  assert.equal(state.xhrs.length, 1); // exactly one POST
  const upload = state.xhrs[0];
  assert.equal(upload.url, '/api/voice/session-a');
  assert.equal(upload.sentBody.get('backend'), 'gemini'); // the live backend id stays

  upload.respond(200, {text: 'after error'});
  await tick();
  await tick();
  assert.equal(state.input.value, 'after error');
  assert.equal(state.beforeunloadCount, 0);
});

test('a relay failure before the first sound keeps its reason when the ready chunk arrives', async () => {
  const {state} = buildHarness();
  const {worklet, socket} = await armLive(state);
  socket.openSocket();
  socket.receiveMessage({type: 'error', message: 'relay down early'});
  await tick();

  worklet.emitPcmCount(RATE);
  assert.deepEqual([...state.buttonClasses].sort(), ['bg-red-600', 'border-red-500']);
  const hint = state.voiceUi().hint.textContent;
  assert.ok(hint.includes('relay down early'), hint);
  assert.ok(!hint.includes('Speak now'), hint);
});

test('a lost socket mid-recording stops visibly and one click uploads the recording', async () => {
  const {context, state} = buildHarness();
  const {worklet, socket} = await armLive(state);
  socket.openSocket();
  worklet.emitPcmCount(RATE);

  socket.dropSocket();
  await tick();
  assert.equal(state.xhrs.length, 0); // the lost relay never uploads by itself
  const hint = state.voiceUi().hint.textContent;
  assert.ok(hint.includes('Gemini 3.5 Transcribe Live'), hint);
  assert.ok(hint.includes('connection lost'), hint);
  assert.equal(state.beforeunloadCount, 1); // still recording

  await state.stopLive(); // the stop state at once
  assert.equal(state.xhrs.length, 0);
  assert.equal(state.beforeunloadCount, 1);

  context.toggleVoice(); // one click
  await tick();
  await tick();
  assert.equal(state.xhrs.length, 1);
  const upload = state.xhrs[0];
  assert.equal(upload.sentBody.get('backend'), 'gemini');

  upload.respond(200, {text: 'after close'});
  await tick();
  await tick();
  assert.equal(state.input.value, 'after close');
  assert.equal(state.beforeunloadCount, 0);
});

test('a spent budget stops visibly and one click uploads the recording', async () => {
  const {context, state} = buildHarness();
  const {worklet, socket} = await armLive(state);
  socket.openSocket();
  worklet.emitPcmCount(21.6 * RATE); // 2432 ms of budget for this length

  await state.stopLive();
  assert.equal(state.xhrs.length, 0); // the run waits for the final

  state.timerByMs(2432).fn(); // the budget expires
  await tick();
  await tick();
  assert.equal(state.xhrs.length, 0); // expiry uploads nothing
  assert.ok(!socket.closed); // the relay stays open for a late final
  const hint = state.voiceUi().hint.textContent;
  assert.ok(hint.includes('Gemini 3.5 Transcribe Live'), hint);
  assert.ok(hint.includes('no final after 2.4 s, still waiting'), hint);
  assert.equal(state.beforeunloadCount, 1); // the guard stays engaged

  context.toggleVoice(); // one click
  await tick();
  await tick();
  assert.equal(state.xhrs.length, 1); // exactly one POST
  const upload = state.xhrs[0];
  assert.equal(upload.sentBody.get('backend'), 'gemini');

  upload.respond(200, {text: 'upload words'});
  await tick();
  await tick();
  assert.equal(state.input.value, 'upload words');
  assert.equal(state.beforeunloadCount, 0);
});

test('a spent budget keeps waiting and a final before the click still wins', async () => {
  const {state} = buildHarness();
  const {worklet, socket} = await armLive(state);
  socket.openSocket();
  worklet.emitPcmCount(RATE); // 2020 ms of budget for this length

  await state.stopLive();
  state.timerByMs(2020).fn(); // the budget expires
  await tick();
  await tick();
  assert.equal(state.xhrs.length, 0); // no upload
  assert.ok(!socket.closed); // the relay stayed open

  socket.receiveMessage({type: 'final', text: 'still mine'});
  await tick();
  await tick();
  assert.equal(state.input.value, 'still mine'); // inserted through the final path
  assert.equal(state.xhrs.length, 0); // zero POSTs
  assert.ok(socket.closed); // the relay closed with the run
  assert.equal(state.beforeunloadCount, 0); // the guard is released
  assert.equal(state.sendLockOpens, 0); // the send lock never engaged
});

test('a spent budget then a click uploads once and discards the late final', async () => {
  const {context, state} = buildHarness();
  const {worklet, socket} = await armLive(state);
  socket.openSocket();
  worklet.emitPcmCount(RATE);

  await state.stopLive();
  state.timerByMs(2020).fn(); // the budget expires
  await tick();
  await tick();
  assert.equal(state.xhrs.length, 0);

  context.toggleVoice(); // the stop state's click
  assert.ok(socket.closed); // the relay closes before any upload work starts
  await tick();
  await tick();
  assert.equal(state.xhrs.length, 1); // exactly one POST
  const upload = state.xhrs[0];
  assert.equal(upload.sentBody.get('backend'), 'gemini');

  socket.receiveMessage({type: 'final', text: 'too late'}); // the handlers are gone
  await tick();
  assert.equal(state.input.value, ''); // the late final is not inserted

  upload.respond(200, {text: 'upload words'});
  await tick();
  await tick();
  assert.equal(state.input.value, 'upload words'); // the upload result owns the input
  assert.equal(state.beforeunloadCount, 0);
});

test('the upload form carries the devices object beside the backend', async () => {
  const {state} = buildHarness();
  const worklet = await state.arm();
  worklet.emitPcmCount(RATE);

  const upload = await state.stopWithFlush();
  assert.equal(upload.sentBody.get('backend'), 'batch');
  assert.deepEqual(JSON.parse(upload.sentBody.get('devices')), FAKE_DEVICES);

  upload.respond(200, {text: 'words'});
  await tick();
  await tick();
  assert.equal(state.input.value, 'words');
});

test('the batch backend opens no relay and uploads right after stop', async () => {
  const {context, state} = buildHarness();
  const worklet = await state.arm();

  assert.equal(state.sockets.length, 0); // no relay for a non-live backend
  worklet.emitPcmCount(FIVE_SECONDS);
  assert.equal(state.voiceUi().hint.textContent, 'Speak now'); // the ready chunk lit it
  await tick();
  await tick();
  assert.equal(state.xhrs.length, 0); // nothing is sent before the stop

  const upload = await state.stopWithFlush();
  assert.equal(upload.sentBody.has('transcript'), false);
  assert.equal(upload.sentBody.get('backend'), 'batch');

  upload.respond(200, {text: 'recognized words'});
  await tick();
  await tick();
  assert.equal(state.input.value, 'recognized words');
});

test('an empty upload result after the stop-state click inserts nothing', async () => {
  const {context, state} = buildHarness();
  const {worklet, socket} = await armLive(state);
  socket.openSocket();
  worklet.emitPcmCount(RATE); // 2020 ms of budget for this length

  await state.stopLive();
  state.timerByMs(2020).fn(); // the budget expires
  await tick();
  await tick();

  context.toggleVoice(); // the stop state's click
  await tick();
  await tick();
  assert.equal(state.xhrs.length, 1); // exactly one POST

  state.xhrs[0].respond(200, {text: ''});
  await tick();
  await tick();
  assert.equal(state.input.value, ''); // the empty result inserted nothing
  assert.deepEqual(state.toasts, [{msg: 'No speech detected', isError: false}]);
});

test('the caret is disabled while a run is active and back on release', async () => {
  const {context, state} = buildHarness();
  const worklet = await state.arm();
  assert.equal(state.caret.disabled, true);

  const upload = await state.stopWithFlush();
  assert.equal(state.caret.disabled, true); // the upload is still in flight
  upload.respond(200, {text: 'done'});
  await tick();
  await tick();
  assert.equal(state.caret.disabled, false);

  const second = await state.arm(); // a second run locks the caret again
  assert.equal(state.caret.disabled, true);
  second.emitPcmCount(RATE);
  const retryUpload = await state.stopWithFlush();
  retryUpload.respond(500, {error: 'boom'});
  await tick();
  await tick();
  assert.equal(state.caret.disabled, true); // the retry state keeps the lock
});

// ---------------------------------------------------------------------------
// Startup report: each recording run posts one voice_startup body at its first
// exit, and the record's flag makes every later exit a no-op.
// ---------------------------------------------------------------------------

test('a normal recording reports ready and stop once with every step time filled', async () => {
  const {context, state} = buildHarness();
  // Hold both startup branches so the clock can move between the click, the
  // module, and the microphone.
  let resolveMic;
  let resolveModule;
  state.micPending = new Promise((resolve) => { resolveMic = resolve; });
  state.modulePending = new Promise((resolve) => { resolveModule = resolve; });
  context.toggleVoice();
  await tick();
  state.advance(20);
  resolveModule();
  await tick();
  state.advance(30);
  resolveMic(new state.FakeStream());
  await tick();
  await tick();
  await tick();
  const worklet = state.workletNodes[state.workletNodes.length - 1];
  state.advance(10);
  worklet.emitPcmCount(2048, 0);
  state.advance(20);
  worklet.emitPcmCount(2048, 8000); // first sound: first_sound_ms, still amber
  for (let index = 0; index < 6; index += 1) worklet.emitPcmCount(2048, 8000); // the ready count
  state.advance(40);
  const upload = await state.stopWithFlush();
  assert.equal(state.startupReports().length, 0); // the report follows insertion into the input
  upload.respond(200, {text: 'done'});
  await tick();
  await tick();

  const reports = state.startupReports();
  assert.equal(reports.length, 1);
  const {url, opts, body} = reports[0];
  assert.equal(url, '/api/voice/session-a/startup');
  assert.equal(opts.method, 'POST');
  assert.equal(opts.keepalive, true);
  assert.equal(opts.credentials, 'same-origin');
  assert.equal(opts.headers['Content-Type'], 'application/json');
  assert.equal(body.backend, 'batch');
  assert.equal(body.reached, 'ready');
  assert.equal(body.end, 'stop');
  assert.equal(body.error, null);
  assert.equal(body.mic_open_ms, 50);
  assert.equal(body.graph_ready_ms, 20);
  assert.equal(body.first_frame_ms, 60);
  assert.equal(body.first_sound_ms, 80);
  assert.equal(body.end_ms, 120);
  assert.equal(body.stop_ms, 120);
  assert.equal(body.text_ms, 120);
  assert.deepEqual(body.chunk_sent_ms, []);
  assert.deepEqual(body.partial_shown_ms, []);
  assert.deepEqual(body.partial_samples, []);
  assert.equal(body.frames, 8);
  assert.equal(body.samples, 8 * 2048);
  assert.equal(body.audio_context_state, 'running');
  assert.equal(body.audio_context_rate, 48000);
  assert.equal(body.audio_context_settled_state, 'running');
  assert.equal(body.audio_context_resume, 'not_needed');
  assert.equal(body.mic_permission, 'granted');
  assert.equal(body.track_ready_state, 'live');
  assert.equal(body.track_muted, false);
  assert.deepEqual(body.devices, FAKE_DEVICES);
  assert.equal(body.user_agent, 'TestAgent/1.0');
  assert.equal(typeof body.client_ts, 'string');
  assert.equal(state.consoleErrors.length, 0);
});

test('all-zero frames report silent with no first_sound_ms', async () => {
  const {state} = buildHarness();
  const worklet = await state.arm();
  worklet.emitPcmCount(2048, 0);
  worklet.emitPcmCount(2048, 0);
  const upload = await state.stopWithFlush();
  upload.respond(200, {text: ''});
  await tick();
  await tick();

  const [report] = state.startupReports();
  assert.equal(report.body.reached, 'silent');
  assert.equal(report.body.end, 'stop');
  assert.equal(report.body.first_sound_ms, null);
  assert.equal(report.body.frames, 2);
});

test('a stop before any audio frame reports no_frames with no first_frame_ms', async () => {
  const {state} = buildHarness();
  await state.arm();
  const upload = await state.stopWithFlush();
  upload.respond(200, {text: ''});
  await tick();
  await tick();

  const [report] = state.startupReports();
  assert.equal(report.body.reached, 'no_frames');
  assert.equal(report.body.end, 'stop');
  assert.equal(report.body.first_frame_ms, null);
  assert.equal(report.body.samples, 0);
});

test('a session switch during a hanging mic reports left once, before the mic returns', async () => {
  const {context, state} = buildHarness();
  let resolveMic;
  state.micPending = new Promise((resolve) => { resolveMic = resolve; });
  context.toggleVoice();
  await tick();
  await tick();

  context.resetVoiceState();
  await tick();
  let reports = state.startupReports();
  assert.equal(reports.length, 1);
  assert.equal(reports[0].body.reached, 'mic_opening');
  assert.equal(reports[0].body.end, 'left');
  assert.equal(reports[0].body.mic_open_ms, null);

  resolveMic(new state.FakeStream());
  await tick();
  await tick();
  await tick();
  reports = state.startupReports();
  assert.equal(reports.length, 1); // the late mic return adds no line
});

test('a graph rejection reports startup_error without waiting for a hanging mic', async () => {
  const {context, state} = buildHarness();
  let releaseMic;
  state.micPending = new Promise((resolve) => { releaseMic = resolve; });
  state.moduleError = new Error('module exploded');
  context.toggleVoice();
  await tick();
  await tick();

  let reports = state.startupReports();
  assert.equal(reports.length, 1);
  assert.equal(reports[0].body.end, 'startup_error');
  assert.ok(reports[0].body.error.startsWith('graph:'));
  assert.equal(state.audioContexts[0].closed, true);

  context.resetVoiceState();
  await tick();
  reports = state.startupReports();
  assert.equal(reports.length, 1); // the catch still waits, the switch adds no line
  const lateStream = new state.FakeStream();
  releaseMic(lateStream);
  await tick();
  await tick();
  assert.equal(lateStream.stopped, true);
});

test('the 5-minute auto-stop reports stop with the capped sample count', async () => {
  const {state} = buildHarness();
  const worklet = await state.arm();
  const chunk = RATE; // 1 s per chunk keeps the loop small
  for (let sent = 0; sent < MAX_SAMPLES / chunk; sent += 1) {
    worklet.emitPcmCount(chunk, 8000);
  }
  const flush = worklet.postMessageCalls.at(-1);
  assert.equal(flush.type, 'flush');
  worklet.replyFlushed(flush.id);
  await tick();
  await tick();
  const upload = state.xhrs.at(-1);
  upload.respond(200, {text: 'done'});
  await tick();
  await tick();

  const [report] = state.startupReports();
  assert.equal(report.body.end, 'stop');
  assert.equal(report.body.reached, 'ready');
  assert.equal(report.body.samples, MAX_SAMPLES);
  assert.equal(report.body.frames, MAX_SAMPLES / chunk);
});

test('a page close while the button is still amber reports page_closed once', async () => {
  const {state} = buildHarness();
  const worklet = await state.arm();
  worklet.emitPcmCount(2048, 0); // frames but no sound: the button stays amber

  state.firePageHide();
  state.firePageHide();

  const reports = state.startupReports();
  assert.equal(reports.length, 1);
  assert.equal(reports[0].body.reached, 'silent');
  assert.equal(reports[0].body.end, 'page_closed');
  assert.equal(state.consoleErrors.length, 0);
});

test('devices ride the report only once collected', async () => {
  const {state} = buildHarness();
  state.enumeratePending = new Promise(() => {}); // the enumeration never settles
  const worklet = await state.arm();
  worklet.emitPcmCount(2048, 8000);
  await state.stopWithFlush();
  state.firePageHide();

  const [report] = state.startupReports();
  assert.equal(report.body.devices, null);
});

test('a running engine reaches the recording phase with no resume beyond the click', async () => {
  const {state} = buildHarness();
  await state.arm();
  assert.equal(state.voiceUi().hint.textContent, 'Preparing microphone…');
  assert.equal(state.audioContexts[0].resumeCalls, 1); // the click's resume only

  const upload = await state.stopWithFlush();
  upload.respond(200, {text: ''});
  await tick();
  await tick();
  const [report] = state.startupReports();
  assert.equal(report.body.audio_context_settled_state, 'running');
  assert.equal(report.body.audio_context_resume, 'not_needed');
});

test('a suspended engine that starts on resume() reaches the recording phase and reports started', async () => {
  const {state} = buildHarness();
  state.audioContextStartState = 'suspended';
  // The click's resume does not start the engine here; the resume after both
  // branches settle does. That call's promise stays pending, so the statechange
  // must end the wait.
  state.audioContextResumeStarts = 2;
  state.audioContextResumePendingCalls.add(2);
  await state.arm();
  assert.equal(state.audioContexts[0].resumeCalls, 2);
  assert.equal(state.voiceUi().hint.textContent, 'Preparing microphone…');

  const upload = await state.stopWithFlush();
  upload.respond(200, {text: ''});
  await tick();
  await tick();
  const [report] = state.startupReports();
  assert.equal(report.body.reached, 'no_frames');
  assert.equal(report.body.end, 'stop');
  assert.equal(report.body.audio_context_state, 'running');
  assert.equal(report.body.audio_context_settled_state, 'suspended');
  assert.equal(report.body.audio_context_resume, 'started');
  assert.equal(state.consoleErrors.length, 0);
});

test('a suspended engine whose resume never settles ends at the bound with a startup error', async () => {
  const {context, state} = buildHarness();
  state.audioContextStartState = 'suspended';
  state.audioContextResumeHangs = true;
  context.toggleVoice();
  await tick();
  await tick();
  await tick();

  // The wait ends on the bound timer: the pending resume promise never settles.
  const bound = state.timerByMs(2000);
  assert.ok(bound);
  assert.equal(state.startupReports().length, 0);
  bound.fn();
  await tick();
  await tick();

  const [report] = state.startupReports();
  assert.equal(report.body.end, 'startup_error');
  assert.equal(report.body.reached, 'mic_opening');
  assert.equal(report.body.error, 'graph: the audio engine did not start');
  assert.equal(report.body.audio_context_settled_state, 'suspended');
  assert.equal(report.body.audio_context_resume, 'timed_out');
  assert.equal(state.workletNodes.length, 0); // no recording phase was entered
  assert.equal(state.audioContexts[0].closed, true);
  assert.equal(state.streams[0].stopped, true);
  assert.equal(state.buttonClasses.has('bg-amber-600'), false);
  assert.equal(state.buttonClasses.has('bg-slate-800'), true);
  assert.equal(state.overlayMap.has('voice-partial-overlay'), false);
  assert.equal(state.toasts.at(-1).isError, true);
});

test('a non-2xx startup response is reported to the console', async () => {
  const {state} = buildHarness();
  state.fetchResponse = {ok: false, status: 500};
  await state.arm();
  const upload = await state.stopWithFlush();
  upload.respond(200, {text: ''});
  await tick();
  await tick();

  assert.equal(state.startupReports().length, 1);
  assert.equal(state.consoleErrors.length, 1);
  assert.equal(state.consoleErrors[0][0], 'Voice startup report failed:');
});

function changeEngineState(context, state) {
  context.state = state;
  context.stateChangeListeners.forEach((listener) => listener({target: context}));
}

for (const interruption of ['suspended', 'interrupted']) {
  test(`a settled engine resumes from ${interruption} before its first chunk`, async () => {
    const {state} = buildHarness();
    const worklet = await state.arm();
    state.audioContextResumeStarts = 2;
    const engine = state.audioContexts[0];
    changeEngineState(engine, interruption);
    assert.equal(engine.resumeCalls, 2);
    assert.equal(engine.state, 'running');
    worklet.emitPcmCount(RATE, 8000);
    assert.ok(state.buttonClasses.has('bg-red-600'));
    assert.equal(state.timerByMs(10000), undefined);
    const upload = await state.stopWithFlush();
    upload.respond(200, {text: ''});
    await tick();
    assert.equal(engine.stateChangeListeners.size, 0);
    assert.equal(state.startupReports()[0].body.audio_context_resume, 'started');
  });
}

for (const [wait, reason] of [
  ['suspended', /engine/], ['no chunks', /no chunks/], ['zero', /zero/],
  ['microphone', /microphone/], ['worklet', /worklet/], ['scripts', /module/],
]) {
  test(`startup timeout releases capture and allows retry while waiting for ${wait}`, async () => {
    const {state, context} = buildHarness();
    let resolveMic;
    const scripts = context.loadPageScripts;
    if (wait === 'scripts') context.loadPageScripts = () => new Promise(() => {});
    if (wait === 'microphone') state.micPending = new Promise((resolve) => { resolveMic = resolve; });
    if (wait === 'worklet') state.modulePending = new Promise(() => {});
    const worklet = await state.arm();
    const engine = state.audioContexts[0];
    if (wait === 'zero') worklet.emitPcmCount(RATE, 0);
    if (wait === 'suspended') {
      state.audioContextResumeHangs = true;
      changeEngineState(engine, 'suspended');
    }
    const timer = state.timerByMs(2000) || state.timerByMs(10000);
    state.advance(timer.ms);
    timer.fn();
    await tick();
    assert.ok(state.buttonClasses.has('bg-slate-800'));
    assert.equal(state.toasts.at(-1).isError, true);
    assert.equal(engine.closed, true);
    assert.equal(engine.stateChangeListeners.size, 0);
    assert.equal(state.startupReports().length, 1);
    assert.match(state.startupReports()[0].body.error, reason);
    if (!resolveMic) assert.equal(state.streams[0].stopped, true);
    state.micPending = null;
    state.modulePending = null;
    state.audioContextResumeHangs = false;
    context.loadPageScripts = scripts;
    const retry = await state.arm();
    if (resolveMic) {
      const late = new state.FakeStream();
      resolveMic(late);
      await tick();
      assert.equal(late.stopped, true);
    }
    retry.emitPcmCount(RATE, 8000);
    assert.ok(state.buttonClasses.has('bg-red-600'));
    assert.equal(state.startupReports().length, 1);
  });
}

test('a pending prompt defers the deadline until grant even when the mic never opens', async () => {
  const {state} = buildHarness();
  state.permissionState = 'prompt';
  state.micPending = new Promise(() => {});
  await state.arm();
  state.advance(15000);
  assert.equal(state.timerByMs(10000), undefined);
  assert.ok(state.buttonClasses.has('bg-amber-600'));
  state.permissionStatus.state = 'granted';
  state.permissionStatus.onchange();
  state.advance(10000);
  state.timerByMs(10000).fn();
  assert.equal(state.startupReports()[0].body.mic_permission, 'granted');
  assert.equal(state.permissionStatus.onchange, null);
});

test('an unrecoverable interruption after the speak cue uploads the captured audio', async () => {
  const {state} = buildHarness();
  const worklet = await state.arm();
  worklet.emitPcmCount(RATE, 8000);
  state.audioContextResumeHangs = true;
  changeEngineState(state.audioContexts[0], 'interrupted');
  state.timerByMs(2000).fn();
  await tick();
  assert.equal(state.toasts.at(-1).isError, true);
  state.timerByMs(500).fn();
  await tick();
  assert.equal(state.xhrs.length, 1);
  state.xhrs[0].respond(200, {text: 'saved'});
  await tick();
  assert.equal(state.startupReports()[0].body.samples, RATE);
});

test('repeat interruptions are rate limited and teardown cancels a queued resume', async () => {
  const {state, context} = buildHarness();
  await state.arm();
  const engine = state.audioContexts[0];
  state.audioContextResumeStarts = 2;
  changeEngineState(engine, 'suspended');
  changeEngineState(engine, 'interrupted');
  changeEngineState(engine, 'suspended');
  assert.equal(engine.resumeCalls, 2);
  assert.ok(state.timerByMs(250));
  context.resetVoiceState();
  assert.equal(engine.stateChangeListeners.size, 0);
  assert.equal(state.timers.filter((timer) => !timer.cleared).length, 0);
  changeEngineState(engine, 'closed');
  assert.equal(engine.resumeCalls, 2);
  assert.equal(state.toasts.length, 0);
});

test('a suspended engine cannot end a pending permission prompt', async () => {
  const {state} = buildHarness();
  state.permissionState = 'prompt';
  let open;
  state.micPending = new Promise((resolve) => { open = resolve; });
  await state.arm();
  changeEngineState(state.audioContexts[0], 'suspended');
  assert.equal(state.timerByMs(2000), undefined);
  assert.equal(state.timerByMs(10000), undefined);
  state.advance(15000);
  changeEngineState(state.audioContexts[0], 'running');
  open(new state.FakeStream());
  await tick();
  assert.ok(state.timerByMs(10000));
  state.workletNodes[0].emitPcmCount(RATE, 8000);
  assert.ok(state.buttonClasses.has('bg-red-600'));
  assert.equal(state.timerByMs(10000), undefined);
});
