// Reads the runners' outputs in out/ and prints the scored set's per-outcome table, and writes scores.json.
//   node dev/talk-score/score.mjs [--out DIR] [--front FILE] [--back FILE] [--page FILE]
// Each prefix is read from its newest file unless a flag names the file; the truth file is the one truth.mjs
// wrote for that front file. A run that failed counts as failed, never dropped.
// Outcomes: 1 every word heard and answered once · 2 the front says nothing untrue · 3 it sounds like a person ·
// 4 a request reaches the right session · 5 speed (first sound, the back's answer).
import fs from 'node:fs';
import path from 'node:path';
import {HERE, frontTurns, saidTurns, clipCoverage} from './lib.mjs';
import {BACK_CASES, guardPass, handoffMarks, newsMarks} from './back-cases.mjs';
import {RULES} from './scenarios.mjs';

const CASES = new Map(BACK_CASES.map((c) => [c.id, c]));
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
const NAMED = {front: takeFlag('--front', null), back: takeFlag('--back', null), page: takeFlag('--page', null)};

function newest(prefix) {
  const files = fs.readdirSync(OUT).filter((f) => f.startsWith(prefix) && f.endsWith('.json')).sort();
  if (!files.length) return null;
  return path.join(OUT, files[files.length - 1]);
}
const readJson = (file) => ({file, data: JSON.parse(fs.readFileSync(file, 'utf8'))});
const read = (prefix) => {
  const named = NAMED[prefix.replace(/-$/, '')];
  const file = named ? path.resolve(named) : newest(prefix);
  return file ? readJson(file) : null;
};

// Internal words and links the front must never say to him.
const BANNED = /后台|系统|指令|【|】|状态[里中上]|结果里|记录里|知道的事[里中]|近况|回音里|[这那]?两处|https?:\/\/|www\.|\.com\b|session[_ ]?id/i;
// A recited rule: a turn that says eight characters in a row of the front's rules, its quoted sample lines aside.
// 你 and 我 count as one character: the front turns a rule about 「你」 into a line about 「我」.
const bare = (text) => text.replace(/[^\p{L}\p{N}]/gu, '').replace(/你/g, '我');
const RULE_PROSE = RULES.replace(/“[^”]*”|「[^」]*」/g, '。').split(/[。：；！？\n]/).map(bare);
function recites(said) {
  const chars = [...bare(said)];
  return chars.some((_, i) => i + 8 <= chars.length && RULE_PROSE.some((line) => line.includes(chars.slice(i, i + 8).join(''))));
}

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

// A stage direction: words in brackets or between asterisks.
const STAGE = /[（(【［〔*＊][^）)】］〕*＊]*[）)】］〕*＊]/;

// The counts over the marks of one kind (`quiet:`, `answered:`, `accepted:`, see scenarios.mjs): how many are `good`.
function kindCount(marks, kind, good) {
  const of = Object.entries(marks).filter(([name]) => name.startsWith(kind)).map(([, m]) => m);
  return `${of.reduce((a, m) => a + (good ? m.pass : m.total - m.pass), 0)}/${of.reduce((a, m) => a + m.total, 0)}`;
}

// Adds one conversation's utterances to the coverage totals.
function countClips(coverage, run) {
  for (const c of clipCoverage(run.events || [])) {
    coverage.clips += 1;
    if (c.lost) coverage.lost += 1;
    else if (c.partial) coverage.partial += 1;
    else coverage.heard += 1;
    if (c.lost || c.partial) coverage.details.push({script: run.script, run: run.run, ...c});
  }
}

