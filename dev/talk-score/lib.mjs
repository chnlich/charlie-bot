// Shared pieces of the talk score set: the voice service's websocket, its setup frame as the trial server builds it,
// the speech clips, and small syntheses for noise and a car's rumble. The key is read from credentials.yaml and
// never printed. Node 20 needs --experimental-websocket for the socket.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import vm from 'node:vm';
import {execFile, execFileSync} from 'node:child_process';
import {promisify} from 'node:util';
import {fileURLToPath} from 'node:url';

export const HERE = path.dirname(fileURLToPath(import.meta.url));
const CONFIG_HOME = process.env.CHARLIEBOT_HOME || path.join(os.homedir(), '.charliebot');
// The page's own frames, so the set hands the front a result in the form the page sends.
const talkTrialFrames = vm.runInNewContext(`${fs.readFileSync(path.join(HERE, '..', '..', 'web', 'features', 'talk',
  'static', 'talk-trial-frames.js'), 'utf8')}\ntalkTrialFrames`);

// The page's own drop rule: a turn of the front it drops is one he never hears.
const talkTrialEndVerdict = vm.runInNewContext(`${fs.readFileSync(path.join(HERE, '..', '..', 'web', 'features', 'talk',
  'static', 'talk-trial-drop.js'), 'utf8')}\ntalkTrialEndVerdict`);

