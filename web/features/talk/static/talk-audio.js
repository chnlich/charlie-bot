// The page's audio: the microphone's samples in the form the live socket takes, the model's audio in the form the
// speaker plays, the page's own speech detector, and the short buffer that keeps the first words across a reconnect.
const TALK_MIC_RATE = 16000;
const TALK_OUT_RATE = 24000;
// The speech detector follows the noise floor. A chunk is speech when its root-mean-square level (samples in [-1, 1])
// is TALK_SPEECH_RATIO times the floor, which is 6 dB above the steady noise of a car. The floor is the average of the
// quiet chunks, so it settles on the noise and not on the speech.
const TALK_SPEECH_RATIO = 2;
// The noise is known once the level has stayed within TALK_SPEECH_RATIO for this many samples (one second). Running
// speech varies by more than that in a second, so a person who speaks from the first chunk on is not taken for noise.
// Until then the floor is the quietest chunk so far, and no audio counts as silence.
const TALK_NOISE_KNOW_SAMPLES = TALK_MIC_RATE;
// The floor's weight for each new quiet chunk, once the average has more than 1 / TALK_FLOOR_WEIGHT chunks: about two
// seconds of chunks.
const TALK_FLOOR_WEIGHT = 0.05;
// A chunk below this level is silence, whatever the floor is.
const TALK_MIN_RMS = 0.001;
// Loud chunks with no quiet one for this long mean that the noise rose: the floor is taken again from them.
const TALK_NOISE_RISE_MS = 3000;
// Speech ends after this many quiet milliseconds.
const TALK_SPEECH_END_MS = 700;
// The silence kept while the socket is down and no speech is buffered: the lead-in of the words that may follow.
const TALK_LEAD_MS = 1500;
// Model audio below this RMS is silence (about -66 dBFS). The model holds its line with zeros between turns; those
// zeros are not speech, so they neither play nor keep a reading or a quiet connection open.
const TALK_SILENCE_RMS = 0.0005;

function talkBase64FromBytes(bytes) {
  let binary = '';
  for (let i = 0; i < bytes.length; i++) binary += String.fromCharCode(bytes[i]);
  return btoa(binary);
}

