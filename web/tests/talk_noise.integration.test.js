// Signals for the talk's speech detection while the front is silent: car noise at each level, and speech a number of
// decibels above it, fed to the ears as the microphone gives them. Each test runs seconds of audio, so the tests are an
// integration suite: a unit test's alone time is capped at 0.15 s by dev/check-unit-test-time.mjs. Both signals are
// deterministic, so a failing run can be read again.
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic} = require('./lib/static_sources');

const CHUNK_SAMPLES = 1600;
const CHUNK_MS = 100;

// The ears of one talk. `hear` feeds one chunk and returns what they made of it.
function listen() {
  const context = vm.createContext({console, btoa, atob});
  for (const name of ['talk-audio.js', 'talk-trial-ears.js']) {
    vm.runInContext(readPackageStatic('features', 'talk', name), context, {filename: name});
  }
  const ears = context.createTalkEars(() => null);
  let now = 0;
  return (samples) => ears.feed(samples, now += CHUNK_MS);
}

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

// Speech from the very first chunk, whose last quarter second is soft (a fifth of the level), then two seconds of pause.
for (const [label, noiseDbfs] of [['in silence', null], ['over steady noise 10 dB below it', -30]]) {
  test(`speech that starts in the first chunk and ends softly ${label} is heard whole`, () => {
    const hear = listen();
    const speech = speechSound(1.6, 10, -30);
    for (let i = speech.length - 4000; i < speech.length; i++) speech[i] /= 5;
    const noise = noiseDbfs === null ? (count) => new Float32Array(count) : carNoise(noiseDbfs);
    const fed = [];
    const heard = [];
    for (let at = 0; at < speech.length + 2 * 16000; at += CHUNK_SAMPLES) {
      fed.push(mixed(noise, speech, at));
      heard.push(hear(fed.at(-1)));
    }
    const events = heard.map(({event}) => event);
    assert.equal(events.filter(Boolean).join(), 'start,end', 'one speech');
    assert.equal(heard[events.indexOf('start')].lead[0], fed[0], 'the audio sent starts with the first chunk');
    assert.ok(events.indexOf('end') >= speech.length / CHUNK_SAMPLES, 'it ends after the last word');
  });
}

for (const dbfs of NOISE_LEVELS_DBFS) {
  test(`steady car noise at ${dbfs} dBFS for ten minutes: no false start`, () => {
    const hear = listen();
    const noise = carNoise(dbfs);
    let starts = 0;
    for (let i = 0; i < (10 * 60 * 1000) / CHUNK_MS; i++) {
      if (hear(noise(CHUNK_SAMPLES)).event === 'start') starts += 1;
    }
    assert.equal(starts, 0);
  });
}

// Speech 10 and 15 dB above each noise level: twenty utterances at each, each started in noise and then quiet. The
// start must come within 1.5 s of the onset.
for (const db of [10, 15]) {
  for (const dbfs of NOISE_LEVELS_DBFS) {
    test(`speech ${db} dB above ${dbfs} dBFS noise is heard at once, in twenty utterances`, () => {
      const hear = listen();
      const noise = carNoise(dbfs, 11);
      for (let trial = 0; trial < 20; trial++) {
        for (let i = 0; i < 30; i++) hear(noise(CHUNK_SAMPLES));
        const speech = speechSound(1.5, db, dbfs);
        let heardAt = null;
        for (let at = 0; at < speech.length; at += CHUNK_SAMPLES) {
          if (hear(mixed(noise, speech, at)).event === 'start' && heardAt === null) heardAt = at;
        }
        assert.notEqual(heardAt, null, `utterance ${trial} is missed`);
        assert.ok(((heardAt + CHUNK_SAMPLES) / 16000) * 1000 <= 1500, `utterance ${trial} starts late`);
        for (let i = 0; i < 90; i++) hear(noise(CHUNK_SAMPLES));
      }
    });
  }
}
