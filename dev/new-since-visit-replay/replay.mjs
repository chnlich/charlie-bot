#!/usr/bin/env node
// Replays the recorded opens' marker inputs through the page's real code.
//
// dev/new-since-visit-replay/new-since-replay (the Rust bin) writes opens.jsonl: per recorded open, the
// bootstrap window the server would have served at that moment — messages, older_for_you rows, has_more and
// the newest event index — rebuilt by truncating the session's event logs at the open's timestamp inside a
// scratch home (a worker session's run logs under data/runs/ cut the same way) and calling the store's own
// build_bootstrap_payload. This runner loads the page's real
// chat modules (namespace.js, shared.js, for-you.js, new-since.js) into a vm context, holds each session's
// last_seen_seq the way the read POSTs would have left it, and runs Chat.NewSince.spec over both views'
// item lists exactly as the turn engine does: For you over forYouRules.items(forYouHead + entries) — or the
// entries alone for a worker session, whose For-you spec reads the whole transcript — Everything over the
// window entries themselves.
//
// The position model follows the read path (sidebar/status.js markSessionRead, owed-read.js,
// last-state.js finishCatchUp): every recorded open is an in-page userStarted switch, whose catch-up end
// posts the read unconditionally, so the position the next open reads is this open's max event index —
// carried forward only while the window holds an indexed message, as a null seen_seq leaves the stored
// value untouched. The first recorded open of a session has no known prior position and reports apart.
//
// Usage: node replay.mjs <opens.jsonl> <repo-root> <out-dir>
//   <opens.jsonl>  the Rust bin's output
//   <repo-root>    the worktree root (web/static/js and web/tests/for_you_rule.json are read from it)
//   <out-dir>      receives replay_results.jsonl and replay_report.md

import {readFileSync, writeFileSync, mkdirSync} from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import {fileURLToPath} from 'node:url';

const [,, opensPath, repoRoot, outDir] = process.argv;
if (!opensPath || !repoRoot || !outDir) {
  console.error('usage: node replay.mjs <opens.jsonl> <repo-root> <out-dir>');
  process.exit(2);
}
mkdirSync(outDir, {recursive: true});

const webRoot = path.join(repoRoot, 'web');
const chatDir = path.join(webRoot, 'static', 'js', 'chat');
const readChat = (name) => readFileSync(path.join(chatDir, name), 'utf8');
// The same object index.html's {{ for_you_rule|tojson }} serves the page.
const FOR_YOU_RULE = JSON.parse(readFileSync(path.join(webRoot, 'tests', 'for_you_rule.json'), 'utf8'));

// The page's module set, in the order the document loads the pieces spec() and items() need: the
// namespace, the shared helpers (Chat.isErrorRow and the platform readers), the For-you rules, and the
// marker module. turn-engine-api.js's registration slots are stubbed — the engine reads them, the spec
// does not.
const sandbox = {
  FOR_YOU_RULE,
  // shared.js reads the icon table's notification body at load; the replay never draws it.
  CB_ICON_TABLE: {notification: {shapes: 'M0 0h24v24H0z'}},
  console,
};
vm.createContext(sandbox);
vm.runInContext(readChat('namespace.js'), sandbox, {filename: 'namespace.js'});
sandbox.Chat.registerForYouRules = (rules) => { sandbox.__forYouRules = rules; };
sandbox.Chat.registerNewSince = (module) => { sandbox.__newSince = module; };
vm.runInContext(readChat('shared.js'), sandbox, {filename: 'shared.js'});
vm.runInContext(readChat('for-you.js'), sandbox, {filename: 'for-you.js'});
vm.runInContext(readChat('new-since.js'), sandbox, {filename: 'new-since.js'});

const {NewSince, ForYou} = sandbox.Chat;
if (!NewSince || !ForYou) throw new Error('the chat modules did not register');

// One open's spec inputs, exactly the engine's mount state and computeNewSince calls. `seenCount` is the
// server's `new_since_seen_count`; `openEnd` is the bootstrap's `event_count`, the index the open's window
// ends before; `hasMore` is `viewState.sessionHasMore`, which each landed older page rewrites through
// setHasMoreOlder.
function stateFor(record, lastSeenSeq, hasMore) {
  return {
    lastSeenSeq,
    seenCount: record.new_since_seen_count ?? null,
    hasMoreOlder: hasMore,
    openEnd: record.event_count ?? null,
  };
}

