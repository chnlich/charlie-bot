// The sample rows of one page, each repetition measured and checked by repetition-retry.mjs. A cold or repeat row takes
// one session for each sample. The warm row takes one session for all its loads, because they share one browser: a
// refused warm load discards that whole session, the smallest unit whose repetition still holds the warm row's meaning
// (perf.md).
import path from 'node:path';

import { MODE } from './navigation-records.mjs';
import { measureRepetitions } from './repetition-retry.mjs';
import { repeatVisit } from './shell-wait.mjs';

// The NetLog file of one session. The first attempt keeps the plain name; each measured-again attempt adds its
// number, so a discarded file and its gate dump stay on disk beside the repetition that replaced them.
export function netlogPath(outDir, label, page, kind, index, attempt) {
  const retry = attempt === 0 ? '' : `-retry${attempt}`;
  return path.join(outDir, `netlog-${label}-${page}-${kind}-${index}${retry}.json`);
}

// Measures the rows of the kinds that `kinds` names. `session(file, drive)` runs one Chrome session and resolves to
// drive's result. `check(run)` runs the clock check of one run and throws its gate error when the clock refuses. Each
// kind resolves to { repetitions, discarded }: its accepted runs in order, and its discards.
export async function measureKinds({ kinds, samples, label, page, outDir, url, expected, session, check }) {
  const measureRow = (kind, count, bound, measure) => measureRepetitions({
    count,
    bound,
    check,
    measure: (repetition, attempt) => measure(repetition, netlogPath(outDir, label, page, kind, repetition, attempt)),
  });
  const rows = {};
  if (kinds.includes('cold')) {
    rows.cold = await measureRow('cold', samples.cold, samples.cold, async (repetition, file) => ({
      kind: 'cold',
      file,
      loads: [0],
      traces: await session(file, async (navigate) => [await navigate(url, expected, MODE.cold)]),
    }));
  }
  if (kinds.includes('warm')) {
    const warmLoads = samples.warmUp + samples.warm;
    rows.warm = await measureRow('warm', 1, samples.warm, async (repetition, file) => ({
      kind: 'warm',
      file,
      loads: Array.from({ length: samples.warm }, (_, i) => samples.warmUp + i),
      traces: await session(file, async (navigate) => {
        const traces = [];
        for (let load = 0; load < warmLoads; load += 1) {
          traces.push(await navigate(url, expected, load < samples.warmUp ? MODE.warmUp : MODE.warm));
        }
        return traces;
      }),
    }));
  }
  if (kinds.includes('repeat')) {
    rows.repeat = await measureRow('repeat', samples.repeat, samples.repeat, async (repetition, file) => ({
      kind: 'repeat',
      file,
      loads: [1],
      traces: await session(file, (navigate, tab) => repeatVisit({
        navigate, tab, url, expected, where: `${label} ${page} repeat ${repetition}`,
      })),
    }));
  }
  return rows;
}
