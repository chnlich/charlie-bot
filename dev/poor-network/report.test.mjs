// Tests of the report's calibration gate: it reads the switch holds that were clicked during a list refresh, not the
// scored scenario's random-phase holds, and only the reference before side's summary line carries a verdict.

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { decideCalibrationGate } from './calibration-gate.mjs';
import { CALIBRATION_HOLD_MS, CALIBRATION_REFERENCE } from './profile.mjs';
import { METRICS, calibrate, formatProbeFlag, formatSide, probeFlags, regressions, summarize } from './report.mjs';

// One background repetition's calibration fields. `random` is the scored scenario's hold, which the gate must not read.
function rep(duringMs, randomMs) {
  return { switchDuringRefreshMs: duringMs, switchMs: randomMs };
}

test('the gate reads the during-refresh holds, not the random-phase switch holds', () => {
  // Random-phase holds above the threshold with during-refresh holds below it must not reproduce. Reading the scored
  // scenario's holds here is the regression this suite exists to catch.
  const background = [
    rep(CALIBRATION_HOLD_MS - 2000, CALIBRATION_HOLD_MS + 4000),
    rep(CALIBRATION_HOLD_MS - 1000, CALIBRATION_HOLD_MS + 3000),
    rep(CALIBRATION_HOLD_MS - 3000, CALIBRATION_HOLD_MS + 5000),
  ];
  const calibration = calibrate(background);
  assert.equal(calibration.reproduced, false);
  assert.equal(calibration.medianMs, CALIBRATION_HOLD_MS - 2000);
});

test('a median at or above the threshold reproduces', () => {
  const background = [
    rep(CALIBRATION_HOLD_MS, 0),
    rep(CALIBRATION_HOLD_MS + 5000, 0),
    rep(CALIBRATION_HOLD_MS + 1000, 0),
  ];
  assert.equal(calibrate(background).reproduced, true);
});

test('the holds carry their count of repetitions recorded at the cap', () => {
  const background = [rep(CALIBRATION_HOLD_MS + 1000, 0), rep(CALIBRATION_HOLD_MS + 2000, 0)];
  background[1].switchDuringRefreshCapped = true;
  assert.equal(calibrate(background).cappedCount, 1);
});

function side(name, calibration, commit = 'test') {
  return { side: name, commit, chrome: { version: 'test' }, metrics: {}, calibration };
}

function calibrationLine(aSide) {
  return formatSide(aSide).split('\n').find((row) => row.startsWith('calibration:'));
}

test("the reference before side's line prints the raw holds and the verdict", () => {
  const calibration = calibrate([rep(CALIBRATION_HOLD_MS + 500, 0), rep(CALIBRATION_HOLD_MS + 1500, 0)]);
  const line = calibrationLine(side('before', calibration, CALIBRATION_REFERENCE));
  assert.match(line, /holds 10\.50 s, 11\.50 s, median 10\.50 s/);
  assert.match(line, /reproduced$/);
});

test("a before side at another commit prints the raw holds without the verdict run.sh does not apply there", () => {
  const calibration = calibrate([rep(CALIBRATION_HOLD_MS - 6000, 0), rep(CALIBRATION_HOLD_MS - 5000, 0)]);
  const line = calibrationLine(side('before', calibration, 'another-commit'));
  assert.match(line, /holds 4\.00 s, 5\.00 s, median 4\.00 s/);
  assert.match(line, /the gate reads the reference before side only$/);
  assert.doesNotMatch(line, /NOT reproduced/);
});

test("the after side's line prints the raw holds without a gate verdict", () => {
  const calibration = calibrate([rep(CALIBRATION_HOLD_MS - 5000, 0), rep(CALIBRATION_HOLD_MS - 4000, 0)]);
  const line = calibrationLine(side('after', calibration));
  assert.match(line, /holds 5\.00 s, 6\.00 s, median 5\.00 s/);
  assert.match(line, /the gate reads the reference before side only$/);
  assert.doesNotMatch(line, /reproduced/);
});

