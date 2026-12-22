#!/usr/bin/env node
// Independent check of the new-since-visit marker replay.
//
// For every recorded open the replay bin serves a bootstrap window cut at the open's timestamp; the page's
// `Chat.NewSince.spec` answers from the server's `new_since_seen_count` — the exact count of unread-source
// events after the stored `last_seen_seq`. This check recomputes that answer without the page's spec or the
// server's count:
//
//   * the unread-source events are the raw chat-event lines whose type is web_reply, web_reply_notice, error,
//     assistant_error or run_error, read from data/archives/chat_events.*.jsonl (name order) and then
//     data/chat_events.jsonl; an event's index is its 0-based line number across those files — the physical
//     line index the store stamps on it;
//   * an open sees the leading prefix of each file whose carried timestamp (a line's own stamp, else the
//     previous line's — the replay bin's FileScan rule) is not past the open, exactly the cut the bin writes;
//   * the scratch index of a kept line counts the kept lines before it, so an open's count is the unread
//     kept lines whose scratch index is past the stored `last_seen_seq`;
//   * the expected kind is 'none' without a stored position, 'icon' when the count is 0, and 'divider'
//     (count = the recomputed count) otherwise, anchored on the first loaded new row in display order.
//
// A worker session's index space is its transcript's event positions, not physical chat lines: the bin's
// record carries `new_since_positions`, the positions of the transcript events the marker counts, and the
// check recomputes the count as the positions past the stored `last_seen_seq`. The transcript fold itself
// is the server's own, so the worker count check verifies the arithmetic and the page answers, not the
// fold — the same trust the manager path places in the store's projection.
//
// It also checks the index space: every new-role row and error row in each window must sit at an index whose
// raw line has the matching unread type, and each open's `new_since_seen_count` must equal the recomputed
// count.
//
// Usage: node independent_check.mjs <charliebot home> <opens_join.json> <opens.jsonl> <replay_results.jsonl> <out dir>

import fs from 'node:fs';
import path from 'node:path';

const UNREAD_TYPES = {
  web_reply: 'web_reply',
  web_reply_notice: 'web_reply_notice',
  error: 'error',
  assistant_error: 'error',
  run_error: 'error',
};
const NEW_ROLES = new Set(['web_reply', 'web_reply_notice']);

// An event timestamp in micros, or null — the bin's ts_key: `YYYY-MM-DD[T ]HH:MM:SS[.fraction]`
// with a UTC suffix (Z, +00:00, -00:00 or none); anything else is no stamp. The same parser serves
// the opens' `YYYY-MM-DD HH:MM:SS.ffffff` stamps.
function microsFromEvent(text) {
  if (typeof text !== 'string' || text.length < 19) return null;
  if (text[4] !== '-' || text[7] !== '-' || (text[10] !== 'T' && text[10] !== ' ') ||
      text[13] !== ':' || text[16] !== ':') return null;
  for (const [pos, len] of [[0, 4], [5, 2], [8, 2], [11, 2], [14, 2], [17, 2]]) {
    if (!/^\d+$/.test(text.slice(pos, pos + len))) return null;
  }
  let index = 19;
  let micros = 0;
  if (index < text.length && text[index] === '.') {
    index += 1;
    const start = index;
    while (index < text.length && /\d/.test(text[index])) index += 1;
    const fraction = text.slice(start, index);
    if (!fraction) return null;
    micros = parseInt((fraction + '000000').slice(0, 6), 10);
  }
  if (!['', 'Z', '+00:00', '-00:00'].includes(text.slice(index))) return null;
  return Date.UTC(
    parseInt(text.slice(0, 4), 10), parseInt(text.slice(5, 7), 10) - 1,
    parseInt(text.slice(8, 10), 10), parseInt(text.slice(11, 13), 10),
    parseInt(text.slice(14, 16), 10), parseInt(text.slice(17, 19), 10)) * 1000 + micros;
}

