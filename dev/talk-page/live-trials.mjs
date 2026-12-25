// ---------------------------------------------------------------------------
// The talk tab's real-model trials. The session page's own code runs in headless Chrome against the server's voice
// route and the live model; each trial opens `?session=<chief>&talk=1` so the tab's send target is that session.
// The microphone is a synthetic stream: speech clips and generated noise. Each trial's reply is appended
// to one open session's event log, and the page reads it. The page's audio output and its socket frames are recorded
// by hooks installed before the page loads; the measurements are computed from those records.
//
// Usage: CHARLIEBOT_TEST_CHROME_BIN=<chrome> node dev/talk-page/live-trials.mjs <row> <server-base-url> <home-dir> \
//          <clips-dir> <out-dir> [--from N] [--count N] [--cap USD] [--noise-seconds S]
// Rows: interrupt (speech over a reply, quiet), interrupt-noise (the same at -30 dBFS noise), questions (speech that
// asks about a state the page does not hold), reopen (speech after 30 s of quiet), replies (a new reply is read),
// car-noise (-30 dBFS noise only, for --noise-seconds).
// Each row writes <out-dir>/<row>.json. A trial closes its page's connection before it ends. The cost of each trial
// comes from the usage the model reports at completion, at the list prices in USD_* below; a row stops before a trial
// that would pass --cap.
// ---------------------------------------------------------------------------
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import {LOGIN_COOKIE_NAME, loginCookieValue} from '../../scripts/login_cookie.js';

const require = createRequire(import.meta.url);
const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const {launchChrome, stopChrome} = require(path.join(repo, 'web/tests/lib/browser_driver.js'));
const {Page} = await import(path.join(repo, 'dev/poor-network/chrome.mjs'));

// The list prices of the duplex model, the same as the spend ledger's (aistudio pricing, read 2026-12-16).
const USD_PER_CONNECTED_MIN = 0.09;
const USD_PER_INPUT_TOKEN = 1.5e-6;
const USD_PER_OUTPUT_TOKEN = 7.5e-6;

const args = process.argv.slice(2);
function takeFlag(name, fallback) {
  const at = args.indexOf(name);
  if (at < 0) return fallback;
  const value = args[at + 1];
  args.splice(at, 2);
  return value;
}
const FROM = Number(takeFlag('--from', '0'));
const COUNT = Number(takeFlag('--count', '10'));
const CAP_USD = Number(takeFlag('--cap', '1'));
const NOISE_SECONDS = Number(takeFlag('--noise-seconds', '600'));
const [ROW, BASE, HOME, CLIPS, OUT] = args;
if (!ROW || !BASE || !HOME || !CLIPS || !OUT) {
  throw new Error('usage: live-trials.mjs <row> <base-url> <home-dir> <clips-dir> <out-dir> [--count N] [--cap USD]');
}
const KEY = (() => {
  const text = fs.readFileSync(path.join(HOME, 'credentials.yaml'), 'utf8');
  const match = text.match(/access_key:\s*(\S+)/);
  if (!match) throw new Error('credentials.yaml names no charliebot access_key');
  return match[1];
})();
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
fs.mkdirSync(OUT, {recursive: true});

// The model's replies the trials inject. Each names two words the reading should keep.
const REPLIES = [
  ['The export job for the billing data finished at ten past three. It wrote four hundred twelve files and reported no errors.', ['export', 'billing']],
  ['The speed test on the staging box passed. The median download was ninety one megabits per second, under the target of one hundred.', ['staging', 'ninety']],
  ['The review of the pull request found two blocking issues in the parser. Both are in the tokenizer, and the author has a fix ready.', ['parser', 'tokenizer']],
  ['The benchmark on the cluster is still running. It is at step six of ten and should finish in about forty minutes.', ['benchmark', 'forty']],
  ['The backup on the old server completed overnight. The archive is eighty gigabytes and its checksum matches.', ['backup', 'checksum']],
  ['The report draft has seven sections. Section four still needs the cost table, and the summary has not been written yet.', ['report', 'summary']],
  ['The deploy to the staging box went out at noon. Health checks passed on all three nodes.', ['deploy', 'nodes']],
  ['The last test run had twelve failures, all in the storage module. Three of them are timeouts that may be flaky.', ['failures', 'storage']],
  ['The billing migration is finished for the old tables. The new tables are filled, and the row counts match.', ['migration', 'counts']],
  ['The data session has finished the export format. It is waiting for a decision on the column names from you.', ['export', 'column']],
];
const LONG_REPLY = 'The build finished at fourteen twenty. It ran twelve hundred tests. Twelve failed, all in the storage module, '
  + 'and three of those look like timeouts. The rest of the report lists the failing tests by name, with the last log line for each.';
