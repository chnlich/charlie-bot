// The trial talk's judge of who is speaking. The page marks the start and the end of the person's speech itself (the
// service's own detection is off). While the front is silent the detector of talk-audio.js decides. While the front
// speaks, only speech that lasts TALK_TRIAL_BARGE_MS and is clearly louder than the front's echo counts, so the front's
// own voice in the microphone stops nothing. All thresholds stand here: change them after a trial on a real phone.

// Speech ends after this much quiet. It is short, so the service starts on its answer early.
const TALK_TRIAL_END_MS = 400;
// The front's answer is heard once the recorded quiet has lasted this long: a pause of 1.2 s inside a sentence, plus one
// microphone chunk. A person who goes on sooner never hears it.
const TALK_TRIAL_HOLD_MS = 1350;
// Speech over the front must last this long, unbroken, to stop it.
const TALK_TRIAL_BARGE_MS = 400;
// The echo is taken to reach the microphone at most this far below the level the speaker plays: 0.14 is -17 dB.
// Speech over the front must be louder than that.
// Measured with 57 spoken clips: the front's echo stops nothing up to 16 dB below, and speech of 0.06 RMS or louder
// still cuts in.
const TALK_TRIAL_ECHO_GAIN = 0.14;
// Speech over the front is at least this loud (samples in [-1, 1]), however quiet the front is.
const TALK_TRIAL_MIN_RMS = 0.01;
// The echo lasts this long after the front's audio: the speaker and microphone delay.
const TALK_TRIAL_ECHO_TAIL_MS = 400;
// The audio kept from before the speech was noticed, so the first sound is kept.
const TALK_TRIAL_LEAD_MS = 300;
// Sounds over the front that lie no further apart than TALK_TRIAL_END_MS are one speech: a short opener, a pause, then
// the run that stops the front. The lead reaches back over them, at most this far before the run. Such a sound is at
// least this share as loud as the run: the front's echo, which also gets into the lead, is quieter than his voice.
const TALK_TRIAL_OPENER_MS = 800;
const TALK_TRIAL_OPENER_SHARE = 0.5;

function talkRms(samples) {
  let sum = 0;
  for (const sample of samples) sum += sample * sample;
  return Math.sqrt(sum / samples.length);
}

// `output(fromMs, toMs)` gives the loudest level of the front's audio that plays within that span, or null when
// none does.
function createTalkEars(output) {
  const detector = talkSpeechDetector(TALK_TRIAL_END_MS);
  // The newest chunks, oldest first: each {samples, ms, at}.
  let recent = [];
  let speaking = false;
  // Over the front: when the unbroken loud run began, and when the speech was last loud.
  let runStart = null;
  let runLast = 0;
  // Whether the current speech began over the front; then the echo gate also judges its end.
  let overFront = false;

  // `over` says the chunk was loud enough to count as speech over the front.
  function keep(samples, ms, at, rms, over) {
    recent.push({samples, ms, at, rms, over});
    const kept = TALK_TRIAL_OPENER_MS + TALK_TRIAL_BARGE_MS + TALK_TRIAL_LEAD_MS + 200;
    while (recent.length && at - recent[0].at > kept) recent.shift();
  }

  function since(atMs) {
    return recent.filter((chunk) => chunk.at >= atMs).map((chunk) => chunk.samples);
  }

  // The audio to send first when the run over the front that started at `runStart` stops it: the run, the audio just
  // before it, and before that a short opener with its pause. Of this older part only the loud sounds and the chunk on
  // each side of them go out as recorded, the rest as silence, so that the front's echo there is not taken for his words.
  function leadOver(runStart) {
    const older = recent.filter((chunk) => chunk.at <= runStart);
    const run = recent.slice(older.length);
    const least = TALK_TRIAL_OPENER_SHARE * talkRms(run.map((chunk) => chunk.rms));
    const loud = (chunk) => Boolean(chunk?.over) && chunk.rms >= least;
    let from = runStart;
    for (const chunk of older.slice().reverse()) {
      if (from - chunk.at > TALK_TRIAL_END_MS || chunk.at - chunk.ms < runStart - TALK_TRIAL_OPENER_MS) break;
      if (loud(chunk)) from = chunk.at - chunk.ms;
    }
    const lead = [];
    recent.forEach((chunk, i) => {
      if (chunk.at < from - TALK_TRIAL_LEAD_MS) return;
      const asRecorded = chunk.at >= runStart - TALK_TRIAL_LEAD_MS || [i - 1, i, i + 1].some((k) => loud(recent[k]));
      lead.push(asRecorded ? chunk.samples : new Float32Array(chunk.samples.length));
    });
    return lead;
  }

  return {
    speaking: () => speaking,
    // Takes one chunk of 16 kHz samples whose recording ended at `nowMs`. Returns {event, lead}: `event` is 'start', 'end'
    // or null; on 'start', `lead` holds the chunks to send first, this one included; on 'end', `loudAt` is when the
    // speech was last loud.
    feed(samples, nowMs) {
      const ms = samples.length / TALK_MIC_RATE * 1000;
      const rms = talkRms(samples);
      const echo = output(nowMs - ms - TALK_TRIAL_ECHO_TAIL_MS, nowMs);
      const threshold = echo === null ? null : Math.max(echo * TALK_TRIAL_ECHO_GAIN, TALK_TRIAL_MIN_RMS);
      keep(samples, ms, nowMs, rms, threshold !== null && rms >= threshold);
      // The front has been told to stop. Once its echo is gone, the detector takes the speech over, since it knows the
      // room's noise: a car's is louder than the least level of speech over the front.
      if (overFront && threshold === null) {
        detector.resume(runLast);
        overFront = false;
        runStart = null;
      }
      if (speaking && !overFront) {
        const event = detector.feed(samples, nowMs) === 'end' ? 'end' : null;
        if (event === 'end') speaking = false;
        return {event, lead: [], loudAt: detector.lastLoudAt()};
      }
      if (speaking) {
        if (rms >= threshold) runLast = nowMs;
        if (nowMs - runLast > TALK_TRIAL_END_MS) {
          speaking = false;
          overFront = false;
          runStart = null;
          return {event: 'end', lead: [], loudAt: runLast};
        }
        return {event: null, lead: []};
      }
      if (threshold === null) {
        runStart = null;
        if (detector.feed(samples, nowMs) !== 'start') return {event: null, lead: []};
        speaking = true;
        return {event: 'start', lead: since(nowMs - ms - TALK_TRIAL_LEAD_MS)};
      }
      if (rms >= threshold) {
        if (runStart === null) runStart = nowMs - ms;
        runLast = nowMs;
      } else {
        runStart = null;
      }
      if (runStart === null || nowMs - runStart < TALK_TRIAL_BARGE_MS) return {event: null, lead: []};
      speaking = true;
      overFront = true;
      return {event: 'start', lead: leadOver(runStart)};
    },
    reset() {
      speaking = false;
      overFront = false;
      runStart = null;
      runLast = 0;
      recent = [];
    },
  };
}
