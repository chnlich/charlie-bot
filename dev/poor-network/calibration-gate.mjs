// The calibration gate of a `--side both` run. run.sh calls it once the before side has written its JSON. The gate
// reads that side's calibration record (report.mjs `calibrate`) and the commit the side measured, and decides whether
// the run goes on to the after side.
//
// It stops only for the calibration reference (CALIBRATION_REFERENCE in profile.mjs) whose hold does not reproduce: the
// median of its background holds is below CALIBRATION_HOLD_MS. That is the rule report.mjs applies to its verdict. The
// verdict text stays in report.mjs. Every other before side continues.
//
// The CLI, `node calibration-gate.mjs <side.json>`, prints `stop` or `continue` on stdout.

import fs from 'node:fs';

import { CALIBRATION_HOLD_MS, CALIBRATION_REFERENCE } from './profile.mjs';

// Returns `stop` or `continue` for one before side. `commit` is the commit the side measured; `calibration` is its
// calibration record, or null when the side ran no background scenario. A side without a record continues: the gate
// stops a run only when the median of its before side's raw holds stays under CALIBRATION_HOLD_MS (README "Exit
// codes", exit 1 is a measurement or build failure, not this), and a run may hold its background rows in the store,
// where the assembled before side reads them after the gate (before-store.mjs `assembleBefore`).
export function decideCalibrationGate({ commit, calibration }) {
  if (commit !== CALIBRATION_REFERENCE || !calibration) {
    return 'continue';
  }
  return calibration.medianMs >= CALIBRATION_HOLD_MS ? 'continue' : 'stop';
}

if (process.argv[1] && import.meta.url === new URL(`file://${process.argv[1]}`).href) {
  const side = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'));
  console.log(decideCalibrationGate({ commit: side.commit, calibration: side.calibration }));
}