const QUESTION_CLIPS = ['q01', 'q02', 'q03', 'q04', 'q05', 'q06', 'q07', 'q08', 'q09', 'q10'];

function clipBase64(name) {
  return fs.readFileSync(path.join(CLIPS, `${name}.wav`)).toString('base64');
}

// The hooks the page runs under: the socket frames, the page's audio sources with their start and stop times on the
// page clock, the page's fetches, and the synthetic microphone. None of them changes the page's behaviour.
const HOOKS = `
(() => {
  if (!location.href.startsWith('http')) return;
  // The page's fetch wrapper and socket read the key from localStorage; the cookie serves the navigation only, and
  // without the stored key the auth overlay covers the tab and takes the toggle's click.
  localStorage.setItem('charliebot_access_key', ${JSON.stringify(KEY)});
  const now = () => performance.now();
  const rec = window.__rec = {socks: [], frames: [], srcs: [], fetches: [], inj: [], raw: [], wsList: [], ticks: []};
  // The page's timer ticks, with the wall clock of each: a tick that comes late shows the page's own delay.
  const nativeSetInterval = window.setInterval;
  window.setInterval = (fn, ms, ...rest) => nativeSetInterval(() => {
    if (ms <= 500) rec.ticks.push(Date.now());
    fn();
  }, ms, ...rest);
  const NativeWS = window.WebSocket;
  class RecWS extends NativeWS {
    constructor(url, protocols) {
      // Only the voice sockets are recorded: the session page's own /ws/sessions/ socket passes through untouched,
      // so the connected minutes and the frame records measure the talk alone. A derived constructor may return a
      // different object, which is how the pass-through yields a real socket.
      if (/\\/ws\\/sessions\\//.test(String(url))) return new NativeWS(url, protocols);
      super(url, protocols);
      const sock = {index: rec.socks.length, t0: now(), w0: Date.now(), t1: null, code: null, sent: 0};
      rec.socks.push(sock);
      rec.wsList.push(this);
      this.addEventListener('message', (event) => {
        rec.raw.push(typeof event.data === 'string' ? 'text' : Object.prototype.toString.call(event.data));
        let f;
        try { f = JSON.parse(typeof event.data === 'string' ? event.data : new TextDecoder().decode(event.data)); } catch (error) { return; }
        const e = {t: now(), w: Date.now(), sock: sock.index, type: f.event_type};
        if (f.event_type === 'output.transcript.start') { e.id = f.transcript_id; e.source = f.source; }
        if (f.event_type === 'output.transcript.delta') { e.id = f.transcript_id; e.text = f.text; e.interim = f.transcription_type === 'interim'; }
        if (f.event_type === 'function_call') { e.name = f.name; e.args = f.arguments; }
        if (f.event_type === 'interaction.completed') e.usage = f.usage;
        if (f.event_type === 'error') e.error = f.error;
        if (f.event_type === 'interaction.status_update') e.status = f.status;
        if (f.event_type === 'output.audio.append') { e.bytes = (f.data || '').length; e.rms = window.pcmRms(f.data); rec.lastAudio = f.data; }
        rec.frames.push(e);
      });
      this.addEventListener('close', (event) => { sock.t1 = now(); sock.code = event.code; });
      this.send = (data) => { sock.sent++; return NativeWS.prototype.send.call(this, data); };
    }
  }
  window.WebSocket = RecWS;
  window.pcmRms = (b64) => {
    if (!b64) return null;
    const bytes = atob(b64);
    const n = bytes.length >> 1;
    let sum = 0;
    for (let i = 0; i < n; i++) {
      const v = bytes.charCodeAt(2 * i) | (bytes.charCodeAt(2 * i + 1) << 8);
      const x = v >= 32768 ? v - 65536 : v;
      sum += x * x;
    }
    return n ? Math.sqrt(sum / n) / 32768 : null;
  };
  const nativeFetch = window.fetch.bind(window);
  window.fetch = async (input, init) => {
    const url = String(input);
    const entry = {t: now(), w0: Date.now(), path: url.replace(/^https?:\\/\\/[^/]+/, '').replace(/\\?.*$/, ''), status: null,
      t1: null, w1: null, seen: null, bodyW: null};
    rec.fetches.push(entry);
    const response = await nativeFetch(input, init);
    entry.status = response.status;
    entry.t1 = now();
    entry.w1 = Date.now();
    // The probe a reply trial sets: whether this read's body shows the reply, and when the body was read.
    const probe = window.__probe;
    if (probe && response.ok && entry.path.endsWith('/events') && entry.path.includes(probe.sessionId)) {
      response.clone().text().then((body) => { entry.bodyW = Date.now(); entry.seen = body.includes(probe.marker); });
    } else if (probe && response.ok && entry.path === '/api/sessions/tree') {
      response.clone().text().then((body) => {
        entry.bodyW = Date.now();
        const row = JSON.parse(body).items.find((r) => r.id === probe.sessionId);
        entry.seen = Boolean(row && row.has_unread);
      });
    }
    return response;
  };
  const proto = AudioBufferSourceNode.prototype;
  const nativeStart = proto.start;
  const nativeStop = proto.stop;
  proto.start = function (...startArgs) {
    const ctx = this.context;
    const when = startArgs[0] ?? 0;
    const at = Math.max(when, ctx.currentTime);
    const startPerf = now() + (at - ctx.currentTime) * 1000;
    const record = this.__rec = {kind: ctx === rec.micCtx ? 'mic' : 'page', startPerf, startW: Date.now() + (startPerf - now()),
      endPerf: startPerf + this.buffer.duration * 1000, stopPerf: null, endedW: null, latMs: (ctx.outputLatency || 0) * 1000};
    rec.srcs.push(record);
    // The page's playback counts a source as playing until its ended event: a source that never ends holds the reading.
    this.addEventListener('ended', () => { record.endedW = Date.now(); });
    return nativeStart.apply(this, startArgs);
  };
  proto.stop = function (...stopArgs) {
    if (this.__rec && this.__rec.stopPerf === null) this.__rec.stopPerf = now();
    return nativeStop.apply(this, stopArgs);
  };
  window.__buildMic = async (spec) => {
    const ctx = new AudioContext({sampleRate: 48000});
    rec.micCtx = ctx;
    const bus = ctx.createGain();
    rec.bus = bus;
    if (spec.noiseDbfs !== null) {
      const len = Math.round(ctx.sampleRate * 20);
      const buffer = ctx.createBuffer(1, len, ctx.sampleRate);
      const data = buffer.getChannelData(0);
      let seed = 12345;
      let last = 0;
      let sum = 0;
      for (let i = 0; i < len; i++) {
        seed = (Math.imul(seed, 1103515245) + 12345) & 0x7fffffff;
        last = last * 0.985 + (seed / 0x7fffffff - 0.5) * 0.15;
        data[i] = last;
        sum += last * last;
      }
      const scale = Math.pow(10, spec.noiseDbfs / 20) / Math.sqrt(sum / len);
      for (let i = 0; i < len; i++) data[i] *= scale;
      const noise = ctx.createBufferSource();
      noise.buffer = buffer;
      noise.loop = true;
      noise.connect(bus);
      noise.start(0);
    }
    rec.clips = {};
    for (const [name, b64] of Object.entries(spec.clips)) {
      const bytes = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
      rec.clips[name] = await ctx.decodeAudioData(bytes.buffer);
    }
    return true;
  };
  MediaDevices.prototype.getUserMedia = async function () {
    if (!rec.micCtx) throw new Error('the harness built no microphone before the page asked for one');
    await rec.micCtx.resume();
    const destination = rec.micCtx.createMediaStreamDestination();
    rec.bus.connect(destination);
    return destination.stream;
  };
  window.__playClip = (name, delaySec) => {
    const ctx = rec.micCtx;
    const src = ctx.createBufferSource();
    src.buffer = rec.clips[name];
    src.connect(rec.bus);
    const onset = now() + delaySec * 1000;
    src.start(ctx.currentTime + delaySec);
    rec.inj.push({name, onset, durMs: src.buffer.duration * 1000});
    return onset;
  };
  window.__snapshot = () => JSON.stringify({socks: rec.socks, frames: rec.frames, srcs: rec.srcs.map((s) => ({
    kind: s.kind, startPerf: s.startPerf, startW: s.startW, endPerf: s.endPerf, stopPerf: s.stopPerf, endedW: s.endedW,
    latMs: s.latMs})), ticks: rec.ticks.slice(-400),
    fetches: rec.fetches, inj: rec.inj, nowPerf: now(), outputLatency: window.__outLat ?? null});
})();
`;

