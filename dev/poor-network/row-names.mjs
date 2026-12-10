#!/usr/bin/env node
// The rows that `run.sh --only-row NAME` runs alone. A scenario row is named as --scenarios names it. An open cell is
// named open:<condition>, which runs the open scenario with that one condition. The open reference cell is no row of
// its own: every open cell runs it, since the CPU rate is derived from it.
//
//   node row-names.mjs NAME   prints {"scenarios": "..."} for a scenario row, and {"scenarios": "open",
//                             "openConditions": "..."} for an open cell; an unknown NAME prints the row names to
//                             stderr and exits 2.

import { fileURLToPath } from 'node:url';

import { OPEN_CONDITIONS } from './open.mjs';
import { RESTART_SCENARIOS } from './restart.mjs';

// The scenario names of bench.mjs's SCENARIOS table, then the view, For-you, open, search and restart scenarios it
// selects by name.
const SCENARIO_ROWS = Object.freeze([
  'background', 'held', 'reset', 'stream', 'tools', 'starred', 'threads', 'foryou', 'open', 'search',
  ...Object.keys(RESTART_SCENARIOS),
]);
const OPEN_PREFIX = 'open:';
export const ROW_NAMES = Object.freeze([...SCENARIO_ROWS, ...OPEN_CONDITIONS.map((name) => `${OPEN_PREFIX}${name}`)]);

// The selection a row name stands for, or null when the name is no row.
export function resolveRow(name) {
  if (SCENARIO_ROWS.includes(name)) {
    return { scenarios: name };
  }
  if (name.startsWith(OPEN_PREFIX) && OPEN_CONDITIONS.includes(name.slice(OPEN_PREFIX.length))) {
    return { scenarios: 'open', openConditions: name.slice(OPEN_PREFIX.length) };
  }
  return null;
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  const name = process.argv[2];
  const row = resolveRow(name);
  if (row === null) {
    console.error(`poor-network: unknown --only-row ${name}; the rows are: ${ROW_NAMES.join(', ')}`);
    process.exit(2);
  }
  process.stdout.write(`${JSON.stringify(row)}\n`);
}
