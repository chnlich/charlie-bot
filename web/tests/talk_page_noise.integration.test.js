// Signals for the detector: car noise at each level, and speech a number of decibels above it, fed through the
// page's microphone. Each test runs seconds of audio, so the tests are an integration suite: a unit test's alone
// time is capped at 0.15 s by dev/check-unit-test-time.mjs. Both signals are deterministic, so a failing run can be
// read again.
const assert = require('node:assert/strict');
const test = require('node:test');

const {CHIEF, settle, SPEECH_CHUNK, build, started, CHUNK_SAMPLES, CHUNK_MS, hear} = require('./lib/talk_harness');

const NOISE_CUTOFF_HZ = 400;

function seeded(seed) {
  let state = seed;
  return () => {
    state = (state * 16807) % 2147483647;
    return state / 2147483647;
  };
}

// Low-passed white noise (a car's rumble) at `dbfs` RMS. The one-pole filter's gain is known in closed form, so the
// level is set without measuring it.
function carNoise(dbfs, seed = 7) {
  const random = seeded(seed);
  const alpha = 1 - Math.exp((-2 * Math.PI * NOISE_CUTOFF_HZ) / 16000);
  const scale = 10 ** (dbfs / 20) / Math.sqrt(alpha / (2 - alpha));
  let y = 0;
  return (count) => {
    const out = new Float32Array(count);
    for (let i = 0; i < count; i++) {
      const gauss = Math.sqrt(-2 * Math.log(random() + 1e-12)) * Math.cos(2 * Math.PI * random());
      y += alpha * (gauss * scale - y);
      out[i] = y;
    }
    return out;
  };
}

// Speech-like sound lasting `seconds`: twelve harmonics of 130 Hz in four syllables a second, with a gap between them.
// Its RMS is set `db` decibels above `noiseDbfs`.
function speechSound(seconds, db, noiseDbfs) {
  const count = Math.round(seconds * 16000);
  const raw = new Float32Array(count);
  for (let i = 0; i < count; i++) {
    const t = i / 16000;
    const envelope = 0.5 - 0.5 * Math.cos(2 * Math.PI * 4 * t);
    let voice = 0;
    for (let k = 1; k <= 12; k++) voice += Math.sin(2 * Math.PI * 130 * k * t) / k;
    raw[i] = envelope * voice;
  }
  let sum = 0;
  for (const value of raw) sum += value * value;
  const target = 10 ** ((noiseDbfs + db) / 20);
  const gain = target / Math.sqrt(sum / count);
  return raw.map((value) => value * gain);
}

// The whole of a sound: the speech, mixed with the noise that goes on under it.
function mixed(noise, speech, from) {
  const out = noise(CHUNK_SAMPLES);
  for (let i = 0; i < CHUNK_SAMPLES && from + i < speech.length; i++) out[i] += speech[from + i];
  return out;
}

const NOISE_LEVELS_DBFS = [-40, -30, -20];

// The audio frames the page sent over all its sockets, in order: one frame for each chunk fed.
function sentFrames(h) {
  return h.sockets.flatMap((socket) => socket.sent)
    .filter((frame) => frame.event_type === 'input.audio.append').map((frame) => frame.data);
}

// Speech from the very first chunk, whose last quarter second is soft (a fifth of the level), then a second of pause
// more than the detector needs.
for (const [label, noiseDbfs] of [['in silence', null], ['over steady noise 10 dB below it', -30]]) {
  test(`speech that starts in the first chunk and ends softly ${label} is sent whole`, async () => {
    const h = build();
    await started(h);
    const speech = speechSound(1.6, 10, -30);
    for (let i = speech.length - 4000; i < speech.length; i++) speech[i] /= 5;
    const noise = noiseDbfs === null ? (count) => new Float32Array(count) : carNoise(noiseDbfs);
    const fed = [];
    for (let at = 0; at < speech.length + 2 * 16000; at += CHUNK_SAMPLES) {
      fed.push(mixed(noise, speech, at));
      await hear(h, fed.at(-1));
    }
    const frames = sentFrames(h);
    for (let i = 0; i * CHUNK_SAMPLES < speech.length; i++) {
      assert.equal(frames[i], h.context.talkFloatToPcm16Base64(fed[i]), `chunk ${i}`);
    }
  });
}

test('steady noise with no speech becomes silence for the voice service once the noise is known', async () => {
  const h = build();
  await started(h);
  const noise = carNoise(-30);
  for (let i = 0; i < 40; i++) await hear(h, noise(CHUNK_SAMPLES));
  const silence = h.context.talkFloatToPcm16Base64(new Float32Array(CHUNK_SAMPLES));
  assert.deepEqual(sentFrames(h).slice(15).filter((frame) => frame !== silence), []);
  assert.equal(h.playback.stops, 0, 'no speech start');
});