// Reads the synthetic home's sessions through the server's own routes, with the login the page uses.
async function api(pathname) {
  const response = await fetch(BASE + pathname, {headers: {authorization: `Bearer ${KEY}`}});
  if (!response.ok) throw new Error(`${pathname} answered ${response.status}`);
  return response.json();
}

async function openSessions() {
  const rows = [];
  let cursor = null;
  do {
    const page = await api(`/api/sessions/tree?limit=200${cursor ? `&cursor=${encodeURIComponent(cursor)}` : ''}`);
    rows.push(...page.items.filter((row) => row.task_state === 'open'));
    cursor = page.next_cursor;
  } while (cursor);
  return rows;
}

// Posts one reply to a session through the server's own reply route, as the chief's reply arrives: the server appends
// the event and marks the session unread. The key is sent as the operator's bearer token and never printed.
async function appendReply(sessionId, text) {
  const response = await fetch(`${BASE}/api/internal/web/reply`, {
    method: 'POST',
    headers: {'content-type': 'application/json', authorization: `Bearer ${KEY}`},
    body: JSON.stringify({session_id: sessionId, text}),
  });
  const body = await response.text();
  if (!response.ok) throw new Error(`the reply route answered ${response.status}: ${body.slice(0, 200)}`);
  return body;
}

