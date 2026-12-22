// --- Indicators -------------------------------------------------------------

function ensureVoiceOverlay() {
  const input = document.getElementById('msg-input');
  if (!input || !input.parentElement) return null;
  let overlay = document.getElementById('voice-partial-overlay');
  if (overlay) return collectVoiceOverlay(overlay);
  overlay = document.createElement('div');
  overlay.id = 'voice-partial-overlay';
  overlay.className = VOICE_OVERLAY_CLASS;
  const partial = document.createElement('div');
  partial.className = VOICE_PARTIAL_CLASS;
  overlay.appendChild(partial);
  const bar = document.createElement('div');
  bar.className = 'voice-level-bar';
  const fill = document.createElement('div');
  fill.className = 'voice-level-fill';
  bar.appendChild(fill);
  const meta = document.createElement('div');
  meta.className = 'voice-meta';
  const timer = document.createElement('span');
  timer.className = 'voice-timer';
  const hint = document.createElement('span');
  hint.className = 'voice-hint';
  meta.appendChild(timer);
  meta.appendChild(hint);
  overlay.appendChild(bar);
  overlay.appendChild(meta);
  input.parentElement.appendChild(overlay);
  return collectVoiceOverlay(overlay);
}

function collectVoiceOverlay(overlay) {
  // children is a live HTMLCollection, not an array: go through Array.from.
  const byClass = (name) => Array.from(overlay.children).find((child) => child.className === name) || null;
  const bar = byClass('voice-level-bar');
  const meta = byClass('voice-meta');
  return {
    partial: byClass(VOICE_PARTIAL_CLASS),
    fill: bar ? Array.from(bar.children).find((child) => child.className === 'voice-level-fill') : null,
    timer: meta ? Array.from(meta.children).find((child) => child.className === 'voice-timer') : null,
    hint: meta ? Array.from(meta.children).find((child) => child.className === 'voice-hint') : null,
  };
}

function updateVoiceIndicator(run) {
  if (!run.ui) return;
  const seconds = Math.floor(run.totalSamples / VOICE_SAMPLE_RATE);
  if (run.ui.timer) run.ui.timer.textContent = Math.floor(seconds / 60) + ':' + String(seconds % 60).padStart(2, '0');
}

function showVoiceHint(run, text) {
  if (run.ui && run.ui.hint) run.ui.hint.textContent = text;
}

function showVoicePartial(run, text, samples) {
  // Keep the latest grey preview for the final merge and scroll it into view.
  run.lastPartial = text;
  run.startup.partialShownMs.push(voiceStartupElapsed(run));
  run.startup.partialSamples.push(samples);
  if (run.ui && run.ui.partial) {
    run.ui.partial.textContent = text;
    run.ui.partial.scrollTop = run.ui.partial.scrollHeight;
  }
}

function updateVoiceLevel(run, samples) {
  // Per-chunk RMS mapped onto the bar, with a decay so silence falls instead of
  // snapping: pure client-side, no server round-trip.
  let sum = 0;
  let nonZero = false;
  for (let i = 0; i < samples.length; i++) {
    if (samples[i] !== 0) nonZero = true;
    const v = samples[i] / 32768;
    sum += v * v;
  }
  const rms = Math.sqrt(sum / Math.max(samples.length, 1));
  const level = Math.min(100, Math.round(rms * 400));
  run.level = Math.max(level, Math.round(run.level * 0.8));
  if (run.ui && run.ui.fill) run.ui.fill.style.width = run.level + '%';
  return {rms, nonZero};
}

// --- Page-leave guard -------------------------------------------------------
// Engaged while recording (including the stop flush), while a request is in
// flight, or while a stopped live recording sits in the stop state. In the stop
// state the buffer exists only in this browser until its click. Disengaged when
// idle. The popstate SPA branch in app.js is untouched: this is the generic
// page-leave path, so a reload cannot silently drop a recording.
let voiceLeaveGuardInstalled = false;

function onVoiceLeaveGuard(event) {
  event.preventDefault();
  event.returnValue = '';
}

