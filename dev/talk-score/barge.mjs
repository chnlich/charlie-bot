// Speaking over the front, through the page's own ears and pause cut: the front plays and its echo is in the
// microphone while his clip starts. Each clip goes to the voice service as the page sends it, with the ears of the
// working tree and, with --base <commit>, with that commit's ears. The first pass is offline and costs nothing: a
// cough, a click and the front's echo alone must not stop the front. The second makes transcription calls.
//   node --experimental-websocket dev/talk-score/barge.mjs [--base <commit>] [--runs 3] [--gains 1,0.3]
//     [--noise 0,0.015] [--echo 0.01] [--clips v3d,o1,o2,o3] [--cough] [--jobs 8] [--offline]
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import {execFileSync} from 'node:child_process';
import {HERE, VoiceSession, clipPcm, noisePcm, rumblePcm, vocabulary} from './lib.mjs';
import {HINTS, RULES, STATUS} from './scenarios.mjs';

const arg = (name, fallback) => {
  const at = process.argv.indexOf(`--${name}`);
  return at < 0 ? fallback : process.argv[at + 1];
};
const RUNS = Number(arg('runs', 3));
const JOBS = Number(arg('jobs', 8));
const GAINS = arg('gains', '1,0.3').split(',').map(Number);
const NOISES = arg('noise', '0,0.015').split(',').map(Number);
const ECHO = Number(arg('echo', 0.01));
const CLIPS = arg('clips', 'v3d,o1,o2,o3').split(',');
const BASE = arg('base', null);
const COUGH = process.argv.includes('--cough');
// The level of the front's own audio while it plays; speech over it must pass 0.2 of this.
const FRONT_LEVEL = 0.15;
const BLOCK = 1365;
// The front starts to speak after this much room noise, from which the page learns the room, as in a talk.
const FRONT_FROM_MS = 1500;
// His words start this long after the front.
const VOICE_FROM_MS = FRONT_FROM_MS + 1000;
const WORDS = {...HINTS, customVocabulary: [...new Set([...vocabulary(), ...HINTS.customVocabulary])]};

const STATIC = path.join('web', 'features', 'talk', 'static');
const ROOT = path.join(HERE, '..', '..');

function page(commit) {
  const context = vm.createContext({console, btoa, atob});
  for (const name of ['talk-audio.js', 'talk-trial-ears.js', 'talk-trial-pause.js']) {
    const file = path.join(STATIC, name);
    const text = commit ? execFileSync('git', ['show', `${commit}:${file}`], {cwd: ROOT, encoding: 'utf8'})
      : fs.readFileSync(path.join(ROOT, file), 'utf8');
    vm.runInContext(text, context, {filename: name});
  }
  return context;
}
const PAGES = {new: page(null), ...(BASE ? {old: page(BASE)} : {})};

const floats = (pcm) => new Float32Array(pcm.length / 2).map((_, i) => pcm.readInt16LE(i * 2) / 32768);
const rms = (x) => Math.sqrt(x.reduce((sum, v) => sum + v * v, 0) / x.length);
const atLevel = (x, level) => {
  const scale = level / rms(x);
  return x.map((v) => v * scale);
};

// The microphone's blocks: room noise throughout, the echo from FRONT_FROM_MS until 200 ms after the front is stopped,
// and `voice` from VOICE_FROM_MS on. `stoppedAt()` is null while the front still plays.
function* microphone(voice, noise, offset, stoppedAt) {
  const length = VOICE_FROM_MS * 16 + offset + voice.length + 16000 * 1.5;
  const bed = noise ? atLevel(floats(rumblePcm(length / 16 | 0)), noise) : null;
  const front = atLevel(floats(clipPcm('v1e')), ECHO);
  for (let at = 0; at < length; at += BLOCK) {
    const block = new Float32Array(BLOCK);
    for (let i = 0; i < BLOCK; i++) {
      const stopped = stoppedAt();
      const n = at + i;
      const echo = n / 16 >= FRONT_FROM_MS && (stopped === null || n / 16 < stopped + 200);
      block[i] = (voice[n - VOICE_FROM_MS * 16 - offset] ?? 0) + (bed?.[n] ?? 0) + (echo ? front[n % front.length] : 0);
    }
    yield {block, ms: (at + BLOCK) / 16};
  }
}

