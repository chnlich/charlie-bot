// ---------------------------------------------------------------------------
// Voice input: record locally, then use the selected backend's live relay or upload
// ---------------------------------------------------------------------------
// One recording = one run object owning its mic stream, capture graph, local PCM
// buffer, and at most one in-flight upload request. The page-level click handler
// starts the mic request. This module claims the run slot when the module arrives.
// Every asynchronous continuation checks that the slot still belongs to it.
//
// The recording itself never touches the persistence path. The worklet's 16 kHz
// PCM chunks append to a local buffer, and the level bar plus elapsed timer are
// computed from those chunks client-side. On release the whole buffer assembles
// into a WAV and uploads once. The server persists it and returns the full text.
// Every failure keeps the buffer and offers retry. Only success or an explicit
// cancel discards it.
//
// The backend comes from the caret menu beside the microphone (the choices ride
// the page as VOICE_BACKENDS). With a backend whose livePartials is true the
// same chunks also stream to the server's preview relay (/ws/voice/{session}).
// That relay forwards the backend's partials while speaking and keeps the
// audio. On stop the run waits for the relay's final inside a budget that grows
// with the recording. The budget is 2 s plus 20 ms per recorded second, because
// the backend needs longer to finalize longer recordings. Receiving the final
// means the relay has already archived the recording: the words go in and the
// run ends with no upload. A live recording that ends with no final never uploads
// on its own. The run enters the stop state, where the buffer stays, and the hint
// names the backend and the reason. One click on the voice button starts the
// upload whose transcript owns the text. The budget expiry itself is not a
// failure:
// the relay stays open, so a final arriving before that click still wins and
// ends the run with no upload. A relay failure (an error frame, a lost socket,
// a failed end send) never starts an upload either. During recording the reason
// lands in the hint at once and the recording continues. At stop the run enters
// the stop state. On a non-live backend the whole buffer assembles
// into a WAV and uploads once, right after stop. The server then archives the
// recording and returns the full text. No request goes out mid-recording.
let activeVoiceRun = null;

const VOICE_CHUNK_SAMPLES = 2048; // 128 ms of audio per worklet chunk
// The upload-phase budget: past it the request aborts into the retry state. The
// decode wait after the body is sent is unbounded but visible ("Decoding...").
const VOICE_UPLOAD_TIMEOUT_MS = 60 * 1000;
// The send gate's message while a transcription window (upload + decode) is open.
const VOICE_TRANSCRIBE_IN_FLIGHT_MESSAGE = 'Please wait for the voice transcription to finish';
// The preview relay's final budget after the end frame: a base plus 20 ms per
// recorded second. The backend needs longer to finalize longer recordings, so
// the budget grows with the run. A fixed wait is either too short for long
// recordings or too long for short ones.
const VOICE_RELAY_FINAL_BUDGET_BASE_MS = 2 * 1000;
const VOICE_RELAY_FINAL_BUDGET_PER_SECOND_MS = 20;
// WebSocket readyState OPEN: relay chunks go out only on an open socket. The
// chunks captured before that ride the open event's replay.
const VOICE_WS_OPEN = 1;
// The states `run.phase` takes. A live recording enters the stop state when it
// ends with no final. An upload that fails enters the retry state with its
// buffer kept. Every read and write of the phase names a member here.
const VOICE_RUN_PHASE = {
  IDLE: 'idle',
  RECORDING: 'recording',
  STOP: 'stop',
  UPLOADING: 'uploading',
  DECODING: 'decoding',
  RETRY: 'retry',
};
// The states the voice button shows: amber from the click until real sound
// holds the ready gate, red after, and slate for the idle button between runs.
const VOICE_BUTTON_STATE = {
  STARTING: 'starting',
  RECORDING: 'recording',
  IDLE: 'idle',
};

// The speak cue's gate, counted in samples at VOICE_SAMPLE_RATE. Measured on
// 513 saved recordings, some microphones open with a placeholder instead of
// real sound: about 50 ms of digital zero, then about 600 ms in which one
// 8 ms fragment repeats and fades, then 60-180 ms of digital zero, and only
// then the real sound. A first-non-zero rule lit the button red about
// 650 ms before real sound in all 160 such recordings, and the words spoken
// in that span never reached the recording. Red therefore waits for 800 ms of
// samples counted from the first non-zero sample, on a chunk whose last
// 10 ms still hold sound: a zero gap inside the count keeps the button amber.
const VOICE_READY_SOUND_SAMPLES = (VOICE_SAMPLE_RATE * 800) / 1000;
const VOICE_READY_TAIL_SAMPLES = (VOICE_SAMPLE_RATE * 10) / 1000;

