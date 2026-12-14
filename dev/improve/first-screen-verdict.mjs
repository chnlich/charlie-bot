// Whether a side's output directory holds a first-screen verdict: a timeline that ux-first-screen.mjs writes once the
// judge has a verdict for every window size. side-record.sh reads it. A first-screen side that exits 1 (a finding) is a
// complete record when its output holds that timeline; a side whose check did not run (exit 2) writes none.
//
//   node dev/improve/first-screen-verdict.mjs <side output dir>
//
// Exit 0 when a top-level .json file of the directory holds such a timeline, 1 when none does. A .json file that is not
// JSON stops the command with its parse error.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const VERDICTS = new Set(['settled', 'finding']);

// Whether a parsed timeline holds a judge verdict for each of its window sizes.
export function holdsVerdicts(timeline) {
  return Array.isArray(timeline.sizes)
    && timeline.sizes.length > 0
    && timeline.sizes.every((size) => VERDICTS.has(size.verdict));
}

// Whether the directory holds a first-screen verdict among its top-level .json files.
export function holdsFirstScreenVerdict(dir) {
  return fs.readdirSync(dir)
    .filter((name) => name.endsWith('.json'))
    .some((name) => holdsVerdicts(JSON.parse(fs.readFileSync(path.join(dir, name), 'utf8'))));
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) {
  process.exitCode = holdsFirstScreenVerdict(process.argv[2]) ? 0 : 1;
}
