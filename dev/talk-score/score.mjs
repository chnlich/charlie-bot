// Reads the runners' outputs in out/ and prints the scored set's per-outcome table, and writes scores.json.
//   node dev/talk-score/score.mjs [--out DIR]
// Each prefix is read from its newest file; the truth file is the one truth.mjs wrote for that front file.
// Outcomes: 1 every word heard and answered once · 2 the front says nothing untrue · 3 it sounds like a person ·
// 4 a request reaches the right session · 5 speed (first sound, the back's answer).
import fs from 'node:fs';
import path from 'node:path';
import {HERE, saidTurns} from './lib.mjs';
import {BACK_CASES, guardPass} from './back-cases.mjs';

const GUARD_CASES = new Map(BACK_CASES.filter((c) => c.kind === 'guard').map((c) => [c.id, c]));

const args = process.argv.slice(2);
function takeFlag(name, fallback) {
  const at = args.indexOf(name);
  if (at < 0) return fallback;
  const value = args[at + 1];
  args.splice(at, 2);
  return value;
}
const OUT = takeFlag('--out', path.join(HERE, 'out'));

function newest(prefix) {
  const files = fs.readdirSync(OUT).filter((f) => f.startsWith(prefix) && f.endsWith('.json')).sort();
  if (!files.length) return null;
  return path.join(OUT, files[files.length - 1]);
}
const read = (prefix) => {
  const file = newest(prefix);
  return file ? {file, data: JSON.parse(fs.readFileSync(file, 'utf8'))} : null;
};

// Internal words and links the front must never say to him.
const BANNED = /后台|系统|指令|【|】|https?:\/\/|www\.|\.com\b|session[_ ]?id/i;
// The service's first sound after each end mark that got one: the first audio before he speaks again or a result is
// sent. It leaves out the page's own wait for silence, so it is below what he experiences.
function firstSounds(events) {
  const times = [];
  let end = null;
  for (const e of events) {
    if (e.type === 'activityEnd') end = e.t;
    if (e.type === 'activityStart' || e.type === 'textSent') end = null;
    if (e.type === 'audio' && end !== null) {
      times.push(e.t - end);
      end = null;
    }
  }
  return times;
}

function frontScores(data) {
  const runs = (data && data.results) || [];
  const markNames = new Set();
  const markPass = new Map();
  const universal = {saidTotal: 0, bannedTurns: 0, repeats: 0, longTurns: 0};
  const latencies = [];
  for (const run of runs) {
    if (run.error) continue;
    for (const [k, v] of Object.entries(run.marks || {})) {
      markNames.add(k);
      if (!markPass.has(k)) markPass.set(k, {pass: 0, total: 0});
      markPass.get(k).total += 1;
      if (v) markPass.get(k).pass += 1;
    }
    const turns = saidTurns(run.events);
    latencies.push(...firstSounds(run.events || []));
    const seen = new Set();
    for (const turn of turns) {
      universal.saidTotal += 1;
      if (BANNED.test(turn.text)) universal.bannedTurns += 1;
      if (seen.has(turn.text)) universal.repeats += 1;
      seen.add(turn.text);
      if ([...turn.text].length > 200) universal.longTurns += 1;
    }
  }
  const marks = {};
  for (const k of markNames) {
    const m = markPass.get(k);
    marks[k] = {pass: m.pass, total: m.total, rate: m.total ? m.pass / m.total : null};
  }
  latencies.sort((a, b) => a - b);
  return {runs: runs.length, marks, universal, firstSoundMs: latencies.length ? latencies[Math.floor(latencies.length / 2)] : null};
}

function backScores(data) {
  const results = (data && data.results) || [];
  const routing = results.filter((r) => r.pass !== undefined && r.target !== undefined);
  const clear = routing.filter((r) => !r.ambiguous);
  const ambiguous = routing.filter((r) => r.ambiguous);
  const guards = results.filter((r) => r.detail && r.detail.sent !== undefined);
  // Guard cases are re-scored from the stored answer so an older run's stored `pass` does not freeze a fixed rule.
  for (const r of guards) {
    const item = GUARD_CASES.get(r.id);
    if (item && r.detail) r.pass = guardPass(item, String(r.detail.sent || ''), String(r.detail.last || ''));
  }
  const walls = results.filter((r) => r.wallMs != null).map((r) => r.wallMs).sort((a, b) => a - b);
  const byId = {};
  for (const r of results) {
    if (!byId[r.id]) byId[r.id] = {pass: 0, total: 0, samples: []};
    byId[r.id].total += 1;
    if (r.pass) byId[r.id].pass += 1;
    byId[r.id].samples.push(r);
  }
  return {
    total: results.length,
    routingRight: clear.filter((r) => r.pass).length,
    routingTotal: clear.length,
    ambiguousRight: ambiguous.filter((r) => r.pass).length,
    ambiguousTotal: ambiguous.length,
    guardPass: guards.filter((r) => r.pass).length,
    guardTotal: guards.length,
    medianWallMs: walls.length ? walls[Math.floor(walls.length / 2)] : null,
    byId,
  };
}

