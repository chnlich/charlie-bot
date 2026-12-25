// The trial talk in one piece: the real page modules in a vm, fed the set's clips at real speed, talking through a
// running trial server's relay to the real front and, when `voice.talk.trial.transcriber` is set, the real
// transcriber. Scores what the back would read: one `User:` line for each utterance with words, in order, the words
// and numbers right, and when the line was sent. The lines are recorded and not posted, so no back session runs.
// relay.sh starts the server and calls this on a build host. Each conversation is one voice conversation.
//   node dev/talk-score/relay.mjs [--runs 10] [--out DIR]
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import {createRequire} from 'node:module';
import {HERE, clipPcm, clipScore, noisePcm} from './lib.mjs';

const require = createRequire(import.meta.url);
const {readPackageStatic} = require('../../web/tests/lib/static_sources');
const args = process.argv.slice(2);
const arg = (name, fallback) => (args.includes(name) ? args[args.indexOf(name) + 1] : fallback);
const RUNS = Number(arg('--runs', 10));
const OUT = arg('--out', path.join(HERE, 'out'));
const BASE = process.env.CHARLIEBOT_SERVE_URL;
const [authName, authValue] = (process.env.CHARLIEBOT_SERVE_AUTH_HEADER || '').split(': ');
if (!BASE || !authValue) throw new Error('relay.mjs needs CHARLIEBOT_SERVE_URL and CHARLIEBOT_SERVE_AUTH_HEADER');
const AUTH = {[authName]: authValue};
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

const MODULES = ['talk-api.js', 'talk-audio.js', 'talk-trial-ears.js', 'talk-trial-frames.js', 'talk-trial-outbox.js',
  'talk-trial-lines.js', 'talk-trial-replies.js', 'talk-trial-client.js'];

// One conversation's turns. `gap` is the quiet after a clip before the next one starts, in ms; without it the next
// clip waits for the front to finish answering. `over` starts the clip while the front is speaking.
const TURNS = [
  {clip: 'v3a'}, {clip: 'v3b'}, {clip: 'v3d'}, {clip: 'n2'}, {clip: 'n3'},
  {clip: 'v1a', gap: 1000}, {clip: 'v1b'},
  {clip: 'v3b', gap: 600}, {noise: 300}, {clip: 'n1'}, {clip: 'v3d', over: true},
];

const toFloat = (pcm) => Float32Array.from({length: pcm.length / 2}, (_, i) => pcm.readInt16LE(i * 2) / 32768);