const VOICE_HINT_LISTENING = 'Speak now';
const VOICE_HINT_WAITING = 'Preparing microphone…';
const VOICE_HINT_MIC_SILENT = 'Microphone went silent for 2 s, recording stopped';
const VOICE_SILENCE_THRESHOLD = 32768 * Math.pow(10, -75 / 20);
const VOICE_SILENCE_WARMUP_CHUNKS = 2;
const VOICE_SILENCE_CHUNKS = 16;
const VOICE_HINT_UPLOADING = 'Uploading...';
const VOICE_HINT_DECODING = 'Decoding...';
const VOICE_HINT_RETRY = 'Upload failed — click to retry';

const VOICE_OVERLAY_CLASS = 'absolute left-0 right-0 bottom-full mb-2 rounded-lg border border-blue-500/40 bg-slate-800 px-3 py-2 text-sm text-slate-100 shadow-lg';
// Not-yet-final words from the preview relay: grey, above the level bar.
const VOICE_PARTIAL_CLASS = 'voice-partial-text text-sm text-slate-400 whitespace-pre-wrap break-words max-h-28 overflow-y-auto';
const VOICE_WORKLET_SOURCE = `
class VoiceCaptureProcessor extends AudioWorkletProcessor {
  constructor(options) {
    super();
    this.inputRate = options.processorOptions.inputSampleRate;
    this.outputRate = ${VOICE_SAMPLE_RATE};
    this.ratio = this.inputRate / this.outputRate;
    this.sourceRemainder = new Float32Array(0);
    this.sourcePosition = 0;
    this.outputSamples = [];
    this.chunkSamples = options.processorOptions.chunkSamples;
    this.port.onmessage = (event) => {
      if (event.data && event.data.type === 'flush') {
        this.flush(event.data.id);
      }
    };
  }

  process(inputs) {
    const input = inputs[0];
    if (!input || !input[0] || input[0].length === 0) return true;
    this.consume(input[0]);
    return true;
  }

  consume(channel) {
    const merged = new Float32Array(this.sourceRemainder.length + channel.length);
    merged.set(this.sourceRemainder, 0);
    merged.set(channel, this.sourceRemainder.length);

    while (this.sourcePosition + 1 < merged.length) {
      const index = Math.floor(this.sourcePosition);
      const fraction = this.sourcePosition - index;
      const sample = merged[index] + (merged[index + 1] - merged[index]) * fraction;
      this.outputSamples.push(this.toInt16(sample));
      if (this.outputSamples.length >= this.chunkSamples) {
        this.sendChunk(this.chunkSamples);
      }
      this.sourcePosition += this.ratio;
    }

    // The read position can step past the buffer's end by less than one input
    // sample. That carry belongs to the next buffer's first sample. Capping the
    // consumed count at the buffer length keeps it, so the output count stays
    // the input duration at 16 kHz.
    const consumed = Math.min(Math.floor(this.sourcePosition), merged.length);
    this.sourceRemainder = merged.slice(consumed);
    this.sourcePosition -= consumed;
  }

  toInt16(sample) {
    const clipped = Math.max(-1, Math.min(1, sample));
    return clipped < 0 ? Math.round(clipped * 32768) : Math.round(clipped * 32767);
  }

  sendChunk(count) {
    const values = this.outputSamples.splice(0, count);
    const pcm = new Int16Array(values.length);
    for (let i = 0; i < values.length; i++) pcm[i] = values[i];
    this.port.postMessage({type: 'pcm', buffer: pcm.buffer}, [pcm.buffer]);
  }

  flush(id) {
    if (this.outputSamples.length > 0) {
      this.sendChunk(this.outputSamples.length);
    }
    this.port.postMessage({type: 'flushed', id});
  }
}

registerProcessor('voice-capture', VoiceCaptureProcessor);
`;

function updateVoiceCaret() {
  // One invariant: the backend cannot change while a run owns the pipeline —
  // recording, upload, and retry all belong to the backend that was chosen.
  const caret = document.getElementById('voice-backend-btn');
  if (!caret) return;
  caret.disabled = !!activeVoiceRun;
}