// Runs the ears over the stream as the client does and hands each step to `on`.
async function listen(context, voice, noise, offset, on) {
  let stopped = null;
  const ears = context.createTalkEars((from, to) => (to > FRONT_FROM_MS && (stopped === null || from < stopped)
    ? FRONT_LEVEL : null));
  const pause = context.createTalkTrialPause();
  let inside = false;
  for (const {block, ms} of microphone(voice, noise, offset, () => stopped)) {
    const {event, lead} = ears.feed(block, ms);
    const parts = [];
    if (event === 'start') {
      stopped ??= ms;
      inside = true;
      pause.end();
      await on('start', ms);
      for (const chunk of lead) parts.push(...pause.take(chunk));
    } else if (inside) {
      parts.push(...pause.take(block));
    }
    if (event === 'end') parts.push(...pause.end());
    await on('audio', ms, parts, event === 'start');
    if (event === 'end') {
      inside = false;
      await on('end', ms);
    }
  }
}

const voiceOf = (name, gain) => floats(clipPcm(name)).map((v) => v * gain);
// A cough 200 ms before the sentence.
const coughed = (voice) => Float32Array.from([...floats(noisePcm(200, 0.3)), ...new Float32Array(3200), ...voice]);

// Offline: what must not stop the front.
const click = new Float32Array(16000);
click.fill(0.6, 100, 420);
const quiet = {cough: floats(noisePcm(250, 0.3)), click, 'echo only': new Float32Array(48000)};
for (const [name, context] of Object.entries(PAGES)) {
  for (const [sound, voice] of Object.entries(quiet)) {
    for (const noise of NOISES) {
      let starts = 0;
      for (let k = 0; k < 5; k++) {
        await listen(context, voice, noise, k * BLOCK / 5 | 0, async (what) => { starts += what === 'start'; });
      }
      console.log(`${name}: ${sound}, noise ${noise}: stopped the front ${starts}/5`);
    }
  }
}
if (process.argv.includes('--offline')) process.exit(0);

async function conversation({version, gain, noise, run}) {
  const session = new VoiceSession({rules: RULES, status: STATUS, hints: WORDS});
  const result = {version, gain, noise, run, clips: []};
  try {
    await session.connect();
    for (const name of CLIPS) {
      const from = session.events.length;
      let ms0 = 0;
      let leadMs = 0;
      const voice = COUGH ? coughed(voiceOf(name, gain)) : voiceOf(name, gain);
      await listen(PAGES[version], voice, noise, run * BLOCK / RUNS | 0, async (what, ms, parts, isLead) => {
        if (what === 'start') {
          session.pendingClip = name;
          session.activityStart();
        } else if (what === 'end') {
          session.activityEnd();
        } else {
          for (const part of parts) {
            const data = PAGES[version].talkFloatToPcm16Base64(part);
            session.send({realtimeInput: {audio: {mimeType: 'audio/pcm;rate=16000', data}}});
            if (isLead) leadMs += part.length / 16;
          }
          // The lead goes at once, as the page sends it; live blocks arrive at their own pace.
          if (!isLead) await session.waitMs(ms - ms0);
          ms0 = ms;
        }
      });
      await session.waitFor((events) => events.slice(from).some((e) => e.type === 'turnComplete'), 20000);
      await session.waitMs(1500);
      const heard = session.events.slice(from).filter((e) => e.type === 'heard').map((e) => e.text).join('').trim();
      result.clips.push({name, leadMs: Math.round(leadMs), heard});
    }
  } catch (error) {
    result.error = String(error.message || error);
  } finally {
    session.close();
  }
  return result;
}

const todo = [];
for (let run = 0; run < RUNS; run++) {
  for (const gain of GAINS) {
    for (const noise of NOISES) for (const version of Object.keys(PAGES)) todo.push({version, gain, noise, run});
  }
}
const results = [];
await Promise.all(Array.from({length: JOBS}, async () => {
  while (todo.length) results.push(await conversation(todo.shift()));
}));

const out = path.join(HERE, 'out');
fs.mkdirSync(out, {recursive: true});
const file = path.join(out, `barge-${new Date().toISOString().replace(/[:.]/g, '-')}.json`);
fs.writeFileSync(file, JSON.stringify(results, null, 1));
for (const failed of results.filter((r) => r.error)) console.log('failed', failed.version, failed.error);
for (const name of CLIPS) {
  for (const gain of GAINS) {
    for (const noise of NOISES) {
      console.log(`\n${name} at ${gain}, noise ${noise}`);
      for (const version of Object.keys(PAGES)) {
        const got = results.filter((r) => r.version === version && r.gain === gain && r.noise === noise)
          .flatMap((r) => r.clips).filter((c) => c.name === name);
        const counts = new Map();
        for (const c of got) counts.set(c.heard, (counts.get(c.heard) || 0) + 1);
        const leads = got.map((c) => c.leadMs).join('/');
        console.log(`  ${version} (lead ${leads} ms): ${[...counts].map(([t, n]) => `${n}× ${t}`).join(' | ')}`);
      }
    }
  }
}
console.log(file);
