// Voice input's page-level registration.
//
// The recording module is a static file, and the first use of the mic, the
// caret or the composer's ⋯ entry loads it (loadVoiceInput below). What a page
// load must already show stays here. That covers the badge of a dictated
// message, the mic's backend tooltip, and the ⋯ menu entry phones use to pick
// a backend.
const VOICE_INPUT_MODE = 'voice';
// Where the caret's choice lives. The server default backs a stored id whose
// credential is unset; a stored id with no entry fails at use instead.
const VOICE_BACKEND_STORAGE_KEY = 'charliebot-voice-backend';
// On phones the caret is hidden and the composer's ⋯ menu carries this entry
// instead. The entry opens the same menu the caret does.
const VOICE_OVERFLOW_MENU_ID = 'overflow-menu';
const VOICE_OVERFLOW_ENTRY_ID = 'voice-backend-menu-entry';

// The choices ride the page as VOICE_BACKENDS (id, label, livePartials,
// unavailableReason) with the server's VOICE_DEFAULT_BACKEND and VOICE_CONFIG_FILE, the configuration file in use. VOICE_BACKENDS
// lists only the backends this host configured. The user's pick lives in
// localStorage.

// The backend a run starts with, and why none can start. A stored pick is the
// user's own choice: an id this host did not configure fails at use, and no
// other backend stands in for it. A stored row whose credential is missing
// falls back to the server default, and the stored id stays put, so a credential
// that arrives later re-activates it on the next page load.
function voiceBackendChoice() {
  const stored = localStorage.getItem(VOICE_BACKEND_STORAGE_KEY);
  if (stored) {
    const storedEntry = VOICE_BACKENDS.find((entry) => entry.id === stored);
    if (!storedEntry) return {entry: null, error: missingVoiceBackendEntryReason(stored)};
    if (!storedEntry.unavailableReason) return {entry: storedEntry, error: null};
  }
  if (!VOICE_DEFAULT_BACKEND) return {entry: null, error: 'voice.default_backend is not set in ' + VOICE_CONFIG_FILE};
  const defaultEntry = VOICE_BACKENDS.find((entry) => entry.id === VOICE_DEFAULT_BACKEND);
  if (!defaultEntry) return {entry: null, error: missingVoiceBackendEntryReason(VOICE_DEFAULT_BACKEND)};
  return {entry: defaultEntry, error: null};
}

// The same reason the server gives for an id with no `voice.backends` entry (VoiceSettings::backend).
function missingVoiceBackendEntryReason(id) {
  return 'voice.backends.' + id + ' is not configured in ' + VOICE_CONFIG_FILE;
}

function selectedVoiceBackend() {
  return voiceBackendChoice().entry;
}

function updateVoiceMicTitle() {
  const btn = document.getElementById('voice-btn');
  const selected = selectedVoiceBackend();
  if (btn && selected) btn.title = 'Voice input · ' + selected.label;
}

let voiceInputBusy = false;
let voiceInputStartPending = null;

// The first-click state is visible before the lazy module arrives.
function setVoiceButtonState(state) {
  const button = document.getElementById('voice-btn');
  let classes;
  switch (state) {
    case 'starting':
      classes = ['bg-amber-600', 'border-amber-500'];
      button.title = 'Preparing microphone…';
      break;
    case 'recording':
      classes = ['bg-red-600', 'border-red-500'];
      button.title = 'Speak now';
      break;
    case 'idle':
      classes = ['bg-slate-800', 'border-slate-600'];
      button.title = 'Voice input';
      break;
    default:
      throw new Error('Unknown voice button state: ' + state);
  }
  button.classList.remove('bg-slate-800', 'border-slate-600', 'bg-amber-600', 'border-amber-500',
      'bg-red-600', 'border-red-500');
  button.classList.add(...classes);
  button.dataset.state = state;
  button.setAttribute('aria-label', button.title);
}

// One promise per key: a second caller joins a pending request. The stylesheet
// and module start together. Neither delays the other.
function loadVoiceInput({downloadTogether = true} = {}) {
  return Promise.all([
    loadPageStyles('voice', ['/static/features/voice/voice-overlay.css']),
    loadPageScripts('voice', [
      '/static/features/voice/voice-backend-menu.js',
      '/static/features/voice/voice-input.js',
      '/static/features/voice/voice-transport.js',
      '/static/features/voice/voice-overlay.js',
    ], {downloadTogether}),
  ]);
}

