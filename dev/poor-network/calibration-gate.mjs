// The calibration gate of a `--side both` run. run.sh calls it once the before side is measured, before the after side
// starts. The gate decides from the run's own scenario list, not from whether a record exists:
//
//   the commit is not CALIBRATION_REFERENCE (profile.mjs), or the run did not select the background scenario:
//   continue, and no record is required;
//   the run selected it and the before side holds no calibration record: missing, which exits 1 (README "Exit codes");
//   the record's median is at least CALIBRATION_HOLD_MS: continue;
//   the record's median is below CALIBRATION_HOLD_MS: stop, which exits 3 (run.sh).
//
// The record is the calibration of the background repetitions (report.mjs `calibrationOf`). It is the measured before
// side's, or the stored background row that a store-mode run reuses (before-store.mjs). The verdict text stays in
// report.mjs.
//
// The CLI, `node calibration-gate.mjs --scenarios LIST [--side FILE] [--stored FILE,...]`, prints `stop` or `continue`
// on stdout. For a missing record it prints the message on stderr and exits 1; a failure to read an input exits 1 with
// its message.

import fs from 'node:fs';
import { fileURLToPath } from 'node:url';

import { flagsOf } from './before-store.mjs';
import { CALIBRATION_HOLD_MS, CALIBRATION_REFERENCE } from './profile.mjs';
import { calibrationOf } from './report.mjs';

const BACKGROUND = 'background';

// Returns `stop`, `continue` or `missing` for one before side. `commit` is the commit the side measured, `scenarios`
// the run's scenario list, and `calibration` the record of its background repetitions, or null when it holds none.
export function decideCalibrationGate({ commit, scenarios, calibration }) {
  if (commit !== CALIBRATION_REFERENCE || !scenarios.includes(BACKGROUND)) {
    return 'continue';
  }
  if (calibration === null) {
    return 'missing';
  }
  return calibration.medianMs >= CALIBRATION_HOLD_MS ? 'continue' : 'stop';
}

// The message for a run that selected the background scenario and whose before side has no record for it.
export function missingRecordMessage({ commit, recordPath }) {
  return `the before side at ${commit} ran the ${BACKGROUND} scenario, and its calibration record is missing from `
    + `${recordPath}; the after side did not start`;
}

function readJson(file) {
  return JSON.parse(fs.readFileSync(file, 'utf8'));
}

function main(argv) {
  const flags = flagsOf(argv);
  if (flags.scenarios === undefined) {
    throw new Error('--scenarios LIST is required');
  }
  if (flags.side === undefined && flags.stored === undefined) {
    throw new Error('--side FILE or --stored FILE,... is required');
  }
  const scenarios = flags.scenarios.split(',');
  const side = flags.side === undefined ? null : { file: flags.side, json: readJson(flags.side) };
  const stored = flags.stored === undefined
    ? []
    : flags.stored.split(',').map((file) => ({ file, row: readJson(file) }));
  // A store-mode run reuses the background row, and then the record is that row's; otherwise it is the side's.
  const background = stored.find(({ row }) => row.row === BACKGROUND) ?? null;
  const commit = side === null ? stored[0].row.key.rev : side.json.commit;
  let calibration;
  if (background !== null) {
    calibration = calibrationOf(background.row.reps);
  } else {
    calibration = side === null ? null : side.json.calibration;
  }
  const decision = decideCalibrationGate({ commit, scenarios, calibration });
  if (decision === 'missing') {
    const recordPath = background === null ? side.file : background.file;
    process.stderr.write(`${missingRecordMessage({ commit, recordPath })}\n`);
    process.exitCode = 1;
    return;
  }
  process.stdout.write(`${decision}\n`);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  try {
    main(process.argv.slice(2));
  } catch (error) {
    process.stderr.write(`calibration gate: ${error.message}\n`);
    process.exitCode = 1;
  }
}