function updateVoiceLeaveGuard() {
  const busy = activeVoiceRun && (activeVoiceRun.recording || activeVoiceRun.stopping ||
      activeVoiceRun.requestInFlight || activeVoiceRun.phase === VOICE_RUN_PHASE.STOP);
  if (busy && !voiceLeaveGuardInstalled) {
    window.addEventListener('beforeunload', onVoiceLeaveGuard);
    voiceLeaveGuardInstalled = true;
  } else if (!busy && voiceLeaveGuardInstalled) {
    window.removeEventListener('beforeunload', onVoiceLeaveGuard);
    voiceLeaveGuardInstalled = false;
  }
}

// --- Teardown ---------------------------------------------------------------

function resetVoiceState() {
  closeVoiceBackendMenu();
  // Teardown takes the run out of the slot first, then aborts it: pending
  // continuations die on the ownership check and no request outlives the view.
  const run = activeVoiceRun;
  activeVoiceRun = null;
  if (run) {
    sendVoiceStartup(run, run.startup.end || 'left');
    abortVoiceRun(run);
  }
  voiceInputBusy = false;
  setVoiceButtonState(VOICE_BUTTON_STATE.IDLE);
  updateVoiceMicTitle();
  removeVoiceOverlay();
  updateVoiceLeaveGuard();
  updateVoiceCaret();
  Chat.setInputMode(null);
}

function discardVoiceRecording(run, message) {
  releaseVoiceRun(run, 'left');
  if (message) showToast(message, true);
}

// End-of-run release for the run that owns the slot: tear down its resources,
// free the slot, and reset the button and overlay. Callers add any toast.
function releaseVoiceRun(run, end) {
  sendVoiceStartup(run, run.startup.end || end);
  abortVoiceRun(run);
  if (activeVoiceRun === run) activeVoiceRun = null;
  voiceInputBusy = false;
  clearVoiceUploadTimer(run);
  setVoiceButtonState(VOICE_BUTTON_STATE.IDLE);
  updateVoiceMicTitle();
  removeVoiceOverlay();
  updateVoiceLeaveGuard();
  updateVoiceCaret();
}

// Tear down every resource a run owns: capture graph, mic stream, and any
// in-flight upload. Idempotent, so an ownership-lost continuation and the
// teardown path can both call it. The later call only sees nulls.
function abortVoiceRun(run) {
  run.startRequest.cancelled = true;
  run.startRequest.stopWatching?.();
  cleanupVoiceCapture(run);
  closeVoiceRelay(run);
  abortVoiceUpload(run);
}

function abortVoiceUpload(run) {
  clearVoiceUploadTimer(run);
  const xhr = run.xhr;
  run.xhr = null;
  if (!xhr) return;
  xhr.abort();
  // An xhr still held here means its startUpload window never settled. The
  // abort's own callbacks die on the ownership guard, so the cancel and the
  // session-switch teardown settle the count at this one spot.
  inputWorkSettled(VOICE_TRANSCRIBE_IN_FLIGHT_MESSAGE);
}

function cleanupVoiceCapture(run) {
  if (run.sourceNode) {
    try { run.sourceNode.disconnect(); } catch (err) { console.warn('Voice source disconnect failed:', err); }
    run.sourceNode = null;
  }
  if (run.workletNode) {
    run.workletNode.port.onmessage = null;
    try { run.workletNode.disconnect(); } catch (err) { console.warn('Voice worklet disconnect failed:', err); }
    run.workletNode = null;
  }
  if (run.audioContext) {
    const ctx = run.audioContext;
    run.startup.audioContextState = ctx.state;
    run.startup.audioContextRate = ctx.sampleRate;
    run.audioContext = null;
    ctx.close().catch((err) => console.warn('Voice audio context close failed:', err));
  }
  if (run.stream) {
    const tracks = run.stream.getTracks();
    const audioTrack = run.stream.getAudioTracks()[0];
    if (audioTrack) {
      run.startup.trackReadyState = audioTrack.readyState;
      run.startup.trackMuted = audioTrack.muted;
    }
    tracks.forEach((track) => track.stop());
    run.stream = null;
  }
  run.flushResolvers.forEach((resolve) => resolve());
  run.flushResolvers.clear();
}

function removeVoiceOverlay() {
  document.getElementById('voice-partial-overlay')?.remove();
}

// The page-close report listens from here, before any run exists. The mic's
// tooltip, the composer's ⋯ menu entry and the dictated-message badge belong
// to the page's voice-events part, which runs before this file loads.
window.addEventListener('pagehide', onVoicePageHide);

// A run ends with the session view it belongs to.
document.addEventListener('charliebot:session-view-teardown', resetVoiceState);