async function toggleVoice(startRequest) {
  const run = activeVoiceRun;
  if (!run) {
    await startRecording(startRequest);
    return;
  }
  // Clicks during arming or finalizing are ignored, not queued. A recording
  // converts a click into stop, an in-flight upload into a cancel, a failed
  // upload into a retry, and a stopped live recording into the upload. A stop
  // is idempotent: the recording flag clears before the first await.
  if (run.recording) await stopRecording(run, 'stop');
  else if (run.phase === VOICE_RUN_PHASE.UPLOADING || run.phase === VOICE_RUN_PHASE.DECODING) cancelVoiceUpload(run);
  else if (run.phase === VOICE_RUN_PHASE.RETRY) startUpload(run);
  else if (run.phase === VOICE_RUN_PHASE.STOP) {
    // The stop state's one click: the relay closes first, so a final still in
    // flight cannot land beside or after the upload's transcript. The form
    // keeps the live backend id. The server transcribes with that backend.
    closeVoiceRelay(run);
    startUpload(run);
  }
}

// The one construction site of a recording's run object: every phase below
// mutates the fields it initializes, so a field the pipeline needs starts here.
function newVoiceRun(sessionId, backend, startRequest) {
  return {
    sessionId,
    runId: newVoiceRunId(),
    startRequest,
    stream: null,
    audioContext: null,
    sourceNode: null,
    workletNode: null,
    recording: false,
    stopping: false,
    signalReady: false,
    // The captured-stream index of the run's first non-zero sample, null until
    // one arrives: the ready count starts at that sample, not at a chunk's start.
    firstSoundIndex: null,
    quietWarmupChunks: 0,
    quietChunks: 0,
    lastPartial: '',
    phase: VOICE_RUN_PHASE.IDLE,
    pcmChunks: [],
    totalSamples: 0,
    level: 0,
    xhr: null,
    requestInFlight: false,
    uploadTimedOut: false,
    uploadTimer: null,
    flushId: 0,
    flushResolvers: new Map(),
    ui: null,
    backend,
    devicesPromise: null,
    devices: null,
    startup: startRequest.startup,
    relaySocket: null,
    relayFinalResolve: null,
    relayWaitTimer: null,
    relayFailure: null,
  };
}

async function startRecording(startRequest) {
  if (!startRequest) throw new Error('The voice button click did not provide its microphone request');
  const run = newVoiceRun(startRequest.sessionId, startRequest.backend, startRequest);
  activeVoiceRun = run;
  voiceInputBusy = true;
  run.stream = startRequest.stream;
  run.audioContext = startRequest.audioContext;
  // Amber from the click on: the mic is not delivering real sound yet, so the
  // user must not speak. Red is the speak cue and lights once the ready gate
  // in handleVoiceWorkletMessage holds.
  setVoiceButtonState(VOICE_BUTTON_STATE.STARTING);
  updateVoiceCaret();
  if (run.backend.livePartials) openVoiceRelay(run);
  run.ui = ensureVoiceOverlay();
  showVoiceHint(run, VOICE_HINT_WAITING);

  const micBranch = tagVoiceStartupError(run, 'mic', (async () => {
    const result = await startRequest.micResultPromise;
    if (result.error) throw result.error;
    if (result.cancelled) return;
    run.stream = result.stream;
    // The recording's device facts: collection starts here, at recording
    // start, without delaying it — the end frame and the upload await the
    // settled object instead. The startup report reads the value only once
    // it exists.
    run.devicesPromise = collectVoiceDevices(run).then((devices) => {
      run.devices = devices;
      return devices;
    });
  })());
  const graphBranch = tagVoiceStartupError(run, 'graph', (async () => {
    const workletUrl = URL.createObjectURL(new Blob([VOICE_WORKLET_SOURCE], {type: 'application/javascript'}));
    try {
      await run.audioContext.audioWorklet.addModule(workletUrl);
    } finally {
      URL.revokeObjectURL(workletUrl);
    }
    run.startup.graphReadyMs = voiceStartupElapsed(run);
  })());

  try {
    await Promise.all([micBranch, graphBranch]);
    if (activeVoiceRun !== run) {
      sendVoiceStartup(run, 'left');
      abortVoiceRun(run);
      return;
    }

    startRequest.onFailure = () => voiceRecoveryFailed(run);
    run.startup.audioContextSettledState = run.audioContext.state;
    if (run.audioContext.state !== 'running') {
      await startRequest.waitForRunning();
      if (activeVoiceRun !== run) return;
    }
    run.startup.audioContextResume ??= 'not_needed';

    run.sourceNode = run.audioContext.createMediaStreamSource(run.stream);
    run.workletNode = new AudioWorkletNode(run.audioContext, 'voice-capture', {
      numberOfInputs: 1,
      numberOfOutputs: 0,
      processorOptions: {
        inputSampleRate: run.audioContext.sampleRate,
        chunkSamples: VOICE_CHUNK_SAMPLES,
      },
    });
    run.workletNode.port.onmessage = (event) => handleVoiceWorkletMessage(run, event);
    run.sourceNode.connect(run.workletNode);

    run.recording = true;
    run.phase = VOICE_RUN_PHASE.RECORDING;
    // Both startup steps are done. The button now waits for the first chunk.
    run.startup.reached = 'no_frames';
    updateVoiceLeaveGuard();
    // Connected is not yet sounding: a just-opened device can deliver
    // seconds of digital zero or a repeating placeholder fragment before real
    // sound, so the button stays amber and the hint waits for the ready gate.
    showVoiceHint(run, VOICE_HINT_WAITING);
    updateVoiceIndicator(run);
  } catch (err) {
    // The first rejection goes out now: the other branch may never settle, and
    // the wait below would hold the report forever.
    sendVoiceStartup(run, 'startup_error');
    if (activeVoiceRun !== run) {
      sendVoiceStartup(run, 'left');
      abortVoiceRun(run);
      return;
    }
    console.error('Voice input failed:', err);
    showToast('Voice input failed: ' + err.message, true);
    releaseVoiceRun(run, 'left');
  }
}