const VOICE_SAMPLE_RATE = 16000;
const VOICE_MAX_SAMPLES = 5 * 60 * VOICE_SAMPLE_RATE; // the server's recording cap

// The run id of one recording: eight lowercase hex characters, the suffix the
// server keeps every file of the run under. One draw of Math.random is enough —
// the id is not a secret and only has to stay unique among the recordings of
// one session.
function newVoiceRunId() {
  return Math.floor(Math.random() * 2 ** 32).toString(16).padStart(8, '0');
}

function newVoiceStartup(clickedAt) {
  return {
    clickedAt,
    reached: 'mic_opening',
    end: null,
    error: null,
    stopMs: null,
    textMs: null,
    chunkSentMs: [],
    partialShownMs: [],
    partialSamples: [],
    micOpenMs: null,
    graphReadyMs: null,
    audioContextSettledState: null,
    audioContextResume: null,
    audioContextState: null,
    audioContextRate: null,
    trackReadyState: null,
    trackMuted: null,
    firstFrameMs: null,
    firstSoundMs: null,
    frames: 0,
    micPermission: null,
    sent: false,
  };
}

// Milliseconds from the click, on the page's monotonic clock, which no clock
// adjustment moves.
function voiceStartupElapsed(run) {
  return Math.max(0, Math.round(performance.now() - run.startup.clickedAt));
}

// The body of one voice_startup line: the run's startup record plus the audio
// and microphone state at this moment. Devices rides only once the collection
// has settled, and the send never waits for it.
function voiceStartupBody(run) {
  const startup = run.startup;
  const context = run.audioContext;
  const track = run.stream ? run.stream.getAudioTracks()[0] : null;
  return {
    run_id: run.runId,
    backend: run.backend.id,
    reached: startup.reached,
    end: startup.end,
    error: startup.error,
    mic_open_ms: startup.micOpenMs,
    graph_ready_ms: startup.graphReadyMs,
    first_frame_ms: startup.firstFrameMs,
    first_sound_ms: startup.firstSoundMs,
    end_ms: voiceStartupElapsed(run),
    stop_ms: startup.stopMs,
    text_ms: startup.textMs,
    chunk_sent_ms: startup.chunkSentMs,
    partial_shown_ms: startup.partialShownMs,
    partial_samples: startup.partialSamples,
    frames: startup.frames,
    samples: Math.min(run.totalSamples, VOICE_MAX_SAMPLES),
    audio_context_state: startup.audioContextState || (context ? context.state : null),
    audio_context_rate: startup.audioContextRate || (context ? context.sampleRate : null),
    audio_context_settled_state: startup.audioContextSettledState,
    audio_context_resume: startup.audioContextResume,
    mic_permission: startup.micPermission,
    track_ready_state: startup.trackReadyState || (track ? track.readyState : null),
    track_muted: startup.trackMuted === null ? (track ? track.muted : null) : startup.trackMuted,
    devices: run.devices,
    user_agent: navigator.userAgent,
    client_ts: new Date().toISOString(),
  };
}

// The one send: the record's flag makes every call after the first a no-op, so
// each run writes exactly one line. Keepalive lets a page-close report outlive
// the page, and only a report from a live page names its own failure.
function sendVoiceStartup(run, end) {
  const startup = run.startup;
  if (startup.sent) return;
  startup.sent = true;
  if (startup.end === null || end === 'page_closed') startup.end = end;
  const report = end !== 'page_closed';
  fetch(`/api/voice/${encodeURIComponent(run.sessionId)}/startup`, {
    method: 'POST',
    headers: JSON_HEADERS,
    body: JSON.stringify(voiceStartupBody(run)),
    keepalive: true,
    credentials: 'same-origin',
  }).then((response) => {
    if (report && !response.ok) console.error('Voice startup report failed:', response.status);
  }).catch((err) => {
    if (report) console.error('Voice startup report failed:', err);
  });
}

const VOICE_NO_SOUND = 'No sound came from the microphone. Click the microphone again to retry.';

// A failed startup step's error text: its name when that name says something
// (NotAllowedError), else its message.
function voiceStartupErrorText(err) {
  const message = err && err.message ? err.message : String(err);
  const name = err && err.name ? err.name : '';
  return name && name !== 'Error' ? name + ': ' + message : message;
}