async function converse(run) {
  const context = vm.createContext({console, URLSearchParams, btoa, atob, TextDecoder});
  for (const name of MODULES) vm.runInContext(readPackageStatic('features', 'talk', name), context, {filename: name});
  const t0 = performance.now();
  const now = () => performance.now() - t0;
  const events = [];
  const log = (type, data) => events.push({t: Math.round(now()), type, ...data});
  const store = new Map();
  let audioEndsAt = 0;
  let onChunk = null;
  const queue = [];
  const client = context.createTalkTrialClient({
    storage: {getItem: (key) => store.get(key) ?? null, setItem: (key, value) => store.set(key, value)},
    fetchFn: async (url, init = {}) => {
      if (url.startsWith('/api/chat/') && init.method === 'POST') {
        log('sent', {content: JSON.parse(init.body).content});
        return {ok: true, status: 200, json: async () => ({})};
      }
      return fetch(BASE + url, {...init, headers: {...init.headers, ...AUTH}});
    },
    openSocket: (url) => {
      const ws = new WebSocket(url);
      const send = ws.send.bind(ws);
      ws.send = (frame) => {
        if (frame.includes('"activityEnd"')) log('end', {});
        send(frame);
      };
      ws.addEventListener('message', (message) => {
        const frame = JSON.parse(typeof message.data === 'string' ? message.data : Buffer.from(message.data));
        if (frame.talkTranscript) log('transcript', {text: frame.talkTranscript.text});
        const heard = frame.serverContent?.inputTranscription?.text;
        if (heard) log('heard', {text: heard});
      });
      ws.addEventListener('close', (close) => log('close', {message: `${close.code} ${close.reason}`}));
      return ws;
    },
    // The socket routes take the access key as `?token=`, as the page sends it.
    relayUrl: (url) => `${BASE.replace(/^http/, 'ws')}${url}?token=${encodeURIComponent(authValue.replace(/^Bearer /, ''))}`,
    mic: {start: async (take) => { onChunk = take; }, stop: () => {}},
    playback: {
      // 24 kHz PCM16: 48 bytes a millisecond.
      play: (data) => { audioEndsAt = Math.max(now(), audioEndsAt) + Buffer.from(data, 'base64').length / 48; },
      stop: () => { audioEndsAt = Math.min(audioEndsAt, now()); },
    },
    now,
    sleep,
    random: Math.random,
    report: (error) => log('error', {message: error.message}),
    ui: {
      showState: (key) => log('state', {key}),
      line: (speaker, text, id) => { if (speaker === 'Talk') log('said', {id, text}); },
      notice: (text) => log('notice', {text}),
      looked: () => {},
    },
    ended: () => {},
  }, process.env.TALK_RELAY_SESSION);
  await client.start();
  // The microphone: 100 ms a block at real speed, the queued speech or a faint room.
  let running = true;
  const mic = (async () => {
    for (let n = 1; running; n++) {
      const block = queue.shift() ?? new Float32Array(1600).map(() => (Math.random() - 0.5) * 0.0004);
      onChunk(block, 16000, now());
      await client.tick();
      await sleep(Math.max(0, n * 100 - now()));
    }
  })();
  const until = async (pred, ms) => {
    for (const end = now() + ms; now() < end && !pred(); ) await sleep(50);
  };
  await until(() => events.some((e) => e.key === 'listening'), 20000);
  for (const [i, turn] of TURNS.entries()) {
    if (turn.over) await until(() => audioEndsAt > now() + 500, 8000);
    const pcm = turn.clip ? clipPcm(turn.clip) : noisePcm(turn.noise, 0.5);
    if (!pcm) throw new Error(`clips/${turn.clip}.pcm missing`);
    log('say', {clip: turn.clip ?? 'noise'});
    const audio = toFloat(pcm);
    for (let p = 0; p < audio.length; p += 1600) queue.push(audio.subarray(p, p + 1600));
    await until(() => !queue.length, 30000);
    if (turn.gap) {
      await sleep(turn.gap);
    } else if (!TURNS[i + 1]?.over) {
      // The front's answer has started and finished, or none came.
      const from = now();
      await until(() => audioEndsAt > from, 5000);
      await until(() => now() > audioEndsAt + 1200, 20000);
    }
  }
  await sleep(6000);
  running = false;
  await mic;
  client.stop();
  return {run, events, ...score(events)};
}

function score(events) {
  const sends = events.filter((e) => e.type === 'sent' && e.content.includes('User: '));
  const lines = sends.flatMap((e) => e.content.split('\n').filter((l) => l.startsWith('User: ')).map((l) => l.slice(6)));
  const words = TURNS.filter((turn) => turn.clip);
  // Lines are matched in order: an utterance takes the next line that holds its words.
  let next = 0;
  const utterances = words.map((turn) => {
    const at = lines.findIndex((line, i) => i >= next && !clipScore(turn.clip, line).lost);
    if (at >= 0) next = at + 1;
    return {clip: turn.clip, ok: at >= 0};
  });
  const ends = events.filter((e) => e.type === 'end');
  // How long after the last end mark before it each send left.
  const waits = sends.map((sent) => sent.t - ends.filter((end) => end.t <= sent.t).at(-1).t);
  // The transcripts come one for each end mark, in order.
  const transcriptMs = events.filter((e) => e.type === 'transcript').map((e, i) => e.t - ends[i].t);
  return {utterances, lines, extra: lines.length - words.length, waits, transcriptMs};
}

const results = [];
for (let run = 0; run < RUNS; run++) {
  const result = await converse(run);
  results.push(result);
  console.log(run, 'lost', JSON.stringify(result.utterances.filter((u) => !u.ok).map((u) => u.clip)),
    'extra', result.extra, 'errors', result.events.filter((e) => e.type === 'error' || e.type === 'notice').length,
    'lines', JSON.stringify(result.lines));
}
const sorted = (key) => results.flatMap((r) => r[key]).sort((a, b) => a - b);
const stat = (all) => (all.length ? `median ${all[all.length >> 1]}, max ${all.at(-1)}, n ${all.length}` : 'none');
const all = results.flatMap((r) => r.utterances);
console.log(`utterances ${all.length}, lost ${all.filter((u) => !u.ok).length}`);
console.log(`send after the last end mark, ms: ${stat(sorted('waits'))}`);
console.log(`transcript after its end mark, ms: ${stat(sorted('transcriptMs'))}`);
fs.mkdirSync(OUT, {recursive: true});
fs.writeFileSync(path.join(OUT, `relay-${new Date().toISOString().replace(/[:.]/g, '-')}.json`),
  JSON.stringify({results}, null, 1));
process.exit(0);