// The line's own timestamp in micros, or null — the bin's line_timestamp.
function lineMicros(line) {
  let event;
  try {
    event = JSON.parse(line);
  } catch {
    return null;
  }
  if (event === null || typeof event !== 'object' || Array.isArray(event)) return null;
  const stamp = event.timestamp;
  if (typeof stamp !== 'string') return null;
  return microsFromEvent(stamp);
}

// The unread-source event type of a line, or null. Only lines that can carry one are parsed; a line
// that fails the parse keeps its physical index and counts as no event, and is recorded malformed.
function unreadType(line, malformed) {
  if (!line.includes('"web_reply') && !line.includes('"error"') &&
      !line.includes('"assistant_error"') && !line.includes('"run_error"')) {
    return null;
  }
  let event;
  try {
    event = JSON.parse(line);
  } catch {
    malformed.push(line);
    return null;
  }
  if (event === null || typeof event !== 'object' || Array.isArray(event)) return null;
  const kind = event.type;
  return kind in UNREAD_TYPES ? kind : null;
}

// The physical lines of an event log as Buffers: split on 0x0A like the Python check's binary
// iteration — a trailing newline ends the last line, and a final partial line still counts.
function* logLines(filePath) {
  const buf = fs.readFileSync(filePath);
  let start = 0;
  for (;;) {
    const nl = buf.indexOf(0x0A, start);
    if (nl === -1) break;
    yield buf.subarray(start, nl);
    start = nl + 1;
  }
  if (start < buf.length) yield buf.subarray(start);
}

// One event log's per-line scan: the carried timestamp and unread type of every physical line.
class EventFile {
  constructor(sid, filePath, live, malformedOut) {
    this.sid = sid;
    this.path = filePath;
    this.live = live;
    this.carry = [];           // carried timestamp micros per line (0 before the first stamp)
    this.types = [];           // the unread-source type per line, else null
    this.unreadPrefix = [0];   // unreadPrefix[i] = unread lines among the first i
    let own = 0;
    let count = 0;
    const malformed = [];
    for (const lineBuf of logLines(filePath)) {
      const line = lineBuf.toString('utf8');
      const ts = lineMicros(line);
      if (ts !== null) own = ts;
      this.carry.push(own);
      const kind = unreadType(line, malformed);
      this.types.push(kind);
      if (kind !== null) count += 1;
      this.unreadPrefix.push(count);
    }
    this.lines = this.carry.length;
    for (const raw of malformed) {
      malformedOut.push({sid, file: path.basename(filePath), line: raw.slice(0, 120)});
    }
  }

  // Advance `ptr` to the first line stamped past the open; returns the kept prefix length.
  keptAt(openMicros, ptr) {
    while (ptr < this.lines && this.carry[ptr] <= openMicros) ptr += 1;
    return ptr;
  }

  // Unread lines in positions [lo, hi) of the file.
  unreadBetween(lo, hi) {
    return this.unreadPrefix[hi] - this.unreadPrefix[lo];
  }

  typeAt(pos) {
    return pos >= 0 && pos < this.lines ? this.types[pos] : null;
  }
}

// The session's event files in index order: archives by name, then the live log.
function loadSession(home, sid, malformedOut) {
  const data = path.join(home, 'sessions', sid, 'data');
  const archives = path.join(data, 'archives');
  const paths = fs.existsSync(archives)
    ? fs.readdirSync(archives).filter((name) => /^chat_events\..*\.jsonl$/.test(name)).sort()
        .map((name) => path.join(archives, name))
    : [];
  const live = path.join(data, 'chat_events.jsonl');
  const files = paths.map((p) => new EventFile(sid, p, false, malformedOut));
  if (fs.existsSync(live)) files.push(new EventFile(sid, live, true, malformedOut));
  return files;
}

function isNewRow(msg) {
  const role = msg.role;
  if (NEW_ROLES.has(role)) return true;
  return role === 'system' && String(msg.content ?? '').startsWith('Error: ');
}

