// The trial talk's modules, driven with fakes: the echo gate, the line outbox, the reply reader and the controller's
// socket. The voice service's behavior is measured against the real service, not here.
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic} = require('./lib/static_sources');
const {createTalkVoice} = require('./lib/talk_voice');

const MODULES = ['talk-api.js', 'talk-audio.js', 'talk-trial-ears.js', 'talk-trial-pause.js', 'talk-trial-frames.js', 'talk-trial-telling.js', 'talk-trial-drop.js',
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
// 100 ms of a level, at 16 kHz.
const chunk = (level) => new Float32Array(1600).map((_, i) => (i % 2 ? level : -level));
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

const separator = (index) => ({role: 'separator', event_index: index});
const assistant = (content, index) => ({role: 'assistant', content, event_index: index});

test('only a finished turn after the newest talk message is told, and `-` is not', async () => {
  const context = load();
  const talk = (index) => ({role: 'user', input_mode: 'talk', event_index: index});
  let messages = [assistant('old', 1), separator(2)];
  const deps = {fetchFn: async () => json({messages, has_more: false})};
  const first = context.createTalkReplies(deps, 's');
  await first.poll();
  assert.equal(first.next(), null, 'a session with no talk yet tells no old result');
  messages = [...messages, talk(3), assistant('-', 4), separator(5), assistant('still running', 6)];
  await first.poll();
  assert.equal(first.next(), null);
  messages = [...messages, separator(7)];
  // The talk ends before it was told: the next start finds it again.
  await first.poll();
  assert.equal(first.next().items[0].text, 'still running');
  const second = context.createTalkReplies(deps, 's');
  await second.poll();
  assert.equal(second.next().items[0].text, 'still running');
  second.told(second.next().items[0].index);
  assert.equal(second.next(), null);
  messages = [...messages, talk(8)];
  const third = context.createTalkReplies(deps, 's');
  await third.poll();
  assert.equal(third.next(), null);
});

// An assistant message a `result` marked carries `answer`: the text of the result that ended its answer.
const answered = (content, index, answer = content) => ({role: 'assistant', content, event_index: index, answer});
const talk = (index) => ({role: 'user', input_mode: 'talk', event_index: index});

test('a talk line that joins a turn mid-answer does not lose the first answer', async () => {
  const context = load();
  // The live server's turn of 2026-12-24 20:18Z: the back answered, a Voice line joined, it answered `-`.
  const answer = '海豚训练没有新动静：它是测试用的假训练，没有真的在跑，时间定在明天下午三点，那边没有要你做的了。';
  const messages = [
    talk(159),
    assistant('', 164),
    talk(167),
    answered(answer, 169),
    answered('-', 175),
    separator(179),
  ];
  const deps = {fetchFn: async () => json({messages, has_more: false})};
  const replies = context.createTalkReplies(deps, 's');
  await replies.poll();
  assert.equal(replies.next().items[0].text, answer);
  replies.told(replies.next().items[0].index);
  assert.equal(replies.next(), null);
});

test('two answers of one turn are told in order', async () => {
  const context = load();
  const messages = [
    talk(1),
    answered('first answer', 2),
    answered('second answer', 3),
    separator(4),
  ];
  const deps = {fetchFn: async () => json({messages, has_more: false})};
  const replies = context.createTalkReplies(deps, 's');
  await replies.poll();
  assert.equal(replies.next().items[0].text, 'first answer');
  replies.told(replies.next().items[0].index);
  assert.equal(replies.next().items[0].text, 'second answer');
  replies.told(replies.next().items[0].index);
  assert.equal(replies.next(), null);
});

test('a text before a tool call with a talk line after it is not told', async () => {
  const context = load();
  const messages = [
    talk(1),
    {...assistant('checking the logs', 2), tools: [{name: 'Bash'}]},
    talk(3),
    answered('the answer', 4),
    separator(5),
  ];
  const deps = {fetchFn: async () => json({messages, has_more: false})};
  const replies = context.createTalkReplies(deps, 's');
  await replies.poll();
  assert.equal(replies.next().items[0].text, 'the answer');
  replies.told(replies.next().items[0].index);
  assert.equal(replies.next(), null);
});

test('a turn whose only answer is `-` tells nothing', async () => {
  const context = load();
  const messages = [talk(1), answered('-', 2), separator(3)];
  const deps = {fetchFn: async () => json({messages, has_more: false})};
  const replies = context.createTalkReplies(deps, 's');
  await replies.poll();
  assert.equal(replies.next(), null);
});

test('a talk that opens after such a turn tells what it missed', async () => {
  const context = load();
  const messages = [
    talk(1),
    assistant('old', 2),
    separator(3),
    talk(4),
    answered('missed one', 5),
    answered('-', 6),
    separator(7),
  ];
  const deps = {fetchFn: async () => json({messages, has_more: false})};
  const replies = context.createTalkReplies(deps, 's');
  await replies.poll();
  assert.equal(replies.next().items[0].text, 'missed one');
  replies.told(replies.next().items[0].index);
  assert.equal(replies.next(), null);
});

// The live server's turn of 2026-12-25 06:30Z: two talk questions in one turn, the back's answer to each marked
// while the turn still runs on to the next line.
test('a marked answer is told at its mark, before its turn closes and before later lines', async () => {
  const context = load();
  const first = 'answer to question 1';
  const second = 'answer to question 2';
  let messages = [talk(19), talk(21), answered(first, 24)];
  const deps = {fetchFn: async () => json({messages, has_more: false})};
  const replies = context.createTalkReplies(deps, 's');
  await replies.poll();
  assert.equal(replies.next().items[0].text, first, 'the first answer is told before question 2 exists');
  replies.told(replies.next().items[0].index);
  messages = [...messages, talk(40), talk(43)];
  await replies.poll();
  assert.equal(replies.next(), null);
  messages = [...messages, answered(second, 50)];
  await replies.poll();
  assert.equal(replies.next().items[0].text, second, 'the second answer is told before the turn closes');
  replies.told(replies.next().items[0].index);
  messages = [talk(19), talk(21), answered(first, 24), answered(second, 50), answered('-', 63), separator(67),
    talk(40), talk(43)];
  await replies.poll();
  assert.equal(replies.next(), null, 'the closed turn tells nothing more');
});

test('a told answer stays told while later work moves its message in a running turn', async () => {
  const store = storage();
  const timestamp = new Date().toISOString();
  const at = (index) => ({...answered('the answer', index), timestamp});
  let messages = [talk(19), at(24)];
  const deps = {fetchFn: async () => json({messages, has_more: false}), storage: store};
  const first = load().createTalkReplies(deps, 's');
  await first.poll();
  assert.equal(first.next().items[0].text, 'the answer');
  first.told(first.next().items[0].index);
  // A tool call with no text joins the same message and gives it that call's index.
  messages = [talk(19), {...at(31), tools: [{name: 'Bash'}]}];
  await first.poll();
  assert.equal(first.next(), null, 'the same talk does not repeat it');
  messages = [talk(19), {...at(35), tools: [{name: 'Bash'}, {name: 'Read'}]}];
  const second = load().createTalkReplies(deps, 's');
  await second.poll();
  assert.equal(second.next(), null, 'the next talk does not repeat it');
});

test('a mark that lands by a later update of a shown message is still told', async () => {
  const context = load();
  const shown = assistant('the answer', 2);
  let messages = [talk(1), shown];
  const deps = {fetchFn: async () => json({messages, has_more: false})};
  const replies = context.createTalkReplies(deps, 's');
  await replies.poll();
  assert.equal(replies.next(), null, 'no mark yet: the running turn gives nothing');
  messages = [talk(1), {...shown, answer: 'the answer'}];
  await replies.poll();
  assert.equal(replies.next().items[0].text, 'the answer');
});

test('an unmarked text of a running turn is not told', async () => {
  const context = load();
  const messages = [talk(1), {...assistant('checking the logs', 2), tools: [{name: 'Bash'}]}];
  const deps = {fetchFn: async () => json({messages, has_more: false})};
  const replies = context.createTalkReplies(deps, 's');
  await replies.poll();
  assert.equal(replies.next(), null);
});

test('a `-` mark in a running turn tells nothing, and its close tells nothing more', async () => {
  const context = load();
  let messages = [talk(1), answered('-', 2)];
  const deps = {fetchFn: async () => json({messages, has_more: false})};
  const replies = context.createTalkReplies(deps, 's');
  await replies.poll();
  assert.equal(replies.next(), null);
  messages = [...messages, separator(3)];
  await replies.poll();
  assert.equal(replies.next(), null);
});

test('a closed turn with no mark still tells its last text', async () => {
  const context = load();
  const messages = [talk(1), assistant('the whole answer', 2), separator(3)];
  const deps = {fetchFn: async () => json({messages, has_more: false})};
  const replies = context.createTalkReplies(deps, 's');
  await replies.poll();
  assert.equal(replies.next().items[0].text, 'the whole answer');
  replies.told(replies.next().items[0].index);
  assert.equal(replies.next(), null);
});

test('a reload recovers only the unheard answer even when both answers have the same text', async () => {
  // This browser sent the newest talk line, after both answers.
  const messages = [talk(19), talk(21), answered('yes', 24), answered('yes', 50), talk(40),
    {...talk(43), request_id: 'own'}];
  const deps = {fetchFn: async () => json({messages, has_more: false}), storage: storage()};
  deps.storage.setItem('charliebot-talk-trial-line-s', 'own');
  const first = load().createTalkReplies(deps, 's');
  await first.poll();
  assert.equal(first.next().items[0].index, 24);
  first.told(first.next().items[0].index);
  const second = load().createTalkReplies(deps, 's');
  await second.poll();
  assert.equal(second.next().items[0].index, 50);
  second.told(second.next().items[0].index);
  await second.poll();
  assert.equal(second.next(), null);
});

test('a last text told in one talk is not told again in the next', async () => {
  const context = load();
  const store = storage();
  const messages = [talk(1), assistant('the answer', 2), separator(3)];
  const deps = {fetchFn: async () => json({messages, has_more: false}), storage: store};
  const first = context.createTalkReplies(deps, 's');
  await first.poll();
  assert.equal(first.next().items[0].text, 'the answer');
  first.told(first.next().items[0].index);
  const second = context.createTalkReplies(deps, 's');
  await second.poll();
  assert.equal(second.next(), null, 'the next talk does not repeat it');
});

test('an answer finished while the talk was closed is told at the next start', async () => {
  const context = load();
  const store = storage();
  let messages = [talk(1)];
  const deps = {fetchFn: async () => json({messages, has_more: false}), storage: store};
  const first = context.createTalkReplies(deps, 's');
  await first.poll();
  assert.equal(first.next(), null);
  // The talk ends; the back finishes an answer while its turn still runs.
  messages = [talk(1), answered('the late answer', 5)];
  const second = context.createTalkReplies(deps, 's');
  await second.poll();
  assert.equal(second.next().items[0].text, 'the late answer');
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

for (const cause of ['the person speaks over it', 'the connection drops', 'the talk is closed']) {
  test(`a result cut off goes again in the other form: told again after ${cause}`, async () => {
    const context = load();
    let messages = [talk(1)];
    const clock = {t: 0};
    const results = [];
    const store = storage();
    let socket = null;
    const open = () => context.createTalkTrialClient({
      storage: store,
      fetchFn: async (path) => json(path.startsWith('/api/voice') ? {url: '/ws/talk/trial', setup: {setup: {}}}
        : {messages: [...messages], has_more: false}),
      openSocket: () => (socket = {send: (frame) => {
        if (frame.includes('answer')) results.push(JSON.parse(frame).realtimeInput.text);
      }, close() {}}),
      relayUrl: (path) => path,
      mic: {start: async () => {}, stop: () => {}},
      playback: {play: () => {}, stop: () => {}},
      now: () => clock.t,
      sleep: async () => {},
      random: Math.random,
      report: (error) => { throw error; },
      ui: {showState: () => {}, line: () => {}, notice: () => {}, looked: () => {}},
      ended: () => {},
    }, 's');
    let client = open();
    const tick = async () => {
      clock.t += 1500;
      await client.tick();
      await settle();
    };
    const serve = (frame) => socket.onmessage({data: JSON.stringify(frame)});
    const start = async () => {
      await client.start();
      await settle();
      serve({setupComplete: {}});
      await tick();
    };
    await start();
    messages = [...messages, assistant('answer', 2), separator(3)];
    await tick();
    await tick();
    assert.equal(results.length, 1);
    if (cause === 'the person speaks over it') {
      serve({serverContent: {interrupted: true}});
    } else if (cause === 'the connection drops') {
      socket.onclose({reason: 'the connection dropped'});
      await settle();
      serve({setupComplete: {}});
    } else {
      client.stop();
      client = open();
      await start();
    }
    await tick();
    await tick();
    assert.equal(results.length, 2);
    for (const text of results) assert.match(text, /^\[回音\]（[^）]+）answer$/);
    assert.notEqual(results[1], results[0]);
    serve({serverContent: {modelTurn: {parts: [{inlineData: {data: ''}}]}, outputTranscription: {text: 'said.'},
      turnComplete: true}});
    await tick();
    await tick();
    assert.equal(results.length, 2);
  });
}

test('a held answer is dropped when the person goes on or the socket drops, and a dropped result is told again',
  async () => {
    const context = load();
    let messages = [separator(1)];
    const clock = {t: 0};
    const results = [];
    const played = [];
    const shown = [];
    const store = storage();
    let socket = null;
    let onChunk = null;
    const client = context.createTalkTrialClient({
      storage: store,
      fetchFn: async (path) => json(path.startsWith('/api/voice') ? {url: '/ws/talk/trial', setup: {setup: {}}}
        : {messages: [...messages], has_more: false}),
      openSocket: () => (socket = {send: (frame) => { if (frame.includes('result-text')) results.push(frame); }, close() {}}),
      relayUrl: (path) => path,
      mic: {start: async (take) => { onChunk = take; }, stop: () => {}},
      playback: {play: (data) => played.push(data), stop: () => {}},
      now: () => clock.t,
      sleep: async () => {},
      random: Math.random,
      report: (error) => { throw error; },
      ui: {showState: () => {}, line: (speaker, text) => shown.push(text), notice: () => {}, looked: () => {}},
      ended: () => {},
    }, 's');
    const serve = (content) => socket.onmessage({data: JSON.stringify({serverContent: content})});
    const audio = {modelTurn: {parts: [{inlineData: {data: context.talkFloatToPcm16Base64(chunk(0.1))}}]}};
    const hear = (level, chunks) => {
      for (let i = 0; i < chunks; i++) {
        clock.t += 100;
        onChunk(chunk(level), 16000);
      }
    };
    const tick = async () => {
      await client.tick();
      await settle();
    };
    await client.start();
    await settle();
    socket.onmessage({data: JSON.stringify({setupComplete: {}})});
    hear(0.002, 10);
    await tick();
    messages = [...messages, assistant('result-text', 2), separator(3)];
    hear(0.002, 15);
    await tick();
    await tick();
    assert.equal(results.length, 1);
    // The person speaks before the result's audio arrives.
    hear(0.2, 5);
    hear(0.002, 6);
    serve(audio);
    serve({outputTranscription: {text: 'dropped'}});
    serve({turnComplete: true});
    hear(0.2, 5);
    // The service judges the new sound as words and interrupts the held answer.
    serve({interrupted: true});
    assert.equal(played.length, 0);
    assert.deepEqual(shown, []);
    hear(0.002, 20);
    // The front ends its turn on the second half.
    serve({turnComplete: true});
    await tick();
    await tick();
    assert.equal(results.length, 2, 'the dropped result is told again');
    serve({turnComplete: true});
    // A held answer does not survive the socket.
    hear(0.2, 5);
    hear(0.002, 6);
    serve(audio);
    serve({outputTranscription: {text: 'lost'}});
    socket.onclose({reason: 'the connection dropped'});
    await settle();
    hear(0.002, 20);
    client.stop();
    await settle();
    assert.equal(played.length, 0);
    assert.deepEqual(shown, []);
    assert.doesNotMatch(JSON.stringify([...store.map.values()]), /dropped|lost/);
  });

// A trial client with fakes for the hold tests: the clock, the played audio, the shown lines, the socket. With
// `voice` — a createTalkVoice result or a factory for one per socket — the fake voice takes what the page sends
// and `deliver` hands the page what it emits.
function trialRig(messages = [], {voice, posted = [], userName} = {}) {
  const context = load();
  const results = [];
  const clock = {t: 0};
  const played = [];
  const shown = [];
  const sockets = [];
  const voices = [];
  let socket = null;
  let onChunk = null;
  const store = storage();
  const client = context.createTalkTrialClient({
    storage: store,
    fetchFn: async (path, init) => {
      if (path.startsWith('/api/chat')) posted.push(JSON.parse(init.body).content);
      return json(path.startsWith('/api/voice') ? {url: '/ws/talk/trial', setup: {setup: {}}, user_name: userName}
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
    clock, context, played, shown, results, sockets, voices, client, store,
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

test('a noise before a result\'s audio arrives leaves the result whole and told once', async () => {
  const messages = [separator(1)];
  const rig = trialRig(messages);
  await rig.start();
  rig.hear(0.002, 10);
  await rig.tick();
  messages.push(assistant('result-text', 2), separator(3));
  rig.hear(0.002, 15);
  await rig.tick();
  await rig.tick();
  assert.equal(rig.results.length, 1);
  rig.hear(0.2, 3);
  const first = rig.pcm(0.1);
  rig.serve(rig.audio(first));
  rig.hear(0.002, 5);
  const last = rig.pcm(0.2);
  rig.serve(rig.audio(last));
  rig.serve({turnComplete: true});
  rig.hear(0.002, 20);
  for (let i = 0; i < 4; i++) {
    rig.hear(0.002, 15);
    await rig.tick();
  }
  assert.deepEqual(rig.played, [first, last]);
  assert.equal(rig.results.length, 1);
});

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

// One session that several browsers talk with, each browser being its storage. `answer` finishes an answer in the
// session; `talk` opens a talk, lets the front say what the page hands it, closes, and returns what was said.
function sharedSession() {
  const context = load();
  const messages = [];
  const add = (message) => messages.push({...message, event_index: messages.length + 1});
  const answer = (text) => add({role: 'assistant', content: text, answer: text, timestamp: `t${messages.length + 1}`});
  async function talk(store, {hear = true, cutFirst = false} = {}) {
    const clock = {t: 0};
    const said = [];
    const pending = [];
    let socket = null;
    const client = context.createTalkTrialClient({
      storage: store,
      fetchFn: async (path, init) => {
        if (path.startsWith('/api/voice')) return json({url: '/ws', setup: {}});
        if (!path.startsWith('/api/chat')) return json({messages: [...messages], has_more: false});
        const body = JSON.parse(init.body);
        add({role: 'user', input_mode: body.input_mode, content: body.content, request_id: body.request_id});
        return json({});
      },
      openSocket: () => (socket = {close() {}, send: (frame) => {
        pending.push(...messages.filter((m) => m.answer && frame.includes(m.answer)).map((m) => m.answer));
      }}),
      relayUrl: (path) => path,
      mic: {start: async () => {}, stop: () => {}},
      playback: {play: () => {}, stop: () => {}},
      now: () => clock.t,
      sleep: async () => {},
      random: Math.random,
      report: (error) => { throw error; },
      ui: {showState: () => {}, line: () => {}, notice: () => {}, looked: () => {}},
      ended: () => {},
    }, 's');
    await client.start();
    await settle();
    socket.onmessage({data: JSON.stringify({setupComplete: {}})});
    // A front that says nothing: close before its turn counts as over.
    for (let i = 0; i < (hear ? 12 : 3); i++) {
      clock.t += 1000;
      await client.tick();
      await settle();
      if (cutFirst && pending.length) {
        const serve = (serverContent) => socket.onmessage({data: JSON.stringify({serverContent})});
        said.push(...pending.splice(0));
        serve({modelTurn: {parts: [{inlineData: {data: 'AAA='}}]}, outputTranscription: {text: 'starting'}});
        serve({interrupted: true});
        serve({turnComplete: true});
        serve({inputTranscription: {text: 'different topic'}});
        serve({modelTurn: {parts: [{inlineData: {data: 'AAA='}}]},
          outputTranscription: {text: 'sure.'}, turnComplete: true});
        break;
      }
      while (hear && pending.length) {
        const text = pending.shift();
        said.push(text);
        socket.onmessage({data: JSON.stringify(
          {serverContent: {modelTurn: {parts: [{inlineData: {data: ''}}]},
            outputTranscription: {text: `heard ${said.length}.`}, turnComplete: true}})});
      }
    }
    client.stop();
    await settle();
    return said;
  }
  return {answer, talk, add};
}

test('a cut handover stays told on reload and in another browser', async () => {
  const session = sharedSession();
  const desk = storage();
  session.answer('width');
  session.answer('height');
  assert.deepEqual(await session.talk(desk, {cutFirst: true}), ['width', 'height']);
  assert.deepEqual(await session.talk(desk), []);
  assert.deepEqual(await session.talk(storage()), []);
});

test('another browser says only the answers that no talk has said yet', async () => {
  const session = sharedSession();
  const desk = storage();
  const phone = storage();
  for (const text of ['alpha', 'bravo', 'charlie']) session.answer(text);
  assert.deepEqual(await session.talk(desk), ['alpha', 'bravo', 'charlie']);
  session.answer('delta');
  assert.deepEqual(await session.talk(phone), ['delta']);
  // The phone's own line is now the newest: what it skipped as said elsewhere stays said.
  assert.deepEqual(await session.talk(phone), []);
  // Back at the desk, whose record is from before the phone's talk.
  session.answer('echo');
  assert.deepEqual(await session.talk(desk), ['echo']);
  session.answer('foxtrot');
  assert.deepEqual(await session.talk(phone), ['foxtrot']);
});

test('the browser that held the newest talk still says what it did not play', async () => {
  const session = sharedSession();
  const desk = storage();
  session.answer('alpha');
  assert.deepEqual(await session.talk(desk), ['alpha']);
  session.answer('bravo');
  assert.deepEqual(await session.talk(desk, {hear: false}), []);
  // A line after the unplayed answer, sent by this browser.
  const id = 'own-line';
  session.add({role: 'user', input_mode: 'talk', request_id: id});
  desk.setItem('charliebot-talk-trial-line-s', id);
  assert.deepEqual(await session.talk(desk), ['bravo']);
});

test('a line that a browser could not send before does not make it hold the newest talk', async () => {
  const session = sharedSession();
  const desk = storage();
  const phone = storage();
  session.answer('alpha');
  assert.deepEqual(await session.talk(phone), ['alpha']);
  session.answer('bravo');
  assert.deepEqual(await session.talk(desk), ['bravo']);
  phone.setItem('charliebot-talk-trial-outbox-s', JSON.stringify({lines: ['User: stranded'], batch: null}));
  assert.deepEqual(await session.talk(phone), []);
});

test('a browser that refuses its record says only what finished after the newest talk line, once', async () => {
  const context = load();
  const refuse = () => { throw new Error('denied'); };
  const messages = [answered('old', 1), talk(2), answered('new', 3)];
  const deps = {fetchFn: async () => json({messages, has_more: false}), storage: {getItem: refuse, setItem: refuse}};
  const replies = context.createTalkReplies(deps, 's');
  replies.sent('line');
  await replies.poll();
  assert.equal(replies.next().items[0].text, 'new');
  replies.told(replies.next().items[0].index);
  await replies.poll();
  assert.equal(replies.next(), null);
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

// A rig whose front has just been handed one result. `pass` moves the clock in ticks, `words` serves the front's words.
async function tellingRig() {
  const messages = [separator(1)];
  const rig = trialRig(messages);
  await rig.start();
  rig.hear(0.002, 10);
  await rig.tick();
  messages.push(assistant('result-text', 2), separator(3));
  rig.hear(0.002, 15);
  await rig.tick();
  await rig.tick();
  assert.equal(rig.results.length, 1);
  rig.pass = async (ms) => {
    for (let left = ms; left > 0; left -= 500) {
      rig.hear(0.002, 5);
      await rig.tick();
    }
  };
  rig.words = (text) => {
    rig.serve(rig.audio(rig.pcm(0.1)));
    rig.serve({outputTranscription: {text}});
  };
  return rig;
}

test('a telling that stops after a comma and goes quiet has its rest told once, and a second stop ends it', async () => {
  const rig = await tellingRig();
  rig.words('one thing, ');
  await rig.pass(3000);
  assert.equal(rig.results.length, 1, 'not before the quiet has lasted');
  await rig.pass(4000);
  assert.equal(rig.results.length, 2);
  assert.notEqual(rig.results[1], rig.results[0]);
  // The end of the turn that stopped arrives late: it ends nothing of the new telling.
  rig.serve({interrupted: true});
  rig.serve({turnComplete: true});
  rig.words('and another, ');
  await rig.pass(30000);
  assert.equal(rig.results.length, 2);
});

test('a telling the service ends after a comma has its rest told once', async () => {
  const rig = await tellingRig();
  rig.words('one thing, ');
  rig.serve({turnComplete: true});
  await rig.pass(1000);
  assert.equal(rig.results.length, 2);
  rig.words('and another, ');
  rig.serve({turnComplete: true});
  await rig.pass(30000);
  assert.equal(rig.results.length, 2);
});

test('a complete telling in other words than the result is not told again', async () => {
  const rig = await tellingRig();
  rig.words('简单说就是办好了。');
  rig.serve({turnComplete: true});
  await rig.pass(30000);
  assert.equal(rig.results.length, 1);
});

test('a slow telling whose gaps stay under the limit is not cut', async () => {
  const rig = await tellingRig();
  for (const text of ['one, ', 'two, ', 'three, ']) {
    rig.words(text);
    await rig.pass(4500);
  }
  rig.words('done.');
  rig.serve({turnComplete: true});
  await rig.pass(30000);
  assert.equal(rig.results.length, 1);
});

// A line of his and the server's news as the chat serves them; `received` is where a running turn took the line.
const said = (index, words, received) => ({role: 'user', input_mode: 'talk', content: words, event_index: index,
  request_id: 'own', ...(received === undefined ? {} : {received_index: received})});
const news = (index) => ({role: 'agent_message', content: 'Waiting on the user: a parcel', event_index: index});

// The texts a browser would tell now, in order.
function tellAll(replies) {
  const texts = [];
  for (let handover = replies.next(); handover; handover = replies.next()) {
    for (const item of handover.items) {
      texts.push(item.text);
      replies.told(item.index);
    }
  }
  return texts;
}

test('his answers go before older news, in their own order, and news that arrives later follows', async () => {
  const context = load();
  let messages = [news(1), answered('parcel news', 2), separator(3),
    said(4, 'User: water the fern'), answered('fern answer', 5), separator(6)];
  const store = storage();
  const deps = {fetchFn: async () => json({messages, has_more: false}), storage: store};
  // This browser sent the newest line, so nothing counts as told elsewhere.
  store.setItem('charliebot-talk-trial-line-s', 'own');
  const first = context.createTalkReplies(deps, 's');
  await first.poll();
  messages = [...messages, said(7, 'User: and the cactus'), answered('cactus answer', 8), separator(9),
    news(10), answered('later news', 11), separator(12)];
  await first.poll();
  assert.equal(first.next().items[0].text, 'fern answer');
  // A reload in the middle keeps the order and tells nothing twice.
  first.told(first.next().items[0].index);
  const second = context.createTalkReplies(deps, 's');
  await second.poll();
  assert.deepEqual(tellAll(second), ['cactus answer', 'parcel news', 'later news']);
});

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

test('news he spoke over waits for the answer to what he then asked, and follows whole', async () => {
  const messages = [separator(1)];
  const rig = trialRig(messages);
  const handed = [];
  await rig.start();
  const send = rig.sockets[0].send;
  rig.sockets[0].send = (frame) => {
    if (/parcel|fern/.test(frame)) handed.push(JSON.parse(frame).realtimeInput.text);
    send(frame);
  };
  const pass = async (ms) => {
    for (let left = ms; left > 0; left -= 500) {
      rig.hear(0.002, 5);
      await rig.tick();
    }
  };
  messages.push(news(2), answered('parcel news', 3), separator(4));
  await pass(1500);
  assert.equal(handed.length, 1);
  rig.serve(rig.audio(rig.pcm(0.1)));
  // He speaks over it and asks for a job; the front answers him, and the back's answer arrives meanwhile.
  rig.hear(0.2, 5);
  rig.hear(0.002, 6);
  rig.serve({interrupted: true});
  rig.serve(rig.audio(rig.pcm(0.1)));
  messages.push(said(5, 'User: water the fern'), answered('fern answer', 6), separator(7));
  await pass(1500);
  rig.serve({outputTranscription: {text: 'sure.'}, turnComplete: true});
  await pass(1500);
  assert.match(handed[1], /fern answer/);
  frontTurn(rig, ['done.']);
  await pass(1500);
  assert.match(handed[2], /parcel news/);
});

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
  const forms = ['略过。', '略过 ---', '（略过）', '«略过»', '*(静音)*', '（没有说话）', '（保持安静）', '……（保持安静，等他把话说完）',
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

test('a result answered with the skip word is told again once, then left', async () => {
  const rig = await tellingRig();
  frontTurn(rig, ['略过']);
  for (let i = 0; i < 4; i++) {
    rig.hear(0.002, 5);
    await rig.tick();
  }
  assert.equal(rig.results.length, 2);
  assert.match(rig.results[1], /把下面这段讲给/);
  frontTurn(rig, ['略过']);
  for (let i = 0; i < 40; i++) {
    rig.hear(0.002, 5);
    await rig.tick();
  }
  assert.equal(rig.results.length, 2);
});

test('the notes beside a result name the user as the server\'s answer does, or say 「用户」 without the field', async () => {
  const apart = '几条就分几句讲，每条说出它自己的名字和数字，像的也不合成一句。';
  const notes = ([you, listener]) => [
    '（你刚才已经讲过的部分别再讲，只讲没讲过的；全都讲过了，就只说一句没有别的新消息。'
      + `${apart}里面的“你”是${you}，要做的事都得他自己做，你别说你去做）`,
    `（下面这段你刚才讲到一半就停了。接着把还没讲到的讲完，讲过的别重复。里面的“你”是${you}，要做的事都得他自己做，你别说你去做）`,
    `（把下面这段讲给${listener}听。${apart}里面的“你”是他，要做的事都得他自己做，你别说你去做）`,
  ];
  // The space after the name stands only where the note has a word after it.
  for (const [userName, spaced] of [['Robin', [' Robin', ' Robin ']], [undefined, ['用户', '用户']]]) {
    const messages = [separator(1)];
    const rig = trialRig(messages, {userName});
    await rig.start();
    const sent = [];
    rig.sockets[0].send = (frame) => sent.push(JSON.parse(frame).realtimeInput?.text);
    const pass = async () => {
      for (let i = 0; i < 3; i++) {
        rig.hear(0.002, 5);
        await rig.tick();
      }
    };
    await pass();
    messages.push({...answered('news'), event_index: 2}, {...separator(), event_index: 3});
    await pass();
    const [first, rest, again] = notes(spaced);
    assert.deepEqual(sent.filter(Boolean), [`[回音]${first}news`]);
    const frames = vm.runInContext('talkTrialFrames', rig.context);
    for (const [form, note] of [['rest', rest], ['again', again]]) {
      assert.equal(JSON.parse(frames.result(['news'], form, userName)).realtimeInput.text, `[回音]${note}news`);
    }
  }
});

// A talk whose front has the handovers in `handed`. `pass` lets time go by in ticks of 0.5 s, `say` serves a complete
// telling and `answer` adds a finished answer of the back to the session.
async function handoverRig(messages = [separator(1)]) {
  const rig = trialRig(messages);
  await rig.start();
  const handed = [];
  const send = rig.sockets[0].send;
  rig.sockets[0].send = (frame) => {
    const text = JSON.parse(frame).realtimeInput?.text;
    if (text) handed.push(text.split('\n').map((line) => line.replace(/^\[回音\](（[^）]*）)?/, '')));
    send(frame);
  };
  const pass = async (ms) => {
    for (let left = ms; left > 0; left -= 500) {
      rig.hear(0.002, 5);
      await rig.tick();
    }
  };
  let index = messages.length;
  const add = (...added) => messages.push(...added.map((message) => ({...message, event_index: ++index})));
  // The talk's first read of the session, before anything a test adds.
  await pass(500);
  // One quiet block a tick: simulated speech is most of a test's time.
  const wait = async (ms) => {
    for (let left = ms; left > 0; left -= 500) {
      rig.hearAt(0.002, rig.clock.t + 500);
      await rig.tick();
    }
  };
  return {rig, handed, pass, wait, add,
    answer: (text) => add(answered(text), separator()),
    say: async () => {
      frontTurn(rig, ['done.']);
      await pass(1500);
    }};
}

test('a correction past the limit is handed over next, before news and before a later text', async () => {
  const {handed, pass, add, say} = await handoverRig();
  add(news(), answered('old news'), separator(), said(0, 'User: which volume'), answered('call volume'), separator(),
    said(0, 'User: and the run'), answered('the run finished'), separator(), said(0, 'User: are you sure'),
    answered('更正：media volume'), separator());
  await pass(1500);
  add(said(0, 'User: and the fern'), answered('fern'), separator());
  await pass(1500);
  for (let i = 0; i < 3; i++) await say();
  assert.deepEqual(handed, [['call volume', 'the run finished'], ['更正：media volume', 'fern'], ['old news']]);
});

test('ordinary results that hold the words of a correction go two at a time', async () => {
  const {handed, pass, add, say} = await handoverRig();
  const texts = ['之前说的报告发了', '依赖更正完了', '上一条讲的那个没写错', '勘误表归档了'];
  add(news(), ...texts.map((text) => answered(text)), separator());
  await pass(1500);
  await say();
  await say();
  assert.deepEqual(handed, [texts.slice(0, 2), texts.slice(2)]);
});

test('opening expires old answers and news and keeps recent news once', async () => {
  const ago = (minutes) => new Date(Date.now() - minutes * 60000).toISOString();
  const messages = [said(1, 'User: which gate'), {...answered('west', 2), timestamp: ago(8640)}, separator(3),
    news(4), {...answered('rain', 5), timestamp: ago(8641)}, {...answered('wind', 6), timestamp: ago(60)},
    separator(7), said(8, 'User: which floor'), {...answered('upper', 9), timestamp: ago(11)}];
  const store = storage();
  store.setItem('charliebot-talk-trial-line-s', 'local');
  messages[7].request_id = 'local';
  const open = () => load().createTalkReplies({storage: store, fetchFn: async () => json({messages})}, 's');
  const first = open();
  await first.poll();
  assert.deepEqual(tellAll(first), ['wind']);
  const next = open();
  await next.poll();
  assert.equal(next.next(), null);
  assert.equal(JSON.parse(store.getItem('charliebot-talk-trial-told-s')).length, 4);
});

function interrupt(rig, words) {
  rig.serve({...rig.audio(rig.pcm(0.1)), outputTranscription: {text: 'first, '}});
  rig.serve({interrupted: true});
  rig.serve({turnComplete: true});
  if (words) rig.serve({inputTranscription: {text: words}});
}

test('a spoken interruption retires the whole handover and keeps waiting news', async () => {
  const {rig, handed, pass, add} = await handoverRig();
  add(news(), answered('one'), answered('two'), answered('correction'), separator());
  await pass(1500);
  interrupt(rig, 'change topic');
  await pass(1500);
  assert.equal(handed.length, 1);
  frontTurn(rig, ['sure']);
  await pass(45000);
  assert.deepEqual(handed, [['one', 'two'], ['correction']]);
});

test('new words retire waiting answers but keep both answers that arrive later', async () => {
  const {rig, handed, pass, add, say} = await handoverRig();
  add(said(0, 'User: size'), answered('small'), separator());
  await pass(1000);
  await heardFromHim(rig);
  add(said(0, 'User: width'), answered('narrow'), separator(),
    said(0, 'User: height'), answered('short'), separator());
  await pass(1000);
  frontTurn(rig, ['sure']);
  await pass(2000);
  await say();
  assert.deepEqual(handed, [['narrow', 'short']]);
});

test('a handover that fails twice gives up its oldest text only', async () => {
  const {rig, handed, pass, add} = await handoverRig();
  add(news(), answered('one'), answered('two'), answered('three'), separator());
  await pass(1500);
  for (let i = 0; i < 3; i++) {
    frontTurn(rig, ['略过']);
    await pass(2000);
  }
  assert.deepEqual(handed, [['one', 'two'], ['one', 'two'], ['two', 'three'], ['two', 'three']]);
});

test('four spoken interruptions never repeat either answer', async () => {
  const {rig, handed, wait, add} = await handoverRig();
  const expected = [];
  for (let i = 0; i < 4; i++) {
    const pair = [`width ${i}`, `height ${i}`];
    expected.push(pair);
    for (const text of pair) add(said(0, 'User: measure'), answered(text), separator());
    await wait(2000);
    rig.serve({...rig.audio(rig.pcm(0.1)), outputTranscription: {text: 'width, '}});
    rig.hear(0.2, 6);
    rig.serve({interrupted: true});
    rig.serve({turnComplete: true});
    rig.hear(0.002, 6);
    rig.serve({inputTranscription: {text: 'next'}});
    frontTurn(rig, ['sure']);
    await wait(2500);
  }
  assert.deepEqual(handed, expected);
});

test('noise and a skip verdict each recover the cut and waiting answers', async () => {
  for (const words of ['', 'aside']) {
    const {rig, handed, pass, add} = await handoverRig();
    add(said(0, 'User: measure'), answered('width'), separator(),
      said(0, 'User: depth'), answered('depth'), separator(), said(0, 'User: height'), answered('height'), separator());
    await pass(1500);
    interrupt(rig, words);
    if (words) {
      rig.serve({turnComplete: true});
      await pass(1000);
      assert.equal(handed.length, 1);
      frontTurn(rig, ['略', '过']);
    }
    await pass(2000);
    frontTurn(rig, ['done.']);
    await pass(1500);
    assert.deepEqual(handed, [['width', 'depth'], ['width', 'depth'], ['height']]);
  }
});

test('a noise cuts one handover twice at most', async () => {
  const {rig, handed, pass, add} = await handoverRig();
  add(said(0, 'User: measure'), answered('width'), separator());
  await pass(1500);
  for (let i = 0; i < 3; i++) {
    interrupt(rig, '');
    await pass(3000);
  }
  assert.deepEqual(handed, [['width'], ['width']]);
});

test('words whose verdict never comes still retire the cut text when the socket drops or the talk stops', async () => {
  for (const end of [(rig) => rig.sockets.at(-1).onclose({reason: ''}), (rig) => rig.client.stop()]) {
    const {rig, pass, add} = await handoverRig();
    add(said(0, 'User: measure'), answered('width'), separator());
    await pass(1500);
    interrupt(rig, 'change topic');
    end(rig);
    assert.equal(JSON.parse(rig.store.getItem('charliebot-talk-trial-told-s')).length, 1);
  }
});

test('a late piece of the transcription retires no answer that became ready after the words', async () => {
  const {rig, handed, pass, add, say} = await handoverRig();
  await heardFromHim(rig);
  const long = rig.context.talkFloatToPcm16Base64(new Float32Array(72000).fill(0.05));
  rig.serve({...rig.audio(long), outputTranscription: {text: 'sure.'}, turnComplete: true});
  add(said(0, 'User: width'), answered('narrow'), separator());
  await pass(1500);
  rig.serve({inputTranscription: {text: ' please'}});
  // The handover goes out at the next pause. The front tells it, since an unanswered one goes again.
  await pass(3000);
  await say();
  await pass(12000);
  assert.deepEqual(handed, [['narrow']]);
});

test('a noise between the words and the reply retires no answer that became ready after the words', async () => {
  const {rig, handed, pass, add, say} = await handoverRig();
  await heardFromHim(rig);
  add(said(0, 'User: width'), answered('narrow'), separator());
  await pass(1500);
  rig.hear(0.2, 6);
  rig.hear(0.002, 15);
  frontTurn(rig, ['sure']);
  await pass(2000);
  await say();
  assert.deepEqual(handed, [['narrow']]);
});

test('a late piece of the transcription after the reply holds no handover', async () => {
  const {rig, handed, pass, add} = await handoverRig();
  await heardFromHim(rig);
  frontTurn(rig, ['sure']);
  rig.serve({inputTranscription: {text: ' please'}});
  add(said(0, 'User: width'), answered('narrow'), separator());
  await pass(1500);
  assert.deepEqual(handed, [['narrow']]);
});

test('a late transcript leaves the next telling free to finish and release another answer', async () => {
  const {rig, handed, pass, add, say} = await handoverRig();
  await heardFromHim(rig);
  frontTurn(rig, ['sure']);
  rig.serve({inputTranscription: {text: ' please'}});
  add(said(0, 'User: width'), answered('narrow'), separator());
  await pass(1500);
  add(said(0, 'User: height'), answered('short'), separator());
  await say();
  await pass(1500);
  assert.deepEqual(handed, [['narrow'], ['short']]);
});

test('closing after a noise and a late transcript keeps the unheard answer', async () => {
  const {rig, pass, add} = await handoverRig();
  await heardFromHim(rig);
  const long = rig.context.talkFloatToPcm16Base64(new Float32Array(72000).fill(0.05));
  rig.serve({...rig.audio(long), outputTranscription: {text: 'sure.'}, turnComplete: true});
  add(said(0, 'User: width'), answered('narrow'), separator());
  await pass(1500);
  rig.hear(0.2, 6);
  rig.hear(0.002, 15);
  rig.serve({inputTranscription: {text: ' please'}});
  rig.client.stop();
  assert.deepEqual(JSON.parse(rig.store.getItem('charliebot-talk-trial-told-s') ?? '[]'), []);
});

test('a late piece of the transcription after a noise retires no answer that became ready after the words', async () => {
  const {rig, handed, pass, wait, add} = await handoverRig();
  await heardFromHim(rig);
  const long = rig.context.talkFloatToPcm16Base64(new Float32Array(72000).fill(0.05));
  rig.serve({...rig.audio(long), outputTranscription: {text: 'sure.'}, turnComplete: true});
  add(said(0, 'User: width'), answered('narrow'), separator());
  await pass(1500);
  rig.hear(0.2, 6);
  rig.hear(0.002, 15);
  rig.serve({inputTranscription: {text: ' please'}});
  await wait(9000);
  assert.deepEqual(handed, [['narrow']]);
});

test('words that arrive after the skip verdict retire nothing', async () => {
  const {rig, handed, pass, add} = await handoverRig();
  add(said(0, 'User: measure'), answered('width'), separator());
  await pass(1500);
  interrupt(rig, '');
  rig.hear(0.2, 6);
  rig.hear(0.002, 30);
  frontTurn(rig, ['略', '过']);
  rig.serve({inputTranscription: {text: 'aside'}});
  await pass(3000);
  assert.deepEqual(handed, [['width'], ['width']]);
});

test('answers and news go in separate handovers, and a long queue in order, each after the last is told', async () => {
  const {handed, pass, add, say} = await handoverRig();
  add(news(), ...['n1', 'n2', 'n3', 'n4', 'n5'].map((text) => answered(text)), separator(),
    said(0, 'User: water the fern'), answered('fern'), separator());
  await pass(1500);
  await pass(5000);
  assert.deepEqual(handed, [['fern']], 'the rest waits for the front to finish');
  for (let i = 0; i < 4; i++) await say();
  assert.deepEqual(handed, [['fern'], ['n1', 'n2'], ['n3', 'n4'], ['n5']]);
});

test('a text past the size of a handover goes alone', async () => {
  const {handed, pass, add, say} = await handoverRig();
  const long = 'long '.repeat(200).trim();
  add(news(), answered('one'), answered(long), answered('two'), separator());
  await pass(1500);
  await say();
  await say();
  assert.deepEqual(handed, [['one'], [long], ['two']]);
});

for (const [name, end, waits] of [
  ['is freed when the turn ends with `-`', (add) => add(answered('-'), separator()), 3000],
  ['is freed at 40 s', () => {}, 40000],
]) {
  test(`news waits while his line is open and ${name}`, async () => {
    const {handed, pass, add} = await handoverRig();
    // A running turn answers the news, and his line waits for the next one.
    add(news(), answered('old news'), said(0, 'User: is the fern watered'));
    await pass(waits - 2000);
    assert.deepEqual(handed, []);
    add(separator());
    end(add);
    await pass(4000);
    assert.deepEqual(handed, [['old news']]);
  });
}

test('an answer to him is told at once while news is held for another line of his', async () => {
  const {handed, pass, add} = await handoverRig();
  add(said(0, 'User: and the cactus'), answered('cactus answer'), said(0, 'User: and the fern'), answered('-'));
  await pass(1500);
  assert.deepEqual(handed, [['cactus answer']]);
});

test('a line of his that has not reached the back holds news', async () => {
  const messages = [separator(1)];
  const {rig, handed, pass, add} = await handoverRig(messages);
  rig.hear(0.002, 10);
  rig.hear(0.2, 10);
  rig.hear(0.002, 10);
  rig.serve({inputTranscription: {text: 'is the fern watered'}});
  frontTurn(rig, ['let me ask.']);
  add(news(), answered('old news'), separator());
  await pass(10000);
  assert.deepEqual(handed, []);
  await pass(32000);
  assert.deepEqual(handed, [['old news']]);
});
