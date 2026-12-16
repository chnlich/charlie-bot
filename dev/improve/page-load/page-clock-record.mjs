// The page clock of one load: the page's own first paint, DOMContentLoaded and code-block times, which the driver reads
// after the navigation settles (code-block-transient.mjs). The driver writes the record when the load ends, before the
// load's check runs, so a refused check leaves the load's values in the output directory. The record exists only when
// the driver runs with --code-block-transient, the switch that reads these values.
//
// The record holds the trace's code_block_transient record: first_paint_ms, dcl_ms, first_paint_to_highlight_ms
// and each block's insertion and token times. It holds no text of the page.

import fs from 'node:fs';
import path from 'node:path';

// The file of one load's page clock: the netlog file's name, and the load's navigation index within its session.
export function pageClockFileOf(outDir, netlogFile, navigation) {
  return path.join(outDir, `page-clock-${path.basename(netlogFile, '.json')}-nav${navigation}.json`);
}

// Writes the page clock of one load, then runs its check. A trace without the record fails at once, because the switch
// that reads the record is on.
export function keepPageClockThenCheck({ outDir, netlogFile, navigation, trace, check }) {
  if (trace.code_block_transient === undefined) {
    throw new Error(`the load ${navigation} of ${path.basename(netlogFile)} has no page clock: its trace carries no `
      + 'code-block record');
  }
  fs.writeFileSync(pageClockFileOf(outDir, netlogFile, navigation),
    `${JSON.stringify(trace.code_block_transient, null, 2)}\n`);
  check();
}
