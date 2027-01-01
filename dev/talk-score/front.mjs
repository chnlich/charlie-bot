// Runs the voice scenarios against the front's real voice service, direct on its websocket: no server, no relay.
// Usage: node --experimental-websocket dev/talk-score/front.mjs [--runs N] [--only v1,v2,v3] [--jobs N] [--out DIR]
// One run of a script is one voice conversation; the round's budget counts them. Results land in
// <out>/front-<utc>.json as {script, run, marks, events} per conversation.
import fs from 'node:fs';
import path from 'node:path';
import {HERE, VoiceSession} from './lib.mjs';
import {VOICE_SCRIPTS, RULES, STATUS, liveHints} from './scenarios.mjs';

const args = process.argv.slice(2);
function takeFlag(name, fallback) {
  const at = args.indexOf(name);
  if (at < 0) return fallback;
  const value = args[at + 1];
  args.splice(at, 2);
  return value;
}
const RUNS = Number(takeFlag('--runs', '10'));
const ONLY = takeFlag('--only', null);
const OUT = takeFlag('--out', path.join(HERE, 'out'));
const JOBS = Number(takeFlag('--jobs', '8'));
const scripts = ONLY ? ONLY.split(',') : Object.keys(VOICE_SCRIPTS);
for (const name of scripts) {
  if (!VOICE_SCRIPTS[name]) throw new Error(`no voice script ${name}`);
}
fs.mkdirSync(OUT, {recursive: true});

const jobs = [];
for (const name of scripts) for (let run = 0; run < RUNS; run++) jobs.push([name, run]);
const results = [];
let next = 0;
await Promise.all(Array.from({length: JOBS}, async () => {
  while (next < jobs.length) {
    const [name, run] = jobs[next++];
    const {status = STATUS, page = null} = VOICE_SCRIPTS[name];
    const sess = new VoiceSession({rules: RULES, status, page, hints: liveHints()});
    const started = Date.now();
    try {
      await sess.connect();
      const {marks, events} = await VOICE_SCRIPTS[name](sess);
      results.push({script: name, run, marks, events, wallMs: Date.now() - started});
      console.log(`${name}#${run}`, Object.entries(marks).map(([k, v]) => `${k}=${v ? 'ok' : 'FAIL'}`).join(' '));
    } catch (error) {
      results.push({script: name, run, error: String(error && error.message || error), events: sess.events, wallMs: Date.now() - started});
      console.log(`${name}#${run} ERROR ${error && error.message || error}`);
    } finally {
      sess.close();
    }
  }
}));

const file = path.join(OUT, `front-${new Date().toISOString().replace(/[:.]/g, '-')}.json`);
fs.writeFileSync(file, JSON.stringify({runs: RUNS, scripts, results}, null, 1));
console.log(`wrote ${file} (${results.length} conversations)`);
