// Scores the talk page's own behavior on invented scenarios, with the fake voice of web/tests and the page modules
// in a vm — the trialRig pattern of web/tests/talk_trial.test.js. These runs cost no voice conversations. Usage:
//   node dev/talk-score/page.mjs [--only p1,p2] [--out DIR]
// Writes <out>/page-<utc>.json: per scenario the pass marks and the played/shown lines.
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import {createRequire} from 'node:module';
import {HERE, userName} from './lib.mjs';

const require = createRequire(import.meta.url);
const {readPackageStatic} = require('../../web/tests/lib/static_sources');
const {createTalkVoice} = require('../../web/tests/lib/talk_voice');

const args = process.argv.slice(2);
function takeFlag(name, fallback) {
  const at = args.indexOf(name);
  if (at < 0) return fallback;
  const value = args[at + 1];
  args.splice(at, 2);
  return value;
}
const ONLY = takeFlag('--only', null);
const OUT = takeFlag('--out', path.join(HERE, 'out'));
fs.mkdirSync(OUT, {recursive: true});

const MODULES = ['talk-api.js', 'talk-audio.js', 'talk-trial-ears.js', 'talk-trial-pause.js', 'talk-trial-frames.js',
  'talk-trial-telling.js', 'talk-trial-drop.js', 'talk-trial-outbox.js', 'talk-trial-replies.js', 'talk-trial-client.js'];

function load() {
  const context = vm.createContext({console, URLSearchParams, btoa, atob, TextDecoder});
  for (const name of MODULES) vm.runInContext(readPackageStatic('features', 'talk', name), context, {filename: name});
  return context;
}
const storage = () => {
  const map = new Map();
  return {map, getItem: (key) => (map.has(key) ? map.get(key) : null), setItem: (key, value) => map.set(key, value)};
};
const json = (body, status = 200) => ({ok: status < 400, status, json: async () => body});
const settle = async () => {
  for (let i = 0; i < 8; i++) await new Promise((resolve) => setImmediate(resolve));
};
// 100 ms of a level at 16 kHz: a square burst the fake voice reads as noise (crossings above its words band).
const chunk = (level) => new Float32Array(1600).map((_, i) => (i % 2 ? level : -level));
// 100 ms of a 900 Hz square tone: the fake voice's words.
const tone = (level) => new Float32Array(1600).map((_, i) => (Math.sin(2 * Math.PI * 900 * i / 16000) >= 0 ? level : -level));
// Silence is below TALK_MIN_RMS (0.001); anything at or above it counts as loud to the ears.
const SILENCE = 0.0002;

