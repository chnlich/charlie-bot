// Outcome 1 on the text the back reads when `voice.talk.trial.transcriber` is set: each clip through that backend,
// one session an utterance as the trial's relay does it, scored by the set's word check. Takes a Gemini live entry of
// `voice.backends` (default `gemini`) and gives it what the relay gives it: the words, no language codes. The words are
// config.yaml's `voice.vocabulary`, whose length changes what the service writes, and the set's invented names.
// `front.mjs` scores the front's own transcript of the same clips.
//   node --experimental-websocket dev/talk-score/lines.mjs [--backend gemini] [--runs 5] [--only v3b,v3d] [--out DIR]
import fs from 'node:fs';
import path from 'node:path';
import {HERE, backendConfig, vocabulary, credential, clipPcm, silencePcm, clipCoverage} from './lib.mjs';
import {HINTS} from './scenarios.mjs';

const words = [...vocabulary(), ...HINTS.customVocabulary];

const args = process.argv.slice(2);
const arg = (name, fallback) => (args.includes(name) ? args[args.indexOf(name) + 1] : fallback);
const {model, endpoint, credentialRef} = backendConfig(arg('--backend', 'gemini'));
const runs = Number(arg('--runs', 5));
const all = Object.keys(JSON.parse(fs.readFileSync(path.join(HERE, 'clips.json'), 'utf8')));
const clips = arg('--only') ? arg('--only').split(',') : all;
const outDir = arg('--out', path.join(HERE, 'out'));
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// The clips that carry a number or an amount: each is right when the text holds its value in one of these forms,
// however the rest is written. The word check reads digits against Chinese numerals as lost.
const VALUES = {
  v1c: ['万分之一', '1/10000', '0.0001'],
  n1: ['128', '一百二十八'],
  n2: ['十万分之三', '3/100000', '0.00003'],
  n3: ['35000块', '三万五千块', '3.5万块'],
  n4: ['0.5%', '百分之零点五'],
  n5: ['12月26号下午2点半', '十二月二十六号下午两点半'],
};

function score(clip, text) {
  if (VALUES[clip]) {
    const written = text.replace(/\s/g, '');
    return {lost: !VALUES[clip].some((value) => written.includes(value)), partial: false};
  }
  const [check] = clipCoverage([{type: 'clip', name: clip, t: 0}, {type: 'heard', text, t: 1}]);
  return {lost: check.lost, partial: check.partial};
}

// The words of one clip, and how long after the end mark they came. No words in 3 s is the relay's empty text.
async function transcribe(clip) {
  const ws = new WebSocket(`${endpoint}?key=${credential(credentialRef)}`);
  ws.binaryType = 'arraybuffer';
  let text = '';
  let ms = null;
  let endAt = 0;
  let ready;
  let done;
  const setUp = new Promise((resolve) => (ready = resolve));
  const heard = new Promise((resolve) => (done = resolve));
  ws.onmessage = (message) => {
    const frame = JSON.parse(typeof message.data === 'string' ? message.data : Buffer.from(message.data).toString());
    if (frame.setupComplete) ready();
    const words = frame.serverContent?.inputTranscription?.text;
    if (!words) return;
    text = words;
    ms = Math.round(performance.now() - endAt);
    done();
  };
  ws.onclose = () => { ready(); done(); };
  await new Promise((resolve, reject) => { ws.onopen = resolve; ws.onerror = () => reject(new Error('no socket')); });
  ws.send(JSON.stringify({setup: {
    model,
    generationConfig: {responseModalities: ['TEXT']},
    inputAudioTranscription: {customVocabulary: words, mode: 'VERBATIM'},
    realtimeInputConfig: {automaticActivityDetection: {disabled: true}},
  }}));
  await setUp;
  const pcm = Buffer.concat([clipPcm(clip), silencePcm(450)]);
  ws.send(JSON.stringify({realtimeInput: {activityStart: {}}}));
  for (let p = 0; p < pcm.length; p += 3200) {
    const data = pcm.subarray(p, p + 3200).toString('base64');
    ws.send(JSON.stringify({realtimeInput: {audio: {mimeType: 'audio/pcm;rate=16000', data}}}));
    await sleep(100);
  }
  endAt = performance.now();
  ws.send(JSON.stringify({realtimeInput: {activityEnd: {}}}));
  await Promise.race([heard, sleep(3000)]);
  ws.close(1000);
  return {clip, text, ms, ...score(clip, text)};
}

const jobs = clips.flatMap((clip) => Array.from({length: runs}, () => clip));
const results = [];
await Promise.all(Array.from({length: 8}, async () => {
  while (jobs.length) results.push(await transcribe(jobs.pop()));
}));
for (const clip of clips) {
  const bad = results.filter((r) => r.clip === clip && (r.lost || r.partial));
  if (bad.length) console.log(clip, `${bad.length}/${runs}`, JSON.stringify([...new Set(bad.map((r) => r.text))]));
}
const times = results.map((r) => r.ms).filter((ms) => ms !== null).sort((a, b) => a - b);
console.log(`utterances ${results.length}, lost ${results.filter((r) => r.lost).length}, partial ${
  results.filter((r) => r.partial).length}; words after the end mark: median ${times[times.length >> 1]} ms, max ${times.at(-1)} ms`);
fs.mkdirSync(outDir, {recursive: true});
const file = path.join(outDir, `lines-${new Date().toISOString().replace(/[:.]/g, '-')}.json`);
fs.writeFileSync(file, JSON.stringify({results}, null, 1));