// Whether the open's session is a worker: the record carries the metadata profile, and the page's
// for-you.js reads the same field through isWorker(). A worker's For-you spec reads the whole loaded
// transcript (`computeNewSince(worker ? this.entries : shown)`), so its answer is the Everything answer.
function isWorkerRecord(record) {
  return record.profile === 'worker';
}

// The page's spec throws on an answer that contradicts its inputs (fail fast). The replay keeps that as an
// 'error' outcome with the page's message, so the report counts it and the gate fails on it; nothing is
// dropped.
function answer(items, state) {
  try {
    return NewSince.spec(items, state);
  } catch (error) {
    return {kind: 'error', count: null, anchor: null, error: error.message};
  }
}

// The entries list the engine would hold after `pages` older pages landed: each emitted page is older than
// the last, so it prepends ahead of what is already loaded, and the engine's prepend dedups on event_index —
// the same dedup key the physical line index now guarantees across read paths.
function entriesWithPages(record, pages) {
  const seen = new Set();
  const merged = [];
  const push = (msg) => {
    const index = msg && msg.event_index;
    if (index != null) {
      if (seen.has(index)) return;
      seen.add(index);
    }
    merged.push({msg});
  };
  for (let p = pages - 1; p >= 0; p--) {
    for (const msg of record.older_pages[p].messages) push(msg);
  }
  for (const msg of record.messages || []) push(msg);
  return merged;
}

// One open's two spec answers over the loaded items. `pages` is how many of the record's older_pages have
// landed; the seek keeps landing them while either view's spec is still 'seek'.
function specs(record, lastSeenSeq, pages) {
  const hasMore = pages === 0
    ? record.has_more === true
    : record.older_pages[pages - 1].has_more === true;
  const state = stateFor(record, lastSeenSeq, hasMore);
  const entries = entriesWithPages(record, pages);
  const worker = isWorkerRecord(record);
  // prependMessages moves a For-you head row into the store when a landed page carries the same message
  // (turn-engine-api.js), so the head keeps only the rows no loaded page repeats. The engine matches on
  // its messageKey (role, id, content); the record drops `id` to stay small, but both row sets project
  // the same event through the same store call, so the same event_index and role name the same row.
  // A worker session's bootstrap carries no older_for_you rows and its For-you spec reads `entries`
  // alone, so the head never forms.
  const carried = new Set();
  for (const entry of entries) {
    const msg = entry.msg;
    if (msg && msg.event_index != null) carried.add(msg.event_index + '|' + msg.role);
  }
  const head = (record.older_for_you || [])
    .filter((msg) => msg.event_index == null || !carried.has(msg.event_index + '|' + msg.role))
    .map((msg) => ({msg}));
  return {
    foryou: worker ? answer(entries, state) : answer(ForYou.items(head.concat(entries)), state),
    everything: answer(entries, state),
    hasMore,
  };
}

const KIND_ORDER = ['none', 'icon', 'divider', 'seek', 'error'];
const stats = {
  opens: 0,
  firstOpens: 0,
  sessions: new Set(),
  byView: {
    foryou: Object.fromEntries(KIND_ORDER.map((k) => [k, 0])),
    everything: Object.fromEntries(KIND_ORDER.map((k) => [k, 0])),
  },
  dividerCounts: {foryou: [], everything: []},
  // Dividers whose first new row sits on an older page: the open's loaded window does not reach it.
  aboveFirstScreen: {foryou: 0, everything: 0},
  seeks: {foryou: 0, everything: 0},
  pagesLanded: [],
};
const perSession = new Map();
const examples = {divider: [], icon: [], error: []};