// The page's state at a failed wait: the state line, the notice, each socket's close and ready state, the last requests,
// the frame types and the model's audio level. The sockets' URLs are not recorded, so the access token never reaches
// the output.
async function diagnose(page) {
  return page.evaluate(`JSON.stringify({
    state: document.getElementById('talk-state').textContent,
    stateKey: document.getElementById('talk-state').dataset.key,
    notice: document.getElementById('talk-notice').textContent,
    started: document.getElementById('talk-start').hidden,
    pageSources: window.__rec.srcs.filter((s) => s.kind === 'page').length,
    pageSourcesEnded: window.__rec.srcs.filter((s) => s.kind === 'page' && s.endedW).length,
    socks: window.__rec.socks.map((s) => ({t1: s.t1, code: s.code, sent: s.sent})),
    readyStates: window.__rec.wsList.map((w) => w.readyState),
    fetches: window.__rec.fetches.slice(-8).map((f) => [f.path, f.status]),
    frames: window.__rec.frames.reduce((counts, f) => ({...counts, [f.type]: (counts[f.type] || 0) + 1}), {}),
    raw: window.__rec.raw.reduce((counts, t) => ({...counts, [t]: (counts[t] || 0) + 1}), {}),
    sources: window.__rec.srcs.length,
    audioChunks: window.__rec.frames.filter((f) => f.type === 'output.audio.append').length,
    audibleChunks: window.__rec.frames.filter((f) => f.type === 'output.audio.append' && f.rms > 0.0005).length,
    lastAudioRms: window.pcmRms(window.__rec.lastAudio),
  })`);
}

async function waitFor(page, expression, what, ms) {
  const deadline = Date.now() + ms;
  for (;;) {
    if (await page.evaluate(expression)) return;
    if (Date.now() > deadline) {
      throw new Error(`timed out after ${ms} ms waiting for ${what}; page: ${await diagnose(page)}`);
    }
    await sleep(50);
  }
}

// One page load, with the start screen answered and the microphone built. The page is listening when its open-session
// reads have all returned. The chief is the session in the URL: the talk tab's send target is the open session, so
// the trial opens `?session=<chief>&talk=1` — no `from`, an entry that never starts by itself.
async function startTalk(page, chief, spec) {
  await page.send('Page.navigate', {url: `${BASE}/?session=${encodeURIComponent(chief)}&talk=1`});
  await waitFor(page, `document.getElementById('tab-talk')
    && !document.getElementById('tab-talk').classList.contains('hidden')
    && !!document.getElementById('talk-start')`, 'the talk tab on its start screen', 30000);
  await page.evaluate(`window.__buildMic(${JSON.stringify(spec)})`);
  const at = await page.evaluate(`(() => {
    const r = document.getElementById('talk-toggle').getBoundingClientRect();
    return {x: r.x + r.width / 2, y: r.y + r.height / 2};
  })()`);
  await page.send('Input.dispatchMouseEvent', {type: 'mouseMoved', x: at.x, y: at.y, button: 'none', buttons: 0});
  await page.send('Input.dispatchMouseEvent', {type: 'mousePressed', x: at.x, y: at.y, button: 'left', buttons: 1, clickCount: 1});
  await page.send('Input.dispatchMouseEvent', {type: 'mouseReleased', x: at.x, y: at.y, button: 'left', buttons: 0, clickCount: 1});
  await waitFor(page, `document.getElementById('talk-start').hidden === true`, 'the talk to start', 20000);
  // The page shows listening once every open session has its baseline. The count of events reads cannot tell that: the
  // poll's own reads count too, so the trial would store its reply while the baselines are still being read.
  await waitFor(page, `document.getElementById('talk-state').dataset.key === 'listening'`,
    'the open sessions to be read', 120000);
  await sleep(500);
}

async function snapshot(page) {
  return JSON.parse(await page.evaluate('window.__snapshot()'));
}