const VOICE_STARTUP_BOUND_MS = 10000;
const VOICE_CONTEXT_RESUME_BOUND_MS = 2000;
const VOICE_RESUME_INTERVAL_MS = 250;

async function resumeVoiceContext(context) {
  try {
    await context.resume();
  } catch (error) {
    console.warn('Voice audio engine resume failed:', error);
  }
}

// The browser can suspend the engine again as soon as it resumes. Space attempts
// apart and use the engine state, since resume() itself may never settle.
function watchVoiceContext(request) {
  const context = request.audioContext;
  let lastAttempt = -Infinity;
  let retry = null;
  let bound = null;
  let onRunning = null;
  const attempt = () => {
    retry = null;
    if (context.state === 'running') return;
    lastAttempt = performance.now();
    resumeVoiceContext(context);
  };
  const changed = () => {
    if (context.state === 'running') {
      clearTimeout(retry);
      clearTimeout(bound);
      retry = bound = null;
      if (lastAttempt !== -Infinity) request.startup.audioContextResume = 'started';
      onRunning?.();
      onRunning = null;
      return;
    }
    if (bound !== null || retry !== null) return;
    // The two-second wait applies once both startup branches have settled.
    // Until then the click deadline owns the wait, including permission prompts.
    if (request.onFailure) {
      bound = setTimeout(() => {
        if (context.state === 'running') return changed();
        request.startup.audioContextResume = 'timed_out';
        request.onFailure();
      }, VOICE_CONTEXT_RESUME_BOUND_MS);
    }
    const delay = lastAttempt + VOICE_RESUME_INTERVAL_MS - performance.now();
    if (delay > 0) retry = setTimeout(attempt, delay);
    else attempt();
  };
  request.waitForRunning = () => new Promise((resolve) => {
    onRunning = resolve;
    clearTimeout(retry);
    retry = null;
    changed();
  });
  context.addEventListener('statechange', changed);
  request.stopWatching = () => {
    request.stopDeadline();
    context.removeEventListener('statechange', changed);
    clearTimeout(retry);
    clearTimeout(bound);
    onRunning?.();
    onRunning = null;
  };
}

function watchVoiceStartup(request) {
  let timer;
  let prompt = null;
  const expire = () => {
    if (request.cancelled || timer === null) return;
    if (request.runStarted) {
      expireVoiceStartup(request);
      return;
    }
    request.startup.error = 'voice module did not load';
    sendVoiceStartup({...request, runId: newVoiceRunId(), totalSamples: 0, devices: null}, 'startup_error');
    cancelPendingVoiceInput();
    showToast(VOICE_NO_SOUND, true, {aboveComposer: true});
  };
  const arm = (delay) => { timer = setTimeout(expire, delay); };
  const finishPrompt = () => {
    if (!prompt) return;
    prompt.onchange = null;
    prompt = null;
    setVoiceButtonState('starting');
    arm(VOICE_STARTUP_BOUND_MS);
  };
  request.stopDeadline = () => {
    clearTimeout(timer);
    timer = null;
    if (prompt) prompt.onchange = null;
    prompt = null;
  };
  request.micSettled = () => {
    request.micDone = true;
    finishPrompt();
  };
  arm(Math.max(0, VOICE_STARTUP_BOUND_MS - (performance.now() - request.clickedAt)));
  if (!navigator.permissions?.query) return;
  navigator.permissions.query({name: 'microphone'}).then((status) => {
    if (request.cancelled || timer === null) return;
    request.startup.micPermission = status.state;
    if (status.state !== 'prompt' || request.micDone) return;
    prompt = status;
    clearTimeout(timer);
    timer = null;
    status.onchange = () => {
      request.startup.micPermission = status.state;
      if (status.state !== 'prompt') finishPrompt();
    };
    const button = document.getElementById('voice-btn');
    button.title = 'Allow the microphone in Chrome’s prompt';
    button.setAttribute('aria-label', button.title);
  }).catch((error) => console.warn('Voice microphone permission query failed:', error));
}

