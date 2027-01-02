// The trial talk's modules, driven with fakes: the echo gate, the line outbox, the reply reader and the controller's
// socket. The voice service's behavior is measured against the real service, not here.
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic} = require('./lib/static_sources');
const {createTalkVoice} = require('./lib/talk_voice');

const MODULES = ['talk-api.js', 'talk-audio.js', 'talk-trial-ears.js', 'talk-trial-pause.js', 'talk-trial-frames.js', 'talk-trial-drop.js',
  'talk-trial-judge.js',
  'talk-trial-outbox.js',
  'talk-trial-replies.js', 'talk-trial-client.js'];

// Compiled once: a test that builds several clients would spend most of its time limit compiling them again.
const SCRIPTS = MODULES.map((name) => new vm.Script(readPackageStatic('features', 'talk', name), {filename: name}));

function load() {
  const context = vm.createContext({console, URLSearchParams, btoa, atob, TextDecoder});
  for (const script of SCRIPTS) script.runInContext(context);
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
// 100 ms of a level, at 16 kHz. Cached so repeated simulated speech does not allocate and fill thousands of arrays.
const CHUNKS = new Map();
const chunk = (level) => {
  let samples = CHUNKS.get(level);
  if (!samples) {
    samples = new Float32Array(1600).map((_, i) => (i % 2 ? level : -level));
    CHUNKS.set(level, samples);
  }
  return samples;
};
// 100 ms of a 900 Hz square tone at a level: the fake voice's words, where `chunk` reads as a noise burst.
const tone = (level) => new Float32Array(1600).map((_, i) => (Math.sin(2 * Math.PI * 900 * i / 16000) >= 0 ? level : -level));

function outboxHarness() {
  const context = load();
  const store = storage();
  const h = {context, store, sent: [], clock: {t: 0}, fail: 0};
  h.deps = {
    storage: store,
    fetchFn: async (path, init) => {
      h.sent.push(JSON.parse(init.body));
      if (h.fail-- > 0) throw new Error('lost');
      return json({});
    },
    sleep: async () => {},
    now: () => h.clock.t,
    random: Math.random,
    onRefused: (error) => { throw error; },
    onSending: () => {},
    onSent: () => {},
  };
  return h;
}

test('lines go 2 s after the last words, or when 20 s of talk have gathered', async () => {
  const h = outboxHarness();
  const outbox = h.context.createTalkOutbox(h.deps, 's');
  outbox.add('User', 'one');
  h.clock.t = 1999;
  await outbox.tick(0);
  assert.equal(h.sent.length, 0);
  h.clock.t = 2000;
  await outbox.tick(0);
  assert.equal(h.sent.length, 1);
  assert.equal(h.sent[0].content, 'User: one');
  assert.equal(h.sent[0].input_mode, 'talk');
  outbox.add('Voice', 'two');
  h.clock.t = 21999;
  await outbox.tick(null);
  assert.equal(h.sent.length, 1);
  h.clock.t = 22000;
  await outbox.tick(null);
  assert.equal(h.sent[1].content, 'Voice: two');
});

test('a lost answer and a reload resend the same batch under the same id', async () => {
  const h = outboxHarness();
  h.fail = 1;
  const outbox = h.context.createTalkOutbox({...h.deps, sleep: () => new Promise(() => {})}, 's');
  outbox.add('User', 'one');
  outbox.flush();
  await settle();
  const reloaded = h.context.createTalkOutbox(h.deps, 's');
  await reloaded.flush();
  assert.equal(h.sent.length, 2);
  assert.deepEqual(h.sent[1], h.sent[0]);
  await reloaded.flush();
  assert.equal(h.sent.length, 2);
});

test('over the front only loud speech of 0.4 s stops it, and its first sound is kept', () => {
  const context = load();
  let playing = null;
  const ears = context.createTalkEars(() => playing);
  let now = 0;
  const feed = (level) => ears.feed(chunk(level), (now += 100));
  for (let i = 0; i < 20; i++) feed(0.002);
  playing = 0.15;
  // The echo of the front at -20 dB, then a short burst: neither counts.
  for (let i = 0; i < 20; i++) assert.equal(feed(0.015).event, null);
  for (const level of [0.2, 0.2, 0.015, 0.015, 0.015]) assert.equal(feed(level).event, null);
  const events = [0.2, 0.2, 0.2, 0.2].map(() => feed(0.2));
  assert.equal(events.at(-1).event, 'start');
  assert.ok(events.at(-1).lead.length >= 4, 'the audio from before the decision goes first');
  // A short opener, a pause, then the rest: the opener goes too.
  ears.reset();
  for (let i = 0; i < 20; i++) feed(0.015);
  for (const level of [0.3, 0.3, 0.015, 0.015, 0.015, 0.2, 0.2, 0.2]) feed(level);
  const late = feed(0.2);
  assert.equal(late.event, 'start');
  assert.equal(late.lead.filter((samples) => Math.abs(samples[0]) > 0.25).length, 2);
  // A click further than a pause before the speech is no part of it.
  ears.reset();
  for (const level of [0.3, 0.015, 0.015, 0.015, 0.015, 0.015, 0.015]) assert.equal(feed(level).event, null);
  for (const level of [0.2, 0.2, 0.2, 0.2]) feed(level);
  assert.ok(feed(0.2).lead.every((samples) => Math.abs(samples[0]) < 0.25));
});

test('the relay URL follows the page origin and carries the access key only when one is stored', () => {
  assert.equal(load().talkRelayUrl('https://app.test', '/ws/talk/trial', 'a b&c'),
    'wss://app.test/ws/talk/trial?token=a%20b%26c');
  assert.equal(load().talkRelayUrl('http://127.0.0.1:8080', '/ws/talk/trial', null),
    'ws://127.0.0.1:8080/ws/talk/trial');
});

test('the model audio plays through the gain and then the limiter', () => {
  const links = [];
  const node = (name, extra) => ({name, ...extra, connect(to) { links.push([name, to.name]); return to; }});
  const gain = node('gain', {gain: {value: 1}});
  const limiter = node('limiter',
    {threshold: {value: 0}, knee: {value: 0}, ratio: {value: 0}, attack: {value: 0}, release: {value: 0}});
  const playback = load().talkPlayback({
    currentTime: 0,
    destination: {name: 'destination'},
    createGain: () => gain,
    createDynamicsCompressor: () => limiter,
    createBuffer: () => ({duration: 0.1, copyToChannel: () => {}}),
    createBufferSource: () => node('source', {start: () => {}}),
  });
  playback.play(Buffer.alloc(4800).toString('base64'));
  assert.deepEqual(links, [['gain', 'limiter'], ['limiter', 'destination'], ['source', 'gain']]);
  assert.equal(gain.gain.value, 2.5);
  const {threshold, knee, ratio, attack, release} = limiter;
  assert.deepEqual([threshold, knee, ratio, attack, release].map((param) => param.value), [-8, 0, 20, 0.002, 0.15]);
});

test('the level taken as played stays within 2 dB of the measured one', () => {
  const context = load();
  for (const [input, measured] of [[0.04, 0.129], [0.1, 0.257], [0.25, 0.367]]) {
    const off = 20 * Math.log10(context.talkPlayedRms(input) / measured);
    assert.ok(Math.abs(off) < 2, `${input}: ${off} dB`);
  }
});

test('the echo gate follows the played level: an echo 17 dB below it stops nothing, speech above it does', async () => {
  const rig = trialRig();
  await rig.start();
  rig.hear(0.002, 20);
  const played = rig.context.talkPlayedRms(0.1);
  const below = (db) => played * 10 ** (-db / 20);
  const block = rig.audio(rig.pcm(0.1));
  for (let i = 0; i < 90; i++) rig.serve(block);
  // The answer's words: without them its audio is held for a moment (talk-trial-drop.js).
  rig.serve({outputTranscription: {text: 'said.'}});
  // 0.14 is 17.08 dB.
  rig.hear(below(17.2), 20);
  assert.equal(countMark(rig, 'activityStart'), 0);
  rig.hear(below(15), 6);
  assert.equal(countMark(rig, 'activityStart'), 1);
});

test('speech over the front ends in a car once the front is quiet', () => {
  const context = load();
  let playing = null;
  const ears = context.createTalkEars(() => playing);
  let now = 0;
  const feed = (level) => ears.feed(chunk(level), (now += 100)).event;
  for (let i = 0; i < 20; i++) feed(0.015);
  playing = 0.15;
  for (let i = 0; i < 4; i++) feed(0.3);
  assert.equal(ears.speaking(), true);
  playing = null;
  for (let i = 0; i < 5; i++) feed(0.3);
  assert.ok([0.015, 0.015, 0.015, 0.015, 0.015, 0.015].map(feed).includes('end'));
});

test('a long pause inside the speech loses only its middle, and the quiet around the speech goes out whole', () => {
  const pause = load().createTalkTrialPause();
  // The samples sent for `blocks` blocks of 100 ms.
  const sent = (level, blocks) => {
    const out = [];
    for (let i = 0; i < blocks; i++) for (const part of pause.take(chunk(level))) out.push(...part);
    return out;
  };
  // The seconds of them.
  const seconds = (level, blocks) => sent(level, blocks).length / 16000;
  assert.equal(seconds(0.001, 3), 0.3, 'before the first word');
  assert.equal(seconds(0.3, 2), 0.2);
  assert.equal(seconds(0.001, 1), 0.1, 'the quiet right after a word goes out at once');
  assert.equal(seconds(0.002, 2) + seconds(0.003, 1), 0, 'later quiet waits');
  const resumed = sent(0.3, 1);
  assert.equal(resumed.length / 16000, 0.2, '100 ms before the next word, and its block');
  assert.ok(Math.abs(Math.abs(resumed[0]) - 0.003) < 1e-6, 'the quiet kept is the one next to the word');
  assert.equal(seconds(0.001, 4), 0.1);
  assert.equal(pause.end().length, 3, 'the quiet after the last word');
  assert.equal(seconds(0.3, 1) + seconds(0.01, 6), 0.7, 'a soft stretch over a loud room is not cut');
});

test('a relay that a newer page took is not opened again', async () => {
  const context = load();
  const sockets = [];
  const ended = [];
  let slept = 0;
  const client = context.createTalkTrialClient({
    storage: storage(),
    fetchFn: async (path) => json(path.startsWith('/api/voice') ? {url: '/ws/talk/trial', setup: {setup: {}}}
      : {messages: [], has_more: false}),
    openSocket: () => {
      const socket = {sent: [], send(frame) { this.sent.push(frame); }, close() {}};
      sockets.push(socket);
      return socket;
    },
    relayUrl: (path) => path,
    mic: {start: async () => {}, stop: () => {}},
    playback: {play: () => {}, stop: () => {}},
    now: () => 0,
    sleep: async () => { slept += 1; },
    random: Math.random,
    report: (error) => { throw error; },
    ui: {showState: () => {}, line: () => {}, notice: () => {}, looked: () => {}},
    ended: (reason) => ended.push(reason),
  }, 's');
  await client.start();
  await settle();
  sockets[0].onclose({reason: 'the relay time is up'});
  await settle();
  assert.equal(sockets.length, 2, 'a time limit opens the relay again');
  sockets[1].onclose({reason: 'a newer talk relay replaced this one'});
  await settle();
  assert.equal(sockets.length, 2);
  assert.equal(ended.length, 1);
});

test('the front\'s answer stays one line when the person\'s line ends while it still grows', async () => {
  const context = load();
  const clock = {t: 0};
  const shown = new Map();
  let socket = null;
  let onChunk = null;
  const store = storage();
  const client = context.createTalkTrialClient({
    storage: store,
    fetchFn: async (path) => json(path.startsWith('/api/voice') ? {url: '/ws/talk/trial', setup: {setup: {}}}
      : {messages: [], has_more: false}),
    openSocket: () => (socket = {send() {}, close() {}}),
    relayUrl: (path) => path,
    mic: {start: async (take) => { onChunk = take; }, stop: () => {}},
    playback: {play: () => {}, stop: () => {}},
    now: () => clock.t,
    sleep: async () => {},
    random: Math.random,
    report: (error) => { throw error; },
    ui: {showState: () => {}, line: (speaker, text, id) => shown.set(id, `${speaker}: ${text}`), notice: () => {}, looked: () => {}},
    ended: () => {},
  }, 's');
  await client.start();
  await settle();
  const serve = (frame) => socket.onmessage({data: JSON.stringify(frame)});
  serve({setupComplete: {}});
  const hear = (level, chunks) => {
    for (let i = 0; i < chunks; i++) {
      clock.t += 100;
      onChunk(chunk(level), 16000);
    }
  };
  hear(0.002, 10);
  hear(0.2, 10);
  hear(0.002, 10);
  serve({serverContent: {inputTranscription: {text: 'question'}}});
  serve({serverContent: {modelTurn: {parts: [{inlineData: {data: ''}}]}}});
  serve({serverContent: {outputTranscription: {text: 'half '}}});
  clock.t += 3000;
  await client.tick();
  serve({serverContent: {outputTranscription: {text: 'answer'}}});
  assert.deepEqual([...shown.values()], ['You: question', 'Talk: half answer']);
});


// The instruction of a reconnect: its recent talk keeps the opening note out of a test that is not about it.
const SAME_TALK = 'rules\n\n【最近的对话】\nUser: hi';

// A trial client with fakes for the hold tests: the clock, the played audio, the shown lines, the socket. With
// `voice` — a createTalkVoice result or a factory for one per socket — the fake voice takes what the page sends
// and `deliver` hands the page what it emits.
function trialRig(messages = [],
    {voice, posted = [], page = {text: SAME_TALK}, store = storage(), judge, context = load()} = {}) {
  const results = [];
  const clock = {t: 0};
  const played = [];
  const shown = [];
  const sockets = [];
  const voices = [];
  let socket = null;
  let onChunk = null;
  const client = context.createTalkTrialClient({
    storage: store,
    fetchFn: async (path, init) => {
      if (path.startsWith('/api/chat')) posted.push(JSON.parse(init.body).content);
      if (path.endsWith('/judge')) return judge(JSON.parse(init.body));
      return json(path.startsWith('/api/voice')
        ? {url: '/ws/talk/trial', setup: {setup: {systemInstruction: {parts: [{text: page.text}]}}}, judge: Boolean(judge)}
        : {messages: [...messages], has_more: false});
    },
    openSocket: () => {
      const v = voice ? (typeof voice === 'function' ? voice() : voice) : null;
      if (v) voices.push(v);
      const ws = {sent: [], voice: v, send: (frame) => {
        ws.sent.push(frame);
        if (frame.includes('result-text')) results.push(frame);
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
  // The current socket's service frames due at the clock's time, to the page.
  const deliver = () => {
    if (!socket?.voice) return;
    for (const frame of socket.voice.poll(clock.t)) socket.onmessage({data: JSON.stringify(frame)});
  };
  return {
    clock, context, played, shown, results, sockets, voices, client, store, page, messages,
    pcm: (level) => context.talkFloatToPcm16Base64(chunk(level)),
    audio: (data) => ({modelTurn: {parts: [{inlineData: {data}}]}}),
    serve: (content) => socket.onmessage({data: JSON.stringify({serverContent: content})}),
    emit: (frame) => socket.onmessage({data: JSON.stringify(frame)}),
    deliver,
    hear: (level, chunks) => {
      for (let i = 0; i < chunks; i++) {
        clock.t += 100;
        onChunk(chunk(level), 16000);
      }
    },
    // Tone chunks, which the fake voice hears as words where `hear`'s square wave reads as noise.
    hearTone: (level, chunks) => {
      for (let i = 0; i < chunks; i++) {
        clock.t += 100;
        onChunk(tone(level), 16000);
      }
    },
    // One chunk recorded at `recordedAt`, taken with the clock moved to it.
    hearAt: (level, recordedAt, make = chunk) => {
      clock.t = recordedAt;
      onChunk(make(level), 16000, recordedAt);
    },
    // Blocks recorded from `recordedAt` on that are taken now, as after a busy spell.
    late: (level, chunks, recordedAt) => {
      for (let i = 1; i <= chunks; i++) onChunk(chunk(level), 16000, recordedAt + i * 100);
    },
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
    },
  };
}

test('a ready socket with nothing sent for 40 s gets one silent frame, outside the person\'s speech only', async () => {
  const rig = trialRig();
  const silence = JSON.stringify({realtimeInput: {audio: {
    data: Buffer.alloc(3200).toString('base64'), mimeType: 'audio/pcm;rate=16000'}}});
  const silences = () => rig.sockets.flatMap((ws) => ws.sent).filter((frame) => frame === silence).length;
  const pass = async (ms) => {
    rig.clock.t += ms;
    await rig.tick();
  };
  await rig.client.start();
  await settle();
  await pass(100000);
  assert.equal(silences(), 0, 'none before the setup');
  rig.emit({setupComplete: {}});
  await pass(39999);
  assert.equal(silences(), 0);
  await pass(1);
  await pass(100);
  assert.equal(silences(), 1);
  await pass(39900);
  assert.equal(silences(), 2, 'one every 40 s');
  rig.hear(0.002, 10);
  rig.hear(0.2, 5);
  await pass(100000);
  assert.equal(silences(), 2, 'none between the start and the end mark');
  rig.hear(0.002, 5);
  assert.equal(countMark(rig, 'activityEnd'), 1);
  await pass(39000);
  assert.equal(silences(), 2, 'the speech put the next one off');
  await pass(1000);
  assert.equal(silences(), 3);
  rig.sockets[0].onclose({reason: 'the connection dropped'});
  await settle();
  await pass(100000);
  assert.equal(silences(), 3, 'none after the socket closed');
  rig.emit({setupComplete: {}});
  await pass(40000);
  assert.equal(silences(), 4, 'the next socket gets its own');
  rig.client.stop();
  await pass(100000);
  assert.equal(silences(), 4, 'none with Talk off');
});

for (const gap of [600, 800, 1000]) {
  test(`a noise ${gap} ms after the words keeps the whole held answer`, async () => {
    const rig = trialRig();
    await rig.start();
    const first = rig.pcm(0.1);
    const middle = rig.pcm(0.2);
    const last = rig.pcm(0.3);
    // A quiet room, then the words: loud, then quiet until the end mark at t=2500.
    rig.hear(0.002, 10);
    rig.hear(0.2, 10);
    rig.hear(0.002, 5);
    // At one gap the words' transcription arrives late, while the noise goes on.
    const transcribe = () => rig.serve({inputTranscription: {text: 'question'}});
    if (gap !== 600) transcribe();
    // The answer's first frames are held.
    rig.serve(rig.audio(first));
    rig.serve(rig.audio(middle));
    // A 0.3 s noise `gap` ms after the words' last loud chunk (t=2000): the service says nothing about it.
    while (rig.clock.t + 100 <= 2000 + gap) rig.hear(0.002, 1);
    rig.hear(0.2, 3);
    if (gap === 600) transcribe();
    rig.hear(0.002, 5);
    // The rest of the same answer arrives.
    rig.serve(rig.audio(last));
    rig.serve({outputTranscription: {text: 'whole answer'}});
    rig.serve({turnComplete: true});
    rig.hear(0.002, 20);
    await rig.tick();
    assert.deepEqual(rig.played, [first, middle, last], `gap ${gap}`);
    assert.deepEqual(rig.shown, ['You: question', 'Talk: whole answer'], `gap ${gap}`);
  });
}

for (const verdict of ['transcription', 'late-interrupted']) {
  test(`words after a pause drop the held answer, verdict by ${verdict}`, async () => {
    const rig = trialRig();
    await rig.start();
    rig.hear(0.002, 10);
    rig.hear(0.2, 10);
    rig.hear(0.002, 5);
    rig.serve({inputTranscription: {text: 'question '}});
    rig.serve(rig.audio(rig.pcm(0.1)));
    rig.serve({outputTranscription: {text: 'old '}});
    rig.serve(rig.audio(rig.pcm(0.2)));
    // The person goes on: a second activity during the hold, ended before its verdict arrives.
    rig.hear(0.2, 5);
    rig.hear(0.002, 6);
    if (verdict === 'transcription') rig.serve({inputTranscription: {text: 'more '}});
    else rig.serve({interrupted: true});
    const neu = rig.pcm(0.3);
    rig.serve(rig.audio(neu));
    rig.serve({outputTranscription: {text: 'new'}});
    rig.serve({turnComplete: true});
    rig.hear(0.002, 20);
    await rig.tick();
    assert.deepEqual(rig.played, [neu], verdict);
    assert.ok(!rig.shown.some((line) => line.includes('old')), verdict);
  });
}

test('words after a pause that reach a busy page late wait for the verdict before the hold ends', async () => {
  const rig = trialRig();
  await rig.start();
  rig.hear(0.002, 10);
  rig.hear(0.2, 10);
  rig.hear(0.002, 5);
  rig.serve(rig.audio(rig.pcm(0.1)));
  // The page is busy while the person goes on: its blocks arrive in a burst, long after they were recorded, and the
  // hold has passed by recording time before the service can judge the words.
  let recordedAt = rig.clock.t;
  rig.clock.t += 4000;
  rig.late(0.2, 5, recordedAt);
  rig.late(0.002, 20, recordedAt + 500);
  await rig.tick();
  rig.serve({interrupted: true});
  const neu = rig.pcm(0.3);
  rig.serve(rig.audio(neu));
  rig.serve({turnComplete: true});
  rig.hear(0.002, 20);
  await rig.tick();
  assert.deepEqual(rig.played, [neu]);
});

test('a noise after the hold, before a slow answer arrives, keeps the whole answer', async () => {
  const rig = trialRig();
  await rig.start();
  rig.hear(0.002, 10);
  rig.hear(0.2, 10);
  // The hold passes with nothing from the service, then a noise covers the answer's first frames.
  rig.hear(0.002, 16);
  rig.hear(0.2, 3);
  const first = rig.pcm(0.1);
  rig.serve(rig.audio(first));
  rig.hear(0.002, 5);
  const last = rig.pcm(0.2);
  rig.serve(rig.audio(last));
  rig.serve({turnComplete: true});
  rig.hear(0.002, 20);
  await rig.tick();
  assert.deepEqual(rig.played, [first, last]);
});

// How many of the page's sent frames carry the mark, over every socket so far.
const countMark = (rig, mark) => rig.sockets.reduce((n, ws) => n + ws.sent.filter((frame) => frame.includes(mark)).length, 0);
const hasLine = (rig, prefix) => rig.shown.some((line) => line.startsWith(prefix));

// Feeds `ms` of a level in blocks of `size` samples at 16 kHz, each taken as it is recorded. 341 samples are the
// worklet's block of 1024 at 48 kHz, 1365 the script capture's 4096.
function hearBlocks(rig, level, ms, size, make = chunk) {
  const block = make(level).subarray(0, size);
  for (let at = 0; at < ms; at += size / 16) rig.hearAt(level, rig.clock.t + size / 16, () => block);
}

test('a sentence with a pause of 1.1 s gets one answer, after its end', async () => {
  const rig = trialRig();
  await rig.start();
  hearBlocks(rig, 0.002, 1000, 341);
  hearBlocks(rig, 0.2, 1000, 341);
  hearBlocks(rig, 0.002, 600, 341);
  assert.equal(countMark(rig, 'activityEnd'), 1);
  rig.serve({inputTranscription: {text: 'first half'}});
  rig.serve(rig.audio(rig.pcm(0.1)));
  rig.serve({outputTranscription: {text: 'early.'}});
  rig.serve({turnComplete: true});
  hearBlocks(rig, 0.002, 500, 341);
  await rig.tick();
  assert.deepEqual(rig.played, [], 'nothing sounds before the pause ends');
  hearBlocks(rig, 0.2, 1000, 341);
  hearBlocks(rig, 0.002, 600, 341);
  rig.serve({inputTranscription: {text: 'second half'}});
  const answer = rig.pcm(0.3);
  rig.serve(rig.audio(answer));
  rig.serve({outputTranscription: {text: 'whole.'}});
  rig.serve({turnComplete: true});
  hearBlocks(rig, 0.002, 1000, 341);
  await rig.tick();
  assert.deepEqual(rig.played, [answer]);
});

for (const [place, noise, worklet, least, most] of [
  ['a quiet place', 0.001, true, 1200, 1250],
  ['noise above the limit', 0.004, true, 1380, 1430],
  ['a page without the audio worklet', 0.001, false, 1380, 1500],
]) {
  test(`in ${place} the answer waits ${least} to ${most} ms of quiet`, async () => {
    const rig = trialRig();
    await rig.start();
    const feed = (level, ms) => (worklet ? hearBlocks(rig, level, ms, 341) : rig.hear(level, ms / 100));
    feed(noise, 1500);
    feed(0.2, 1000);
    const lastLoud = rig.clock.t;
    feed(noise, 600);
    rig.serve({inputTranscription: {text: 'question'}});
    rig.serve(rig.audio(rig.pcm(0.1)));
    rig.serve({turnComplete: true});
    while (!rig.played.length && rig.clock.t < lastLoud + 2000) feed(noise, worklet ? 20 : 100);
    const waited = rig.clock.t - lastLoud;
    assert.ok(waited >= least && waited <= most, `${waited} ms`);
  });
}

for (const size of [341, 1365]) {
  test(`a connection lost during long speech loses none of it (blocks of ${size} samples)`, async () => {
    const rig = trialRig();
    await rig.start();
    // Skip expensive sample-by-sample base64 encoding inside the VM so 42 s of audio runs well under 0.1 s.
    rig.context.talkFloatToPcm16Base64 = (samples) => Buffer.alloc(samples.length * 2).toString('base64');
    hearBlocks(rig, 0.002, 1000, size);
    hearBlocks(rig, 0.2, 1000, size, tone);
    rig.sockets[0].onclose({reason: 'the connection dropped'});
    await settle();
    // Short dips keep the detector from taking the unbroken tone for noise.
    for (let second = 0; second < 40; second += 2) {
      hearBlocks(rig, 0.2, 1900, size, tone);
      hearBlocks(rig, 0.002, 100, size);
    }
    rig.emit({setupComplete: {}});
    const bytes = rig.sockets[1].sent.map((frame) => JSON.parse(frame).realtimeInput?.audio?.data)
      .filter(Boolean).reduce((total, data) => total + Buffer.from(data, 'base64').length, 0);
    assert.ok(bytes / 32 >= 41000, `${bytes / 32} ms of audio went to the new socket`);
  });
}

for (const firstMs of [30, 130, 400]) {
  test(`speech after a pause inside a sentence is held for the first message (${firstMs} ms) and heard whole`, async () => {
    const voice = createTalkVoice({firstMs});
    const rig = trialRig([], {voice});
    await rig.start();
    // A quiet room, then the first half as words: loud tone, then quiet until the end mark.
    rig.hear(0.002, 10);
    rig.hearTone(0.2, 10);
    rig.hear(0.002, 4);
    rig.hearAt(0.002, 2500);
    // The person goes on 10 ms after the end mark: on the base commit this start reaches the service inside the
    // window where it loses it, and the second half is never heard.
    rig.hearAt(0.2, 2510, tone);
    rig.hearTone(0.2, 3);
    rig.hear(0.002, 5);
    // The service's first message about the first half arrives inside the hold; the second half goes whole.
    rig.deliver();
    rig.clock.t += 2500;
    rig.deliver();
    rig.clock.t += 2500;
    rig.deliver();
    assert.equal(voice.utterances, 2, 'both halves answered');
    assert.equal(countMark(rig, 'activityStart'), 2);
    assert.equal(countMark(rig, 'activityEnd'), 2);
    assert.ok(hasLine(rig, 'You: part1 part2'), JSON.stringify(rig.shown));
  });
}

test('speech after a sound without words is released by the 1 s limit, whole', async () => {
  const voice = createTalkVoice({firstMs: 100});
  const rig = trialRig([], {voice});
  await rig.start();
  rig.hear(0.002, 10);
  // The first sound is a noise burst: the service answers nothing about it, so no first message ever comes.
  rig.hear(0.2, 10);
  rig.hear(0.002, 4);
  rig.hearAt(0.002, 2500);
  rig.hearAt(0.2, 2510, tone);
  rig.hearTone(0.2, 3);
  rig.hear(0.002, 5);
  // Before the limit the second half is still held: only the noise's own start and end reached the service.
  assert.equal(countMark(rig, 'activityStart'), 1);
  assert.equal(countMark(rig, 'activityEnd'), 1);
  // At 1 s the tick releases it whole; its own end mark arms the next wait.
  rig.clock.t = 3500;
  await rig.tick();
  assert.equal(countMark(rig, 'activityStart'), 2);
  assert.equal(countMark(rig, 'activityEnd'), 2);
  rig.clock.t += 2000;
  rig.deliver();
  rig.clock.t += 2000;
  rig.deliver();
  assert.equal(voice.utterances, 1, 'only the words are answered');
  assert.ok(hasLine(rig, 'You: part1'), JSON.stringify(rig.shown));
});

test('a second half that ends while still held waits again for its own first message', async () => {
  const voice = createTalkVoice({firstMs: 400});
  const rig = trialRig([], {voice});
  await rig.start();
  rig.hear(0.002, 10);
  rig.hearTone(0.2, 10);
  rig.hear(0.002, 4);
  rig.hearAt(0.002, 2500);
  // The whole second half fits inside the first hold: it ends at t=3210, before the first message is delivered.
  rig.hearAt(0.2, 2510, tone);
  rig.hearTone(0.2, 2);
  rig.hear(0.002, 5);
  rig.clock.t = 3310;
  rig.deliver();
  // The flush ends the second half, which arms its own wait; a third half inside it is held the same way.
  rig.hearAt(0.2, 3320, tone);
  rig.hearTone(0.2, 2);
  rig.hear(0.002, 5);
  assert.equal(countMark(rig, 'activityStart'), 2, 'the third half is held');
  rig.clock.t = 4300;
  rig.deliver();
  assert.equal(countMark(rig, 'activityStart'), 3, 'released by the second half’s first message');
  rig.clock.t = 5500;
  rig.deliver();
  rig.clock.t = 6500;
  rig.deliver();
  assert.equal(voice.utterances, 3, 'every half answered once');
  assert.equal(countMark(rig, 'activityEnd'), 3);
});

test('a socket that drops while speech is held sends it again whole and once', async () => {
  const voices = [];
  const rig = trialRig([], {voice: () => {
    const v = createTalkVoice({firstMs: 400});
    voices.push(v);
    return v;
  }});
  await rig.start();
  rig.hear(0.002, 10);
  rig.hearTone(0.2, 10);
  rig.hear(0.002, 4);
  rig.hearAt(0.002, 2500);
  rig.hearAt(0.2, 2510, tone);
  rig.hearTone(0.2, 2);
  // The socket drops while the second half is still held: none of it reached the dead service.
  rig.sockets[0].onclose({reason: 'the connection dropped'});
  await settle();
  const ws2 = rig.sockets[1];
  ws2.onopen();
  rig.clock.t += 25;
  rig.deliver();
  // The held speech went to the new socket from its start, once.
  const starts = ws2.sent.filter((frame) => frame.includes('activityStart')).length;
  assert.equal(starts, 1, 'one start mark on the new socket');
  assert.equal(voices[0].taken.filter((frame) => frame.realtimeInput?.activityStart).length, 1,
    'the dead socket never saw the held start');
  // The person finishes the second half on the new socket; its end mark arms the wait there too.
  rig.hear(0.002, 5);
  rig.clock.t += 600;
  rig.deliver();
  rig.clock.t += 800;
  rig.deliver();
  assert.equal(countMark(rig, 'activityEnd'), 2);
  assert.equal(voices[1].utterances, 1, 'the resent speech is answered on the new socket');
});

test('speech held while the front is cut off waits for the new turn’s first message, not the old turn’s end', async () => {
  const voice = createTalkVoice({firstMs: 100});
  const rig = trialRig([], {voice});
  await rig.start();
  rig.hear(0.002, 10);
  rig.hearTone(0.2, 10);
  rig.hear(0.002, 4);
  rig.hearAt(0.002, 2500);
  // The first message about the first half arrives at t=2600; its answer starts streaming at t=2700.
  rig.clock.t = 2600;
  rig.deliver();
  rig.clock.t = 2700;
  rig.deliver();
  // The person speaks over the front: the second half ends and is held; a third half starts inside the hold.
  rig.hearTone(0.2, 3);
  rig.hear(0.002, 5);
  rig.hearAt(0.2, 3510, tone);
  rig.hearAt(0.2, 3520, tone);
  // At t=3550 the old turn's interrupted and turnComplete are due; the second half's first message is not, so
  // the held third half must not be sent on them.
  rig.clock.t = 3550;
  rig.deliver();
  assert.equal(countMark(rig, 'activityStart'), 2, 'the held start is not sent on the old turn’s end');
  // The third half ends inside the hold too; the second half's first message releases it whole.
  rig.hear(0.002, 5);
  rig.clock.t = 4100;
  rig.deliver();
  assert.equal(countMark(rig, 'activityStart'), 3, 'released by the second half’s first message');
  rig.clock.t = 5600;
  rig.deliver();
  rig.clock.t = 6600;
  rig.deliver();
  assert.equal(voice.utterances, 3, 'every half answered once');
});

test('a talk reopened while a send is on its way sends each line once', async () => {
  const context = load();
  const store = storage();
  const posts = new Map();
  const releases = [];
  const client = () => context.createTalkTrialClient({
    storage: store,
    fetchFn: (path, init) => {
      if (!path.startsWith('/api/chat')) return Promise.resolve(json({url: '/ws', setup: {}}));
      const body = JSON.parse(init.body);
      posts.set(body.request_id, body.content);
      return new Promise((resolve) => releases.push(() => resolve(json({}))));
    },
    openSocket: () => ({close() {}, send() {}}),
    relayUrl: (path) => path,
    mic: {start: async () => {}, stop: () => {}},
    playback: {play: () => {}, stop: () => {}},
    now: () => 0,
    sleep: async () => {},
    random: Math.random,
    report: (error) => { throw error; },
    ui: {showState: () => {}, line: () => {}, notice: () => {}, looked: () => {}},
    ended: () => {},
  }, 's');
  const sendAll = async () => {
    while (releases.length) {
      releases.shift()();
      await settle();
    }
  };
  store.setItem('charliebot-talk-trial-outbox-s',
    JSON.stringify({lines: ['User: queued'], batch: {requestId: 'first', content: 'User: in flight'}}));
  const closed = client();
  await closed.start();
  closed.stop();
  const reopened = client();
  await reopened.start();
  await sendAll();
  reopened.stop();
  await sendAll();
  assert.deepEqual([...posts.values()], ['User: in flight', 'User: queued']);
});

test('a late response from a closed talk cannot restore its queue or replace the newest line', async () => {
  const {context, deps} = outboxHarness();
  const releases = [];
  deps.fetchFn = () => new Promise((resolve) => releases.push(() => resolve(json({}))));
  const sent = [];
  deps.onSent = (id) => sent.push(id);
  const first = context.createTalkOutbox(deps, 's');
  first.add('User', 'first');
  const pending = first.flush();
  first.add('User', 'queued');
  const closing = first.close();
  const reopened = context.createTalkOutbox(deps, 's');
  const draining = reopened.close();
  releases[1]();
  await settle();
  releases[2]();
  await draining;
  releases[0]();
  await Promise.all([pending, closing]);
  assert.equal(sent.length, 2);
  assert.deepEqual(JSON.parse(deps.storage.getItem('charliebot-talk-trial-outbox-s')).lines, []);
});

// An assistant message a `result` marked carries `answer`: the text of the result that ended its answer. The back marks
// it for the front to speak.
const answered = (content, index) => ({role: 'assistant', content: `TELL: ${content}`, event_index: index,
  answer: `TELL: ${content}`});
const assistant = (content, index) => ({role: 'assistant', content, event_index: index});
const separator = (index) => ({role: 'separator', event_index: index});
const said = (index, words, received) => ({role: 'user', input_mode: 'talk', content: words, event_index: index,
  request_id: 'own', ...(received === undefined ? {} : {received_index: received})});
const news = (index) => ({role: 'agent_message', content: 'Waiting on the user: a parcel', event_index: index});

// The texts a browser would tell now, in order.
function tellAll(replies) {
  const texts = [];
  for (let next = replies.next(); next; next = replies.next()) {
    texts.push(next.text);
    replies.told(next.index);
  }
  return texts;
}

for (const [name, turns, expected] of [
  ['a turn that took both his line and a message of the server counts as his',
    [news(1), answered('old news', 2), separator(3), news(4), {...assistant('', 5), tools: [{name: 'Bash'}]},
      said(6, 'User: water the fern', 7), answered('both', 8), separator(9)], ['both', 'old news']],
  ['a line that waits for the next turn leaves the running turn\'s text news',
    [news(1), {...assistant('', 2), tools: [{name: 'Bash'}]}, said(3, 'User: water the fern'), answered('news', 4),
      separator(5), answered('fern answer', 6), separator(7)], ['fern answer', 'news']],
  ['each marked part of a running turn goes by the inputs it took',
    [news(1), answered('news', 2), said(3, 'User: water the fern', 4), answered('fern answer', 5), separator(6)],
    ['fern answer', 'news']],
  ['the voice\'s own words are no line of his',
    [news(1), answered('old news', 2), separator(3), said(4, 'Voice: sure'), answered('newer', 5), separator(6),
      said(7, 'User: thanks'), answered('welcome', 8), separator(9)], ['welcome', 'old news', 'newer']],
]) {
  test(name, async () => {
    const context = load();
    const store = storage();
    // This browser sent the newest line, so nothing counts as told elsewhere.
    store.setItem('charliebot-talk-trial-line-s', 'own');
    const replies = context.createTalkReplies({fetchFn: async () => json({messages: turns, has_more: false}), storage: store},
      's');
    await replies.poll();
    assert.deepEqual(tellAll(replies), expected);
  });
}

// The front's turn as the service sends it: its words in `parts` beside its audio, then the turn's end. `audio` false
// sends a transcript with no audio, `words` empty sends audio with no transcript.
function frontTurn(rig, parts, {audio = true} = {}) {
  if (audio) rig.serve(rig.audio(rig.pcm(0.1)));
  for (const text of parts) rig.serve({outputTranscription: {text}});
  rig.serve({turnComplete: true});
}

const heardFromHim = async (rig) => {
  rig.hear(0.002, 10);
  rig.hear(0.2, 10);
  rig.hear(0.002, 15);
  rig.serve({inputTranscription: {text: 'his words'}});
};

test('a turn of the front that says it skips, or acts out a direction, is not played, shown or posted', async () => {
  const forms = ['闭麦。', '略过。', '略过 ---', '（略过）', '«略过»', '*(静音)*', '（没有说话）', '（保持安静）', '……（保持安静，等他把话说完）',
    '\u200b\u200b', '略过 --- The user is speaking to someone else', '略過。'];
  // One talk takes every form in turn; simulated speech costs the most here, so he speaks only around them.
  const posted = [];
  const rig = trialRig([], {posted});
  await rig.start();
  const turns = forms.flatMap((form) => [[form], [...form]]);
  await heardFromHim(rig);
  for (const parts of turns) {
    frontTurn(rig, parts);
    assert.equal(rig.played.length, 0, parts.join(''));
  }
  frontTurn(rig, ['好的。'], {audio: false});
  assert.deepEqual(rig.shown, ['You: his words'], 'no line of a dropped turn');
  // Speech right after the dropped turn is answered.
  await heardFromHim(rig);
  frontTurn(rig, ['好的。']);
  assert.equal(rig.played.length, 1);
  assert.equal(rig.shown.at(-1), 'Talk: 好的。');
  rig.client.stop();
  await settle();
  // Both of his lines are posted, and of the front only the answer.
  const lines = posted.join('\n').split('\n');
  assert.equal(lines.filter((line) => line === 'User: his words').length, 2);
  assert.deepEqual(lines.filter((line) => line.startsWith('Voice:')), ['Voice: 好的。']);
});

test('an answer that only contains the skip word, or whose transcript is late or missing, is played', async () => {
  const rig = trialRig();
  await rig.start();
  await heardFromHim(rig);
  for (const parts of [['这一步可以略过。'], [...'略微快了一点。']]) {
    const before = rig.played.length;
    frontTurn(rig, parts);
    assert.equal(rig.played.length, before + 1);
    assert.equal(rig.shown.at(-1), `Talk: ${parts.join('')}`);
  }
  const shown = [...rig.shown];
  const played = rig.played.length;
  rig.serve(rig.audio(rig.pcm(0.1)));
  rig.hear(0.002, 1);
  assert.equal(rig.played.length, played, 'held for its transcript');
  rig.hear(0.002, 2);
  assert.equal(rig.played.length, played + 1, 'no longer than 300 ms');
  // A transcript that then says to skip silences it and leaves no line.
  rig.serve({outputTranscription: {text: '略过'}});
  rig.serve({turnComplete: true});
  assert.deepEqual(rig.shown, shown);
});


// A talk in which he has spoken once and the front has answered. `pass` lets quiet time go by in ticks of 0.5 s, `say`
// is a line of his with the front's answer, `back` adds a finished turn of the back, `told` lists what the page handed
// the front, and `sound` serves the front's turn for it.
async function talkRig(messages = [], options = {}) {
  const rig = trialRig(messages, {page: {text: 'rules'}, ...options});
  await rig.start();
  rig.pass = async (ms) => {
    for (let left = ms; left > 0; left -= 500) {
      rig.hearAt(0.002, rig.clock.t + 500);
      await rig.tick();
    }
  };
  // Advances quiet time in one step when no intermediate tick matters (the idle silence frame fires every 40 s, so
  // keep each step below that when silence frames are checked).
  rig.skip = async (ms) => {
    rig.hearAt(0.002, rig.clock.t + ms);
    await rig.tick();
  };
  rig.sound = () => frontTurn(rig, ['said.']);
  rig.say = async (words, answer = 'sure.') => {
    rig.hear(0.2, 6);
    rig.hear(0.002, 6);
    rig.serve({inputTranscription: {text: words}});
    frontTurn(rig, [answer]);
    // The answer is held until the quiet after his line has lasted.
    await rig.skip(1000);
  };
  rig.back = (text, {minutesAgo = 0, asked} = {}) => {
    const add = (message) => messages.push({...message, event_index: messages.length + 1,
      timestamp: new Date(Date.now() - minutesAgo * 60000 + messages.length).toISOString()});
    if (asked) add({role: 'user', input_mode: 'talk', content: `User: ${asked}`, request_id: 'asked'});
    add({role: 'assistant', content: text, answer: text});
    add({role: 'separator'});
  };
  const frames = () => rig.sockets.flatMap((ws) => ws.sent).map((frame) => JSON.parse(frame).realtimeInput?.text);
  rig.told = () => frames().filter((text) => text?.startsWith('[回音]')).map((text) => text.slice(4));
  rig.openings = () => frames().filter((text) => text === '[开场]').length;
  await rig.pass(500);
  // The opening's turn is over.
  rig.serve({turnComplete: true});
  rig.hear(0.002, 10);
  return rig;
}

test('a changed page of facts goes to the service once while the front speaks, and an unchanged one sends nothing',
  async () => {
    const page = {text: 'rules\n\nfacts one\n\n【最近的对话】\nUser: hello'};
    const rig = await talkRig([], {page});
    const updates = () => rig.sockets[0].sent.map((frame) => JSON.parse(frame).contextUpdate).filter(Boolean)
      .map((update) => update.systemInstruction.parts[0].text);
    await rig.say('how is the kiln');
    // 10 s of the front's sound as PCM16 bytes: encoding it sample by sample in the page's context costs over 0.1 s.
    const long = Buffer.from(new Int16Array(240000).fill(1638).buffer).toString('base64');
    rig.serve({...rig.audio(long), outputTranscription: {text: 'the kiln'}});
    const played = rig.played.length;
    await rig.pass(4000);
    assert.deepEqual(updates(), []);
    // Newer talk lines alone change nothing: the socket keeps the recent talk its setup carried.
    page.text = 'rules\n\nfacts one\n\n【最近的对话】\nUser: hello\nUser: how is the kiln';
    await rig.pass(4000);
    assert.deepEqual(updates(), []);
    page.text = 'rules\n\nfacts two\n\n【最近的对话】\nUser: how is the kiln';
    await rig.pass(8000);
    assert.deepEqual(updates(), ['rules\n\nfacts two\n\n【最近的对话】\nUser: hello']);
    assert.equal(rig.played.length, played);
    frontTurn(rig, ['is hot.']);
    assert.equal(rig.played.length, played + 1, 'its sound goes on');
  });

test('an unmarked text is never handed to the front; a marked one once, and not again after he talks over it, reloads'
  + ' or opens the next talk', async () => {
  const messages = [];
  const store = storage();
  const rig = await talkRig(messages, {store});
  rig.back('The glaze is picked.');
  rig.back('TELL: The kiln is hot.');
  await rig.pass(10000);
  assert.deepEqual(rig.told(), [], 'not before he has said anything');
  await rig.say('hello');
  await rig.pass(2000);
  assert.deepEqual(rig.told(), [], 'news waits for four seconds of quiet');
  await rig.pass(3000);
  assert.deepEqual(rig.told(), ['The kiln is hot.']);
  rig.serve({...rig.audio(rig.pcm(0.1)), outputTranscription: {text: 'the kiln'}});
  rig.hear(0.2, 6);
  rig.serve({interrupted: true});
  rig.serve({turnComplete: true});
  rig.hear(0.002, 6);
  await rig.say('stop');
  await rig.pass(20000);
  assert.equal(rig.told().length, 1);
  rig.client.stop();
  await settle();
  const next = await talkRig(messages, {store});
  await next.say('hello');
  await next.pass(20000);
  assert.deepEqual(next.told(), []);
});

for (const cause of ['the socket drops', 'the service times out', 'a noise and his words take its place', 'the front ends it without a word']) {
  test(`a text whose sound never began is handed over again when ${cause}`, async () => {
    const rig = await talkRig();
    await rig.say('hello');
    rig.back('TELL: The kiln is hot.');
    await rig.pass(6000);
    assert.equal(rig.told().length, 1);
    if (cause === 'the socket drops') {
      rig.sockets[0].onclose({reason: 'the connection dropped'});
      await settle();
      rig.emit({setupComplete: {}});
    } else if (cause === 'the service times out') {
      await rig.pass(7000);
    } else if (cause === 'the front ends it without a word') {
      rig.serve({turnComplete: true});
      await rig.pass(20000);
      assert.equal(rig.told().length, 1, 'not again before he says something');
      await rig.say('well');
    } else {
      rig.hear(0.2, 6);
      rig.hear(0.002, 6);
      rig.serve({interrupted: true});
      await rig.say('wait');
    }
    await rig.pass(6000);
    assert.equal(rig.told().length, 2);
    rig.sound();
    await rig.pass(20000);
    assert.equal(rig.told().length, 2);
  });
}

test('the newest answer to him goes first and soon, a later text on one thing replaces the earlier, and an old one'
  + ' stays unsaid', async () => {
  const rig = await talkRig();
  await rig.say('hello');
  rig.back('TELL: A parcel came.');
  rig.back('TELL(kiln): The kiln is warming.');
  rig.back('TELL(kiln)：The kiln is hot.');
  rig.back('TELL: The fern is watered.', {asked: 'the fern?'});
  rig.back('TELL: The door is shut.', {asked: 'the door?'});
  rig.back('TELL: An old answer.', {asked: 'the gate?', minutesAgo: 11});
  rig.back('TELL: Older news.', {minutesAgo: 13 * 60});
  await rig.pass(2000);
  assert.deepEqual(rig.told(), ['The door is shut.']);
  for (let i = 0; i < 4; i++) {
    rig.sound();
    await rig.pass(6000);
  }
  assert.deepEqual(rig.told(), ['The door is shut.', 'The fern is watered.', 'A parcel came.', 'The kiln is hot.']);
});

test('a marked text is not told as written once a newer fact names its thing, he stopped the front or it aged', async () => {
  const rig = await talkRig();
  await rig.say('hello');
  rig.back('TELL(kiln): The kiln is warming.');
  rig.back('The kiln is cold again.');
  await rig.pass(8000);
  assert.deepEqual(rig.told(), [], 'a newer unmarked fact on its thing takes its place');
  // The fern's text arrives in the quiet after his words, and he stops the front before that quiet is long enough.
  await rig.say('well');
  rig.back('TELL(fern): The fern is dry.');
  await rig.pass(1200);
  await rig.say('stop', '闭麦。');
  await rig.pass(20000);
  assert.deepEqual(rig.told(), [], 'he stopped the front');
  rig.back('TELL(door): The door is shut.', {minutesAgo: 11});
  await rig.pass(8000);
  assert.deepEqual(rig.told(), [], 'older than ten minutes');
  rig.back('TELL(gate): The gate is open.');
  await rig.pass(8000);
  assert.deepEqual(rig.told(), ['The gate is open.']);
});

test('a marked text the front skips counts as told, and one that waits when he ends the talk stays unsaid', async () => {
  const messages = [];
  const store = storage();
  const rig = await talkRig(messages, {store});
  await rig.say('hello');
  rig.back('TELL: The kiln is hot.');
  await rig.pass(6000);
  frontTurn(rig, ['略过']);
  await rig.say('well');
  await rig.pass(10000);
  assert.equal(rig.told().length, 1);
  rig.back('TELL: The door is shut.');
  await rig.pass(1200);
  rig.client.stop();
  await settle();
  const next = await talkRig(messages, {store});
  await next.say('hello');
  await next.pass(10000);
  assert.deepEqual(next.told(), []);
});

// 90 s of lines to a passenger, each of which the front skips, with pauses shorter than the quiet that news waits for.
// Each line spans ~30 s (a brief dip resets `loudSince` before jumping to the end of the utterance), so 3 lines span 90 s.
async function sideTalk(rig) {
  for (let i = 0; i < 3; i++) {
    rig.hear(0.2, 1);
    rig.hearAt(0.002, rig.clock.t + 300);
    rig.hearAt(0.2, rig.clock.t + 29000);
    rig.hearAt(0.002, rig.clock.t + 500);
    rig.serve({inputTranscription: {text: 'shall we stop for lunch'}});
    frontTurn(rig, ['略过']);
    await rig.skip(1000);
  }
}

test('a result that came during 90 s of side talk is told after it, once, after the quiet that news waits for', async () => {
  const rig = await talkRig();
  await rig.say('how is the kiln');
  await rig.say('mind the step', '略过');
  // An answer to him, which goes soon after his own lines, and 90 s old by now.
  rig.back('TELL(kiln): The kiln is hot.', {asked: 'the kiln?', minutesAgo: 1.5});
  await rig.skip(1200);
  assert.deepEqual(rig.told(), [], 'not sooner than other news after words to a passenger');
  await sideTalk(rig);
  assert.deepEqual(rig.told(), []);
  await rig.skip(5000);
  rig.sound();
  await rig.skip(20000);
  assert.deepEqual(rig.told(), ['The kiln is hot.']);
});

test('an answer to him goes after the short quiet again once the front has replied to later words of his', async () => {
  const rig = await talkRig();
  await rig.say('mind the step', '略过');
  await rig.say('how is the kiln');
  rig.back('TELL(kiln): The kiln is hot.', {asked: 'the kiln?'});
  await rig.skip(1200);
  await rig.skip(1000);
  assert.deepEqual(rig.told(), ['The kiln is hot.']);
});

test('a result that waited at a stop stays unsaid through later talk', async () => {
  const rig = await talkRig();
  await rig.say('hello');
  rig.back('TELL(kiln): The kiln is hot.');
  await rig.skip(1200);
  await rig.say('enough', '闭麦');
  await sideTalk(rig);
  await rig.say('well');
  await rig.skip(10000);
  assert.deepEqual(rig.told(), []);
});

// The end of the stop's turn is held while he speaks on, or has not arrived yet. One test each keeps both quick.
for (const [closed, when] of [[true, 'is held'], [false, 'has not arrived']]) {
  test(`a stop counts when he speaks on while its turn's end ${when}`, async () => {
    const rig = await talkRig();
    await rig.say('hello');
    rig.back('TELL(kiln): The kiln is hot.');
    await rig.skip(1200);
    rig.hear(0.2, 6);
    rig.hear(0.002, 7);
    rig.serve({inputTranscription: {text: 'enough'}});
    rig.serve({outputTranscription: {text: '闭麦'}});
    if (closed) rig.serve({turnComplete: true});
    rig.hear(0.2, 6);
    if (!closed) {
      rig.serve({interrupted: true});
      rig.serve({turnComplete: true});
    }
    rig.hear(0.002, 7);
    rig.serve({inputTranscription: {text: 'shall we eat'}});
    frontTurn(rig, ['略过']);
    await rig.skip(20000);
    assert.deepEqual(rig.told(), []);
  });
}

test('a result that a later text overtook during side talk is told only in its newer state', async () => {
  const rig = await talkRig();
  await rig.say('hello');
  rig.back('TELL(kiln): The kiln is warming.');
  await rig.skip(1200);
  await rig.say('mind the step', '略过');
  rig.back('TELL(kiln): The kiln is hot.');
  await rig.skip(1000);
  await sideTalk(rig);
  await rig.skip(5000);
  rig.sound();
  await rig.skip(20000);
  assert.deepEqual(rig.told(), ['The kiln is hot.']);
});

test('two results that waited through side talk are told apart, once each', async () => {
  const rig = await talkRig();
  await rig.say('hello');
  await rig.say('mind the step', '略过');
  rig.back('TELL(kiln): The kiln is hot.');
  rig.back('TELL(door): The door is shut.');
  await rig.pass(6000);
  assert.deepEqual(rig.told(), ['The kiln is hot.']);
  rig.sound();
  await rig.pass(2000);
  assert.deepEqual(rig.told(), ['The kiln is hot.'], 'a pause to speak in');
  await rig.pass(6000);
  rig.sound();
  await rig.pass(20000);
  assert.deepEqual(rig.told(), ['The kiln is hot.', 'The door is shut.']);
});

test('the opening note goes once for a new talk, not at a reconnect, in the same talk, or over his speech', async () => {
  const rig = await talkRig();
  assert.equal(rig.openings(), 1);
  rig.sockets[0].onclose({reason: 'the connection dropped'});
  await settle();
  rig.emit({setupComplete: {}});
  await rig.pass(2000);
  assert.equal(rig.openings(), 1);
  const same = await talkRig([], {page: {text: 'rules\n\n【最近的对话】\nVoice: here'}});
  assert.equal(same.openings(), 0);
  // He speaks before the service is ready.
  const speaking = trialRig([], {page: {text: 'rules'}});
  await speaking.client.start();
  await settle();
  speaking.hear(0.002, 10);
  speaking.hear(0.2, 5);
  speaking.emit({setupComplete: {}});
  speaking.hear(0.2, 5);
  assert.ok(!speaking.sockets[0].sent.some((frame) => frame.includes('[开场]')));
});

test('a connection lost for 2 s sounds two falling notes, and its return two rising ones', async () => {
  const rig = await talkRig();
  const played = rig.played.length;
  rig.sockets[0].onclose({reason: 'the connection dropped'});
  await settle();
  await rig.pass(1500);
  assert.equal(rig.played.length, played);
  await rig.pass(2000);
  assert.equal(rig.played.length, played + 1);
  rig.emit({setupComplete: {}});
  assert.equal(rig.played.length, played + 2);
});

test('after old marked texts, a greeting and complaints, nothing old is heard and each line gets one answer', async () => {
  const messages = [];
  const rig = await talkRig(messages);
  rig.back('TELL: The first old text.', {asked: 'the first?', minutesAgo: 6 * 24 * 60});
  rig.back('TELL: The second old text.', {minutesAgo: 6 * 24 * 60});
  await rig.pass(3000);
  const answers = () => rig.shown.filter((line) => line.startsWith('Talk:')).length;
  const before = answers();
  const lines = ['hello', 'why twice', 'I never asked', 'you keep on', 'stop', 'are you listening'];
  for (const words of lines) {
    await rig.say(words);
    await rig.pass(6000);
  }
  assert.deepEqual(rig.told(), []);
  assert.equal(answers() - before, lines.length);
});

// A drop reaches the page while the utterance is still spoken, or after it ended.
async function resultAfterDrop(during) {
  const messages = [separator(1)];
  const rig = trialRig(messages);
  await rig.start();
  rig.hear(0.002, 10);
  // He speaks and is answered.
  rig.hear(0.2, 15);
  rig.hear(0.002, 6);
  rig.serve({inputTranscription: {text: 'hello'}});
  rig.serve(rig.audio(rig.pcm(0.1)));
  rig.serve({turnComplete: true});
  // The page releases the answer after its hold.
  rig.hear(0.002, 20);
  await rig.tick();
  rig.hear(0.2, 15);
  if (during) rig.emit({talkRelay: {dropped: true}});
  rig.hear(0.002, 6);
  if (!during) rig.emit({talkRelay: {dropped: true}});
  messages.push(assistant('TELL: result-text', 2), separator(3));
  // Past the quiet a text waits for, and well inside the 8 s a page waits for an answer that is owed.
  for (let i = 0; i < 4; i++) {
    rig.hear(0.002, 12);
    await rig.tick();
  }
  assert.equal(rig.results.length, 1, `dropped ${during ? 'during' : 'after'} the utterance`);
  rig.client.stop();
}

test('after an utterance dropped while spoken a waiting result is handed over unanswered', () => resultAfterDrop(true));

test('after an utterance dropped at its end a waiting result is handed over unanswered', () => resultAfterDrop(false));

// A talk with a judge that answers `reply(question)`. `passenger()` is an utterance the relay drops, and `driver(words)`
// one that the front hears and answers at once.
function judgedRig(reply, messages = []) {
  const asked = [];
  const posted = [];
  const rig = trialRig(messages, {posted, judge: async (question) => {
    asked.push(question);
    return reply(question, asked.length);
  }});
  const speak = () => {
    rig.hear(0.3, 5);
    rig.hear(0.002, 8);
  };
  const passenger = async () => {
    speak();
    rig.emit({talkRelay: {dropped: true}});
    await rig.tick();
  };
  const driver = async (words) => {
    speak();
    rig.serve({inputTranscription: {text: words}});
    rig.serve(rig.audio(rig.pcm(0.1)));
    rig.serve({outputTranscription: {text: 'an answer.'}});
    rig.serve({turnComplete: true});
    await settle();
  };
  const quiet = async (ms) => {
    for (let at = 0; at < ms; at += 100) {
      rig.hear(0.002, 1);
      await rig.tick();
    }
  };
  const start = async () => {
    await rig.start();
    rig.hear(0.002, 20);
  };
  return {rig, asked, posted, start, passenger, driver, quiet};
}

const verdict = (word) => json({verdict: word});

test('a reply to the passenger judged other makes no sound, and a waiting text is told later', async () => {
  const messages = [];
  const talk = judgedRig(() => verdict('other'), messages);
  await talk.start();
  await talk.passenger();
  messages.push(assistant('TELL: result-text', 2), separator(3));
  await talk.driver('no thanks');
  await talk.quiet(1500);
  assert.equal(talk.rig.played.length, 0);
  assert.equal(talk.asked.length, 1);
  assert.equal(talk.asked[0].words, 'no thanks');
  await talk.quiet(6000);
  assert.equal(talk.rig.results.length, 1, 'the text that waited goes to the front');
  assert.ok(talk.posted.join('\n').includes('User?: no thanks'), talk.posted.join('\n'));
});

async function judgeFallback(reply) {
  const talk = judgedRig(reply);
  await talk.start();
  await talk.passenger();
  await talk.driver('do it');
  // The answer could sound 1.38 s after the last loud sample, 0.8 s of which the utterance's end has passed.
  await talk.quiet(600 + 1000 + 100);
  assert.equal(talk.rig.played.length, 1);
}

test('a judge that fails leads to the answer, at most 1 s late', () => judgeFallback(() => { throw new Error('lost'); }));

test('a judge that answers 429 leads to the answer, at most 1 s late', () => judgeFallback(() => json({error: 'limit'}, 429)));

test('a judge that is late leads to the answer, at most 1 s late', () => judgeFallback(() => new Promise(() => {})));

test('an utterance with no dropped one in the last 20 s makes no call and waits no longer', async () => {
  const talk = judgedRig(() => verdict('other'));
  await talk.start();
  await talk.driver('do it');
  await talk.quiet(700);
  assert.equal(talk.rig.played.length, 1);
  await talk.passenger();
  await talk.quiet(21000);
  await talk.driver('do it again');
  await talk.quiet(700);
  assert.equal(talk.rig.played.length, 2);
  assert.equal(talk.asked.length, 0);
});

test('an early verdict is thrown away when the driver goes on, and the whole utterance is judged again', async () => {
  const talk = judgedRig((question, call) => verdict(call === 1 ? 'other' : 'talk'));
  await talk.start();
  await talk.passenger();
  await talk.driver('sure,');
  await talk.driver(' and send it');
  await talk.quiet(1500);
  assert.equal(talk.asked.at(-1).words, 'sure, and send it');
  assert.equal(talk.asked.at(-1).utterance, talk.asked[0].utterance);
  assert.equal(talk.rig.played.length, 1);
});

test('a reply right after the passenger is judged, though the person spoke to the talk before', async () => {
  const talk = judgedRig(() => verdict('talk'));
  await talk.start();
  await talk.driver('do it');
  await talk.quiet(1500);
  await talk.passenger();
  await talk.driver('no thanks');
  assert.equal(talk.asked.length, 1);
  assert.equal(talk.asked[0].words, 'no thanks');
});

test('a skip holds though the tail of an earlier turn comes first, and a later text is still heard', async () => {
  const messages = [];
  const talk = judgedRig(() => verdict('other'), messages);
  await talk.start();
  await talk.passenger();
  talk.rig.hear(0.3, 5);
  talk.rig.hear(0.002, 8);
  talk.rig.serve({inputTranscription: {text: 'no thanks'}});
  talk.rig.serve({turnComplete: true});
  await settle();
  await talk.quiet(1000);
  talk.rig.serve(talk.rig.audio(talk.rig.pcm(0.1)));
  talk.rig.serve({outputTranscription: {text: 'an answer.'}});
  talk.rig.serve({turnComplete: true});
  assert.equal(talk.rig.played.length, 0);
  messages.push(assistant('TELL: result-text', 2), separator(3));
  await talk.quiet(6000);
  talk.rig.serve(talk.rig.audio(talk.rig.pcm(0.1)));
  talk.rig.serve({outputTranscription: {text: 'the result.'}});
  assert.equal(talk.rig.played.length, 1);
});

test('a covered sound that brings no words and no audio does not keep a waiting text back', async () => {
  const messages = [];
  const talk = judgedRig(() => verdict('talk'), messages);
  await talk.start();
  await talk.driver('do it');
  await talk.quiet(1500);
  await talk.passenger();
  talk.rig.hear(0.3, 5);
  talk.rig.hear(0.002, 8);
  messages.push(assistant('TELL: result-text', 2), separator(3));
  await talk.quiet(15000);
  assert.ok(talk.rig.results.length > 0, 'the waiting text reaches the front');
});

// The four orders below start from the same talk: another voice is dropped, and the person answers it.
test('a sound without words does not keep a held answer waiting for the judge', async () => {
  const talk = judgedRig(() => new Promise(() => {}));
  await talk.start();
  await talk.driver('do it');
  await talk.passenger();
  talk.rig.hear(0.3, 5);
  talk.rig.hear(0.002, 8);
  // The rest of the hold, and the judge's whole second.
  await talk.quiet(600 + 1000 + 100);
  assert.equal(talk.rig.played.length, 1);
});

for (const [after, moment] of [[2, 'while the reply goes on'], [5, 'after the reply ended']]) {
  test(`a reply is judged when the notice of the other voice arrives ${moment}`, async () => {
    const talk = judgedRig(() => verdict('other'));
    await talk.start();
    talk.rig.hear(0.3, 5);
    talk.rig.hear(0.002, 8);
    talk.rig.hear(0.3, 5);
    if (after === 5) talk.rig.hear(0.002, 8);
    talk.rig.emit({talkRelay: {dropped: true}});
    if (after !== 5) talk.rig.hear(0.002, 8);
    talk.rig.serve({inputTranscription: {text: 'no thanks'}});
    talk.rig.serve(talk.rig.audio(talk.rig.pcm(0.1)));
    talk.rig.serve({outputTranscription: {text: 'an answer.'}});
    talk.rig.serve({turnComplete: true});
    await settle();
    await talk.quiet(1500);
    assert.equal(talk.asked.length, 1);
    assert.equal(talk.rig.played.length, 0);
  });
}

// The verdict is in before the reply has brought any words, and another sound starts before the reply ends.
for (const [early, what] of [[false, 'its sound has begun'], [true, 'nothing of it has arrived']]) {
  test(`a skipped reply stays silent when another sound starts and ${what}`, async () => {
    const talk = judgedRig(() => verdict('other'));
    await talk.start();
    await talk.passenger();
    talk.rig.hear(0.3, 5);
    talk.rig.hear(0.002, 8);
    talk.rig.serve({inputTranscription: {text: 'no thanks'}});
    await settle();
    const audio = () => talk.rig.serve(talk.rig.audio(talk.rig.pcm(0.1)));
    if (!early) audio();
    await talk.quiet(1500);
    talk.rig.hear(0.3, 5);
    audio();
    talk.rig.serve({outputTranscription: {text: 'an answer.'}});
    talk.rig.serve({turnComplete: true});
    talk.rig.hear(0.002, 8);
    // Past the hold and the judge's whole second, when a held reply would sound.
    await talk.quiet(3000);
    assert.equal(talk.rig.played.length, 0);
  });
}

test('a verdict that arrives while another voice is heard counts', async () => {
  let answer;
  const talk = judgedRig(() => new Promise((resolve) => { answer = resolve; }));
  await talk.start();
  await talk.passenger();
  await talk.driver('no thanks');
  talk.rig.hear(0.3, 5);
  answer(verdict('other'));
  await settle();
  talk.rig.hear(0.002, 8);
  talk.rig.emit({talkRelay: {dropped: true}});
  await talk.quiet(3000);
  assert.equal(talk.asked.length, 1);
  assert.equal(talk.rig.played.length, 0);
});

// A repeatable random source (mulberry32).
function seeded(seed) {
  let state = seed;
  return () => {
    state = state + 0x6D2B79F5 | 0;
    let mixed = Math.imul(state ^ state >>> 15, 1 | state);
    mixed ^= mixed + Math.imul(mixed ^ mixed >>> 7, 61 | mixed);
    return ((mixed ^ mixed >>> 14) >>> 0) / 4294967296;
  };
}

// Watches the judge from outside: how long it made a held answer wait, and which reply it called off.
function watchJudge(context, clock, {onForget, onSkip}) {
  const create = context.createTalkTrialJudge;
  context.createTalkTrialJudge = (...args) => {
    const judge = create(...args);
    let audioAt = null;
    let releaseAt = null;
    let over = true;
    const forget = () => {
      audioAt = null;
      releaseAt = null;
      onForget();
    };
    return {...judge,
      start(goesOn, at) {
        if (!goesOn || over) forget();
        over = false;
        judge.start(goesOn, at);
      },
      audio() {
        audioAt ??= clock.t;
        judge.audio();
      },
      discardAudio() {
        forget();
        judge.discardAudio();
      },
      ruling(at, arrived) {
        // The first release with audio to play: a later sound moves the page's release, not the judge's second.
        if (audioAt !== null) releaseAt ??= at;
        const ruling = judge.ruling(at, arrived);
        if (ruling === 'wait' && audioAt !== null) {
          assert.ok(clock.t < Math.max(releaseAt, audioAt) + 1000, `held past the limit at ${clock.t}`);
        }
        over = ruling !== 'wait';
        if (ruling === 'skip') onSkip();
        return ruling;
      },
    };
  };
}

// One random order of what a talk with another voice in it can bring, then a plain request of the person's. The relay
// tells of a dropped sound before the page's hold runs out and before the service answers anything sent after it.
async function randomOrder(context, createJudge, seed) {
  const random = seeded(seed);
  const pick = (choices) => choices[Math.floor(random() * choices.length)];
  const pendingVerdicts = [];
  const posted = [];
  const said = [];
  // The replies the service still owes, the one it is sending, and those the page called off.
  const owed = [];
  let reply = null;
  let replies = 0;
  const heldReplies = new Set();
  const calledOff = new Set();
  context.createTalkTrialJudge = createJudge;
  let rig = null;
  watchJudge(context, {get t() { return rig.clock.t; }}, {
    onForget: () => heldReplies.clear(),
    onSkip: () => {
      for (const id of heldReplies) calledOff.add(id);
    },
  });
  rig = trialRig([], {context, posted, judge: () => new Promise((resolve) => pendingVerdicts.push(resolve))});
  await rig.start();
  rig.hear(0.002, 20);

  // The sound at the microphone, and whether the notice of a dropped one is on its way.
  let sound = null;
  let notice = false;
  let heardUpTo = 0;
  const checkPlayed = () => {
    for (const data of rig.played.slice(heardUpTo)) {
      const id = Buffer.from(data, 'base64').readUInt16LE(0);
      assert.ok(!calledOff.has(id), `reply ${id} was skipped and sounded`);
    }
    heardUpTo = rig.played.length;
  };
  const dropped = () => {
    rig.emit({talkRelay: {dropped: true}});
    notice = false;
  };
  const begin = async (kind) => {
    // Another voice reaches the relay live, so that the relay can drop it.
    if (kind === 'passenger') {
      for (let i = 0; i < 3; i++) {
        rig.clock.t += 1000;
        await rig.tick();
      }
    }
    sound = {kind, told: false};
    rig.hear(0.3, 5);
  };
  const end = () => {
    rig.hear(0.002, 9);
    if (sound.kind === 'passenger' && !sound.told) notice = true;
    if (sound.kind === 'driver') owed.push(`w${said.length + owed.length} `);
    sound = null;
  };
  const words = () => {
    const word = owed.shift();
    said.push(word);
    rig.serve({inputTranscription: {text: word}});
    replies += 1;
    reply ??= {id: replies, sent: 0};
  };
  const speak = (kind) => {
    if (!reply) return;
    heldReplies.add(reply.id);
    if (kind === 'said') return rig.serve({outputTranscription: {text: 'reply. '}});
    const data = Buffer.alloc(4);
    data.writeUInt16LE(reply.id);
    reply.sent += 1;
    rig.serve(rig.audio(data.toString('base64')));
  };
  const complete = () => {
    if (!reply) return;
    rig.serve({turnComplete: true});
    reply = null;
  };
  const judged = async (word) => {
    pendingVerdicts.shift()?.(verdict(word));
    await settle();
  };
  const quiet = async (chunks) => {
    for (let i = 0; i < chunks; i++) {
      rig.hear(0.002, 1);
      if (!notice) await rig.client.tick();
      checkPlayed();
    }
    await settle();
  };

  for (let step = 0; step < 30; step++) {
    const steps = [];
    if (sound) {
      steps.push('end', 'end');
      if (sound.kind === 'passenger' && !sound.told && !notice) steps.push('droppedNow');
    } else {
      steps.push('driver', 'driver', 'noise', 'quiet', 'quiet', 'quiet');
      if (!notice) steps.push('passenger', 'passenger');
    }
    if (notice) steps.push('dropped', 'dropped', 'dropped');
    else if (owed.length) steps.push('words', 'words', 'words');
    if (reply) steps.push('audio', 'audio', 'said', 'complete');
    if (pendingVerdicts.length) steps.push('other', 'talk');
    const next = pick(steps);
    if (next === 'end') end();
    else if (next === 'driver' || next === 'noise' || next === 'passenger') await begin(next);
    else if (next === 'droppedNow') {
      rig.hear(0.3, 10);
      await rig.tick();
      dropped();
      sound.told = true;
    } else if (next === 'quiet') await quiet(1 + Math.floor(random() * 12));
    else if (next === 'dropped') dropped();
    else if (next === 'words') words();
    else if (next === 'audio' || next === 'said') speak(next);
    else if (next === 'complete') complete();
    else await judged(next);
    checkPlayed();
  }

  if (sound) end();
  if (notice) dropped();
  while (owed.length) words();
  complete();
  await quiet(20);
  // Past the longest a turn of the front is waited for.
  rig.clock.t += 9000;
  await quiet(20);
  // The person's own request: its reply sounds within the hold and the judge's second.
  await begin('driver');
  end();
  words();
  speak('audio');
  const last = reply.id;
  complete();
  await quiet(25);
  assert.ok(rig.played.some((data) => Buffer.from(data, 'base64').readUInt16LE(0) === last),
    'the last request was not answered');
  await quiet(22);
  const lines = posted.join('\n');
  for (const word of said) assert.match(lines, new RegExp(`${word.trim()}\\b`), `the person's ${word} was lost`);
  rig.client.stop();
}

// 500 orders, in runs short enough for one test each.
for (let first = 0; first < 500; first += 5) {
  test(`random orders ${first} to ${first + 4} keep the limit, the silence and the person's words`, async () => {
    const context = load();
    context.console = {warn: () => {}};
    // No one reads the microphone's audio here, and working on its samples is most of an order's time: the chunks are
    // square waves already at the service's rate, so one sample gives the level.
    context.talkFloatToPcm16Base64 = () => 'AAAA';
    context.talkRms = (samples) => Math.abs(samples[0] ?? 0);
    context.talkResample = (samples) => samples;
    const createJudge = context.createTalkTrialJudge;
    for (let seed = first; seed < first + 5; seed++) {
      await randomOrder(context, createJudge, seed).catch((error) => {
        error.message = `seed ${seed}: ${error.message}`;
        throw error;
      });
    }
  });
}