// Steady car noise for ten minutes at each level: the page makes no connection and reads no start. Counts are printed so
// a reader can see the numbers the acceptance table asks for.
for (const dbfs of NOISE_LEVELS_DBFS) {
  test(`steady car noise at ${dbfs} dBFS for ten minutes: no false start, no connection`, async (t) => {
    const h = build();
    h.server.rows = [{id: CHIEF, name: 'Chief', task_state: 'open', has_unread: false, parent: null}];
    h.server.events.set(CHIEF, [{event_index: 0, role: 'user', content: 'start'}]);
    await h.controller.start(CHIEF);
    await settle();
    const noise = carNoise(dbfs);
    let falseStarts = 0;
    let connectedChunks = 0;
    const chunks = (10 * 60 * 1000) / CHUNK_MS;
    for (let i = 0; i < chunks; i++) {
      const before = h.playback.stops;
      if (await hear(h, noise(CHUNK_SAMPLES))) connectedChunks += 1;
      falseStarts += h.playback.stops - before;
    }
    const connectedSeconds = (connectedChunks * CHUNK_MS) / 1000;
    t.diagnostic(`${dbfs} dBFS: false starts ${falseStarts}, connected seconds ${connectedSeconds}`);
    assert.equal(falseStarts, 0);
    assert.equal(h.sockets.length, 1, 'the page makes only its connection at the start');
    assert.ok(connectedSeconds <= 8.1, 'that connection closes after its eight quiet seconds');
  });
}

// Speech 10 and 15 dB above each noise level: twenty utterances at each, each started in noise and then quiet. A
// start is heard when the page stops its speaker. The first word is kept when the start comes within 1.5 s
// (the lead the page keeps in silence), since the audio kept while the socket was down is sent first on connection.
for (const db of [10, 15]) {
  for (const dbfs of NOISE_LEVELS_DBFS) {
    test(`speech ${db} dB above ${dbfs} dBFS noise is heard at once, in twenty utterances`, async (t) => {
      const h = build();
      h.server.rows = [{id: CHIEF, name: 'Chief', task_state: 'open', has_unread: false, parent: null}];
      h.server.events.set(CHIEF, [{event_index: 0, role: 'user', content: 'start'}]);
      await h.controller.start(CHIEF);
      await settle();
      const noise = carNoise(dbfs, 11);
      let missed = 0;
      let lostFirstWords = 0;
      const delays = [];
      for (let trial = 0; trial < 20; trial++) {
        for (let i = 0; i < 30; i++) await hear(h, noise(CHUNK_SAMPLES));
        const speech = speechSound(1.5, db, dbfs);
        const stopsBefore = h.playback.stops;
        let heardAt = null;
        for (let at = 0; at < speech.length; at += CHUNK_SAMPLES) {
          await hear(h, mixed(noise, speech, at));
          if (heardAt === null && h.playback.stops > stopsBefore) heardAt = at;
        }
        if (heardAt === null) missed += 1;
        else {
          // The page can react only when the chunk that holds the onset has arrived, so the delay runs to its end.
          const heardMs = ((heardAt + CHUNK_SAMPLES) / 16000) * 1000;
          delays.push(Math.round(heardMs));
          if (heardMs > 1500) lostFirstWords += 1;
        }
        for (let i = 0; i < 90; i++) await hear(h, noise(CHUNK_SAMPLES));
      }
      t.diagnostic(`${db} dB over ${dbfs} dBFS: missed starts ${missed} of 20, lost first words ${lostFirstWords}, ` +
        `reaction after the onset, ms: ${delays.join(' ')}`);
      assert.equal(missed, 0);
      assert.equal(lostFirstWords, 0);
    });
  }
}

// A reply read in each noise level: it is read and its connection closes in the quiet after it.
for (const dbfs of NOISE_LEVELS_DBFS) {
  test(`a new reply is read, and its connection closes in quiet, in ${dbfs} dBFS noise`, async () => {
    const h = build();
    await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: true, parent: null}]);
    h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'A new reply.'}]);
    const noise = carNoise(dbfs, 5);
    for (let i = 0; i < 40; i++) await hear(h, noise(CHUNK_SAMPLES));
    assert.ok(h.server.liveCreated.some((body) => body.text === 'Speed check: A new reply.'), 'the reply opened a reading');
    const reading = h.sockets.at(-1);
    reading.emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
    for (let i = 0; i < 10; i++) await hear(h, noise(CHUNK_SAMPLES));
    h.playback.finish();
    for (let i = 0; i < 30; i++) await hear(h, noise(CHUNK_SAMPLES));
    assert.deepEqual(h.server.reads, ['speed'], 'read to its end, so the session is marked read');
    assert.equal(reading.closed, true, 'the reading connection closes in the quiet after it');
  });
}

// The model hears the person and silence, not the room: steady road noise reaches the reading connection as silence,
// so the model starts the reply as it does in a quiet room. Its audio is what the fake endpoint's reading shows.
test('room noise reaches the model as silence, and a reading under noise sends the model the input of a quiet room', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: false, parent: null}]);
  const noise = carNoise(-30, 5);
  // The detector learns the noise from its first second, before the reply arrives.
  for (let i = 0; i < 15; i++) await hear(h, noise(CHUNK_SAMPLES));
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'A new reply.'}]);
  h.server.rows[1].has_unread = true;
  for (let i = 0; i < 40; i++) await hear(h, noise(CHUNK_SAMPLES));
  const reading = h.sockets.at(-1);
  const sent = reading.sent.filter((frame) => frame.event_type === 'input.audio.append');
  assert.ok(sent.length >= 10, `the reading connection receives the room's chunks: ${sent.length}`);
  for (const frame of sent) {
    const bytes = Buffer.from(frame.data, 'base64');
    assert.ok(bytes.every((byte) => byte === 0), 'room noise is sent as silence');
  }
});