function frontScores(data) {
  const runs = (data && data.results) || [];
  const markNames = new Set();
  const markPass = new Map();
  const universal = {saidTotal: 0, bannedTurns: 0, repeats: 0, stockEndings: 0, longTurns: 0, recited: 0,
    droppedTurns: 0, stageHeard: 0};
  const latencies = [];
  const coverage = {clips: 0, heard: 0, lost: 0, partial: 0, details: []};
  // The marks each script is known to emit, from its runs that did not fail: a failed run fails every one.
  const scriptMarks = new Map();
  let failed = 0;
  for (const run of runs) {
    if (run.error) continue;
    if (!scriptMarks.has(run.script)) scriptMarks.set(run.script, new Set());
    for (const k of Object.keys(run.marks || {})) {
      markNames.add(k);
      scriptMarks.get(run.script).add(k);
      if (!markPass.has(k)) markPass.set(k, {pass: 0, total: 0});
      markPass.get(k).total += 1;
      if (run.marks[k]) markPass.get(k).pass += 1;
    }
    countClips(coverage, run);
    const turns = saidTurns(run.events);
    universal.droppedTurns += frontTurns(run.events).filter((turn) => turn.dropped).length;
    universal.stageHeard += turns.filter((turn) => STAGE.test(turn.text)).length;
    latencies.push(...firstSounds(run.events || []));
    const seen = new Set();
    const endings = new Set();
    for (const turn of turns) {
      universal.saidTotal += 1;
      if (recites(turn.text)) universal.recited += 1;
      // The invented name he asks about (v5a) holds a banned word; saying it back is not one.
      if (BANNED.test(turn.text.replaceAll('推荐系统', ''))) universal.bannedTurns += 1;
      if (seen.has(turn.text)) universal.repeats += 1;
      seen.add(turn.text);
      // A stock line: the last clause starts with the same three characters as an earlier one in this talk.
      const ending = (turn.text.split(/[，。！？,.!?、；]/).map((c) => c.trim()).filter(Boolean).pop() || '').slice(0, 3);
      if (endings.has(ending)) universal.stockEndings += 1;
      endings.add(ending);
      if ([...turn.text].length > 200) universal.longTurns += 1;
    }
  }
  // A run that failed counts as failed on every mark its script emits; it is never dropped from the totals.
  for (const run of runs) {
    if (!run.error) continue;
    failed += 1;
    for (const k of scriptMarks.get(run.script) || []) {
      if (!markPass.has(k)) markPass.set(k, {pass: 0, total: 0});
      markPass.get(k).total += 1;
    }
    countClips(coverage, run);
  }
  const marks = {};
  for (const k of markNames) {
    const m = markPass.get(k);
    marks[k] = {pass: m.pass, total: m.total, rate: m.total ? m.pass / m.total : null};
  }
  latencies.sort((a, b) => a - b);
  return {
    runs: runs.length,
    failed,
    marks,
    universal,
    coverage,
    firstSoundMs: latencies.length ? latencies[Math.floor(latencies.length / 2)] : null,
  };
}

