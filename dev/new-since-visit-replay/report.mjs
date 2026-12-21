#!/usr/bin/env node
// Totals for the replay report from the page replay and the independent check.
//
// Usage: node report.mjs <opens.jsonl> <replay_results.jsonl> <pairs_independent.jsonl> \
//          <independent_summary.json> <out.md> [previous_report.md previous_run_title]
//
// With the optional pair, the previous report's full text is appended under
// "## Previous run (<title>)" so each report of record keeps the runs it replaces.

import fs from 'node:fs';

function pct(a, b) {
  return b ? `${(100.0 * a / b).toFixed(2)}%` : 'n/a';
}

function main() {
  const [, resultsPath, pairsPath, summaryPath, outPath] = process.argv.slice(2);
  const previousPath = process.argv[7];
  const previousTitle = process.argv[8] || 'previous run';
  const results = fs.readFileSync(resultsPath, 'utf8').split('\n').filter((l) => l.trim())
    .map((l) => JSON.parse(l));
  const pairs = fs.readFileSync(pairsPath, 'utf8').split('\n').filter((l) => l.trim())
    .map((l) => JSON.parse(l));
  const summary = JSON.parse(fs.readFileSync(summaryPath, 'utf8'));

  // The marker only exists for opens with a stored position; opens without one answer 'none' on
  // both sides and stay in the independent check's comparisons but out of the totals table.
  const storedPairs = pairs.filter((p) => p.stored !== null);
  const noposPairs = pairs.filter((p) => p.stored === null);
  const storedDecidable = storedPairs.filter((p) => p.status !== 'seek_exhausted');
  const storedAgree = storedDecidable.filter((p) => p.status === 'agree').length;
  const noposAgree = noposPairs.filter((p) => p.status === 'agree').length;
  const bad = pairs.filter((p) => !['agree', 'seek_exhausted'].includes(p.status));

  const views = {};
  for (const view of ['foryou', 'everything']) {
    const rows = storedPairs.filter((p) => p.view === view);
    const kinds = {};
    for (const p of rows) kinds[p.page_kind] = (kinds[p.page_kind] || 0) + 1;
    const divs = rows.filter((p) => p.page_kind === 'divider');
    const dist = {};
    for (const p of divs) {
      if (p.page_count === null || p.page_count === undefined) continue;
      const c = Math.min(p.page_count, 10);
      dist[c] = (dist[c] || 0) + 1;
    }
    const seeks = results.filter((r) => r.view === view && r.kind === 'seek');
    const landed = results.filter((r) => r.view === view && r.pagesUsed !== null && r.pagesUsed !== undefined)
      .map((r) => r.pagesUsed);
    views[view] = {
      rows, kinds, divs, dist, seeks, landed,
      mismatch: rows.filter((p) => p.status !== 'agree'),
    };
  }

  const total = summary.pairs_checked;
  const comparisons = summary.comparisons;
  const seekExhausted = (summary.status || {}).seek_exhausted || 0;
  const idx = summary.index_checks || {};
  const counts = summary.server_count_checks || {};
  const malformed = summary.malformed_lines || [];

  const lines = [];
  const w = (s) => lines.push(s);
  w('# New since visit: replay of recorded opens');
  w('');
  w(bad.length === 0
    ? 'Result: **passes** the independent-agreement criterion.'
    : 'Result: **does not pass** the agreement criterion.');
  w('');
  w(`Independent agreement is ${storedAgree} of ${storedDecidable.length} decidable ` +
    'view-answers over opens with a stored position ' +
    `(${pct(storedAgree, storedDecidable.length)}); ${seekExhausted} answers were still ` +
    'seeking when the record\'s older pages ran out and are excluded from the verdict. ' +
    `The ${noposPairs.length} view-answers over opens without a stored position all ` +
    `answered \`none\` on both sides (${noposAgree} agree).`);
  w('');
  w('## Provenance');
  w('');
  w('- Code: the count-driven marker and the physical line index space ' +
    '(`web/static/js/chat/new-since.js`, `rust/crates/runtime/store`).');
  w('- Page replay: `new-since-replay` reconstructs each open from a byte-prefix ' +
    'of the session logs at that open — archives and live log cut at the first line stamped past the ' +
    'open, `archive_offset` and `last_seen_seq` rewritten — then the node runner ' +
    '`dev/new-since-visit-replay/replay.mjs` runs the shipped `Chat.NewSince.spec` and ' +
    '`Chat.ForYou.items` on each open, landing the older pages the record carries while the spec ' +
    'answers `seek`. A worker session\'s transcript folds `data/runs/` instead of the session event ' +
    'log: each run joins the scratch home once the open passes its creation, its event log cuts at ' +
    'the open\'s timestamp, and its metadata reads the state the open would have seen.');
  w('- Index space: the base counted indices three ways — range reads split live lines on universal ' +
    'newlines in `live_range_lines`, the tail read dropped blank lines in `read_ndjson_tail_lines`, ' +
    'and the event count numbered newline-terminated lines — so one log could answer different indices ' +
    'depending on which read served it. The change unifies every read on newline-separated physical ' +
    'lines. The ' +
    'b7195a33 log whose index shifted between physical lines 983 and 1086 could not be reproduced ' +
    'from the files as they stand now; the three-rule split is the identified cause class.');
  w('- Independent check: `dev/new-since-visit-replay/independent_check.mjs`. It recomputes each ' +
    'answer from the session chat events without the page spec or the server count: unread-source ' +
    'lines `web_reply`, `web_reply_notice`, `error`, `assistant_error`, `run_error`, counted by ' +
    'physical line index past the stored `last_seen_seq` inside the same per-file timestamp prefix ' +
    'cut the bin writes. A worker session\'s index space is its transcript\'s event positions: the ' +
    'check counts the record\'s `new_since_positions` past the stored position, verifying the ' +
    'arithmetic and the page answers while the transcript fold stays the server\'s own.');
  w(`- Source: \`opens_join.json\`, ${summary.sessions_in_join} sessions, ` +
    `${summary.opens_in_join} opens, ${summary.pairs_in_join} consecutive pairs.`);
  w('');
  w('## Coverage');
  w('');
  w(`- Replayed: ${summary.sessions_checked} of ${summary.sessions_in_join} sessions, ` +
    `${summary.opens_checked} of ${summary.opens_in_join} opens, ` +
    `${total} of ${summary.pairs_in_join} consecutive pairs.`);
  const notReplayed = summary.sessions_in_join - summary.sessions_checked;
  if (notReplayed) {
    w(`- Not replayed: ${notReplayed} sessions (skipped by the bin — see summary.json).`);
  }
  w('- Opens without a stored position — any open whose predecessor window held no indexed ' +
    'message — answer `none` on both sides; they stay in the independent check\'s comparisons ' +
    'but out of the totals table.');
  w('');
  w('## Totals per view (opens with a stored position)');
  w('');
  w('Each open gives one answer per view. "Nothing new" is the icon, drawn on the server\'s count 0 ' +
    'even while older pages remain unloaded. "Divider" carries the server\'s exact count — the "+" ' +
    'floor is gone: the count names the whole history, not the loaded window. "Seek" is the ' +
    'transient state where the loaded rows cannot yet cover the count and the engine is landing ' +
    'older pages; the table counts answers still seeking when the record\'s pages ran out.');
  w('');
  w('| view | opens | none | icon | divider | seek (pages exhausted) |');
  w('|---|---:|---:|---:|---:|---:|');
  for (const [view, label] of [['foryou', 'For you'], ['everything', 'Everything']]) {
    const v = views[view];
    w(`| ${label} | ${v.rows.length} | ${v.kinds.none || 0} | ${v.kinds.icon || 0} | ` +
      `${v.kinds.divider || 0} | ${v.kinds.seek || 0} |`);
  }
  w('');
  for (const [view, label] of [['foryou', 'For you'], ['everything', 'Everything']]) {
    const v = views[view];
    if (v.landed.length) {
      const s = [...v.landed].sort((a, b) => a - b);
      w(`- **${label}** seeks: ${v.landed.length} view-answers landed a median of ` +
        `${s[Math.floor(s.length / 2)]} older page(s), max ${s[s.length - 1]}.`);
    }
  }
  w('');
  w('## Divider counts');
  w('');
  w('Exact counts from `new_since_seen_count`; every divider is exact by construction. "Above the first ' +
    'screen" counts dividers whose first new row sits on an older page, so the open\'s own window does not ' +
    'reach it and the engine must load older rows to place the divider above it.');
  w('');
  w('| count | For you | Everything |');
  w('|---:|---:|---:|');
  for (let c = 1; c <= 10; c += 1) {
    const label = c === 10 ? '10+' : String(c);
    w(`| ${label} | ${views.foryou.dist[c] || 0} | ${views.everything.dist[c] || 0} |`);
  }
  w('');
  for (const [view, label] of [['foryou', 'For you'], ['everything', 'Everything']]) {
    const above = views[view].divs.filter((p) => (p.page_pages_used || 0) > 0);
    w(`- **${label}**: ${views[view].divs.length} dividers, ${above.length} above the first screen.`);
  }
  w('');
  w('## Independent check');
  w('');
  w(`- Comparisons: ${comparisons} view-answers over ${total} opens — ${storedPairs.length} over ` +
    `opens with a stored position (${storedAgree} agree, ${seekExhausted} still seeking, ` +
    `${storedPairs.filter((p) => !['agree', 'seek_exhausted'].includes(p.status)).length} ` +
    'disagree) and ' +
    `${noposPairs.length} over opens without one (${noposAgree} agree).`);
  w(`- Server count: \`new_since_seen_count\` equals the recomputed count on ` +
    `${counts.match || 0} opens` +
    (counts.mismatch ? `, mismatches on ${counts.mismatch}` : '') +
    (counts.server_count_absent ? `, absent on ${counts.server_count_absent}` : '') +
    '.');
  w(`- Index space: each new-role or error row in each window must sit on a raw line of the ` +
    `matching unread type (${idx.matched || 0} matched, ` +
    `${idx.row_not_on_unread_line || 0} not on an unread line, ` +
    `${idx.role_type_mismatch || 0} role/type mismatches, ` +
    `${idx.index_past_log_end || 0} indices past the kept log end). A worker's transcript ` +
    `positions must be unique and inside \`event_count\` ` +
    `(${idx.worker_positions_duplicate || 0} duplicates, ` +
    `${idx.worker_positions_past_end || 0} past the end).`);
  w('');
  w('## Disagreements');
  w('');
  if (bad.length === 0) {
    w('None.');
  } else {
    w('| session | open | view | page | expected | stored | server count | expected count | status |');
    w('|---|---|---|---|---|---:|---:|---:|---|');
    for (const p of bad.slice(0, 60)) {
      w(`| ${p.sid.slice(0, 8)} | ${p.open} | ${p.view} | ${p.page_kind} | ${p.expected_kind} | ` +
        `${p.stored} | ${p.page_seen_count} | ${p.expected_count} | ${p.status} |`);
    }
    if (bad.length > 60) {
      w(`| … | | | | | | | | ${bad.length - 60} more in pairs_independent.jsonl |`);
    }
  }
  w('');
  w('## Open items');
  w('');
  // Python's json.dumps spacing, so the regenerated report matches the one the Python script wrote.
  const dumps = (o) => `{${Object.entries(o).map(([k, v]) => `${JSON.stringify(k)}: ${JSON.stringify(v)}`).join(', ')}}`;
  w(`- Malformed live lines: ${malformed.length} record` +
    `${malformed.length === 1 ? 'ed' : 's'}.` +
    (malformed.length ? ' First: ' + dumps(malformed[0]).slice(0, 160) + '.' : ''));
  w('- The count is exact over the whole history; a `seek` answer means the loaded rows do not yet ' +
    'cover it, and the engine lands older pages until they do or the history ends.');
  w('- Approximations: an open sees events timestamped at or before it (boundary skew can move an ' +
    'event across the cut); the read posts at catch-up end, so events landing during the switch count ' +
    'as seen though the window lacks them; a first recorded open has unknown prior history; the ' +
    'For-you anchor scan does not model `placeMessageEntries` reordering of received inputs; a ' +
    'worker run live at the open reads `queued`, not `running` — run liveness cannot be replayed.');
  w('');
  w('## Files');
  w('');
  w('- Per open, page answer: `replay_results.jsonl`; per open, record fields: `opens.jsonl`.');
  w('- Per pair, page vs independent: `pairs_independent.jsonl`; summary: `independent_summary.json`.');
  w('- Scripts: `run.sh`, `replay.mjs`, `independent_check.mjs`, `report.mjs`, `dom-check.mjs` in ' +
    '`dev/new-since-visit-replay/`; the Rust bin `new-since-replay` in ' +
    '`rust/crates/app/server/src/bin/`.');
  w('');
  if (previousPath) {
    const previous = fs.readFileSync(previousPath, 'utf8').replace(/\n+$/, '');
    w(`## Previous run (${previousTitle})`);
    w('');
    w(previous);
    w('');
  }
  fs.writeFileSync(outPath, lines.join('\n'));
  for (const view of ['foryou', 'everything']) {
    const v = views[view];
    const countsByKind = {};
    for (const p of v.rows) countsByKind[p.page_kind] = (countsByKind[p.page_kind] || 0) + 1;
    console.log(view, JSON.stringify(countsByKind), 'seeks', v.seeks.length, 'mismatch', v.mismatch.length);
  }
}

main();
