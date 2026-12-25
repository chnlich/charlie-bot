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
// The echo is taken to reach the microphone at most this far below the front's own output level: 0.2 is -14 dB.
// Speech over the front must be louder than that.
const TALK_TRIAL_ECHO_GAIN = 0.2;
// Speech over the front is at least this loud (samples in [-1, 1]), however quiet the front is.
const TALK_TRIAL_MIN_RMS = 0.01;
// The echo lasts this long after the front's audio: the speaker and microphone delay.
const TALK_TRIAL_ECHO_TAIL_MS = 400;
// The audio kept from before the speech was noticed, so the first sound is kept.
const TALK_TRIAL_LEAD_MS = 300;
// Loud sounds over the front that lie no further apart than TALK_TRIAL_END_MS are one speech: a short opener, a pause,
// then the 0.4 s that stop the front. The lead reaches back to the first of them, at most this far before that run.
const TALK_TRIAL_OPENER_MS = 1500;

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
  let runLast = -Infinity;
  // Where the loud sounds that lead up to `runLast` began.
  let openStart = null;
  // Whether the current speech began over the front; then the echo gate also judges its end.
  let overFront = false;

  function keep(samples, ms, at) {
    recent.push({samples, ms, at});
    const kept = TALK_TRIAL_OPENER_MS + TALK_TRIAL_BARGE_MS + TALK_TRIAL_LEAD_MS + 200;
    while (recent.length && at - recent[0].at > kept) recent.shift();
  }

  function since(atMs) {
    return recent.filter((chunk) => chunk.at >= atMs).map((chunk) => chunk.samples);
  }

  return {
    speaking: () => speaking,
    // Takes one chunk of 16 kHz samples whose recording ended at `nowMs`. Returns {event, lead}: `event` is 'start', 'end'
    // or null; on 'start', `lead` holds the chunks to send first, this one included; on 'end', `loudAt` is when the
    // speech was last loud.
    feed(samples, nowMs) {
      const ms = samples.length / TALK_MIC_RATE * 1000;
      const rms = talkRms(samples);
      keep(samples, ms, nowMs);
      const echo = output(nowMs - ms - TALK_TRIAL_ECHO_TAIL_MS, nowMs);
      const threshold = echo === null ? null : Math.max(echo * TALK_TRIAL_ECHO_GAIN, TALK_TRIAL_MIN_RMS);
      // The front has been told to stop. Once its echo is gone, the detector takes the speech over, since it knows the
      // room's noise: a car's is louder than the least level of speech over the front.
      if (overFront && threshold === null) {
        detector.resume(runLast);
        overFront = false;
        runStart = null;
        openStart = null;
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
          openStart = null;
          return {event: 'end', lead: [], loudAt: runLast};
        }
        return {event: null, lead: []};
      }
      if (threshold === null) {
        runStart = null;
        if (detector.feed(samples, nowMs) !== 'start') return {event: null, lead: []};
        speaking = true;
        // Speech that began while the front's echo still lasted keeps its opener too.
        const from = openStart !== null && nowMs - ms - runLast <= TALK_TRIAL_END_MS ? openStart : nowMs - ms;
        openStart = null;
        return {event: 'start', lead: since(from - TALK_TRIAL_LEAD_MS)};
      }
      if (rms >= threshold) {
        if (openStart === null || nowMs - ms - runLast > TALK_TRIAL_END_MS) openStart = nowMs - ms;
        if (runStart === null) runStart = nowMs - ms;
        runLast = nowMs;
      } else {
        runStart = null;
      }
      if (runStart === null || nowMs - runStart < TALK_TRIAL_BARGE_MS) return {event: null, lead: []};
      speaking = true;
      overFront = true;
      const from = Math.max(openStart, runStart - TALK_TRIAL_OPENER_MS);
      openStart = null;
      return {event: 'start', lead: since(from - TALK_TRIAL_LEAD_MS)};
    },
    reset() {
      speaking = false;
      overFront = false;
      runStart = null;
      runLast = -Infinity;
      openStart = null;
      recent = [];
    },
  };
}