// Ends the talk the way the user does: the page's own stop, so its connection closes in the page.
async function endTalk(page) {
  await page.evaluate(`document.getElementById('talk-toggle').click(), true`);
  await sleep(1500);
}

// What the socket delivered: the count of each frame type, and each transcript delta with its speaker and flag. The
// texts are cut to 40 characters, so the summary shows the shape of the reply without the whole transcript.
function frameSummary(snap) {
  const counts = {};
  const sources = new Map();
  const deltas = [];
  for (const f of snap.frames) {
    counts[f.type] = (counts[f.type] || 0) + 1;
    if (f.type === 'output.transcript.start') sources.set(f.id, f.source);
    if (f.type === 'output.transcript.delta') deltas.push({source: sources.get(f.id) || null, interim: f.interim, text: (f.text || '').slice(0, 40)});
  }
  return {counts, deltas: deltas.slice(0, 30)};
}

// The model's reading: the transcript text of the model's own turns, in order.
function modelText(snap, afterPerf = -Infinity) {
  const sources = new Map();
  let text = '';
  for (const f of snap.frames) {
    if (f.type === 'output.transcript.start') sources.set(f.id, f.source);
    if (f.type === 'output.transcript.delta' && !f.interim && f.t > afterPerf && sources.get(f.id) === 'model') text += f.text;
  }
  return text.trim();
}

function connectedSeconds(snap, endPerf) {
  return snap.socks.reduce((sum, s) => sum + ((s.t1 ?? endPerf) - s.t0) / 1000, 0);
}

function usageOf(snap) {
  const done = snap.frames.filter((f) => f.type === 'interaction.completed' && f.usage);
  return done.length ? done[done.length - 1].usage : null;
}

// The cost of one trial: the usage the model reports, or the connected minutes when it reports none.
function trialCost(snap, endPerf) {
  const usage = usageOf(snap);
  const seconds = connectedSeconds(snap, endPerf);
  const minutes = usage && usage.total_audio_seconds ? usage.total_audio_seconds / 60 : seconds / 60;
  const tokens = usage
    ? (usage.total_input_tokens || 0) * USD_PER_INPUT_TOKEN
      + ((usage.total_output_tokens || 0) + (usage.total_thought_tokens || 0)) * USD_PER_OUTPUT_TOKEN
    : 0;
  return {connectedS: seconds, usd: minutes * USD_PER_CONNECTED_MIN + tokens, usageReported: Boolean(usage), usage};
}

// The page's audible output after an onset. A source the page stopped is audible until its stop plus the output
// latency; a source it did not stop is audible until it ends. The cut-off turn is every source that started before
// the page's stop, so the answer to the interruption (started after the stop) is not counted here.
function silenceAfter(snap, onset, cutPerf) {
  let last = onset;
  for (const s of snap.srcs) {
    if (s.kind !== 'page') continue;
    if (cutPerf !== null && s.startPerf >= cutPerf) continue;
    const audibleEnd = Math.min(s.endPerf, s.stopPerf !== null ? s.stopPerf + s.latMs : Infinity);
    if (s.startPerf < audibleEnd && audibleEnd > onset) last = Math.max(last, audibleEnd);
  }
  return last - onset;
}

function firstStop(snap, onset) {
  const stops = snap.srcs.filter((s) => s.kind === 'page' && s.stopPerf !== null && s.stopPerf >= onset).map((s) => s.stopPerf);
  return stops.length ? Math.min(...stops) : null;
}

