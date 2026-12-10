async function startUpload(run) {
  // The devices object settled at recording start rides the form. Awaiting it
  // here is the upload waiting for the enumeration, never the reverse.
  const devices = await run.devicesPromise;
  if (activeVoiceRun !== run) return;
  run.phase = VOICE_RUN_PHASE.UPLOADING;
  run.uploadTimedOut = false;
  run.requestInFlight = true;
  // The transcription window (upload + decode) opens here: it counts toward
  // the send-button lock. The recording before it never did.
  inputWorkStarted(VOICE_TRANSCRIBE_IN_FLIGHT_MESSAGE);
  updateVoiceLeaveGuard();
  showVoiceHint(run, VOICE_HINT_UPLOADING);
  run.uploadTimer = setTimeout(() => {
    run.uploadTimer = null;
    if (activeVoiceRun !== run || !run.xhr) return;
    run.uploadTimedOut = true;
    run.xhr.abort();
  }, VOICE_UPLOAD_TIMEOUT_MS);
  const wav = assembleVoiceWav(run.pcmChunks, Math.min(run.totalSamples, VOICE_MAX_SAMPLES));
  postVoiceRecording(`/api/voice/${encodeURIComponent(run.sessionId)}`, wav, {
    runId: run.runId,
    backendId: run.backend.id,
    devices,
    onXhr: (xhr) => { run.xhr = xhr; },
    onSent: () => {
      if (activeVoiceRun !== run) return;
      clearVoiceUploadTimer(run);
      run.phase = VOICE_RUN_PHASE.DECODING;
      showVoiceHint(run, VOICE_HINT_DECODING);
    },
  }).then((text) => {
    if (activeVoiceRun !== run) return;
    applyVoiceFinal(run, text);
  }).catch((err) => {
    if (activeVoiceRun !== run) return;
    failVoiceUpload(run, err);
  });
}

function failVoiceUpload(run, err) {
  clearVoiceUploadTimer(run);
  run.xhr = null;
  run.requestInFlight = false;
  // The window closes with the failure. A retry re-enters startUpload and
  // opens a fresh one.
  inputWorkSettled(VOICE_TRANSCRIBE_IN_FLIGHT_MESSAGE);
  run.phase = VOICE_RUN_PHASE.RETRY; // the buffer stays; the next click re-uploads it
  updateVoiceLeaveGuard();
  const message = run.uploadTimedOut ? 'Voice upload timed out' : err.message;
  console.warn('Voice upload failed:', err);
  showToast(message, true);
  showVoiceHint(run, VOICE_HINT_RETRY);
}

function cancelVoiceUpload(run) {
  // Explicit user cancel: the only failure-free path that drops the buffer.
  discardVoiceRecording(run, 'Voice upload canceled');
}

function applyVoiceFinal(run, fullText) {
  clearVoiceUploadTimer(run);
  run.xhr = null;
  run.requestInFlight = false;
  // The window closes once the decode lands. The run's xhr is already null, so
  // the release's abort below settles nothing further.
  inputWorkSettled(VOICE_TRANSCRIBE_IN_FLIGHT_MESSAGE);
  const words = fullText.trim();
  if (!words) {
    showToast('No speech detected');
    releaseVoiceRun(run, run.startup.end || 'stop');
    return;
  }
  insertVoiceText(run, words);
  run.startup.textMs = voiceStartupElapsed(run);
  releaseVoiceRun(run, run.startup.end || 'stop');
}

function insertVoiceText(run, text) {
  // The one text-insertion path for recognized voice words: append to the input,
  // mark the message as voice-contributed, and restore the caret. Returns the
  // start offset of the inserted span.
  const input = document.getElementById('msg-input');
  const current = input.value.trim();
  const merged = mergeVoiceText(run.lastPartial, text).trim();
  input.value = current ? current + ' ' + merged : merged;
  Chat.setInputMode(VOICE_INPUT_MODE);
  autoResize(input);
  saveDraft();
  input.focus();
  return input.value.length - merged.length;
}