const lastSeen = new Map(); // sid -> last_seen_seq the next open would read
const results = [];
const lines = readFileSync(opensPath, 'utf8').split('\n').filter((line) => line.trim());
for (const line of lines) {
  const record = JSON.parse(line);
  const sid = record.sid;
  stats.sessions.add(sid);
  stats.opens += 1;
  const seen = record.first ? null : (lastSeen.get(sid) ?? null);
  if (record.first) stats.firstOpens += 1;
  // The engine's seek lands older pages while the spec answers 'seek': the record carries the pages the
  // route would have served, and each view stops needing them the moment its own spec leaves 'seek'.
  const pageCount = (record.older_pages || []).length;
  let answers = specs(record, seen, 0);
  const seekingInitially = {
    foryou: answers.foryou && answers.foryou.kind === 'seek',
    everything: answers.everything && answers.everything.kind === 'seek',
  };
  let pagesUsed = {foryou: null, everything: null};
  for (let p = 1; p <= pageCount; p++) {
    answers = specs(record, seen, p);
    for (const view of ['foryou', 'everything']) {
      if (seekingInitially[view] && pagesUsed[view] === null && answers[view].kind !== 'seek') {
        pagesUsed[view] = p;
      }
    }
    if (pagesUsed.foryou !== null && pagesUsed.everything !== null) break;
  }
  for (const view of ['foryou', 'everything']) {
    if (seekingInitially[view]) stats.pagesLanded.push(pagesUsed[view] ?? pageCount);
  }
  const maxIndex = record.max_event_index ?? null;
  for (const view of ['foryou', 'everything']) {
    const spec = answers[view];
    const kind = spec ? spec.kind : 'none';
    // A first recorded open has no known prior position: its 'none' is the missing input, not an answer,
    // so it stays out of the kind tallies.
    if (!record.first) stats.byView[view][kind] += 1;
    if (kind === 'divider') {
      stats.dividerCounts[view].push(spec.count);
      if (pagesUsed[view]) stats.aboveFirstScreen[view] += 1;
      if (examples.divider.length < 400) {
        examples.divider.push({sid, open: record.open, view, count: spec.count,
          lastSeenSeq: seen, hasMore: answers.hasMore, pagesUsed: pagesUsed[view]});
      }
    } else if (kind === 'icon' && examples.icon.length < 200) {
      examples.icon.push({sid, open: record.open, view, lastSeenSeq: seen});
    } else if (kind === 'error' && examples.error.length < 200) {
      examples.error.push({sid, open: record.open, view, error: spec.error, lastSeenSeq: seen});
    }
    if (kind === 'seek') stats.seeks[view] += 1;
    const anchorMsg = spec && spec.anchor ? (spec.anchor.msg || spec.anchor) : null;
    results.push({
      sid, open: record.open, first: record.first === true, view,
      kind, count: spec && spec.count != null ? spec.count : null,
      error: kind === 'error' ? spec.error : null,
      anchorIndex: anchorMsg && anchorMsg.event_index != null ? anchorMsg.event_index : null,
      lastSeenSeq: seen, hasMoreOlder: answers.hasMore,
      seenCount: record.new_since_seen_count ?? null,
      pagesUsed: pagesUsed[view], olderPages: pageCount,
      maxEventIndex: maxIndex, historyLines: record.history_lines ?? null,
    });
  }
  // The read this open's catch-up posted: the window's newest index, carried only while one exists.
  if (maxIndex != null) lastSeen.set(sid, maxIndex);
  const bucket = perSession.get(sid) || {opens: 0, dividerViews: 0};
  bucket.opens += 1;
  for (const view of ['foryou', 'everything']) {
    if (answers[view] && answers[view].kind === 'divider') bucket.dividerViews += 1;
  }
  perSession.set(sid, bucket);
}

writeFileSync(path.join(outDir, 'replay_results.jsonl'),
  results.map((row) => JSON.stringify(row)).join('\n') + '\n');

// ---- report ----------------------------------------------------------------

const quantile = (sorted, q) => sorted.length ? sorted[Math.min(sorted.length - 1, Math.floor(q * sorted.length))] : null;
const median = (values) => {
  if (!values.length) return null;
  const s = [...values].sort((a, b) => a - b);
  return s.length % 2 ? s[(s.length - 1) / 2] : (s[s.length / 2 - 1] + s[s.length / 2]) / 2;
};

const fmt = (n) => (n == null ? '—' : String(n));
const pct = (part, whole) => (whole ? ((100 * part) / whole).toFixed(1) + '%' : '—');
const VIEW_NAME = {foryou: 'For you', everything: 'Everything'};

const out = [];
const w = (text = '') => out.push(text);
w('# New-since-visit marker: replay over recorded opens');
w();
w(`Replayed ${stats.opens} recorded opens across ${stats.sessions.size} sessions ` +
  `(${stats.firstOpens} first recorded opens, whose prior position is unknown and which stay out of the tallies).`);
w();
w('## Method');
w();
w('Each open\'s timestamp truncates the session\'s archive files and live event log inside a scratch home. The ' +
  'store\'s own `build_bootstrap_payload` then produces the message window, the `older_for_you` rows, `has_more`, ' +
  '`event_count` and `new_since_seen_count` exactly as the server computes them. When the count says new rows sit ' +
  'below the window, the record carries the older-page requests the events route serves: each asks for the gap ' +
  'between its cursor and the stored position, capped at the route\'s page size, as the page\'s seek sizes it. ' +
  '`Chat.NewSince.spec` and `Chat.ForYou.items` — the shipped modules, loaded into a vm context — answer for ' +
  'both views, landing those pages the way the engine\'s seek does. `last_seen_seq` follows the read path: each ' +
  'recorded open is an in-page switch whose catch-up end posts the read, so the next open reads this open\'s ' +
  'newest window index.');