// The entries the engine would hold after `pagesUsed` older pages landed, in display order —
// the replay.mjs entriesWithPages merge. For you puts its older_for_you head ahead of the entries.
function landedItems(rec, view, pagesUsed) {
  const seen = new Set();
  const merged = [];
  const push = (msg) => {
    const index = msg && typeof msg === 'object' ? msg.event_index : null;
    if (index !== null && index !== undefined) {
      if (seen.has(index)) return;
      seen.add(index);
    }
    merged.push(msg);
  };
  const pages = rec.older_pages || [];
  for (let p = pagesUsed - 1; p >= 0; p -= 1) {
    for (const msg of pages[p].messages || []) push(msg);
  }
  for (const msg of rec.messages || []) push(msg);
  if (view === 'foryou') {
    // Chat.ForYou.items keeps the head rows ahead of the entries and every new row survives its
    // filter; placeMessageEntries can move a received input, which the scan notes as an approximation.
    // prependMessages moves a head row into the store when a landed page carries the same message
    // (turn-engine-api.js); the record drops `id`, but both sets project the same event through the
    // same store call, so the same event_index and role name the same row — replay.mjs applies the
    // same filter.
    const carried = new Set(merged
      .filter((msg) => msg && typeof msg === 'object' && msg.event_index !== null && msg.event_index !== undefined)
      .map((msg) => JSON.stringify([msg.event_index, msg.role])));
    const head = (rec.older_for_you || []).filter((msg) =>
      !(msg && typeof msg === 'object' && msg.event_index !== null && msg.event_index !== undefined &&
        carried.has(JSON.stringify([msg.event_index, msg.role]))));
    return head.concat(merged);
  }
  return merged;
}

// The first loaded new row in display order — the spec's fresh[0], as an event index.
function expectedAnchor(rec, view, stored, pagesUsed) {
  for (const msg of landedItems(rec, view, pagesUsed)) {
    const index = msg && typeof msg === 'object' ? msg.event_index : null;
    if (index !== null && index !== undefined && index > stored && isNewRow(msg)) return index;
  }
  return null;
}

// The independent answer for one open and view, from the raw events and the recomputed count.
function expectedAnswer(stored, count, rec, view, pagesUsed) {
  if (stored === null || stored === undefined) return {kind: 'none', count: null, anchor: null};
  if (count === 0) return {kind: 'icon', count: 0, anchor: null};
  return {kind: 'divider', count, anchor: expectedAnchor(rec, view, stored, pagesUsed)};
}