// Match the visible preview to the backend final. A matching token anchors
// its surrounding span. A preview-only span survives while a final-only span
// wins when the backend rewrote those words.
function mergeVoiceText(partialText, finalText) {
  const tokenPattern = /[A-Za-z0-9_]+(?:['.-][A-Za-z0-9_]+)*|\p{Script=Han}/gu;
  const tokenize = (text) => Array.from(text.matchAll(tokenPattern), (match) => ({
    text: match[0],
    key: match[0].toLocaleLowerCase('en-US'),
    start: match.index,
    end: match.index + match[0].length,
  }));
  const partial = tokenize(partialText);
  const final = tokenize(finalText);
  if (!partial.length || !final.length) return partial.length ? partialText : finalText;

  const lengths = Array.from({length: partial.length + 1}, () => new Uint32Array(final.length + 1));
  for (let i = partial.length - 1; i >= 0; i--) {
    for (let j = final.length - 1; j >= 0; j--) {
      lengths[i][j] = partial[i].key === final[j].key
        ? lengths[i + 1][j + 1] + 1
        : Math.max(lengths[i + 1][j], lengths[i][j + 1]);
    }
  }

  const matches = [];
  let i = 0;
  let j = 0;
  while (i < partial.length && j < final.length) {
    if (partial[i].key === final[j].key) {
      matches.push([i++, j++]);
    } else if (lengths[i][j + 1] >= lengths[i + 1][j]) {
      // On a tie keep the earlier preview token available to match.
      j += 1;
    } else {
      i += 1;
    }
  }

  const insertions = [];
  let previousPartial = -1;
  let previousFinal = -1;
  for (const [matchedPartial, matchedFinal] of [...matches, [partial.length, final.length]]) {
    const partialStart = previousPartial + 1;
    const finalStart = previousFinal + 1;
    const partialCount = matchedPartial - partialStart;
    const finalCount = matchedFinal - finalStart;
    if (partialCount > 0 && finalCount === 0) {
      const start = partial[partialStart].start;
      const end = partial[matchedPartial - 1].end;
      const offset = matchedFinal < final.length
        ? final[matchedFinal].start
        : final[final.length - 1].end;
      insertions.push({offset, text: partialText.slice(start, end)});
    }
    previousPartial = matchedPartial;
    previousFinal = matchedFinal;
  }

  let merged = finalText;
  for (const insertion of insertions.sort((left, right) => right.offset - left.offset)) {
    const before = merged[insertion.offset - 1] || '';
    const after = merged[insertion.offset] || '';
    const first = insertion.text[0] || '';
    const last = insertion.text[insertion.text.length - 1] || '';
    const asciiWord = (character) => /[A-Za-z0-9_]/.test(character);
    const prefix = asciiWord(before) && asciiWord(first) ? ' ' : '';
    const suffix = asciiWord(last) && asciiWord(after) ? ' ' : '';
    merged = merged.slice(0, insertion.offset) + prefix + insertion.text + suffix + merged.slice(insertion.offset);
  }
  return merged;
}

// --- WAV assembly -----------------------------------------------------------
// The buffer is a list of int16-LE ArrayBuffers in capture order. The WAV is
// built once at upload from the first sampleCount samples (the auto-stop trim).

function assembleVoiceWav(chunks, sampleCount) {
  const bytes = new Uint8Array(44 + sampleCount * 2);
  writeWavHeader(new DataView(bytes.buffer), sampleCount);
  let offset = 44;
  let remaining = sampleCount;
  for (const chunk of chunks) {
    if (remaining <= 0) break;
    const source = new Uint8Array(chunk);
    const take = Math.min(source.length, remaining * 2);
    bytes.set(source.subarray(0, take), offset);
    offset += take;
    remaining -= take / 2;
  }
  return bytes.buffer;
}

function writeWavHeader(view, sampleCount) {
  // Canonical PCM16 mono 16 kHz WAV header, the one format the server accepts.
  const writeStr = (offset, text) => {
    for (let i = 0; i < text.length; i++) view.setUint8(offset + i, text.charCodeAt(i));
  };
  writeStr(0, 'RIFF');
  view.setUint32(4, 36 + sampleCount * 2, true);
  writeStr(8, 'WAVE');
  writeStr(12, 'fmt ');
  view.setUint32(16, 16, true); // fmt chunk size
  view.setUint16(20, 1, true); // PCM
  view.setUint16(22, 1, true); // mono
  view.setUint32(24, VOICE_SAMPLE_RATE, true);
  view.setUint32(28, VOICE_SAMPLE_RATE * 2, true); // byte rate
  view.setUint16(32, 2, true); // block align
  view.setUint16(34, 16, true); // bits per sample
  writeStr(36, 'data');
  view.setUint32(40, sampleCount * 2, true);
}

// --- Upload transport -------------------------------------------------------

function sendVoiceXhr(path, body, {onSent, onXhr}) {
  // XHR, not fetch: the two-state progress needs upload.onload, the one event
  // that fires when the body is fully sent, to switch Uploading -> Decoding.
  // XHR gets no auth from the fetch wrapper, so the header goes on explicitly.
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    if (onXhr) onXhr(xhr);
    xhr.open('POST', path);
    const authorization = accessTokenAuthorization();
    if (authorization) xhr.setRequestHeader('Authorization', authorization);
    xhr.responseType = 'json';
    xhr.onload = () => {
      if (xhr.status >= 200 && xhr.status < 300) {
        resolve(xhr.response && typeof xhr.response.text === 'string' ? xhr.response.text : '');
      } else {
        reject(new Error((xhr.response && xhr.response.error) || `Voice request failed (HTTP ${xhr.status})`));
      }
    };
    xhr.onerror = () => reject(new Error('Voice request failed: network error'));
    xhr.onabort = () => reject(new Error('Voice upload canceled'));
    xhr.upload.onload = () => {
      if (onSent) onSent();
    };
    xhr.send(body);
  });
}