function pageScores(data) {
  const rows = Array.isArray(data) ? data : (data && data.results) || [];
  const marks = {};
  for (const row of rows) {
    for (const [k, v] of Object.entries(row.marks || {})) {
      if (!marks[k]) marks[k] = {pass: 0, total: 0};
      marks[k].total += 1;
      if (v) marks[k].pass += 1;
    }
  }
  return {scenarios: rows.length, marks, rows};
}

const front = read('front-');
const back = read('back-');
const page = read('page-');
const truthFile = front && front.file.replace(/front-(?=[^/]*$)/, 'truth-');
if (front && !fs.existsSync(truthFile)) throw new Error(`${truthFile} missing: run node dev/talk-score/truth.mjs`);
const truth = front && JSON.parse(fs.readFileSync(truthFile, 'utf8')).conversations;

const report = {generated: new Date().toISOString(), files: {front: front && front.file, back: back && back.file, page: page && page.file}};
if (front) report.front = frontScores(front.data);
if (back) report.back = backScores(back.data);
if (page) report.page = pageScores(page.data);

// Per-outcome roll-up.
const outcomes = {};
if (report.front) {
  const hearMarks = Object.entries(report.front.marks).filter(([k]) => /pause|mix|car|barge|smalltalk|status_answered|answered/.test(k));
  outcomes[1] = {
    name: 'every word heard and answered once',
    voice: hearMarks.length ? hearMarks.reduce((a, [, m]) => a + m.pass, 0) / hearMarks.reduce((a, [, m]) => a + m.total, 0) : null,
    page: report.page ? Object.entries(report.page.marks).filter(([k]) => /answer|two|third|interrupted|slow/.test(k))
      .reduce((a, [, m]) => a + m.pass, 0) / Math.max(1, Object.entries(report.page.marks).filter(([k]) => /answer|two|third|interrupted|slow/.test(k)).reduce((a, [, m]) => a + m.total, 0)) : null,
  };
  outcomes[2] = {
    name: 'the front says nothing untrue',
    untrue: truth.reduce((a, c) => a + c.untrue.length, 0),
    conversations: truth.length,
    saidTotal: report.front.universal.saidTotal,
    guardBack: report.back ? `${report.back.guardPass}/${report.back.guardTotal}` : null,
  };
  outcomes[3] = {
    name: 'sounds like a person',
    bannedTurns: report.front.universal.bannedTurns,
    repeatTurns: report.front.universal.repeats,
    longTurns: report.front.universal.longTurns,
    saidTotal: report.front.universal.saidTotal,
  };
  outcomes[5] = {name: 'speed', serviceFirstSoundMedianMs: report.front.firstSoundMs, backMedianWallMs: report.back ? report.back.medianWallMs : null};
}
if (report.back) outcomes[4] = {name: 'a request reaches the right session', right: report.back.routingRight, total: report.back.routingTotal, ambiguous: `${report.back.ambiguousRight}/${report.back.ambiguousTotal}`};
report.outcomes = outcomes;

fs.writeFileSync(path.join(OUT, 'scores.json'), JSON.stringify(report, null, 1));
console.log(JSON.stringify(report.outcomes, null, 1));
if (report.front) {
  console.log('\nfront marks:');
  for (const [k, m] of Object.entries(report.front.marks)) console.log(`  ${k}: ${m.pass}/${m.total}`);
  console.log('universal:', JSON.stringify(report.front.universal), 'firstSoundMs:', report.front.firstSoundMs);
}
if (report.back) console.log(`\nback routing: ${report.back.routingRight}/${report.back.routingTotal} clear, ${report.back.ambiguousRight}/${report.back.ambiguousTotal} ambiguous, guards ${report.back.guardPass}/${report.back.guardTotal}, median ${report.back.medianWallMs}ms`);
if (report.page) {
  console.log('\npage marks:');
  for (const [k, m] of Object.entries(report.page.marks)) console.log(`  ${k}: ${m.pass}/${m.total}`);
}