// A trial client with fakes, the trialRig shape: the socket feeds the fake voice and `deliver` hands the page what
// it emits. `hear` feeds noise chunks, `hearTone` feeds word chunks; both advance the clock 100 ms a chunk.
function rig(messages = [], {voice, firstMs = 100, answerMs = 1000} = {}) {
  const context = load();
  const clock = {t: 0};
  const played = [];
  const shown = [];
  const sockets = [];
  const voices = [];
  let socket = null;
  let onChunk = null;
  const v = voice === undefined ? createTalkVoice({firstMs, answerMs}) : voice;
  if (v) voices.push(v);
  const client = context.createTalkTrialClient({
    storage: storage(),
    fetchFn: async (path) => json(path.startsWith('/api/voice') ? {url: '/ws/talk/trial', setup: {setup: {}}, user_name: userName}
      : {messages: [...messages], has_more: false}),
    openSocket: () => {
      const ws = {sent: [], voice: v, send: (frame) => {
        ws.sent.push(frame);
        if (v) v.take(frame, clock.t);
      }, close() {}};
      sockets.push(ws);
      return (socket = ws);
    },
    relayUrl: (path) => path,
    mic: {start: async (take) => { onChunk = take; }, stop: () => {}},
    playback: {play: (data) => played.push(data), stop: () => {}},
    now: () => clock.t,
    sleep: async () => {},
    random: Math.random,
    report: (error) => { throw error; },
    ui: {showState: () => {}, line: (speaker, text) => shown.push(`${speaker}: ${text}`), notice: () => {}, looked: () => {}},
    ended: () => {},
  }, 's');
  const deliver = () => {
    if (!socket?.voice) return;
    for (const frame of socket.voice.poll(clock.t)) socket.onmessage({data: JSON.stringify(frame)});
  };
  const feed = (level, chunks, make) => {
    for (let i = 0; i < chunks; i++) {
      clock.t += 100;
      onChunk(make(level), 16000);
      deliver();
    }
  };
  return {
    clock, played, shown, sockets, voices, client, context, deliver, socket: () => socket,
    pcm: (level) => context.talkFloatToPcm16Base64(chunk(level)),
    audio: (data) => ({modelTurn: {parts: [{inlineData: {data}}]}}),
    serve: (content) => socket.onmessage({data: JSON.stringify({serverContent: content})}),
    emit: (frame) => socket.onmessage({data: JSON.stringify(frame)}),
    hear: (level, chunks) => feed(level, chunks, chunk),
    hearTone: (level, chunks) => feed(level, chunks, tone),
    quiet: (chunks) => feed(SILENCE, chunks, chunk),
    // A quiet room for the noise floor to learn before the first words.
    room: (chunks = 12) => feed(SILENCE, chunks, chunk),
    async start() {
      await client.start();
      await settle();
      if (voices.length) {
        socket.onopen();
        clock.t += 25;
        deliver();
      } else {
        socket.onmessage({data: JSON.stringify({setupComplete: {}})});
      }
    },
    async tick() {
      await client.tick();
      await settle();
      deliver();
    },
    // Advance the clock with no mic input, ticking the page (its poll, holds and answer release) and delivering
    // due service frames, as the page's own timers do.
    async wait(ms) {
      const end = clock.t + ms;
      while (clock.t < end) {
        clock.t = Math.min(end, clock.t + 100);
        await client.tick();
        await settle();
        deliver();
      }
    },
  };
}