// The upload's transport: a multipart form with the audio plus the run id,
// the backend the browser selected and the recording's device object as JSON.
// The server keeps the recording under the run id's stem, transcribes it, and
// returns the text. A null backendId or devices leaves that form field out.
function postVoiceRecording(path, wavBuffer, {runId, backendId, devices, ...opts}) {
  const form = new FormData();
  form.append('audio', new Blob([wavBuffer]), 'recording.wav');
  form.append('run_id', runId);
  if (backendId !== null) form.append('backend', backendId);
  if (devices !== null) form.append('devices', JSON.stringify(devices));
  return sendVoiceXhr(path, form, opts);
}

function clearVoiceUploadTimer(run) {
  if (run.uploadTimer !== null) {
    clearTimeout(run.uploadTimer);
    run.uploadTimer = null;
  }
}

// --- Preview relay -----------------------------------------------------------
// One live recording's channel to /ws/voice/{session}: binary chunks out,
// partial/final/error frames in. Receiving the final means the relay archived
// the recording it already received, so the run ends and nothing uploads. A
// relay failure, an error frame, a lost socket, or a failed end send, never
// starts an upload. During recording the reason lands on the run and in the
// hint at once while the recording continues. At stop the run enters the stop
// state, where a failure only rewrites the hint reason.

function openVoiceRelay(run) {
  const socket = new WebSocket(wsUrlWithToken(
      `/ws/voice/${encodeURIComponent(run.sessionId)}?backend=${encodeURIComponent(run.backend.id)}` +
      `&run_id=${encodeURIComponent(run.runId)}`));
  run.relaySocket = socket;
  socket.onopen = () => {
    if (activeVoiceRun !== run) return;
    // Chunks captured while the handshake ran go out first, in capture order.
    for (const chunk of run.pcmChunks) sendVoiceRelayAudio(run, chunk);
  };
  socket.onmessage = (event) => handleVoiceRelayMessage(run, event);
  socket.onerror = () => failVoiceRelay(run, 'connection lost');
  socket.onclose = () => failVoiceRelay(run, 'connection lost');
}

function sendVoiceRelayAudio(run, chunk) {
  const socket = run.relaySocket;
  // Chunks captured before the socket opens ride the open event's replay.
  if (!socket || socket.readyState !== VOICE_WS_OPEN) return;
  try {
    socket.send(chunk);
    run.startup.chunkSentMs.push(voiceStartupElapsed(run));
  } catch (err) {
    console.warn('Voice relay send failed:', err);
    failVoiceRelay(run, 'connection lost');
  }
}

