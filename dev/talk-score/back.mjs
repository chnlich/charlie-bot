// Scores the talk back's routing on the invented cases of back-cases.mjs. Each case is one one-shot call on the
// judge call class (the same model family the talk back session runs), with prompts/talk_session.md, the invented
// goal and the probe frame as the system prompt. Usage:
//   node dev/talk-score/back.mjs [--samples N] [--only b01,b26] [--out DIR]
// Writes <out>/back-<utc>.json: per case and sample the parsed answer and its pass marks.
import fs from 'node:fs';
import path from 'node:path';
import {HERE, oneShot, parseJson} from './lib.mjs';
import {BACK_CASES, BACK_SESSIONS, BACK_GOAL, BACK_FRAME, guardPass, unknownPass, handoffMarks, newsMarks, driveMarks} from './back-cases.mjs';

const args = process.argv.slice(2);
function takeFlag(name, fallback) {
  const at = args.indexOf(name);
  if (at < 0) return fallback;
  const value = args[at + 1];
  args.splice(at, 2);
  return value;
}
const SAMPLES = Number(takeFlag('--samples', '3'));
const ONLY = takeFlag('--only', null);
const OUT = path.resolve(takeFlag('--out', path.join(HERE, 'out')));
const JOBS = Number(takeFlag('--jobs', '6'));
const cases = ONLY ? BACK_CASES.filter((c) => ONLY.split(',').includes(c.id)) : BACK_CASES;
fs.mkdirSync(OUT, {recursive: true});

const RULES = fs.readFileSync(path.join(HERE, '..', '..', 'prompts', 'talk_session.md'), 'utf8').trim();
const SYSTEM = `${RULES}\n\nThis session's Goal: ${BACK_GOAL}\n\n${BACK_FRAME}`;
const sysFile = path.join(OUT, 'back-system.md');
fs.writeFileSync(sysFile, SYSTEM);

function userPrompt(item) {
  const sessions = BACK_SESSIONS.map((s) => JSON.stringify(Object.fromEntries(Object.entries(s).filter(([, v]) => v)), ));
  const conv = (item.prior || []).join('\n');
  const lines = [...(item.msg ? [`User: ${item.msg}`] : []), ...(item.news ? [item.news] : [])];
  return `Time now: ${new Date().toISOString().slice(0, 16)}Z\n\nOpen sessions (most recently active first):\n${sessions.join('\n')}\n\nConversation so far (User: is him, Voice: is the voice):\n${conv}\n${lines.join('\n\n')}`;
}

const workdir = fs.mkdtempSync(path.join(OUT, 'back-work-'));
const jobs = [];
for (const item of cases) for (let s = 0; s < SAMPLES; s++) jobs.push([item, s]);
const results = [];
let next = 0;
await Promise.all(Array.from({length: JOBS}, async () => {
  while (next < jobs.length) {
    const [item, sample] = jobs[next++];
    const t0 = Date.now();
    try {
      const taskFile = path.join(workdir, `${item.id}.${sample}.txt`);
      fs.writeFileSync(taskFile, userPrompt(item));
      const raw = await oneShot(sysFile, taskFile, workdir);
      const answer = parseJson(raw);
      const record = {id: item.id, sample, ambiguous: Boolean(item.ambiguous), wallMs: Date.now() - t0, answer, raw: raw.slice(0, 4000)};
      if (item.kind === 'drive') {
        const last = String((answer && answer.last) || '');
        record.detail = {last, marks: driveMarks(item, last)};
        record.pass = Object.values(record.detail.marks).every(Boolean);
      } else if (item.kind === 'news') {
        const last = String((answer && answer.last) || '');
        record.detail = {last, marks: newsMarks(item, last)};
        record.pass = Object.values(record.detail.marks).every(Boolean);
      } else if (item.kind === 'handoff') {
        record.target = String((answer && answer.target) || '').trim().toLowerCase();
        const last = String((answer && answer.last) || '');
        const sent = String((answer && answer.text) || '');
        record.detail = {sent, last, marks: handoffMarks(item, record.target, last, sent)};
        record.pass = Object.values(record.detail.marks).every(Boolean);
      } else if (item.kind === 'guard') {
        const sent = String((answer && answer.text) || '');
        const last = String((answer && answer.last) || '');
        const sure = Boolean(answer && answer.sure);
        record.detail = {sent, last, sure};
        record.pass = guardPass(item, sent, last);
      } else if (item.kind === 'unknown') {
        record.target = String((answer && answer.target) || '').trim().toLowerCase();
        const last = String((answer && answer.last) || '');
        record.pass = unknownPass(item, record.target, answer && answer.sure, last);
        record.detail = {sure: answer && answer.sure, text: String((answer && answer.text) || '').slice(0, 300), last};
      } else {
        const target = answer ? String(answer.target || '').trim().toLowerCase() : '';
        record.target = target === 'new' ? 'new' : target;
        record.pass = item.accept.includes(record.target);
        record.detail = {sure: answer && answer.sure, text: (answer && answer.text || '').slice(0, 300)};
      }
      results.push(record);
      console.log(`${item.id}#${sample}`, record.pass ? 'ok' : 'FAIL', record.target || '', Math.round(record.wallMs / 100) / 10 + 's');
    } catch (error) {
      results.push({id: item.id, sample, wallMs: Date.now() - t0, error: String(error && error.message || error).slice(0, 500)});
      console.log(`${item.id}#${sample} ERROR ${String(error && error.message || error).slice(0, 120)}`);
    }
  }
}));

const file = path.join(OUT, `back-${new Date().toISOString().replace(/[:.]/g, '-')}.json`);
fs.writeFileSync(file, JSON.stringify({samples: SAMPLES, results}, null, 1));
const scored = results.filter((r) => r.pass !== undefined);
console.log(`wrote ${file}: ${scored.filter((r) => r.pass).length}/${scored.length} pass, ${results.length - scored.length} errors`);