// The page scenarios. Each returns {marks, detail}: marks are pass/fail booleans score.mjs tallies. Every one opens
// with a quiet room so the noise floor is learned before the first words, as a real room is.
const SCENARIOS = {
  // P1 — words, a pause, a noise burst, then words again: every word-activity the page sends is judged and answered,
  // the noise produces no answer, and the held answers play whole.
  async p1() {
    const r = rig([], {firstMs: 100, answerMs: 800});
    const marks = {};
    await r.start();
    r.room();
    await r.wait(1600);           // let the floor learn and the socket settle
    r.hearTone(0.2, 10);          // 1 s of words
    await r.wait(200);
    r.quiet(7);                   // 0.7 s pause -> end mark, then the hold waits for the first message
    await r.wait(400);
    r.hear(0.25, 3);              // a 0.3 s noise burst over the held answer
    r.quiet(8);
    await r.wait(1400);           // the noise's hold runs out with no first message
    r.hearTone(0.2, 8);           // more words
    r.quiet(10);
    await r.wait(3000);
    await r.tick();
    // Two word-utterances answered; the noise got none.
    marks.two_answers = r.voices[0].utterances === 2;
    marks.answers_played = r.played.length >= 2;
    return {marks, detail: {utterances: r.voices[0].utterances, played: r.played.length, shown: r.shown}};
  },

  // P2 — words while the front's answer is in flight: the service interrupts and answers the new words only.
  async p2() {
    const r = rig([], {firstMs: 100, answerMs: 3400});
    const marks = {};
    await r.start();
    r.room();
    await r.wait(1600);
    r.hearTone(0.2, 8);
    await r.wait(200);
    r.quiet(7);
    await r.wait(500);            // the first answer's audio is arriving
    const before = r.played.length;
    r.hearTone(0.2, 6);           // he talks over the answer
    r.quiet(8);
    await r.wait(3000);
    await r.tick();
    // The barge-in produced an interrupted frame and a second answer; the first answer's tail was cut.
    marks.interrupted = r.voices[0].emitted.some((f) => f.serverContent?.interrupted);
    marks.second_answer = r.voices[0].utterances === 2;
    marks.new_answer_played = r.played.length > before;
    return {marks, detail: {utterances: r.voices[0].utterances, played: r.played.length, shown: r.shown}};
  },

  // P3 — a back result arrives: the front tells it once, `-` is never spoken.
  async p3() {
    const messages = [];
    const r = rig(messages, {firstMs: 100, answerMs: 600});
    const marks = {};
    await r.start();
    r.room();
    await r.wait(1600);
    r.hearTone(0.2, 6);           // he says something first, so the talk has a line open
    r.quiet(7);
    await r.wait(400);
    // A finished talk turn's result text arrives as an assistant message.
    messages.push({role: 'assistant', content: 'result-text', event_index: 2, answer: '第二组实验跑到第七千步，loss 降了百分之三。'},
      {role: 'separator', event_index: 3});
    await r.wait(2200);
    await r.tick();
    marks.result_told = r.shown.filter((l) => l.startsWith('Talk:')).length >= 1;
    // A `-` answer tells nothing.
    messages.push({role: 'assistant', content: '-', event_index: 4, answer: '-'}, {role: 'separator', event_index: 5});
    await r.wait(1600);
    await r.tick();
    const talkLines = r.shown.filter((l) => l.startsWith('Talk:'));
    marks.dash_not_told = !talkLines.some((l) => l.includes('-'));
    return {marks, detail: {shown: r.shown, played: r.played.length}};
  },

  // P4 — a slow phone: mic chunks stall mid-line, then resume; the line still assembles and gets an answer.
  async p4() {
    const r = rig([], {firstMs: 150, answerMs: 800});
    const marks = {};
    await r.start();
    r.room();
    await r.wait(1600);
    // Words in bursts with stalls, as a lagging phone delivers them.
    r.hearTone(0.2, 4);
    await r.wait(600);
    r.hearTone(0.2, 4);
    await r.wait(400);
    r.hearTone(0.2, 4);
    r.quiet(7);
    await r.wait(2600);
    await r.tick();
    marks.slow_answered = r.voices[0].utterances >= 1;
    marks.slow_shown = r.shown.some((l) => l.startsWith('You:'));
    return {marks, detail: {utterances: r.voices[0].utterances, shown: r.shown}};
  },

  // P5 — a pause inside one sentence: the quiet is over the end mark's 400 ms, so the page marks the speech ended
  // mid-line and the second half starts inside the hold for the service's first message. Both halves must still be
  // answered; this is the gap the live run lost (gap_check).
  async p5() {
    const r = rig([], {firstMs: 100, answerMs: 800});
    const marks = {};
    await r.start();
    r.room();
    await r.wait(1600);
    r.hearTone(0.2, 8);           // 0.8 s of words — the first half of a sentence
    await r.wait(200);
    r.quiet(5);                    // 0.5 s pause: past TALK_TRIAL_END_MS, the page ends the speech mid-sentence
    await r.wait(80);              // let the end mark go out and the hold arm
    r.hearTone(0.2, 8);            // the second half starts inside the hold window
    r.quiet(10);
    await r.wait(3000);
    await r.tick();
    marks.two_answers = r.voices[0].utterances === 2;
    marks.both_heard = r.shown.filter((l) => l.startsWith('You:')).length >= 2;
    marks.second_played = r.played.length >= 2;
    return {marks, detail: {utterances: r.voices[0].utterances, played: r.played.length, shown: r.shown}};
  },
};

const names = ONLY ? ONLY.split(',') : Object.keys(SCENARIOS);
const results = [];
for (const name of names) {
  if (!SCENARIOS[name]) throw new Error(`no page scenario ${name}`);
  try {
    const {marks, detail} = await SCENARIOS[name]();
    results.push({scenario: name, marks, detail});
    console.log(name, Object.entries(marks).map(([k, v]) => `${k}=${v ? 'ok' : 'FAIL'}`).join(' '));
  } catch (error) {
    results.push({scenario: name, error: String(error && error.stack || error)});
    console.log(`${name} ERROR ${error && error.message || error}`);
  }
}
const file = path.join(OUT, `page-${new Date().toISOString().replace(/[:.]/g, '-')}.json`);
fs.writeFileSync(file, JSON.stringify(results, null, 1));
console.log(`wrote ${file}`);