function openVoiceInput() {
  if (voiceInputStartPending) return;
  if (voiceInputBusy) {
    loadVoiceInput().then(() => toggleVoice()).catch(handleVoiceInputLoadError);
    return;
  }
  if (!SESSION_ID) {
    showToast('Open a session before recording voice input', true);
    return;
  }
  // With no backend that can start a run, the click names the missing key before it asks for the microphone.
  const choice = voiceBackendChoice();
  if (!choice.entry) {
    showToast('Voice input needs a backend: ' + choice.error, true);
    return;
  }
  if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia) {
    showToast('Microphone access is not available. Use HTTPS or a supported browser.', true);
    return;
  }
  const AudioContextCtor = window.AudioContext || window.webkitAudioContext;
  if (!AudioContextCtor) {
    showToast('Audio capture is not available in this browser', true);
    return;
  }

  const clickedAt = performance.now();
  const request = {
    clickedAt,
    sessionId: SESSION_ID,
    backend: choice.entry,
    startup: newVoiceStartup(clickedAt),
    stream: null,
    micDone: false,
    micResultPromise: null,
    audioContext: null,
    runStarted: false,
    cancelled: false,
  };
  voiceInputStartPending = request;
  setVoiceButtonState('starting');

  const fail = (error) => {
    if (voiceInputStartPending !== request) return;
    cancelPendingVoiceInput();
    showToast('Voice input failed: ' + voiceStartupErrorText(error), true);
  };
  try {
    request.audioContext = new AudioContextCtor();
  } catch (error) {
    fail(error);
    return;
  }
  watchVoiceStartup(request);
  watchVoiceContext(request);
  resumeVoiceContext(request.audioContext);
  let micPromise;
  try {
    micPromise = navigator.mediaDevices.getUserMedia({
      audio: {channelCount: 1, echoCancellation: true, noiseSuppression: true, autoGainControl: true},
    });
  } catch (error) {
    micPromise = Promise.reject(error);
  }
  request.micResultPromise = Promise.resolve(micPromise).then((stream) => {
    if (request.cancelled) {
      stream.getTracks().forEach((track) => track.stop());
      return {cancelled: true};
    }
    request.micSettled();
    request.stream = stream;
    request.startup.micOpenMs = voiceStartupElapsed(request);
    return {stream};
  }, (error) => {
    request.micSettled();
    return {error};
  });
  loadVoiceInput().then(() => {
    if (voiceInputStartPending !== request) return;
    request.runStarted = true;
    voiceInputStartPending = null;
    toggleVoice(request).catch(handleVoiceInputLoadError);
  }, fail);
}

function handleVoiceInputLoadError(error) {
  console.error('Voice input failed:', error);
  showToast('Voice input failed: ' + error.message, true);
}

function cancelPendingVoiceInput() {
  const request = voiceInputStartPending;
  if (!request) return;
  voiceInputStartPending = null;
  request.cancelled = true;
  request.stopWatching?.();
  setVoiceButtonState('idle');
  updateVoiceMicTitle();
  request.stream?.getTracks().forEach((track) => track.stop());
  request.audioContext?.close().catch((error) => console.error('Voice audio engine close failed:', error));
}

function toggleVoiceBackend() {
  loadVoiceInput().then(() => toggleVoiceBackendMenu()).catch(handleVoiceInputLoadError);
}

// The composer's ⋯ menu entry, created by this package so the core template
// names nothing it defines. Opening it closes the ⋯ menu first. It drives the
// one backend menu, which belongs to the recording module.
function ensureVoiceBackendEntry() {
  const overflow = document.getElementById(VOICE_OVERFLOW_MENU_ID);
  if (!overflow || document.getElementById(VOICE_OVERFLOW_ENTRY_ID)) return;
  const entry = document.createElement('button');
  entry.type = 'button';
  entry.id = VOICE_OVERFLOW_ENTRY_ID;
  entry.textContent = 'Voice backend';
  entry.onclick = () => {
    overflow.classList.remove('show');
    loadVoiceInput().then(() => openVoiceBackendMenu()).catch(handleVoiceInputLoadError);
  };
  overflow.appendChild(entry);
}

// A dictated message's bubble carries the microphone badge from the first
// paint, before any recording loads the module.
Chat.registerInputMode(VOICE_INPUT_MODE, cbIcon('voice', 12) + ' Voice');
updateVoiceMicTitle();
ensureVoiceBackendEntry();

window.addEventListener('pagehide', cancelPendingVoiceInput);
document.addEventListener('charliebot:session-view-teardown', cancelPendingVoiceInput);
window.addEventListener('load', () => {
  if (typeof window.requestIdleCallback === 'function') {
    window.requestIdleCallback(() => {
      loadVoiceInput({downloadTogether: false}).catch(handleVoiceInputLoadError);
    });
  }
}, {once: true});
