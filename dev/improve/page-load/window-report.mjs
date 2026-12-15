// The #6839 window's reports on a side's pageloads-<label>.json (perf-side.sh output).
//   node window-report.mjs summary <pageloads.json>
//     prints the medians of interval_ms per row (page.kind) and the slow-repeat count: the repeat rows' loads whose
//     interval_ms is in the 5 to 6 s mode, out of all repeat loads.
//   node window-report.mjs compare <origin pageloads.json> <patched pageloads.json>
//     acceptance test 3: the fetch lists and each row's per-load bytes must be equal, and the patched output must hold
//     no code_block_transient key (the switch is off). Every check runs. Each failing check prints one FAIL line with
//     its name, the first position at which its two lists differ, and the two list lengths; no list value is printed.
//     The check names are pages, rows, <page>.fetch_list, <page>.<kind>.bytes and code_block_transient.
//     Exit 1 when any check fails, 0 when none does.
import fs from 'node:fs';

const BAND_MS = [5000, 6000];
const [mode, ...files] = process.argv.slice(2);

const load = (file) => JSON.parse(fs.readFileSync(file, 'utf8'));

// row name ("page.kind") -> the row's reps; every rep must carry a finite interval_ms and bytes, or the report stops.
function rowsOf(json) {
  const rows = {};
  for (const [page, body] of Object.entries(json.pages)) {
    for (const [kind, value] of Object.entries(body)) {
      if (kind === 'fetch_list' || !value || !Array.isArray(value.reps)) continue;
      for (const rep of value.reps) {
        if (!Number.isFinite(rep.interval_ms) || !Number.isFinite(rep.bytes)) {
          throw new Error(`${page}.${kind} has a rep without a finite interval_ms and bytes`);
        }
      }
      rows[`${page}.${kind}`] = value.reps;
    }
  }
  return rows;
}

function median(values) {
  const sorted = [...values].sort((a, b) => a - b);
  const mid = sorted.length >> 1;
  return sorted.length % 2 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
}

// The first path at which the key appears in the object, or null.
function findKey(node, key, path = '$') {
  if (node === null || typeof node !== 'object') return null;
  for (const [name, value] of Object.entries(node)) {
    const here = `${path}.${name}`;
    if (name === key) return here;
    const hit = findKey(value, key, here);
    if (hit) return hit;
  }
  return null;
}

// One failing check's FAIL line: its name, the first position at which its two lists differ (the shorter length when
// one list is a prefix of the other), and the two lengths. A list passed as undefined counts as empty for the position
// and prints as absent. No list value is printed.
function failureOf(name, origin, patched) {
  const a = origin ?? [];
  const b = patched ?? [];
  const shorter = Math.min(a.length, b.length);
  let position = shorter;
  for (let i = 0; i < shorter; i++) {
    if (JSON.stringify(a[i]) !== JSON.stringify(b[i])) {
      position = i;
      break;
    }
  }
  const length = (list) => (list === undefined ? 'absent' : list.length);
  return `FAIL ${name} first differs at position ${position}; lengths ${length(origin)} and ${length(patched)}`;
}

if (mode === 'summary') {
  const [file] = files;
  const json = load(file);
  const medians = {};
  let slow = 0;
  let repeatLoads = 0;
  for (const [row, reps] of Object.entries(rowsOf(json))) {
    medians[row] = median(reps.map((rep) => rep.interval_ms));
    if (row.endsWith('.repeat')) {
      repeatLoads += reps.length;
      slow += reps.filter((rep) => rep.interval_ms >= BAND_MS[0] && rep.interval_ms < BAND_MS[1]).length;
    }
  }
  console.log(JSON.stringify({
    label: json.label,
    kit_revision: json.kit_revision,
    interval_ms_median: medians,
    slow_repeat: { count: slow, of: repeatLoads, band_ms: BAND_MS },
  }, null, 2));
} else if (mode === 'compare') {
  const [origin, patched] = files.map(load);
  const failures = [];
  if (JSON.stringify(Object.keys(origin.pages)) !== JSON.stringify(Object.keys(patched.pages))) {
    failures.push(failureOf('pages', Object.keys(origin.pages), Object.keys(patched.pages)));
  }
  for (const page of Object.keys(origin.pages)) {
    const a = JSON.stringify(origin.pages[page].fetch_list);
    const b = JSON.stringify(patched.pages[page]?.fetch_list);
    if (a !== b) {
      failures.push(failureOf(`${page}.fetch_list`, origin.pages[page].fetch_list, patched.pages[page]?.fetch_list));
    }
  }
  const rowsOrigin = rowsOf(origin);
  const rowsPatched = rowsOf(patched);
  const names = Object.keys(rowsOrigin);
  if (JSON.stringify(names) !== JSON.stringify(Object.keys(rowsPatched))) {
    failures.push(failureOf('rows', names, Object.keys(rowsPatched)));
  }
  for (const row of names) {
    const a = rowsOrigin[row].map((rep) => rep.bytes);
    const b = (rowsPatched[row] ?? []).map((rep) => rep.bytes);
    if (JSON.stringify(a) !== JSON.stringify(b)) failures.push(failureOf(`${row}.bytes`, a, b));
  }
  // The switch is off, so the expected list of key paths is empty; the patched list holds the first path found.
  const switched = findKey(patched, 'code_block_transient');
  if (switched) failures.push(failureOf('code_block_transient', [], [switched]));
  if (failures.length) {
    for (const line of failures) console.log(line);
    process.exitCode = 1;
  } else {
    console.log(`PASS rows ${names.join(',')}: bytes per load equal, fetch lists equal, no code_block_transient`);
  }
} else {
  throw new Error(`window-report.mjs: mode must be summary or compare, got ${mode}`);
}