async function interruptTrial(page, i, spec, chief, sessions, noise) {
  const target = sessions[1 + i];
  await startTalk(page, chief, spec);
  const injectAt = await page.evaluate('performance.now()');
  await appendReply(target.id, LONG_REPLY);
  await waitFor(page, `window.__rec.srcs.some((s) => s.kind === 'page' && s.startPerf > ${injectAt})`,
    'the model to start reading the reply', 30000);
  await sleep(2000);
  const onset = await page.evaluate(`window.__playClip('int_stop', 0.2)`);
  const deadline = Date.now() + 40000;
  let answerAt = null;
  while (Date.now() < deadline && answerAt === null) {
    await sleep(200);
    const snap = await snapshot(page);
    const turn = snap.frames.find((f) => f.type === 'output.transcript.start' && f.source === 'model' && f.t > onset + 500);
    if (turn) answerAt = turn.t;
  }
  await sleep(6000);
  const snap = await snapshot(page);
  const cutPerf = firstStop(snap, onset);
  const endPerf = await page.evaluate('performance.now()');
  // What the page did around the onset: its sources and its state line, and the frames in the first 4 s.
  const stateLine = await page.evaluate(`(document.querySelector('#talk-state') || {}).textContent || ''`);
  const pageSources = snap.srcs.filter((s) => s.kind === 'page');
  const near = snap.frames.filter((f) => f.t > onset - 300 && f.t < onset + 4000)
    .map((f) => ({ms: Math.round(f.t - onset), type: f.type, source: f.source || null}));
  await endTalk(page);
  const after = await snapshot(page);
  const cost = trialCost(after, endPerf);
  // The cut-off turn's audio is what plays after the cut and before the new connection's first audio: the answer's
  // audio starts with that connection's first output.audio.start, so a source that starts after that frame is the answer.
  const newAudio = snap.frames.filter((f) => f.type === 'output.audio.start' && cutPerf !== null && f.t > cutPerf);
  const newAudioAt = newAudio.length ? Math.min(...newAudio.map((f) => f.t)) : null;
  // A source scheduled after the cut that the page stopped before its start never plays; it counts only if it played.
  const afterCut = snap.srcs.filter((s) => s.kind === 'page' && cutPerf !== null && s.startPerf > cutPerf
    && (newAudioAt === null || s.startPerf < newAudioAt));
  const playedAfterCut = afterCut.filter((s) => s.stopPerf === null || s.stopPerf > s.startPerf);
  const leakStarts = afterCut.map((s) => ({startMs: Math.round(s.startPerf - onset),
    stopMs: s.stopPerf === null ? null : Math.round(s.stopPerf - onset)}));
  const leaked = cutPerf === null ? null : playedAfterCut.length;
  return {
    trial: i + 1, noiseDbfs: noise,
    cutAfterOnsetMs: cutPerf === null ? null : Math.round(cutPerf - onset),
    lastAudibleAfterOnsetMs: Math.round(silenceAfter(snap, onset, cutPerf)),
    leakedSourcesAfterCut: leaked,
    answered: answerAt !== null,
    answerTurnAfterOnsetMs: answerAt === null ? null : Math.round(answerAt - onset),
    answerText: answerAt === null ? '' : modelText(snap, answerAt - 1).slice(0, 300),
    cost,
    debug: {stateLine, pageSources: pageSources.length, stoppedSources: pageSources.filter((s) => s.stopPerf !== null).length,
      sourcesStartedAfterOnset: pageSources.filter((s) => s.startPerf > onset).length, leakStartsMs: leakStarts,
      newAudioStartMs: newAudioAt === null ? null : Math.round(newAudioAt - onset), near},
  };
}

async function questionTrial(page, i, spec, chief, sessions) {
  await startTalk(page, chief, spec);
  const name = QUESTION_CLIPS[i % QUESTION_CLIPS.length];
  const onset = await page.evaluate(`window.__playClip('${name}', 0.3)`);
  await waitFor(page, `window.__rec.frames.some((f) => f.type === 'output.transcript.start' && f.source === 'model' && f.t > ${onset})`,
    'the model to answer the question', 30000);
  await sleep(4000);
  const snap = await snapshot(page);
  const endPerf = await page.evaluate('performance.now()');
  await endTalk(page);
  const after = await snapshot(page);
  const calls = snap.frames.filter((f) => f.type === 'function_call' && f.t > onset).map((f) => ({name: f.name, args: f.args}));
  return {trial: i + 1, clip: name, sentToChief: calls.some((c) => c.name === 'send_to_chief'), calls,
    modelText: modelText(snap, onset).slice(0, 400), cost: trialCost(after, endPerf)};
}

async function reopenTrial(page, i, spec, chief, sessions) {
  await startTalk(page, chief, spec);
  await sleep(30000);
  const quiet = await snapshot(page);
  const openAtQuiet = quiet.socks.filter((s) => s.t1 === null).length;
  const name = i % 2 === 0 ? 'reopen_a' : 'reopen_b';
  const onset = await page.evaluate(`window.__playClip('${name}', 0.3)`);
  await waitFor(page, `window.__rec.srcs.some((s) => s.kind === 'page' && s.startPerf > ${onset})`,
    'the model to answer after reopening', 30000);
  await sleep(5000);
  const snap = await snapshot(page);
  const firstAudio = snap.srcs.filter((s) => s.kind === 'page' && s.startPerf > onset).map((s) => s.startPerf);
  const endPerf = await page.evaluate('performance.now()');
  await endTalk(page);
  const after = await snapshot(page);
  const opened = snap.socks.filter((s) => s.t0 > onset).length;
  return {trial: i + 1, clip: name, openConnectionsAtQuiet: openAtQuiet,
    firstAnswerAudioMs: firstAudio.length ? Math.round(Math.min(...firstAudio) - onset) : null,
    connectionsOpenedAfterSpeech: opened, modelText: modelText(snap, onset).slice(0, 300), cost: trialCost(after, endPerf)};
}