// One side of a cross-side comparison, with the switch metric's summary. `switchMs - switchFloorMs` is the value the
// bench holds against `TARGETS.switchExtraMs`.
function switchSide(name, switchMs, switchFloorMs) {
  const metric = METRICS.find((candidate) => candidate.id === 'switch');
  return {
    side: name,
    commit: 'test',
    chrome: { version: 'test' },
    metrics: { switch: summarize([{ switchMs, switchFloorMs }], metric) },
    units: [],
  };
}

test('a metric that passed before and fails after is a regression', () => {
  const found = regressions(switchSide('before', 500, 400), switchSide('after', 2000, 400));
  assert.deepEqual(found.map((metric) => metric.id), ['switch']);
});

test('a metric that failed before and passes after is not a regression, and neither is one absent from a side', () => {
  assert.deepEqual(regressions(switchSide('before', 2000, 400), switchSide('after', 500, 400)), []);
  assert.deepEqual(regressions(switchSide('before', 500, 400), { side: 'after', metrics: {} }), []);
});

test('the cross-side CLI exits 4 on a regression and 0 without one', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-report-'));
  const report = new URL('./report.mjs', import.meta.url).pathname;
  const run = (before, after) => {
    const beforePath = path.join(dir, 'before.json');
    const afterPath = path.join(dir, 'after.json');
    fs.writeFileSync(beforePath, JSON.stringify(before));
    fs.writeFileSync(afterPath, JSON.stringify(after));
    return spawnSync(process.execPath, [report, beforePath, afterPath], { encoding: 'utf8' });
  };
  try {
    const regressed = run(switchSide('before', 500, 400), switchSide('after', 2000, 400));
    assert.equal(regressed.status, 4);
    assert.match(regressed.stdout, /regression: switch/);
    const clean = run(switchSide('before', 2000, 400), switchSide('after', 500, 400));
    assert.equal(clean.status, 0);
    assert.match(clean.stdout, /regressions: none/);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// One side's probe medians: each entry is a segment's number and its median, carried by one of the segment's row units.
function probeSide(name, medians) {
  return {
    side: name,
    commit: 'test',
    chrome: { version: 'test' },
    metrics: {},
    units: medians.map(([segment, probeMedian]) => ({
      kind: 'rep', name: `background ${segment}`, segment, probeMedian,
    })),
  };
}

test('a probe flag names a segment whose probe median moved over 10 %, and not one that moved less', () => {
  const flags = probeFlags(probeSide('before', [[1, 4.0], [2, 4.0]]), probeSide('after', [[1, 4.5], [2, 4.3]]));
  assert.deepEqual(flags, [{ segment: 1, before: 4.0, after: 4.5 }]);
  const line = formatProbeFlag(flags[0]);
  assert.ok(line.includes('4.00') && line.includes('4.50'), 'the flag names both medians');
});

test('a probe flag pairs segments by number, so a segment only one side has is not compared', () => {
  assert.deepEqual(probeFlags(probeSide('before', [[1, 4.0], [2, 4.0]]), probeSide('after', [[1, 4.0]])), []);
});

test('the cross-side CLI prints a probe flag and still exits 0 when no scenario regresses', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-report-'));
  const report = new URL('./report.mjs', import.meta.url).pathname;
  try {
    const beforePath = path.join(dir, 'before.json');
    const afterPath = path.join(dir, 'after.json');
    fs.writeFileSync(beforePath, JSON.stringify(probeSide('before', [[1, 4.0]])));
    fs.writeFileSync(afterPath, JSON.stringify(probeSide('after', [[1, 4.5]])));
    const result = spawnSync(process.execPath, [report, beforePath, afterPath], { encoding: 'utf8' });
    assert.equal(result.status, 0);
    assert.ok(result.stdout.includes('4.00') && result.stdout.includes('4.50'), 'the flag names both medians');
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('the switch-to-catchup number is reported with a median and p90, and has no target', () => {
  const metric = METRICS.find((candidate) => candidate.id === 'switch-catchup');
  const summary = summarize([{ switchCatchupMs: 1200 }, { switchCatchupMs: 1400 }], metric);
  assert.equal(summary.target, null);
  assert.equal(summary.pass, null);
  assert.equal(summary.median, 1200);
  assert.equal(summary.p90, 1400);
  const aSide = { side: 'after', commit: 'test', chrome: { version: 'test' }, metrics: { 'switch-catchup': summary } };
  const line = formatSide(aSide)
    .split('\n')
    .find((row) => row.startsWith('| switch-catchup'));
  assert.match(line, /1\.20 s \| 1\.40 s \| 1\.20 s \| 0 of 2 \| - \| - \|$/);
});

// A repetition that did not run a For-you cell carries null for it; that repetition is left out of the cell's values.
test('a repetition without a For-you switch-large cell is left out of its values', () => {
  const metric = METRICS.find((row) => row.id === 'foryou.switch.large');
  const reps = [{switch: {large: {firstRowMs: 900}}}, {switch: null}, {switch: {large: {firstRowMs: 1100}}}];
  assert.deepEqual(summarize(reps, metric).values, [900, 1100]);
});

test('a failed For-you open rep or a null metric readout is left out of the summary', () => {
  const timeMetric = METRICS.find((row) => row.id === 'foryou.open.large');
  const pagesMetric = METRICS.find((row) => row.id === 'foryou.open.large.pages');
  const reps = [
    { open: { large: { failed: true, reason: 'warm not reported' } } },
    { open: { large: { firstRowMs: 180000, capped: true, pages: null } } },
    { open: { large: { firstRowMs: 1050, capped: false, pages: 0 } } },
  ];
  assert.deepEqual(summarize(reps, timeMetric).values, [180000, 1050]);
  assert.deepEqual(summarize(reps, pagesMetric).values, [0]);
  assert.equal(summarize(reps, pagesMetric).median, 0);
});

test('the restart gate reads the catch-up wait, and the probe row is reported without a target', () => {
  // The gate is plan 6 v4 section 4.2's wait from the return to catch-up. A probe row that paints in time must not
  // pass a gate whose catch-up misses it.
  const reps = [
    { waitMs: 2500, probeWaitMs: 1300 },
    { waitMs: 2600, probeWaitMs: 1200 },
    { waitMs: 2400, probeWaitMs: 1250 },
  ];
  const gate = summarize(reps, METRICS.find((candidate) => candidate.id === 'restart-visible'));
  assert.equal(gate.median, 2500);
  assert.equal(gate.pass, false);
  const probe = summarize(reps, METRICS.find((candidate) => candidate.id === 'restart-visible.probeRow'));
  assert.equal(probe.median, 1250);
  assert.equal(probe.target, null);
  assert.equal(probe.pass, null);
});

test('an invalid held repetition has no value in the held metric, so it moves no median or value', () => {
  const held = METRICS.find((candidate) => candidate.id === 'held-blackout');
  const timed = { restoreToRenderedMs: 2000, lastFloorMs: 1000 };
  const invalid = { invalid: true, failedRequests: [] };
  const summary = summarize([timed, invalid], held);
  assert.deepEqual(summary.values, [1000]);
  assert.equal(summary.median, 1000);
});

test('each held row names the harness commit, and an aborted request is shown as not invalidating', () => {
  const at = '2026-12-02T01:01:01.431Z';
  const url = 'https://front.test/api/sessions/';
  const span = { startedAt: at, finishedAt: at, otherTrials: [] };
  const held = [
    {
      ...span,
      restoreToRenderedMs: 2000,
      lastFloorMs: 1000,
      shownMs: 1000,
      socketMs: 500,
      catchupMs: 1500,
      failedRequests: [{ at, source: 'service worker', url, error: 'net::ERR_ABORTED', invalidates: false }],
    },
    {
      ...span,
      invalid: true,
      failedRequests: [{ at, source: 'visible', url, error: 'net::ERR_SSL_PROTOCOL_ERROR', invalidates: true }],
    },
  ];
  const lines = formatSide({ ...side('after', null), harnessCommit: 'abc1234', reps: { held } }).split('\n');
  const heldLines = lines.filter((line) => line.startsWith('held'));
  assert.ok(heldLines.length > 0);
  for (const line of heldLines) {
    assert.match(line, /abc1234/);
  }
  const abortedLine = lines.find((line) => line.includes('net::ERR_ABORTED'));
  assert.match(abortedLine, /abc1234/);
  assert.ok(abortedLine.includes(url) && abortedLine.includes(at), abortedLine);
  assert.match(abortedLine, /invalidates: false$/);
  const sslLine = lines.find((line) => line.includes('net::ERR_SSL_PROTOCOL_ERROR'));
  assert.match(sslLine, /abc1234/);
  assert.match(sslLine, /invalidates: true$/);
});

test('a held row names the origin commit and its tree, and says what a side recorded without them lacks', () => {
  const at = '2026-12-02T01:01:01.431Z';
  const held = [{
    startedAt: at, finishedAt: at, otherTrials: [], restoreToRenderedMs: 2000, lastFloorMs: 1000, shownMs: 1000,
    socketMs: 500, catchupMs: 1500, failedRequests: [],
  }];
  const heldRow = (harness) => formatSide({ ...side('after', null), ...harness, reps: { held } })
    .split('\n').find((line) => line.startsWith('held repetition 1 '));
  assert.match(heldRow({ harnessCommit: 'a1b2c3d', harnessTree: 'e4f5a6b' }), /\(harness a1b2c3d tree e4f5a6b, /);
  assert.match(heldRow({ harnessCommit: 'a1b2c3d' }), /\(harness a1b2c3d tree not recorded, /);
  assert.match(heldRow({}), /\(harness not recorded, /);
});

// The calibration gate (calibration-gate.mjs) decides the before side's run.sh outcome from the run's scenario list and
// the same record `calibrate` builds, so these tests build records with `calibrate` and never with a hand-written
// reproduced flag. A run that selects the background scenario is the run whose record the gate reads.
const RUN_WITH_BACKGROUND = ['background', 'held'];

test('the reference side with a hold below CALIBRATION_HOLD_MS: exit 3, and no after side', () => {
  const calibration = calibrate([
    rep(CALIBRATION_HOLD_MS - 6000, 0),
    rep(CALIBRATION_HOLD_MS - 5000, 0),
    rep(CALIBRATION_HOLD_MS - 4000, 0),
  ]);
  assert.equal(calibration.reproduced, false);
  assert.equal(decideCalibrationGate({ commit: CALIBRATION_REFERENCE, scenarios: RUN_WITH_BACKGROUND, calibration }),
    'stop');
});

test('the reference side with a median exactly at CALIBRATION_HOLD_MS reproduces, so the run continues', () => {
  const calibration = calibrate([
    rep(CALIBRATION_HOLD_MS - 1000, 0),
    rep(CALIBRATION_HOLD_MS, 0),
    rep(CALIBRATION_HOLD_MS + 5000, 0),
  ]);
  assert.equal(calibration.reproduced, true);
  assert.equal(decideCalibrationGate({ commit: CALIBRATION_REFERENCE, scenarios: RUN_WITH_BACKGROUND, calibration }),
    'continue');
});

test('a before side at another commit is never gated, with a short hold or with no calibration record', () => {
  const shortHold = calibrate([rep(CALIBRATION_HOLD_MS - 6000, 0), rep(CALIBRATION_HOLD_MS - 5000, 0)]);
  const another = { commit: 'another-commit', scenarios: RUN_WITH_BACKGROUND };
  assert.equal(decideCalibrationGate({ ...another, calibration: shortHold }), 'continue');
  assert.equal(decideCalibrationGate({ ...another, calibration: null }), 'continue');
});

// The gate CLI as run.sh runs it: the decision on stdout; a missing record exits 1 with its message on stderr.
function runGate(args) {
  const gate = new URL('./calibration-gate.mjs', import.meta.url).pathname;
  return spawnSync(process.execPath, [gate, ...args], { encoding: 'utf8' });
}

function withScratchDir(body) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-gate-'));
  try {
    body(dir);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

// A stored row as before-store.mjs writes it: `reps` are the row's repetitions, empty when it holds none.
function storedRow(dir, row, reps) {
  const file = path.join(dir, `${row}.json`);
  fs.writeFileSync(file, JSON.stringify({ row, key: { rev: CALIBRATION_REFERENCE }, reps }));
  return file;
}

test('the reference side that ran the background scenario and wrote no record: exit 1, naming side and record', () => {
  withScratchDir((dir) => {
    const sidePath = path.join(dir, 'before.json');
    fs.writeFileSync(sidePath, JSON.stringify(side('before', null, CALIBRATION_REFERENCE)));
    const result = runGate(['--scenarios', 'background,held', '--side', sidePath]);
    assert.equal(result.status, 1);
    assert.equal(result.stdout, '');
    assert.match(result.stderr, /the before side at /);
    assert.ok(result.stderr.includes(CALIBRATION_REFERENCE));
    assert.ok(result.stderr.includes(sidePath));
  });
});

test('the reference side that did not run the background scenario continues, with no record required', () => {
  withScratchDir((dir) => {
    const sidePath = path.join(dir, 'before.json');
    fs.writeFileSync(sidePath, JSON.stringify(side('before', null, CALIBRATION_REFERENCE)));
    const result = runGate(['--scenarios', 'held,reset,stream', '--side', sidePath]);
    assert.equal(result.status, 0);
    assert.equal(result.stdout, 'continue\n');
    assert.equal(result.stderr, '');
    // A stored row list without the background scenario continues the same way.
    const heldPath = storedRow(dir, 'held', []);
    const stored = runGate(['--scenarios', 'held', '--stored', heldPath]);
    assert.equal(stored.status, 0);
    assert.equal(stored.stdout, 'continue\n');
  });
});

test('a store-mode reference whose stored background row has no record: exit 1, naming side and record', () => {
  withScratchDir((dir) => {
    const rowPath = storedRow(dir, 'background', []);
    const result = runGate(['--scenarios', 'background,held', '--stored', rowPath]);
    assert.equal(result.status, 1);
    assert.equal(result.stdout, '');
    assert.match(result.stderr, /the before side at /);
    assert.ok(result.stderr.includes(CALIBRATION_REFERENCE));
    assert.ok(result.stderr.includes(rowPath));
  });
});

test('the gate CLI reads the commit, the run and the record, and prints the decision', () => {
  withScratchDir((dir) => {
    const holds = [rep(CALIBRATION_HOLD_MS - 6000, 0), rep(CALIBRATION_HOLD_MS - 5000, 0)];
    const sidePath = path.join(dir, 'before.json');
    fs.writeFileSync(sidePath, JSON.stringify(side('before', calibrate(holds), CALIBRATION_REFERENCE)));
    const result = runGate(['--scenarios', 'background,held', '--side', sidePath]);
    assert.equal(result.status, 0);
    assert.equal(result.stdout, 'stop\n');
    // A store-mode run reads the record of its stored background row the same way.
    const rowPath = storedRow(dir, 'background', holds);
    const stored = runGate(['--scenarios', 'background,held', '--stored', rowPath]);
    assert.equal(stored.status, 0);
    assert.equal(stored.stdout, 'stop\n');
  });
});
