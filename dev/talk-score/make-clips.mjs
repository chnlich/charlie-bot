// Makes the spoken test lines as 16 kHz PCM with the speech model and endpoint the server uses for its own voice
// (`voice.talk.speech_model` at `voice.talk.endpoint`, the streamGenerateContent path speak.rs calls). The key is
// read from credentials.yaml and never printed. Each clip of clips.json becomes clips/<name>.pcm, skipped when
// present; delete a file to remake it. Node: `node dev/talk-score/make-clips.mjs [name...]`.
import fs from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';
import {speechConfig, credential} from './lib.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const CLIPS = JSON.parse(fs.readFileSync(path.join(HERE, 'clips.json'), 'utf8'));
// The speech model's voice, as speak.rs SPEECH_VOICE names it.
const VOICE = 'Kore';
const wanted = process.argv.slice(2);
const names = wanted.length ? wanted : Object.keys(CLIPS);
const {model, endpoint, credentialRef} = speechConfig();
const key = credential(credentialRef);
const url = `${endpoint.replace(/\/$/, '')}/models/${model}:streamGenerateContent?alt=sse`;
fs.mkdirSync(path.join(HERE, 'clips'), {recursive: true});

for (const name of names) {
  if (!CLIPS[name]) throw new Error(`clips.json has no ${name}`);
  if (fs.existsSync(path.join(HERE, 'clips', `${name}.pcm`))) continue;
  const body = {
    contents: [{role: 'user', parts: [{text: CLIPS[name]}]}],
    generationConfig: {
      responseModalities: ['AUDIO'],
      speechConfig: {voiceConfig: {prebuiltVoiceConfig: {voiceName: VOICE}}},
    },
  };
  const response = await fetch(url, {
    method: 'POST',
    headers: {'content-type': 'application/json', 'x-goog-api-key': key},
    body: JSON.stringify(body),
  });
  if (!response.ok) throw new Error(`tts ${name}: ${response.status} ${await response.text()}`);
  // The answer is server-sent events whose `data:` lines carry JSON with base64 audio: raw PCM16, mono, 24 kHz.
  const text = await response.text();
  const audio = [];
  for (const match of text.matchAll(/^data:\s*(\{.*\})\s*$/gm)) {
    const data = JSON.parse(match[1]);
    for (const part of data.candidates?.[0]?.content?.parts || []) {
      if (part.inlineData?.data) audio.push(Buffer.from(part.inlineData.data, 'base64'));
    }
  }
  const raw = Buffer.concat(audio);
  if (!raw.length) throw new Error(`tts ${name}: no audio in the answer`);
  const samples = new Int16Array(raw.buffer, raw.byteOffset, raw.length / 2);
  // 24 kHz to 16 kHz by linear interpolation.
  const out = new Int16Array(Math.floor(samples.length * 2 / 3));
  for (let i = 0; i < out.length; i++) {
    const x = i * 1.5;
    const j = Math.floor(x);
    const f = x - j;
    out[i] = Math.round(samples[j] * (1 - f) + samples[Math.min(j + 1, samples.length - 1)] * f);
  }
  fs.writeFileSync(path.join(HERE, 'clips', `${name}.pcm`), Buffer.from(out.buffer));
  fs.writeFileSync(path.join(HERE, 'clips', `${name}.txt`), CLIPS[name]);
  console.log(name, (out.length / 16000).toFixed(2), 's');
}