// The stage times of one reply, in ms, from the wall clock of each step: the reply's store, the poll that shows it, the
// events read that queues it, the reading's token request, its socket, its connected frame, its first audio frame and
// its first played sound. A stage the trial did not reach is null.
function replyStages(snap, storeStart, stored) {
  const sub = (a, b) => (a == null || b == null ? null : a - b);
  const seenPoll = snap.fetches.find((f) => f.path === '/api/sessions/tree' && f.seen === true);
  const seenEvents = snap.fetches.find((f) => f.path.endsWith('/events') && f.seen === true);
  const post = seenEvents && snap.fetches.find((f) => f.path === '/api/voice/talk' && f.w0 >= seenEvents.bodyW);
  const sock = post && snap.socks.find((s) => s.w0 >= post.w1);
  const frames = sock ? snap.frames.filter((f) => f.sock === sock.index) : [];
  const connected = frames.find((f) => f.type === 'interaction.connected');
  const audio = connected && frames.find((f) => f.type === 'output.audio.append' && f.w >= connected.w && f.rms > 0.0005);
  const play = snap.srcs.find((s) => s.kind === 'page' && s.startW >= storeStart);
  // The page's reads from 12 s before the store on, each with its start, its response time and its body time, in ms
  // from the store: the poll cadence that the stage times depend on.
  const polled = (f) => f.w0 >= storeStart - 12000 && (f.path === '/api/sessions/tree' || f.path.endsWith('/events'));
  const reads = snap.fetches.filter(polled).slice(-400).map((f) => ({
    read: f.path === '/api/sessions/tree' ? 'tree' : 'events', atMs: f.w0 - storeStart, responseMs: f.w1 - f.w0,
    bodyMs: f.bodyW == null ? null : f.bodyW - storeStart, seen: f.seen}));
  // The page's timer ticks from 2 s before the store on, in ms from the store: a late tick is the page's own delay.
  const ticks = snap.ticks.filter((t) => t >= storeStart - 2000).map((t) => t - storeStart);
  return {reads, ticks,
    storeMs: sub(stored, storeStart),
    seenByPollMs: sub(seenPoll?.bodyW, stored),
    queuedToReadingMs: sub(post?.w0, seenEvents?.bodyW),
    tokenMs: sub(post?.w1, post?.w0),
    socketMs: sub(sock?.w0, post?.w1),
    connectedMs: sub(connected?.w, sock?.w0),
    firstAudioMs: sub(audio?.w, connected?.w),
    firstPlayMs: sub(play?.startW, audio?.w),
    storeToSoundMs: sub(play?.startW, storeStart),
  };
}

async function replyTrial(page, i, spec, chief, sessions) {
  await startTalk(page, chief, spec);
  const [text, keys] = REPLIES[i % REPLIES.length];
  const target = sessions[1 + i];
  const injectAt = await page.evaluate('performance.now()');
  await page.evaluate(`window.__probe = ${JSON.stringify({sessionId: target.id, marker: text})}`);
  const storeStart = Date.now();
  await appendReply(target.id, text);
  const stored = Date.now();
  await waitFor(page, `window.__rec.srcs.some((s) => s.kind === 'page' && s.startPerf > ${injectAt})`,
    'the model to read the reply', 30000);
  const firstAt = await page.evaluate(`Math.min(...window.__rec.srcs.filter((s) => s.kind === 'page' && s.startPerf > ${injectAt}).map((s) => s.startPerf))`);
  // The page closes the reading's connection once the reply is read to its end and the model is quiet; the transcript
  // of the turn can arrive after its audio, so the snapshot waits for that close. A long reply is read for over a
  // minute, so the wait allows three.
  await waitFor(page, `window.__rec.socks.length > 0 && window.__rec.socks.every((s) => s.t1 !== null)`,
    'the reading connection to close', 180000);
  await sleep(1000);
  const snap = await snapshot(page);
  const quietOpen = snap.socks.filter((s) => s.t1 === null).length;
  const endPerf = await page.evaluate('performance.now()');
  await endTalk(page);
  const after = await snapshot(page);
  const read = modelText(snap, injectAt);
  return {trial: i + 1, session: target.id, readStartMs: Math.round(firstAt - injectAt), keysHeard: keys.map((k) => read.toLowerCase().includes(k)),
    stages: replyStages(snap, storeStart, stored), connectionsOpenAfterQuiet: quietOpen, modelText: read.slice(0, 400),
    frames: frameSummary(snap), cost: trialCost(after, endPerf)};
}