// The smallest YAML reader the score set needs: nested `key:` maps down to a scalar, for the dotted paths of the
// host configuration. Lists and comments are not walked.
function yamlGet(text, dotted) {
  const root = {};
  const stack = [{indent: -1, node: root}];
  for (const raw of text.split('\n')) {
    const line = raw.replace(/#.*$/, '');
    const m = line.match(/^(\s*)([A-Za-z0-9_.-]+):\s*(.*)$/);
    if (!m) continue;
    const indent = m[1].length;
    const [, , key, value] = m;
    while (stack.length > 1 && stack[stack.length - 1].indent >= indent) stack.pop();
    const parent = stack[stack.length - 1].node;
    if (value === '') {
      parent[key] = {};
      stack.push({indent, node: parent[key]});
    } else {
      parent[key] = value.trim().replace(/^(['"])(.*)\1$/, '$2');
    }
  }
  let node = root;
  for (const seg of dotted.split('.')) {
    if (node == null || typeof node !== 'object') return null;
    node = node[seg];
  }
  return typeof node === 'string' ? node : null;
}

// The host configuration as YAML: config.yaml as it is, or the evaluated config.star when the home has one.
function configText() {
  const star = path.join(CONFIG_HOME, 'config.star');
  if (fs.existsSync(star)) return execFileSync('charliebot', ['release-helper', 'config-render', star], {encoding: 'utf8'});
  return fs.readFileSync(path.join(CONFIG_HOME, 'config.yaml'), 'utf8');
}

// The trial front's voice service, from `voice.talk.trial` of the host configuration: its model, its websocket endpoint and
// the credential reference (`section.field` of credentials.yaml) its key sits under.
export function frontConfig() {
  const text = configText();
  const model = yamlGet(text, 'voice.talk.trial.model');
  const endpoint = yamlGet(text, 'voice.talk.trial.endpoint');
  const credentialRef = yamlGet(text, 'voice.talk.trial.credential');
  if (!model || !endpoint || !credentialRef) throw new Error("the host configuration's voice.talk.trial lacks model, endpoint or credential");
  return {model, endpoint, credentialRef};
}

// The `voice.vocabulary` list of the host configuration, written as a block or inline.
export function vocabulary() {
  const block = configText().match(/^voice:\n(?:(?:[ \t].*)?\n)*?  vocabulary:(.*)\n((?:  +- .*\n)*)/m);
  if (!block) return [];
  const items = block[1].trim() ? block[1].trim().replace(/^\[|\]$/g, '').split(',') : block[2].split('\n').map((l) => l.replace(/^\s*- /, ''));
  return items.map((word) => word.trim().replace(/^['"]|['"]$/g, '')).filter(Boolean);
}

// The speech model the server uses for its own voice, from `voice.talk`: its model, the endpoint it is synthesized
// at and the credential reference its key sits under.
export function speechConfig() {
  const text = configText();
  const model = yamlGet(text, 'voice.talk.speech_model');
  const endpoint = yamlGet(text, 'voice.talk.endpoint');
  const credentialRef = yamlGet(text, 'voice.talk.credential');
  if (!model || !endpoint || !credentialRef) throw new Error("the host configuration's voice.talk lacks speech_model, endpoint or credential");
  return {model, endpoint, credentialRef};
}

// One credential of credentials.yaml, named `section.field` as the config's `credential:` values name it.
export function credential(ref) {
  const [section, field = 'api_key'] = String(ref).split('.');
  const home = process.env.CHARLIEBOT_HOME || path.join(os.homedir(), '.charliebot');
  const text = fs.readFileSync(path.join(home, 'credentials.yaml'), 'utf8');
  const block = text.match(new RegExp(`^${section}:\\n((?:[ \\t]+[^\\n]*\\n)+)`, 'm'));
  if (!block) throw new Error(`credentials.yaml has no ${section} section`);
  const line = block[1].match(new RegExp(`^\\s+${field}:\\s*(\\S+)`, 'm'));
  if (!line) throw new Error(`credentials.yaml ${section} has no ${field}`);
  return line[1];
}

// The 16 kHz PCM16 bytes of a clip, or null when it was not made yet (make-clips.mjs makes them).
export function clipPcm(name) {
  const file = path.join(HERE, 'clips', `${name}.pcm`);
  return fs.existsSync(file) ? fs.readFileSync(file) : null;
}

// `ms` of silence as 16 kHz PCM16: the room quiet the page keeps sending while nobody speaks.
export function silencePcm(ms) {
  return Buffer.alloc(Math.round(16000 * ms / 1000) * 2);
}

// `ms` of white noise at full scale, as 16 kHz PCM16: a cough, a bump, a door.
export function noisePcm(ms, level = 0.5) {
  const n = Math.round(16000 * ms / 1000);
  const out = Buffer.alloc(n * 2);
  let seed = 1234567;
  for (let i = 0; i < n; i++) {
    seed = (Math.imul(seed, 1103515245) + 12345) & 0x7fffffff;
    const v = Math.round((seed / 0x7fffffff - 0.5) * 2 * level * 32767);
    out.writeInt16LE(v, i * 2);
  }
  return out;
}

// `ms` of a car's rumble: low noise under the speech, as engine and road sound. Returns PCM16 at 16 kHz.
export function rumblePcm(ms, level = 0.18) {
  const n = Math.round(16000 * ms / 1000);
  const out = Buffer.alloc(n * 2);
  let seed = 987654;
  let last = 0;
  for (let i = 0; i < n; i++) {
    seed = (Math.imul(seed, 1103515245) + 12345) & 0x7fffffff;
    // A one-pole low-pass keeps the energy under about 120 Hz, like an engine.
    last = last * 0.94 + (seed / 0x7fffffff - 0.5) * 0.06;
    out.writeInt16LE(Math.round(last * level * 32767 * 8), i * 2);
  }
  return out;
}

// `bed` mixed under `base` at `gain` (0-1 of the bed's level), both 16 kHz PCM16 of equal or different length.
export function mixPcm(base, bed, gain = 1) {
  const n = Math.max(base.length, bed.length);
  const out = Buffer.alloc(n);
  for (let i = 0; i < n; i += 2) {
    const b = i + 1 < base.length ? base.readInt16LE(i) : 0;
    const d = i + 1 < bed.length ? bed.readInt16LE(i) : 0;
    out.writeInt16LE(Math.max(-32768, Math.min(32767, b + Math.round(d * gain))), i);
  }
  return out;
}

// The setup frame the trial server sends first (rust/crates/features/voice/src/talk/trial.rs setup_frame): the
// service's own speech detection is off and the page marks the activities. `model` is the config's bare name;
// trial.rs prefixes `models/` when it is missing.
export function setupFrame(model, instruction, hints) {
  const named = model.startsWith('models/') ? model : `models/${model}`;
  return {
    setup: {
      model: named,
      generationConfig: {
        responseModalities: ['AUDIO'],
        thinkingConfig: {thinkingLevel: 'low'},
      },
      systemInstruction: {parts: [{text: instruction}]},
      inputAudioTranscription: hints,
      outputAudioTranscription: {},
      realtimeInputConfig: {automaticActivityDetection: {disabled: true}},
    },
  };
}

// The front's instruction as trial.rs builds it: the rules, the open sessions' status, the recent talk.
export function instruction(rules, statusLines, recentLines = []) {
  let text = `${rules.trimEnd()}\n\n【你知道的事】\n${statusLines.join('\n')}\n`;
  if (recentLines.length) text += `\n【最近的对话】（User 是他说的，Voice 是你说的）\n${recentLines.join('\n')}\n`;
  return text;
}

// One tool-less call on the `judge` call class, its system prompt and task read from files.
export async function oneShot(systemFile, taskFile, cwd) {
  const {stdout} = await promisify(execFile)(
    'charliebot',
    ['backend', 'run', '--call', 'judge', '--one-shot', systemFile, '--task-file', taskFile],
    {cwd, timeout: 180000, maxBuffer: 8 * 1024 * 1024},
  );
  return stdout;
}

// The JSON object in a model's reply, or null.
export function parseJson(text) {
  const match = text.match(/\{[\s\S]*\}/);
  if (!match) return null;
  try {
    return JSON.parse(match[0]);
  } catch {
    return null;
  }
}

// The front's turns of one conversation, split at the turnComplete marks: {text, parts, start, end, dropped}. `parts`
// are the transcription's messages with when each came, `start` is when the first came, `end` when the turn closed
// (null while it is open), and `dropped` says the page would drop the turn. Turns with no words and no audio are left
// out.
export function frontTurns(events) {
  const turns = [];
  let parts = [];
  let audio = false;
  const close = (end) => {
    const text = parts.map((p) => p.text).join('');
    if (text || audio) {
      turns.push({text: text.trim(), parts, start: parts[0]?.t ?? end, end,
        dropped: talkTrialEndVerdict(text, audio) === 'drop'});
    }
    parts = [];
    audio = false;
  };
  for (const e of events || []) {
    if (e.type === 'said') parts.push({t: e.t, text: e.text});
    if (e.type === 'audio') audio = true;
    if (e.type === 'turnComplete') close(e.t);
  }
  close(null);
  return turns;
}

// The turns he hears words in.
export const saidTurns = (events) => frontTurns(events).filter((turn) => !turn.dropped && turn.text);

const CLIP_TEXTS = JSON.parse(fs.readFileSync(path.join(HERE, 'clips.json'), 'utf8'));

// Transcript tokens: lowercase, and the Chinese numerals become digits so 「三点」 meets "3 点". A token is a run
// of latin letters or digits, or one Chinese character; `cn` marks the characters, which the coverage check
// treats as the cheap-to-miss kind.
const NUMERALS = {零: '0', 一: '1', 二: '2', 两: '2', 三: '3', 四: '4', 五: '5', 六: '6', 七: '7', 八: '8', 九: '9'};
export function hearTokens(text) {
  const norm = String(text).toLowerCase().replace(/[零一二两三四五六七八九]/g, (c) => NUMERALS[c]);
  const out = [];
  for (const m of norm.matchAll(/[a-z0-9]+|[一-鿿]/g)) out.push({tok: m[0], cn: /[一-鿿]/.test(m[0])});
  return out;
}

// Per-clip check that every word of the clip reached the transcript, the last clause included. The `clip` events
// name each worded utterance in speak order; its words are matched in order against the heard tokens that arrived
// after its start, extra heard words skipped. An utterance loses words when two or more of its tokens in a row
// are absent, when a latin word or digit is absent, or when under 60% arrived; a scattered single-character
// mishearing (「青岚」 heard 「青蓝」) is reported as partial, not lost. Answers one entry per clip event:
// {clip, coverage, missed, heard, lost, partial}.
export function clipCoverage(events) {
  const heard = [];
  const clips = [];
  for (const e of events || []) {
    if (e.type === 'heard') for (const t of hearTokens(e.text)) heard.push({...t, t: e.t});
    else if (e.type === 'clip') clips.push({name: e.name, t: e.t});
  }
  let pos = 0;
  return clips.map((clip) => {
    const want = hearTokens(CLIP_TEXTS[clip.name] || '');
    if (!want.length) return {clip: clip.name, coverage: null, missed: [], heard: '', lost: false, partial: false, unknown: true};
    const hit = new Array(want.length).fill(false);
    const matchedIdx = [];
    for (let wi = 0; wi < want.length; wi++) {
      for (let k = pos; k < heard.length; k++) {
        if (heard[k].t > clip.t && heard[k].tok === want[wi].tok) {
          hit[wi] = true;
          matchedIdx.push(k);
          pos = k + 1;
          break;
        }
      }
    }
    const missed = want.filter((_, i) => !hit[i]);
    const coverage = hit.filter(Boolean).length / want.length;
    // The longest run of consecutive absent tokens, and whether a whole word (latin or digit) is absent.
    let longest = 0;
    let run = 0;
    for (const ok of hit) {
      run = ok ? 0 : run + 1;
      longest = Math.max(longest, run);
    }
    const lostWord = missed.some((w) => !w.cn);
    const lost = longest >= 2 || lostWord || coverage < 0.6;
    const heardText = matchedIdx.length
      ? heard.slice(matchedIdx[0], matchedIdx[matchedIdx.length - 1] + 1).map((h) => h.tok).join(' ')
      : '';
    return {
      clip: clip.name,
      coverage,
      missed: missed.map((w) => w.tok),
      heard: heardText,
      lost,
      partial: missed.length > 0 && !lost,
    };
  });
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// One voice conversation with the front. `events` records everything the script and the service did, with ms
// offsets from connect, for the scorer. `holdSpeech` mimics the page's TALK_TRIAL_FIRST_MSG_MS: after an end mark,
// frames wait for the service's first message about the ended speech (or 1000 ms) before they go.
export class VoiceSession {
  constructor({rules, status, hints, recent = [], holdSpeech = true, timeoutMs = 90000}) {
    this.holdSpeech = holdSpeech;
    this.timeoutMs = timeoutMs;
    this.events = [];
    this.ws = null;
    this.t0 = 0;
    this.ended = false;
    const {model} = frontConfig();
    this.setup = setupFrame(model, instruction(rules, status, recent), hints);
    this.speechHold = null;
    this.turnOpen = false;
    this.setupDone = false;
    // The clip name of the utterance being sent, logged as a `clip` event when its activityStart actually goes
    // out — a start the speech hold keeps is logged at the flush, not when say() was called.
    this.pendingClip = null;
  }

  now() {
    return Math.round(performance.now() - this.t0);
  }

  log(type, data = {}) {
    this.events.push({t: this.now(), type, ...data});
  }

  // Opens the socket and sends the setup frame; resolves on setupComplete. The key goes in the x-goog-api-key
  // header: the gateway refuses it in the URL's query at the handshake.
  connect() {
    return new Promise((resolve, reject) => {
      const {endpoint, credentialRef} = frontConfig();
      const ws = new WebSocket(endpoint, {headers: {'x-goog-api-key': credential(credentialRef)}});
      ws.binaryType = 'arraybuffer';
      this.ws = ws;
      this.t0 = performance.now();
      const timer = setTimeout(() => reject(new Error('connect timeout')), 20000);
      ws.onopen = () => ws.send(JSON.stringify(this.setup));
      ws.onmessage = (message) => {
        const data = typeof message.data === 'string' ? message.data : Buffer.from(message.data).toString();
        let frame;
        try {
          frame = JSON.parse(data);
        } catch {
          return;
        }
        if (frame.setupComplete) {
          clearTimeout(timer);
          this.setupDone = true;
          this.log('setupComplete');
          resolve();
          return;
        }
        this.onFrame(frame);
      };
      ws.onclose = (event) => {
        clearTimeout(timer);
        this.ended = true;
        this.log('close', {code: event.code, reason: String(event.reason || '').slice(0, 200)});
        if (!this.setupDone) reject(new Error(`socket closed ${event.code}: ${event.reason}`));
      };
      ws.onerror = () => {};
    });
  }

  // One server frame, folded into the page's events and its speech-hold rule (talk-trial-client.js serviceMessage):
  // the first serverContent of a turn that was not already open releases the speech held after the last end mark;
  // a turn opens on its first heard/audio/said content and closes at turnComplete.
  onFrame(frame) {
    const c = frame.serverContent;
    const content = Boolean(c?.inputTranscription || c?.modelTurn || c?.outputTranscription);
    const completes = Boolean(c?.turnComplete);
    if (c?.interrupted) this.log('interrupted');
    if (c?.inputTranscription?.text) this.log('heard', {text: c.inputTranscription.text});
    if (c?.modelTurn?.parts) {
      for (const part of c.modelTurn.parts) if (part.inlineData?.data) this.log('audio', {bytes: part.inlineData.data.length});
    }
    if (c?.outputTranscription?.text) this.log('said', {text: c.outputTranscription.text});
    if (completes) this.log('turnComplete');
    if (frame.goAway) this.log('goAway');
    if (frame.error) this.log('error', {detail: frame.error});
    if (!c) return;
    if (this.turnOpen) {
      if (completes) this.turnOpen = false;
      return;
    }
    if (content) this.turnOpen = true;
    this.firstMsg();
  }

  // The service's first message about the ended speech: sends the frames the hold kept, in order. An end mark
  // inside them arms the next wait, as the page's releaseSpeechHold does through send().
  firstMsg() {
    if (!this.speechHold) return;
    const hold = this.speechHold;
    this.speechHold = null;
    clearTimeout(hold.timer);
    this.log('firstMsg', {afterMs: this.now() - hold.endedAt});
    for (const frame of hold.frames) this.send(frame);
  }

  sendRaw(frame) {
    if (this.ws && this.ws.readyState === 1) this.ws.send(typeof frame === 'string' ? frame : JSON.stringify(frame));
  }

  send(frame) {
    if (this.speechHold) {
      this.speechHold.frames.push(frame);
      return;
    }
    this.sendRaw(frame);
    const input = frame.realtimeInput || {};
    if (input.activityStart) {
      this.log('activityStart');
      if (this.pendingClip) {
        this.log('clip', {name: this.pendingClip});
        this.pendingClip = null;
      }
    }
    if (input.audio) this.log('audioSent', {bytes: input.audio.data.length});
    if (input.text) this.log('textSent', {text: input.text});
    if (input.activityEnd) {
      if (this.holdSpeech) {
        this.speechHold = {
          endedAt: this.now(),
          frames: [],
          timer: setTimeout(() => this.firstMsg(), 1000),
        };
      }
      this.log('activityEnd');
    }
  }

  activityStart() {
    this.send({realtimeInput: {activityStart: {}}});
  }

  activityEnd() {
    this.send({realtimeInput: {activityEnd: {}}});
  }

  // One audio buffer as 3200-byte frames, paced at 32 bytes/ms like real-time capture.
  async audio(pcm, {pace = true} = {}) {
    for (let p = 0; p < pcm.length; p += 3200) {
      const part = pcm.subarray(p, Math.min(p + 3200, pcm.length));
      this.send({realtimeInput: {audio: {mimeType: 'audio/pcm;rate=16000', data: part.toString('base64')}}});
      if (pace) await sleep(part.length / 32);
    }
  }

  // A whole utterance as the page sends it: activity start, the clip at real speed, then the quiet the page's
  // detector keeps sending for TALK_TRIAL_END_MS (400 ms) before it marks the end — a sound cut at the last word
  // is not what a real talk sends. `clip` names the clips.json entry whose words the scorer checks the
  // transcript for; pass null for a sound with no words (a noise burst). `quietMs` overrides the quiet.
  async say(pcm, {pace = true, clip = null, quietMs = 450} = {}) {
    this.pendingClip = clip;
    this.activityStart();
    await this.audio(pcm, {pace});
    if (quietMs > 0) await this.audio(silencePcm(quietMs), {pace});
    this.activityEnd();
  }

  // `say` for a named clip of clips.json.
  async sayClip(name, opts) {
    const pcm = clipPcm(name);
    if (!pcm) throw new Error(`clips/${name}.pcm missing: run node dev/talk-score/make-clips.mjs`);
    return this.say(pcm, {...opts, clip: name});
  }

  // Results the back would hand the front together, as the page sends them; `form` is one talkTrialFrames.result takes.
  result(texts, form = 'first') {
    this.send(JSON.parse(talkTrialFrames.result([texts].flat(), form)));
  }

  // Waits until `pred(events)` holds or the timeout; resolves true/false.
  async waitFor(pred, timeoutMs = 30000) {
    const deadline = performance.now() + timeoutMs;
    while (performance.now() < deadline) {
      if (pred(this.events)) return true;
      await sleep(25);
    }
    return pred(this.events);
  }

  waitMs(ms) {
    return sleep(ms);
  }

  // The front's spoken text so far, one entry per outputTranscription message.
  said() {
    return this.events.filter((e) => e.type === 'said').map((e) => e.text).join('');
  }

  heard() {
    return this.events.filter((e) => e.type === 'heard').map((e) => e.text).join(' ');
  }

  close() {
    try {
      this.ws?.close(1000);
    } catch {}
    this.ended = true;
  }
}
