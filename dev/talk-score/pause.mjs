// The page's pause cut against the voice service: each clip goes out in the microphone's blocks, once as recorded and
// once through the page's own cut, at several volumes. One conversation sends the clips in order, so a clip has an
// earlier turn, as the words lost after an opener need. These are transcription calls: read the printed lines; a
// number or a name that changes only with the cut counts against it.
//   node --experimental-websocket dev/talk-score/pause.mjs [--runs 5] [--gains 1,0.3,0.15] [--clips a,b] [--jobs 8]
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import {HERE, VoiceSession, clipPcm, silencePcm, vocabulary} from './lib.mjs';
import {HINTS, RULES, STATUS} from './scenarios.mjs';

const arg = (name, fallback) => {
  const at = process.argv.indexOf(`--${name}`);
  return at < 0 ? fallback : process.argv[at + 1];
};
const RUNS = Number(arg('runs', 5));
const JOBS = Number(arg('jobs', 8));
const GAINS = arg('gains', '1,0.3,0.15').split(',').map(Number);
const CLIPS = arg('clips', 'v5a,n2,v3a,v3d,v4a,v6a,v2b').split(',');
// A 4096-sample block of a 48 kHz microphone, at 16 kHz.
const BLOCK = 1365;
// The live name list beside the set's names: which words a transcript loses depends on the list.
const WORDS = {...HINTS, customVocabulary: [...new Set([...vocabulary(), ...HINTS.customVocabulary])]};

const page = vm.createContext({console, btoa, atob});
for (const name of ['talk-audio.js', 'talk-trial-ears.js', 'talk-trial-pause.js']) {
  const file = path.join(HERE, '..', '..', 'web', 'features', 'talk', 'static', name);
  vm.runInContext(fs.readFileSync(file, 'utf8'), page, {filename: name});
}

// The clip at `gain` after `lead` samples of quiet, then the 450 ms of quiet before the page's end mark, as blocks.
function blocks(name, gain, lead) {
  const pcm = Buffer.concat([Buffer.alloc(lead * 2), clipPcm(name), silencePcm(450)]);
  const samples = new Float32Array(pcm.length / 2).map((_, i) => pcm.readInt16LE(i * 2) / 32768 * gain);
  const out = [];
  for (let at = 0; at < samples.length; at += BLOCK) out.push(samples.slice(at, at + BLOCK));
  return out;
}

async function sendClip(session, name, gain, lead, cut) {
  const pause = page.createTalkTrialPause();
  let dropped = 0;
  const send = async (part) => {
    const data = page.talkFloatToPcm16Base64(part);
    session.send({realtimeInput: {audio: {mimeType: 'audio/pcm;rate=16000', data}}});
    await session.waitMs(part.length / 16);
  };
  const from = session.events.length;
  session.pendingClip = name;
  session.activityStart();
  for (const block of blocks(name, gain, lead)) {
    dropped += block.length;
    for (const part of cut ? pause.take(block) : [block]) {
      dropped -= part.length;
      await send(part);
    }
  }
  for (const part of cut ? pause.end() : []) {
    dropped -= part.length;
    await send(part);
  }
  session.activityEnd();
  await session.waitFor((events) => events.slice(from).some((e) => e.type === 'turnComplete'), 20000);
  await session.waitMs(800);
  return {from, droppedMs: Math.round(dropped / 16)};
}

async function conversation({gain, cut, run}) {
  const session = new VoiceSession({rules: RULES, status: STATUS, hints: WORDS});
  const result = {gain, cut, run, clips: []};
  try {
    await session.connect();
    const sent = [];
    // Each run starts the blocks at another point of the clip.
    for (const name of CLIPS) sent.push({name, ...await sendClip(session, name, gain, run * BLOCK / RUNS | 0, cut)});
    sent.forEach((clip, i) => {
      const events = session.events.slice(clip.from, sent[i + 1]?.from);
      const heard = events.filter((e) => e.type === 'heard').map((e) => e.text).join('').trim();
      result.clips.push({name: clip.name, droppedMs: clip.droppedMs, heard});
    });
  } catch (error) {
    result.error = String(error.message || error);
  } finally {
    session.close();
  }
  return result;
}

const todo = [];
for (let run = 0; run < RUNS; run++) {
  for (const gain of GAINS) for (const cut of [false, true]) todo.push({gain, cut, run});
}
const results = [];
await Promise.all(Array.from({length: JOBS}, async () => {
  while (todo.length) results.push(await conversation(todo.shift()));
}));

const out = path.join(HERE, 'out');
fs.mkdirSync(out, {recursive: true});
const file = path.join(out, `pause-${new Date().toISOString().replace(/[:.]/g, '-')}.json`);
fs.writeFileSync(file, JSON.stringify(results, null, 1));
for (const failed of results.filter((r) => r.error)) console.log('failed', failed.gain, failed.cut, failed.error);
for (const name of CLIPS) {
  for (const gain of GAINS) {
    console.log(`\n${name} at ${gain}`);
    for (const cut of [false, true]) {
      const got = results.filter((r) => r.gain === gain && r.cut === cut).flatMap((r) => r.clips)
        .filter((c) => c.name === name);
      const counts = new Map();
      for (const c of got) counts.set(c.heard, (counts.get(c.heard) || 0) + 1);
      const dropped = got.map((c) => c.droppedMs).join('/');
      console.log(`  ${cut ? `cut (${dropped} ms)` : 'uncut'}: ${[...counts].map(([t, n]) => `${n}× ${t}`).join(' | ')}`);
    }
  }
}
console.log(file);