function expireVoiceStartup(request) {
  const run = activeVoiceRun;
  if (!run || run.startRequest !== request || run.signalReady) return;
  const startup = run.startup;
  if (run.audioContext.state !== 'running') {
    startup.audioContextResume = 'timed_out';
    startup.error = 'graph: the audio engine did not start';
  } else if (!run.stream) {
    startup.error = 'microphone did not open';
  } else if (startup.graphReadyMs === null) {
    startup.error = 'worklet did not load';
  } else if (!startup.frames) {
    startup.error = 'no chunks from microphone';
  } else {
    startup.error = run.firstSoundIndex === null ? 'all chunks zero' : 'sound did not continue';
  }
  releaseVoiceRun(run, 'startup_error');
  showToast(VOICE_NO_SOUND, true, {aboveComposer: true});
}

function voiceRecoveryFailed(run) {
  if (activeVoiceRun !== run || run.stopping) return;
  if (!run.signalReady) {
    expireVoiceStartup(run.startRequest);
    return;
  }
  run.startup.error = 'audio engine did not resume';
  showToast('The microphone stopped. Transcribing the recording so far.', true, {aboveComposer: true});
  stopRecording(run, 'stop');
}

// --- Recording devices ------------------------------------------------------
// One devices object per recording, collected when the mic opens. It lists
// which microphone captured it, the audio processing the track actually ran
// with, and the output devices outside sound could have bled in from. Exactly
// five keys — the server's voice_transcribed log schema.
async function collectVoiceDevices(run) {
  const track = run.stream.getAudioTracks()[0];
  const devices = {
    input_device: track.label,
    capture_settings: voiceCaptureSettings(track.getSettings()),
    output_device: null,
    communications_output_device: null,
    device_error: null,
  };
  try {
    const listed = await navigator.mediaDevices.enumerateDevices();
    devices.output_device = voiceOutputDeviceLabel(listed, 'default');
    devices.communications_output_device = voiceOutputDeviceLabel(listed, 'communications');
  } catch (err) {
    // Enumeration failing never stops the recording: the two output fields
    // stay null and the error rides the devices object into the server log.
    console.error('Voice device enumeration failed:', err);
    devices.device_error = err && err.message ? err.message : String(err);
  }
  return devices;
}

// The track's effective audio processing, with unreported settings as null so
// the object JSON-roundtrips with all four keys present.
function voiceCaptureSettings(settings) {
  const picked = {};
  for (const key of ['echoCancellation', 'noiseSuppression', 'autoGainControl', 'sampleRate']) {
    picked[key] = settings[key] === undefined ? null : settings[key];
  }
  return picked;
}