w();
w('An "above first screen" divider is one whose first new row sits on an older page: the open\'s own window does ' +
  'not reach it, so the page must load older rows to place the divider above it.');
w();
w('Approximations: an open sees events timestamped at or before it (boundary skew can move an event across); the ' +
  'read posts at catch-up end, so events landing during the switch count as seen though the window lacks them. ' +
  'A worker session\'s transcript folds its run logs, so the replay slices `data/runs/` the same way — a run ' +
  'joins once the open passes its creation, its event log cuts at the open, and its metadata reads the state ' +
  'the open would have seen. Run liveness cannot be replayed: a run live at the open reads `queued`, not ' +
  '`running`, which is the worker answers\' one documented gap.');
w();
w('## Coverage');
w();
w('| view | none | icon | divider | seek | error |');
w('|---|---|---|---|---|---|');
const evaluable = stats.opens - stats.firstOpens;
w(`Evaluated opens: ${evaluable} (every open after a session's first).`);
w();
for (const view of ['foryou', 'everything']) {
  const b = stats.byView[view];
  w(`| ${VIEW_NAME[view]} | ${b.none} (${pct(b.none, evaluable)}) | ${b.icon} (${pct(b.icon, evaluable)}) | ` +
    `${b.divider} (${pct(b.divider, evaluable)}) | ${b.seek} (${pct(b.seek, evaluable)}) | ` +
    `${b.error} (${pct(b.error, evaluable)}) |`);
}
w();
if (stats.pagesLanded.length) {
  const sorted = stats.pagesLanded.slice().sort((a, b) => a - b);
  w(`Seeks: ${stats.pagesLanded.length} view-answers began seeking older pages; the median seek landed ` +
    `${fmt(median(sorted))} request(s), p90 ${fmt(quantile(sorted, 0.9))}, max ${fmt(sorted[sorted.length - 1])}. ` +
    `${stats.seeks.foryou + stats.seeks.everything} answer(s) were still seeking when the record's pages ran out.`);
  w();
}
w('## Divider counts');
w();
for (const view of ['foryou', 'everything']) {
  const counts = stats.dividerCounts[view].slice().sort((a, b) => a - b);
  w(`- **${VIEW_NAME[view]}**: ${counts.length} dividers, median ${fmt(median(counts))}, ` +
    `p90 ${fmt(quantile(counts, 0.9))}, max ${fmt(counts[counts.length - 1])}; ` +
    `${stats.aboveFirstScreen[view]} above the first screen.`);
}
w();
w('## Examples');
w();
w('Largest divider counts:');
w();
w('| open | view | count | last_seen | has_more | requests |');
w('|---|---|---|---|---|---|');
for (const row of [...examples.divider].sort((a, b) => b.count - a.count).slice(0, 15)) {
  w(`| ${row.sid.slice(0, 8)} ${row.open} | ${row.view} | ${row.count} | ${fmt(row.lastSeenSeq)} | ` +
    `${row.hasMore ? 'yes' : 'no'} | ${row.pagesUsed ?? 0} |`);
}
w();
const icons = examples.icon.slice(0, 8);
if (icons.length) {
  w('Nothing-new icons:');
  w();
  w('| open | view | last_seen |');
  w('|---|---|---|');
  for (const row of icons) {
    w(`| ${row.sid.slice(0, 8)} ${row.open} | ${row.view} | ${fmt(row.lastSeenSeq)} |`);
  }
  w();
}
if (examples.error.length) {
  w('Errors (the page spec threw):');
  w();
  for (const row of examples.error.slice(0, 20)) {
    w(`- ${row.sid.slice(0, 8)} ${row.open} ${row.view}: ${row.error}`);
  }
  w();
}
w('Per-open rows: `replay_results.jsonl`.');

writeFileSync(path.join(outDir, 'replay_report.md'), out.join('\n') + '\n');
console.log(`opens: ${stats.opens} across ${stats.sessions.size} sessions (${stats.firstOpens} first)`);
for (const view of ['foryou', 'everything']) {
  const b = stats.byView[view];
  console.log(`${view}: none=${b.none} icon=${b.icon} divider=${b.divider} seek=${b.seek} error=${b.error}`);
}
console.log(`wrote ${path.join(outDir, 'replay_results.jsonl')} and replay_report.md`);
