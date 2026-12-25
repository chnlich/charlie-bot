// A fake of the trial talk's voice service for unit tests, on the test's clock. It takes the frames the page
// sends and emits the service's answers when the test advances the clock: an activity start that arrives before
// the service's first message about the activity that just ended is lost, and a sound without words gets no
// message at all — the measured behavior of the real service. dev/talk-page/fake-voice.js is its browser twin.

// The loud part of one audio frame as zero crossings per second and its level: the tests' tone crosses near
// 900 a second, a noise burst thousands, and a low rumble hundreds.
function crossingsOf(data) {
  const bytes = Uint8Array.from(atob(data), (c) => c.charCodeAt(0));
  const view = new DataView(bytes.buffer);
  let crossings = 0;
  let sum = 0;
  let prev = 0;
  for (let i = 0; i + 1 < bytes.length; i += 2) {
    const v = view.getInt16(i, true);
    sum += v * v;
    if (v !== 0 && prev !== 0 && (v < 0) !== (prev < 0)) crossings += 1;
    prev = v;
  }
  const samples = bytes.length / 2;
  return {crossings, seconds: samples / 16000, rms: Math.sqrt(sum / samples) / 32768};
}

const pcm = (ms) => {
  const bytes = new Uint8Array(new Int16Array(24 * ms).map((_, i) => (i % 100 < 50 ? 3000 : -3000)).buffer);
  let binary = '';
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary);
};

// `firstMs` is how long after an end mark the service's first message about the ended speech comes; `answerMs`
// the answer's audio length, in 200 ms parts.
function createTalkVoice({firstMs = 100, answerMs = 1000} = {}) {
  const voice = {
    // Frames the page sent, in order, parsed.
    taken: [],
    // Service frames emitted so far, in order.
    emitted: [],
    // Answered word-utterances.
    utterances: 0,
    now: 0,
    turn: null,
    // The time the service's first message about the ended speech is owed, while it is still owed.
    pendingFirst: null,
    schedule: [],
    answerId: 0,
  };

  // `answer` tags a frame of an answer in flight, so a later words verdict can cut it off.
  function emit(at, frame, answer) {
    voice.schedule.push({at, frame, answer});
  }

  // The answer to a finished utterance, as the real front gives it: its transcription `firstMs` after the end
  // mark — the first message about the ended speech — then `answerMs` of audio in 200 ms parts, its words and
  // the turn's end.
  function answer(at) {
    const n = ++voice.utterances;
    voice.answerId += 1;
    const id = voice.answerId;
    voice.pendingFirst = at + firstMs;
    emit(at + firstMs, {serverContent: {inputTranscription: {text: `part${n} `}}}, id);
    const parts = Math.max(1, Math.round(answerMs / 200));
    for (let i = 0; i < parts; i++) {
      emit(at + firstMs + 100 + i * 200, {serverContent: {modelTurn: {parts: [{inlineData: {data: pcm(200)}}]}}}, id);
    }
    emit(at + firstMs + 100 + parts * 200, {serverContent: {outputTranscription: {text: `answer${n}`}}}, id);
    emit(at + firstMs + 100 + parts * 200, {serverContent: {turnComplete: true}}, id);
  }

  // Words over an answer in flight cut it off: the service says interrupted and ends its turn, then answers the
  // new activity. A noise changes nothing.
  function judge(at, turn) {
    const rate = turn.seconds > 0 ? turn.crossings / turn.seconds : 0;
    turn.words = rate > 250 && rate < 3000;
    if (!turn.words) return;
    if (voice.schedule.some((item) => item.answer !== undefined)) {
      voice.schedule = voice.schedule.filter((item) => item.answer === undefined);
      emit(at, {serverContent: {interrupted: true}});
      emit(at, {serverContent: {turnComplete: true}});
    }
    answer(at);
  }

  // One frame the page sent, at time `at` on the test's clock.
  voice.take = (raw, at) => {
    const frame = typeof raw === 'string' ? JSON.parse(raw) : raw;
    voice.taken.push(frame);
    voice.now = Math.max(voice.now, at);
    const input = frame.realtimeInput;
    if (frame.setup) emit(at + 20, {setupComplete: {}});
    if (input?.activityStart) {
      // A start before the service's first message about the ended speech is lost: its turn is never judged.
      const lost = voice.pendingFirst !== null;
      voice.turn = {crossings: 0, seconds: 0, judged: lost, lost};
    }
    if (input?.audio?.data && voice.turn && !voice.turn.judged) {
      const stat = crossingsOf(input.audio.data);
      if (stat.rms >= 0.02) {
        voice.turn.crossings += stat.crossings;
        voice.turn.seconds += stat.seconds;
      }
    }
    if (input?.activityEnd && voice.turn) {
      const turn = voice.turn;
      voice.turn = null;
      if (!turn.lost) judge(at, turn);
    }
    if (input?.text) {
      emit(at, {serverContent: {modelTurn: {parts: [{inlineData: {data: pcm(400)}}]}}});
      emit(at, {serverContent: {outputTranscription: {text: input.text.replace(/^\[回音\](（[^）]*）| )/, '')}}});
      emit(at, {serverContent: {turnComplete: true}});
    }
  };

  // The service frames due at time `at`, in order.
  voice.poll = (at) => {
    voice.now = Math.max(voice.now, at);
    if (voice.pendingFirst !== null && at >= voice.pendingFirst) voice.pendingFirst = null;
    const due = voice.schedule.filter((item) => item.at <= at).sort((a, b) => a.at - b.at);
    voice.schedule = voice.schedule.filter((item) => item.at > at);
    const frames = [];
    for (const item of due) {
      frames.push(item.frame);
      voice.emitted.push(item.frame);
    }
    return frames;
  };

  return voice;
}

module.exports = {createTalkVoice};