function handleVoiceRelayMessage(run, event) {
  if (activeVoiceRun !== run) return;
  let message;
  try {
    message = JSON.parse(event.data);
  } catch (err) {
    console.warn('Voice preview frame was not JSON:', err);
    failVoiceRelay(run, 'bad frame');
    return;
  }
  if (message.type === 'partial') {
    if (!Number.isSafeInteger(message.samples) || message.samples < 0) {
      console.warn('Voice preview partial had an invalid sample count');
      failVoiceRelay(run, 'bad partial frame');
      return;
    }
    showVoicePartial(run, message.text, message.samples);
    return;
  }
  if (message.type === 'final') {
    // The final ends the run wherever it can still matter. Inside the budget it
    // arrives through the wait's resolve. In the stop state (the budget expired,
    // the relay stayed open) it arrives through the one insertion path. With
    // neither, after the click that started the upload or after the release,
    // the socket is already down and the late final is discarded.
    if (run.relayFinalResolve) {
      settleVoiceRelayWait(run, message.text);
      return;
    }
    if (run.phase === VOICE_RUN_PHASE.STOP) finishWithRelayFinal(run, message.text);
    return;
  }
  if (message.type === 'error') {
    console.warn('Voice preview failed:', message.message);
    failVoiceRelay(run, message.message);
    return;
  }
  console.warn('Voice preview sent an unknown frame type:', message.type);
  failVoiceRelay(run, 'unknown frame type: ' + message.type);
}

// The final budget one recording earns: the base plus the per-second rate for
// every recorded second, from the sample count the run accumulated. The math
// stays in integers so a 201.6 s recording budgets exactly 6032 ms.
function voiceRelayFinalBudgetMs(run) {
  return VOICE_RELAY_FINAL_BUDGET_BASE_MS +
      (VOICE_RELAY_FINAL_BUDGET_PER_SECOND_MS * run.totalSamples) / VOICE_SAMPLE_RATE;
}

// The stop state's two hints: a relay failure names what broke, a spent budget
// says the run is still waiting and offers the upload.
function voiceRelayFailureHint(run, reason) {
  return run.backend.label + ': ' + reason + '. Click to transcribe.';
}

function voiceRelayBudgetHint(run) {
  const seconds = (voiceRelayFinalBudgetMs(run) / 1000).toFixed(1);
  return run.backend.label + ': no final after ' + seconds + ' s, still waiting. Click to transcribe.';
}

function voiceReadyHint(run) {
  // A relay that already failed keeps its reason up. The ready cue must not
  // overwrite it.
  if (run && run.relayFailure !== null) return voiceRelayFailureHint(run, run.relayFailure);
  return VOICE_HINT_LISTENING;
}

async function collectVoiceRelayFinal(run) {
  // Seal the relay's recording and wait out the final for the budget the
  // recording's length earns. Null means the budget expired with the relay
  // still open, and the stop state keeps waiting for it. The end frame carries
  // the devices object collected at recording start.
  const devices = await run.devicesPromise;
  const socket = run.relaySocket;
  try {
    socket.send(JSON.stringify({type: 'end', devices}));
  } catch (err) {
    // The relay died between the last chunk and the stop: no final is coming,
    // and the stop state owns the recording until a click uploads it.
    console.warn('Voice relay end send failed:', err);
    failVoiceRelay(run, 'connection lost');
    return null;
  }
  return new Promise((resolve) => {
    run.relayFinalResolve = resolve;
    run.relayWaitTimer = setTimeout(() => {
      run.relayWaitTimer = null;
      settleVoiceRelayWait(run, null);
    }, voiceRelayFinalBudgetMs(run));
  });
}

// Settle the final wait with *text* (or null at budget expiry): resolve the
// waiter and disarm the timer. The socket's fate belongs to the callers, the
// release path closing it behind a final and the stop state keeping it open
// for one.
function settleVoiceRelayWait(run, text) {
  const resolve = run.relayFinalResolve;
  run.relayFinalResolve = null;
  if (run.relayWaitTimer !== null) {
    clearTimeout(run.relayWaitTimer);
    run.relayWaitTimer = null;
  }
  if (resolve) resolve(text);
}

// A relay failure, an error frame, a lost socket, or a failed end send. The
// reason lands on the run and in the hint at once, and the socket goes down.
// No upload starts here. During recording the recording just continues, and at
// stop the run is on its way into (or already sits in) the stop state. There
// the failure only rewrites the hint reason.
function failVoiceRelay(run, reason) {
  closeVoiceRelay(run);
  run.relayFailure = reason;
  showVoiceHint(run, voiceRelayFailureHint(run, reason));
}

function closeVoiceRelay(run) {
  const socket = run.relaySocket;
  run.relaySocket = null;
  if (run.relayFinalResolve) settleVoiceRelayWait(run, null);
  if (!socket) return;
  socket.onopen = null;
  socket.onmessage = null;
  socket.onerror = null;
  socket.onclose = null;
  try {
    socket.close();
  } catch (err) {
    console.warn('Voice relay close failed:', err);
  }
}