// The label of the audiooutput entry with this deviceId, null when there is
// none — 'communications' exists only on Windows Chrome.
function voiceOutputDeviceLabel(listed, deviceId) {
  const match = listed.find((info) => info.kind === 'audiooutput' && info.deviceId === deviceId);
  return match ? match.label : null;
}

// --- Startup report ---------------------------------------------------------
// One record per recording run keeps the click-time origin, startup steps and
// terminal result. Its flag makes later exits no-ops, so a session switch or
// page close after completion adds no second line. The server writes one line.

// Tags a startup branch's first rejection with the step it came from, so the
// catch reports `mic: ...` or `graph: ...` without waiting for both branches.
function tagVoiceStartupError(run, step, promise) {
  return promise.catch((err) => {
    if (run.startup.error === null) run.startup.error = step + ': ' + voiceStartupErrorText(err);
    throw err;
  });
}

// A page close, reload or navigation during a run: the report goes out from
// this handler so keepalive can carry it after the document is gone.
function onVoicePageHide() {
  const run = activeVoiceRun;
  if (!run) return;
  sendVoiceStartup(run, 'page_closed');
  if (!run.signalReady && run.startup.stopMs === null) releaseVoiceRun(run, 'page_closed');
}

// Whether the chunk's last VOICE_READY_TAIL_SAMPLES hold a non-zero sample:
// sound still arrives at the chunk's end, so the zero gap a placeholder
// carries inside the ready count cannot pass for real sound.
function voiceChunkEndsInSound(samples) {
  for (let i = Math.max(0, samples.length - VOICE_READY_TAIL_SAMPLES); i < samples.length; i++) {
    if (samples[i] !== 0) return true;
  }
  return false;
}

function handleVoiceWorkletMessage(run, event) {
  if (activeVoiceRun !== run) return;
  const data = event.data || {};
  if (data.type === 'flushed') {
    const resolve = run.flushResolvers.get(data.id);
    if (resolve) {
      run.flushResolvers.delete(data.id);
      resolve();
    }
    return;
  }
  if (data.type !== 'pcm') return;
  // Chunks keep appending through the stop flush (a transfer in flight when the
  // click lands would otherwise lose its samples). Trigger checks stay live only
  // while actually recording.
  if (!run.recording && !run.stopping) return;
  const samples = new Int16Array(data.buffer);
  run.pcmChunks.push(data.buffer);
  run.totalSamples += samples.length;
  if (run.startup.firstFrameMs === null) {
    run.startup.firstFrameMs = voiceStartupElapsed(run);
    run.startup.reached = 'silent';
  }
  run.startup.frames += 1;
  const wasReady = run.signalReady;
  const levels = updateVoiceLevel(run, samples);
  updateVoiceIndicator(run);
  sendVoiceRelayAudio(run, data.buffer);
  if (run.recording) {
    // The ready signal: real sound is arriving, so the button may go red — the
    // speak cue. Two conditions hold on this chunk: the run holds
    // VOICE_READY_SOUND_SAMPLES counted from its first non-zero sample, and
    // the chunk's last VOICE_READY_TAIL_SAMPLES hold a non-zero sample, so a
    // zero gap inside the count keeps the button amber. A level threshold
    // would keep a quiet room amber forever. The flag ends the inspection for
    // the rest of the run.
    if (!run.signalReady && levels.nonZero) {
      if (run.firstSoundIndex === null) {
        const chunkStart = run.totalSamples - samples.length;
        for (let i = 0; i < samples.length; i++) {
          if (samples[i] !== 0) {
            run.firstSoundIndex = chunkStart + i;
            run.startup.firstSoundMs = voiceStartupElapsed(run);
            break;
          }
        }
      }
      if (run.firstSoundIndex !== null &&
          run.totalSamples - run.firstSoundIndex >= VOICE_READY_SOUND_SAMPLES &&
          voiceChunkEndsInSound(samples)) {
        run.signalReady = true;
        run.startRequest.stopDeadline();
        run.startup.reached = 'ready';
        setVoiceButtonState(VOICE_BUTTON_STATE.RECORDING);
        showVoiceHint(run, voiceReadyHint(run));
      }
    }
    if (wasReady) {
      if (run.quietWarmupChunks < VOICE_SILENCE_WARMUP_CHUNKS) {
        run.quietWarmupChunks += 1;
      } else if (levels.nonZero && levels.rms * 32768 < VOICE_SILENCE_THRESHOLD) {
        run.quietChunks += 1;
        if (run.quietChunks >= VOICE_SILENCE_CHUNKS) stopRecording(run, 'mic_silent');
      } else {
        run.quietChunks = 0;
      }
    }
    if (run.totalSamples >= VOICE_MAX_SAMPLES) stopRecording(run, 'stop'); // auto-stop enters the stop flow
  }
}