function main() {
  const [home, joinPath, opensPath, resultsPath, outDir] = process.argv.slice(2);
  fs.mkdirSync(outDir, {recursive: true});
  const join = JSON.parse(fs.readFileSync(joinPath, 'utf8'));
  const totalPairsExpected = Object.values(join).reduce((n, v) => n + Math.max(0, v.opens.length - 1), 0);
  const totalOpensExpected = Object.values(join).reduce((n, v) => n + v.opens.length, 0);

  const records = new Map();
  for (const line of fs.readFileSync(opensPath, 'utf8').split('\n')) {
    if (!line.trim()) continue;
    const rec = JSON.parse(line);
    rec._micros = microsFromEvent(rec.open);
    if (!records.has(rec.sid)) records.set(rec.sid, []);
    records.get(rec.sid).push(rec);
  }
  const results = new Map();
  for (const line of fs.readFileSync(resultsPath, 'utf8').split('\n')) {
    if (!line.trim()) continue;
    const row = JSON.parse(line);
    results.set(JSON.stringify([row.sid, row.open, row.view]), row);
  }

  const pairRows = [];
  const mismatch = new Map();
  const bump = (map, key) => map.set(key, (map.get(key) || 0) + 1);
  const indexChecks = new Map();
  const countChecks = new Map();
  const countMismatchRows = [];
  const malformedOut = [];
  const lineTotals = {};
  for (const sid of [...records.keys()].sort()) {
    const recs = records.get(sid).sort((a, b) => a._micros - b._micros);
    const worker = recs[0].profile === 'worker';
    // A worker's chat log holds facts only; its index space is transcript positions, so the raw-line
    // scan has nothing to check and the session's files never load.
    const files = worker ? [] : loadSession(home, sid, malformedOut);
    lineTotals[sid] = {lines: files.reduce((n, f) => n + f.lines, 0), files: files.length};
    // Per-file cut pointers: opens ascend, so each file's kept prefix only grows — the sweep is
    // amortized O(lines + opens) per file.
    let ptrs = files.map(() => 0);
    for (let pos = 0; pos < recs.length; pos += 1) {
      const rec = recs[pos];
      const openMicros = rec._micros;
      const kept = files.map((f, i) => f.keptAt(openMicros, ptrs[i]));
      ptrs = kept;
      // Scratch-space bases: the kept lines of the files before each one, live last — the same
      // numbering archive_offset + live position gives the store's stamped indices.
      const bases = [];
      let base = 0;
      for (let i = 0; i < files.length; i += 1) {
        bases.push(base);
        base += kept[i];
      }
      const totalKept = base;

      const typeAtScratch = (scratchIndex) => {
        for (let i = 0; i < files.length; i += 1) {
          if (scratchIndex < bases[i]) return null;
          const posInFile = scratchIndex - bases[i];
          if (posInFile < kept[i]) return files[i].typeAt(posInFile);
        }
        return null;
      };

      const stored = rec.last_seen_seq;
      let positions = null;
      let eventCount = null;
      if (worker) {
        // Transcript-position space: the record's positions are every counted event's index; the open's
        // count is the positions past the stored position. Positions must be unique and inside the
        // transcript's event_count — a duplicate or out-of-range one would corrupt every later count.
        positions = rec.new_since_positions || [];
        eventCount = rec.event_count;
        if (new Set(positions).size !== positions.length) bump(indexChecks, 'worker_positions_duplicate');
        if (eventCount !== null && eventCount !== undefined && positions.some((p) => p >= eventCount)) {
          bump(indexChecks, 'worker_positions_past_end');
        }
      } else {
        // Index space: each new-role or error row must sit on a raw line of the matching unread type.
        for (const msg of (rec.older_for_you || []).concat(rec.messages || [])) {
          const idx = msg && typeof msg === 'object' ? msg.event_index : null;
          if (idx === null || idx === undefined || !isNewRow(msg)) continue;
          const raw = typeAtScratch(idx);
          if (raw === null) {
            bump(indexChecks, 'row_not_on_unread_line');
            continue;
          }
          if (NEW_ROLES.has(msg.role) && raw !== msg.role) bump(indexChecks, 'role_type_mismatch');
          else bump(indexChecks, 'matched');
        }
        const maxIndex = rec.max_event_index;
        if (maxIndex !== null && maxIndex !== undefined && maxIndex >= totalKept) {
          bump(indexChecks, 'index_past_log_end');
        }
      }

      let count = null;
      if (stored !== null && stored !== undefined) {
        if (worker) {
          count = positions.filter((p) => p > stored).length;
        } else {
          count = 0;
          for (let i = 0; i < files.length; i += 1) {
            // Positions p of file i sit at scratch index bases[i] + p; kept positions are [0, kept[i]).
            let lo = stored - bases[i] + 1;
            if (lo < 0) lo = 0;
            else if (lo > kept[i]) continue;
            count += files[i].unreadBetween(lo, kept[i]);
          }
        }
        const serverCount = rec.new_since_seen_count;
        if (serverCount === null || serverCount === undefined) bump(countChecks, 'server_count_absent');
        else if (serverCount === count) bump(countChecks, 'match');
        else {
          bump(countChecks, 'mismatch');
          countMismatchRows.push({
            sid, open: rec.open, stored,
            server: serverCount, expected: count,
          });
        }
      }

      if (pos === 0 || stored === null || stored === undefined) {
        // The first recorded open has no known prior position; a later open without one answers 'none'
        // the same way. Only stored-position opens form pairs.
        if (pos > 0 && (stored === null || stored === undefined)) {
          for (const view of ['foryou', 'everything']) {
            const got = results.get(JSON.stringify([sid, rec.open, view]));
            if (!got) throw new Error(`no replay result for ${sid} ${rec.open} ${view}`);
            const status = got.kind === 'none' ? 'agree' : 'kind';
            bump(mismatch, status);
            pairRows.push({
              sid, open: rec.open, prev_open: recs[pos - 1].open, view,
              stored, has_more: Boolean(rec.has_more),
              page_kind: got.kind, page_count: got.count ?? null,
              page_anchor: got.anchorIndex ?? null, page_seen_count: got.seenCount ?? null,
              page_pages_used: got.pagesUsed ?? null, page_older_pages: got.olderPages ?? null,
              expected_kind: 'none', expected_count: null,
              expected_anchor: null, status,
            });
          }
        }
        continue;
      }

      for (const view of ['foryou', 'everything']) {
        const got = results.get(JSON.stringify([sid, rec.open, view]));
        if (!got) throw new Error(`no replay result for ${sid} ${rec.open} ${view}`);
        let pagesUsed = got.pagesUsed;
        if (pagesUsed === null || pagesUsed === undefined) pagesUsed = (rec.older_pages || []).length;
        const want = expectedAnswer(stored, count, rec, view, pagesUsed);
        let status = 'agree';
        if (got.kind === 'seek') status = 'seek_exhausted';
        else if (got.kind !== want.kind) status = 'kind';
        else if (want.kind === 'divider') {
          if (got.count !== want.count) status = 'count';
          else if ((got.anchorIndex ?? null) !== want.anchor) status = 'anchor';
        }
        bump(mismatch, status);
        pairRows.push({
          sid, open: rec.open, prev_open: recs[pos - 1].open, view,
          stored, has_more: Boolean(rec.has_more),
          page_kind: got.kind, page_count: got.count ?? null,
          page_anchor: got.anchorIndex ?? null, page_seen_count: got.seenCount ?? null,
          page_pages_used: got.pagesUsed ?? null, page_older_pages: got.olderPages ?? null,
          expected_kind: want.kind, expected_count: want.count,
          expected_anchor: want.anchor,
          status,
        });
      }
    }
  }

  fs.mkdirSync(outDir, {recursive: true});
  fs.writeFileSync(path.join(outDir, 'pairs_independent.jsonl'),
    pairRows.map((row) => JSON.stringify(row)).join('\n') + '\n');
  const summary = {
    sessions_in_join: Object.keys(join).length,
    opens_in_join: totalOpensExpected,
    pairs_in_join: totalPairsExpected,
    sessions_checked: records.size,
    opens_checked: [...records.values()].reduce((n, v) => n + v.length, 0),
    pairs_checked: Math.floor(pairRows.length / 2),
    comparisons: pairRows.length,
    status: Object.fromEntries(mismatch),
    server_count_checks: Object.fromEntries(countChecks),
    server_count_mismatch: countMismatchRows.slice(0, 50),
    index_checks: Object.fromEntries(indexChecks),
    malformed_lines: malformedOut.slice(0, 50),
    line_totals: lineTotals,
  };
  // json.dump's sort_keys: every object's keys sorted, so the summary reads the same as the Python
  // script's wrote it.
  const sortKeys = (value) => {
    if (Array.isArray(value)) return value.map(sortKeys);
    if (value !== null && typeof value === 'object') {
      return Object.fromEntries(Object.keys(value).sort().map((k) => [k, sortKeys(value[k])]));
    }
    return value;
  };
  const sorted = sortKeys(summary);
  fs.writeFileSync(path.join(outDir, 'independent_summary.json'), JSON.stringify(sorted, null, 2));
  console.log(JSON.stringify(sorted, null, 2));
}

main();