function talkBytesFromBase64(text) {
  const binary = atob(text);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

// Float samples in [-1, 1] to base64 of little-endian PCM16.
function talkFloatToPcm16Base64(samples) {
  const bytes = new Uint8Array(samples.length * 2);
  const view = new DataView(bytes.buffer);
  for (let i = 0; i < samples.length; i++) {
    const s = Math.max(-1, Math.min(1, samples[i]));
    view.setInt16(i * 2, s < 0 ? s * 0x8000 : s * 0x7fff, true);
  }
  return talkBase64FromBytes(bytes);
}

// Base64 of little-endian PCM16 to float samples in [-1, 1].
// True when a block of the model's audio is silence.
function talkIsSilent(pcm16Base64) {
  const samples = talkPcm16Base64ToFloat(pcm16Base64);
  let sum = 0;
  for (const sample of samples) sum += sample * sample;
  return Math.sqrt(sum / samples.length) < TALK_SILENCE_RMS;
}

function talkPcm16Base64ToFloat(text) {
  const bytes = talkBytesFromBase64(text);
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const samples = new Float32Array(bytes.length / 2);
  for (let i = 0; i < samples.length; i++) {
    const s = view.getInt16(i * 2, true);
    samples[i] = s < 0 ? s / 0x8000 : s / 0x7fff;
  }
  return samples;
}

// Linear resampling from one rate to another. The page resamples the microphone to 16 kHz and the model's audio to the
// speaker's rate, when a browser does not give the rate the page asks for.
function talkResample(samples, fromRate, toRate) {
  if (fromRate === toRate) return samples;
  const length = Math.floor(samples.length * toRate / fromRate);
  const out = new Float32Array(length);
  for (let i = 0; i < length; i++) {
    const at = i * fromRate / toRate;
    const low = Math.floor(at);
    const high = Math.min(low + 1, samples.length - 1);
    const frac = at - low;
    out[i] = samples[low] * (1 - frac) + samples[high] * frac;
  }
  return out;
}

// The speech detector. `feed` takes one chunk of microphone samples and the time it arrived, and answers 'start' when
// speech begins, 'end' when it has been quiet for TALK_SPEECH_END_MS, and null otherwise. `silent` says whether the
// last chunk can be taken for silence: the noise is known and nobody is speaking.
// `endMs` is how long it must be quiet before speech ends; today's talk takes the default.
function talkSpeechDetector(endMs = TALK_SPEECH_END_MS) {
  let speaking = false;
  let floor = Infinity;
  let noiseKnown = false;
  // The newest chunks while the noise is unknown, as many as TALK_NOISE_KNOW_SAMPLES take.
  let recent = [];
  let recentSamples = 0;
  let quietCount = 0;
  let lastLoud = -Infinity;
  let startedAt = null;
  let loudSince = null;
  let loudMin = Infinity;

  function learnNoise(rms, samples) {
    recent.push({rms, samples});
    recentSamples += samples;
    while (recentSamples - recent[0].samples >= TALK_NOISE_KNOW_SAMPLES) recentSamples -= recent.shift().samples;
    const levels = recent.map((chunk) => chunk.rms);
    const steady = Math.max(...levels) < Math.max(Math.min(...levels) * TALK_SPEECH_RATIO, TALK_MIN_RMS);
    if (recentSamples >= TALK_NOISE_KNOW_SAMPLES && steady) {
      noiseKnown = true;
      quietCount = levels.length;
      floor = levels.reduce((total, level) => total + level, 0) / levels.length;
      recent = [];
    } else {
      floor = Math.min(floor, rms);
    }
  }

  return {
    feed(samples, nowMs) {
      let sum = 0;
      for (let i = 0; i < samples.length; i++) sum += samples[i] * samples[i];
      const rms = Math.sqrt(sum / samples.length);
      if (!noiseKnown) learnNoise(rms, samples.length);
      if (rms < Math.max(floor * TALK_SPEECH_RATIO, TALK_MIN_RMS)) {
        if (noiseKnown) {
          quietCount += 1;
          floor += Math.max(TALK_FLOOR_WEIGHT, 1 / quietCount) * (rms - floor);
        }
        loudSince = null;
        if (speaking && nowMs - lastLoud > endMs) {
          speaking = false;
          return 'end';
        }
        return null;
      }
      lastLoud = nowMs;
      if (loudSince === null) {
        loudSince = nowMs;
        loudMin = rms;
      }
      loudMin = Math.min(loudMin, rms);
      if (nowMs - loudSince > TALK_NOISE_RISE_MS) {
        floor = loudMin;
        loudSince = nowMs;
        loudMin = rms;
      }
      if (!speaking) {
        speaking = true;
        startedAt = nowMs;
        return 'start';
      }
      return null;
    },
    speaking() {
      return speaking;
    },
    // Takes over speech that was judged elsewhere and was last heard at `atMs`: its end is judged here.
    resume(atMs) {
      speaking = true;
      startedAt = atMs;
      lastLoud = atMs;
      loudSince = null;
    },
    // When the newest loud chunk arrived.
    lastLoudAt: () => lastLoud,
    silent() {
      return noiseKnown && !speaking;
    },
    // How long the speech now heard has been loud, from its first loud chunk to its last.
    loudMs() {
      return speaking ? lastLoud - startedAt : 0;
    },
  };
}

// The microphone frames kept while no socket is open, in arrival order: the newest `speechKeepMs` of them while they
// hold speech, else the newest TALK_LEAD_MS. A quiet wait then sends no long silence ahead of the next words.
function talkPreBuffer(speechKeepMs) {
  let frames = [];
  let totalMs = 0;
  return {
    push(frame, durationMs, speech) {
      frames.push({frame, durationMs, speech});
      totalMs += durationMs;
      while (frames.length > 1 && totalMs > (frames.some((item) => item.speech) ? speechKeepMs : TALK_LEAD_MS)) {
        totalMs -= frames.shift().durationMs;
      }
    },
    drain() {
      const drained = frames.map((item) => item.frame);
      frames = [];
      totalMs = 0;
      return drained;
    },
  };
}

// The model speaks at about -22 dBFS, too quiet for a phone. The page plays it louder: a fixed gain, then a limiter that
// holds the peaks below full scale. Measured on 8 recorded replies: 8 dB louder, no clipped sample.
const TALK_LOUD_GAIN = 2.5;
const TALK_LIMITER = {threshold: -8, knee: 0, ratio: 20, attack: 0.002, release: 0.15};

// The level the speaker plays for model audio of level `rms`: a fit to the gain and limiter above, measured per 100 ms.
function talkPlayedRms(rms) {
  return 4 * rms / (1 + 6 * rms);
}

// Plays the model's audio through `audioContext` (an AudioContext at TALK_OUT_RATE). `stop` ends everything queued at once.
function talkPlayback(audioContext) {
  const loud = audioContext.createGain();
  loud.gain.value = TALK_LOUD_GAIN;
  const limiter = audioContext.createDynamicsCompressor();
  for (const [name, value] of Object.entries(TALK_LIMITER)) limiter[name].value = value;
  loud.connect(limiter).connect(audioContext.destination);
  let sources = [];
  let endsAt = 0;
  return {
    play(pcm16Base64) {
      const samples = talkPcm16Base64ToFloat(pcm16Base64);
      const buffer = audioContext.createBuffer(1, samples.length, TALK_OUT_RATE);
      buffer.copyToChannel(samples, 0);
      const source = audioContext.createBufferSource();
      source.buffer = buffer;
      source.connect(loud);
      const startAt = Math.max(audioContext.currentTime, endsAt);
      source.start(startAt);
      endsAt = startAt + buffer.duration;
      sources.push(source);
      source.onended = () => {
        sources = sources.filter((item) => item !== source);
      };
    },
    stop() {
      for (const source of sources) source.stop();
      sources = [];
      endsAt = 0;
    },
    busy() {
      return sources.length > 0;
    },
  };
}

// Reads the microphone on the page's main thread; blocks that fall while the thread is busy are lost. Answers the
// capture's detach.
function talkScriptCapture(context, source, onChunk) {
  const processor = context.createScriptProcessor(4096, 1, 1);
  processor.onaudioprocess = (event) => {
    onChunk(new Float32Array(event.inputBuffer.getChannelData(0)), context.sampleRate);
  };
  source.connect(processor);
  processor.connect(context.destination);
  return () => {
    processor.onaudioprocess = null;
    processor.disconnect();
  };
}

// The microphone's processing. On an Android phone with a canceller of its own, echo cancellation puts the phone in call
// mode while the microphone is open.
const TALK_MIC_AUDIO = {echoCancellation: true, noiseSuppression: true, autoGainControl: true};

// Android's Chrome fixes an output's kind when it opens. In call mode the volume keys move the call volume, but an output
// opened before the microphone plays at the media volume, so the keys do nothing to the voice. One opened after it is
// call sound: on the loudspeaker or the connected headset, at the volume the keys move. So on Android the microphone
// opens before any output of the talk.
const talkMicOpensFirst = () => /Android/.test(navigator.userAgent);

// Opens the microphone ahead of the talk's outputs. Answers its release, to call once talkMic has its own stream.
async function talkOpenMicFirst(mediaDevices) {
  const stream = await mediaDevices.getUserMedia({audio: TALK_MIC_AUDIO});
  return () => stream.getTracks().forEach((track) => track.stop());
}

// The microphone with echo cancellation requested. `onChunk(samples, rate)` gets each block of samples the browser
// captures. A browser that refuses the request makes `start` reject with the browser's error. `prepare(context)`, when
// given, answers the capture to use in place of talkScriptCapture, before the microphone opens.
function talkMic(mediaDevices, audioContextFactory, prepare = null) {
  let stream = null;
  let context = null;
  let detach = null;
  // Counts stops. A start whose wait spans a stop is superseded: what it opens late is closed, never kept, so a later
  // start cannot overwrite a live stream that no stop would reach.
  let stops = 0;
  function stop() {
    stops += 1;
    if (detach) detach();
    if (stream) for (const track of stream.getTracks()) track.stop();
    if (context) context.close();
    detach = null;
    stream = null;
    context = null;
  }
  return {
    async start(onChunk) {
      const startedAt = stops;
      context = audioContextFactory();
      const own = context;
      // A context plays only while it runs: resume is tried before the permission wait and again after it, so the
      // entry tap's gesture and the prompt's own allow each get a chance to start it. An older webkit's resume can
      // answer nothing or throw, and a context that will not start costs only the sound, never the microphone.
      const resume = () => {
        try {
          Promise.resolve(own.resume())
            .catch((error) => console.warn('talk: the microphone audio context did not start', error));
        } catch (error) {
          console.warn('talk: the microphone audio context did not start', error);
        }
      };
      resume();
      try {
        const attach = prepare ? await prepare(own) : talkScriptCapture;
        if (startedAt !== stops) return;
        const opened = await mediaDevices.getUserMedia({audio: TALK_MIC_AUDIO});
        if (startedAt !== stops) {
          for (const track of opened.getTracks()) track.stop();
          return;
        }
        stream = opened;
        resume();
        const source = context.createMediaStreamSource(stream);
        detach = attach(context, source, onChunk);
      } catch (error) {
        // A refused prompt leaves nothing running; a superseded start was already cleaned up by its stop.
        if (startedAt === stops) stop();
        throw error;
      }
    },
    stop,
  };
}