function flushVoiceWorklet(run) {
  if (!run.workletNode) return Promise.resolve();
  const id = ++run.flushId;
  return new Promise((resolve) => {
    run.flushResolvers.set(id, () => {
      clearTimeout(timer);
      resolve();
    });
    const timer = setTimeout(() => {
      const pending = run.flushResolvers.get(id);
      if (pending) {
        run.flushResolvers.delete(id);
        pending();
      }
    }, 500);
    run.workletNode.port.postMessage({type: 'flush', id});
  });
}

async function stopRecording(run, end) {
  if (!run.recording) return;
  run.startRequest.stopWatching();
  run.recording = false;
  run.stopping = true;
  run.startup.stopMs = voiceStartupElapsed(run);
  run.startup.end = end;
  setVoiceButtonState(VOICE_BUTTON_STATE.IDLE);
  updateVoiceMicTitle();
  updateVoiceLeaveGuard();
  if (end === 'mic_silent') {
    showVoiceHint(run, VOICE_HINT_MIC_SILENT);
    showToast(VOICE_HINT_MIC_SILENT, true);
  }
  try {
    // The worklet drains its buffered tail into the local buffer — and, live,
    // out to the relay — so the recording is whole before it ends. The upload
    // (after a stop-state click, or right away on a non-live backend)
    // assembles its WAV from the same buffer.
    await flushVoiceWorklet(run);
    if (activeVoiceRun !== run) return;
    cleanupVoiceCapture(run);
    // A live backend gets the length-scaled final budget here. The leave guard
    // stays engaged through the wait because run.stopping has not cleared yet.
    const finalText = run.relaySocket ? await collectVoiceRelayFinal(run) : null;
    if (activeVoiceRun !== run) return;
    run.stopping = false;
    if (finalText !== null) {
      // The relay's final means the recording is already archived server-side.
      // The words go in through the one insertion path and the run ends with
      // no upload, so the send lock never engages.
      finishWithRelayFinal(run, finalText);
      return;
    }
    if (run.backend.livePartials) {
      // No final from a live relay: the budget expired (the relay is still
      // open) or a relay failure was recorded earlier. No upload starts from
      // here. The run stops visibly and one click starts the upload.
      enterVoiceStopState(run);
      return;
    }
    startUpload(run);
  } catch (err) {
    console.error('Voice stop failed:', err);
    showToast('Voice input failed: ' + err.message, true);
    releaseVoiceRun(run, run.startup.end || 'stop');
  }
}

// The relay's final arrives inside the budget, or after it through the stop
// state's still-open relay. The recording is already archived, so the words go
// in and the run ends with nothing uploaded. An empty final means the recording
// held no speech.
function finishWithRelayFinal(run, finalText) {
  const words = finalText.trim();
  if (!words) {
    showToast('No speech detected');
    releaseVoiceRun(run, run.startup.end || 'stop');
    return;
  }
  insertVoiceText(run, words);
  run.startup.textMs = voiceStartupElapsed(run);
  releaseVoiceRun(run, run.startup.end || 'stop');
}

// The stop state: a live recording is over, no final owns the words, and no
// upload may start on its own. The buffer stays and the hint names the backend
// and the reason. One click on the voice button (the toggleVoice stop branch)
// closes the relay and starts the upload. While the relay is
// still open, the budget-expiry case, a final arriving before that click ends
// the run through finishWithRelayFinal instead. The phase also keeps the leave
// guard engaged: the recording exists only in this browser until the click.
function enterVoiceStopState(run) {
  run.phase = VOICE_RUN_PHASE.STOP;
  updateVoiceLeaveGuard();
  showVoiceHint(run, run.relayFailure !== null
      ? voiceRelayFailureHint(run, run.relayFailure)
      : voiceRelayBudgetHint(run));
}