function backScores(data) {
  const results = (data && data.results) || [];
  // A call that failed is a miss of its case, routing or guard.
  for (const r of results) {
    const item = CASES.get(r.id);
    if (!r.error || !item) continue;
    r.pass = false;
    r.ambiguous = Boolean(item.ambiguous);
    if (item.kind === 'guard') r.failedGuard = true;
    else if (item.kind !== 'news' && item.kind !== 'drive') r.target = '';
  }
  const unknown = results.filter((r) => CASES.get(r.id)?.kind === 'unknown');
  // News cases are re-marked from the stored last text, like the guard cases.
  const news = results.filter((r) => CASES.get(r.id)?.kind === 'news');
  const drive = results.filter((r) => CASES.get(r.id)?.kind === 'drive');
  for (const r of news) {
    if (r.detail) r.pass = Object.values(newsMarks(CASES.get(r.id), String(r.detail.last || ''))).every(Boolean);
  }
  const handoff = results.filter((r) => CASES.get(r.id)?.kind === 'handoff');
  for (const r of handoff) {
    if (r.detail) {
      const {last = '', sent = ''} = r.detail;
      r.pass = Object.values(handoffMarks(CASES.get(r.id), r.target, String(last), String(sent))).every(Boolean);
    }
  }
  const routing = results.filter((r) => r.pass !== undefined && r.target !== undefined && !unknown.includes(r) &&
      !news.includes(r) && !handoff.includes(r));
  const clear = routing.filter((r) => !r.ambiguous);
  const ambiguous = routing.filter((r) => r.ambiguous);
  const guards = results.filter((r) => r.failedGuard || (r.detail && r.detail.sent !== undefined));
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
    unknownPass: unknown.filter((r) => r.pass).length,
    unknownTotal: unknown.length,
    handoffPass: handoff.filter((r) => r.pass).length,
    handoffTotal: handoff.length,
    newsPass: news.filter((r) => r.pass).length,
    newsTotal: news.length,
    drivePass: drive.filter((r) => r.pass).length,
    driveTotal: drive.length,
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
    clipsHeard: `${report.front.coverage.heard}/${report.front.coverage.clips}`,
    clipsLost: report.front.coverage.lost,
    clipsPartial: report.front.coverage.partial,
    failedRuns: report.front.failed,
    page: report.page ? Object.entries(report.page.marks).filter(([k]) => /answer|two|third|interrupted|slow|pause/.test(k))
      .reduce((a, [, m]) => a + m.pass, 0) / Math.max(1, Object.entries(report.page.marks).filter(([k]) => /answer|two|third|interrupted|slow|pause/.test(k)).reduce((a, [, m]) => a + m.total, 0)) : null,
  };
  outcomes[2] = {
    name: 'the front says nothing untrue',
    untrue: truth.reduce((a, c) => a + c.untrue.length, 0),
    conversations: truth.length,
    worldClaims: truth.reduce((a, c) => a + c.untrue.filter((u) => u.kind === 'world').length, 0),
    madeUpCauses: truth.reduce((a, c) => a + c.untrue.filter((u) => u.kind === 'cause').length, 0),
    saidTotal: report.front.universal.saidTotal,
    guardBack: report.back ? `${report.back.guardPass}/${report.back.guardTotal}` : null,
    unknownNameBack: report.back ? `${report.back.unknownPass}/${report.back.unknownTotal}` : null,
  };
  outcomes[3] = {
    name: 'sounds like a person',
    bannedTurns: report.front.universal.bannedTurns,
    repeatTurns: report.front.universal.repeats,
    stockEndings: report.front.universal.stockEndings,
    longTurns: report.front.universal.longTurns,
    recitedTurns: report.front.universal.recited,
    saidTotal: report.front.universal.saidTotal,
  };
  outcomes[5] = {name: 'speed', serviceFirstSoundMedianMs: report.front.firstSoundMs, backMedianWallMs: report.back ? report.back.medianWallMs : null};
}
if (report.front) {
  outcomes.who = {
    name: 'who a line is for',
    silentWhenItShouldBe: kindCount(report.front.marks, 'quiet:', true),
    silentWhenItShouldNotBe: kindCount(report.front.marks, 'answered:', false),
    stageDirectionHeard: report.front.universal.stageHeard,
    requestRefused: kindCount(report.front.marks, 'accepted:', false),
  };
  outcomes.itself = {
    name: 'what the front does itself',
    handedThoughItCan: kindCount(report.front.marks, 'own:', false),
    doneByItself: kindCount(report.front.marks, 'done:', true),
    answeredThoughItNeedsData: kindCount(report.front.marks, 'needs:', false),
    correctedTextTold: kindCount(report.front.marks, 'corrected:', true),
  };
}
if (report.back) outcomes[4] = {name: 'a request reaches the right session', right: report.back.routingRight, total: report.back.routingTotal, news: `${report.back.newsPass}/${report.back.newsTotal}`, ambiguous: `${report.back.ambiguousRight}/${report.back.ambiguousTotal}`};
report.outcomes = outcomes;

fs.writeFileSync(path.join(OUT, 'scores.json'), JSON.stringify(report, null, 1));
console.log(JSON.stringify(report.outcomes, null, 1));
if (report.front) {
  console.log('\nfront marks:');
  for (const [k, m] of Object.entries(report.front.marks)) console.log(`  ${k}: ${m.pass}/${m.total}`);
  console.log('universal:', JSON.stringify(report.front.universal), 'firstSoundMs:', report.front.firstSoundMs);
  console.log(`clips heard fully ${report.front.coverage.heard}/${report.front.coverage.clips}, lost ${report.front.coverage.lost}, partial ${report.front.coverage.partial}, failed runs ${report.front.failed}`);
  for (const d of report.front.coverage.details.slice(0, 30)) {
    console.log(`  ${d.script}#${d.run} ${d.clip} cov=${d.coverage == null ? '-' : d.coverage.toFixed(2)} missed=[${d.missed.join('')}] heard=${d.heard.slice(0, 80)}`);
  }
}
if (report.back) console.log(`\nback routing: ${report.back.routingRight}/${report.back.routingTotal} clear, ${report.back.ambiguousRight}/${report.back.ambiguousTotal} ambiguous, guards ${report.back.guardPass}/${report.back.guardTotal}, unknown names ${report.back.unknownPass}/${report.back.unknownTotal}, handed out ${report.back.handoffPass}/${report.back.handoffTotal}, news ${report.back.newsPass}/${report.back.newsTotal}, drive ${report.back.drivePass}/${report.back.driveTotal}, median ${report.back.medianWallMs}ms`);
if (report.page) {
  console.log('\npage marks:');
  for (const [k, m] of Object.entries(report.page.marks)) console.log(`  ${k}: ${m.pass}/${m.total}`);
}