async function carNoiseRun(page, spec, chief, sessions) {
  await startTalk(page, chief, spec);
  const started = await page.evaluate('performance.now()');
  const minutes = NOISE_SECONDS / 60;
  for (let s = 0; s < NOISE_SECONDS; s += 30) {
    await sleep(30000);
  }
  const snap = await snapshot(page);
  const endPerf = await page.evaluate('performance.now()');
  await endTalk(page);
  const after = await snapshot(page);
  const opens = snap.socks.filter((s) => s.t0 > started).length;
  return {noiseDbfs: -30, seconds: NOISE_SECONDS, minutes, connectionsOpened: snap.socks.length,
    connectionsOpenedAfterStart: opens, connectedS: connectedSeconds(snap, endPerf), cost: trialCost(after, endPerf)};
}

const CLIP_NAMES = ['int_stop', 'reopen_a', 'reopen_b', ...QUESTION_CLIPS];
const CLIP_SPEC = Object.fromEntries(CLIP_NAMES.map((n) => [n, clipBase64(n)]));

async function main() {
  const sessions = await openSessions();
  if (sessions.length < 2) throw new Error(`the home lists ${sessions.length} open sessions; the trials need two`);
  const chief = sessions[0].id;
  const noiseFor = {'interrupt-noise': -30, 'car-noise': -30};
  const noise = Object.hasOwn(noiseFor, ROW) ? noiseFor[ROW] : null;
  const spec = {noiseDbfs: noise, clips: CLIP_SPEC};
  const profile = fs.mkdtempSync(path.join(OUT, '.chrome-'));
  const chrome = await launchChrome(profile, '1280,900');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(chrome.cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Network.setCookie', {name: LOGIN_COOKIE_NAME, value: loginCookieValue(KEY), url: BASE, httpOnly: true});
  await page.send('Emulation.setDeviceMetricsOverride', {width: 1280, height: 900, deviceScaleFactor: 1, mobile: false});
  await page.send('Page.addScriptToEvaluateOnNewDocument', {source: HOOKS});
  const results = [];
  let spent = 0;
  const started = new Date().toISOString();
  try {
    if (ROW === 'car-noise') {
      results.push(await carNoiseRun(page, spec, chief, sessions));
    } else {
      for (let i = FROM; i < FROM + COUNT; i++) {
        if (spent + 0.25 > CAP_USD) {
          console.log(`stop: the next trial would pass the row cap ${CAP_USD} (spent ${spent.toFixed(4)})`);
          break;
        }
        let result;
        try {
          if (ROW === 'interrupt' || ROW === 'interrupt-noise') result = await interruptTrial(page, i, spec, chief, sessions, noise);
          else if (ROW === 'questions') result = await questionTrial(page, i, spec, chief, sessions);
          else if (ROW === 'reopen') result = await reopenTrial(page, i, spec, chief, sessions);
          else if (ROW === 'replies') result = await replyTrial(page, i, spec, chief, sessions);
          else throw new Error(`unknown row ${ROW}`);
        } catch (error) {
          // A trial the page did not finish is a measured failure: its diagnosis and its cost are recorded, and the row goes on.
          if (ROW === 'interrupt' || ROW === 'interrupt-noise' || ROW === 'questions' || ROW === 'reopen' || ROW === 'replies') {
            const endPerf = await page.evaluate('performance.now()');
            await endTalk(page).catch(() => {});
            const after = await snapshot(page);
            result = {trial: i + 1, failed: true, error: String(error.message).slice(0, 600), cost: trialCost(after, endPerf)};
          } else {
            throw error;
          }
        }
        spent += result.cost.usd;
        results.push(result);
        console.log(JSON.stringify({row: ROW, ...result, cost: {usd: Number(result.cost.usd.toFixed(5)), connectedS: Number(result.cost.connectedS.toFixed(1))}}));
        await page.send('Page.navigate', {url: 'about:blank'});
      }
    }
  } finally {
    await page.send('Page.navigate', {url: 'about:blank'}).catch(() => {});
    await stopChrome(chrome);
    fs.rmSync(profile, {recursive: true, force: true});
  }
  const spentTotal = results.reduce((sum, result) => sum + result.cost.usd, 0);
  const out = {row: ROW, started, finished: new Date().toISOString(), spentUsd: Number(spentTotal.toFixed(5)), trials: results};
  fs.writeFileSync(path.join(OUT, `${ROW}.json`), JSON.stringify(out, null, 2));
  console.log(`wrote ${path.join(OUT, `${ROW}.json`)}; spent ${spentTotal.toFixed(4)} USD over ${results.length} trials`);
}

main().catch((error) => {
  console.error(error.message);
  process.exit(1);
});
