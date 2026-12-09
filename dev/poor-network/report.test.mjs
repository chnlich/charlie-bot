// Tests of the report's side tables, probe flags and cross-side verdict.

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { METRICS, deriveSide, formatProbeFlag, formatSide, probeFlags, regressions, summarize } from './report.mjs';
import { TURN_END_NOTICE_TEXT_COUNTS_AS_CONTENT } from './reply-text.mjs';

function side(name) {
  return { side: name, commit: 'test', chrome: { version: 'test' }, metrics: {} };
}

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

// The pin of a normal run's output: every line the report prints for a side's own scenarios, byte for byte. The
// golden is origin/main's output for this side with the calibration line taken out — the line and the JSON
// `calibration` field are the only run output the gate's removal dropped. A change here needs that check rerun
// against origin/main before the golden moves.
const pinSide = {
  side: 'before',
  commit: 'abcd1234',
  chrome: { version: '150' },
  status: 'measured',
  harnessCommit: 'abc1234',
  harnessTree: 'def5678',
  reps: {
    background: [
      {
        startedAt: '2026-12-02T01:00:00.000Z', finishedAt: '2026-12-02T01:01:15.000Z', otherTrials: [],
        receivedKbPerMin: 210, sentKbPerMin: 40, switchMs: 5000, switchFloorMs: 1000, switchCapped: false,
        switchListRefreshes: ['2026-12-02T01:00:10.000Z'], sendMs: 3000, sendFloorMs: 800, sendCapped: false,
        switchDuringRefreshMs: 11000, switchDuringRefreshCapped: false,
        receivedByEndpoint: { statusPolls: 1200, fullList: 90000 },
        statusPoll: {
          perMinute: 27, answered200: 20, answered304: 3, noWireStatus: 0, bytes200: 5700, bytes304: null,
          changedBodies: 1, unchangedBodies: 18, changedFields: { has_pending_trigger: 2 },
          changedRows: { has_pending_trigger: 1 },
        },
      },
      {
        startedAt: '2026-12-02T01:01:15.000Z', finishedAt: '2026-12-02T01:02:30.000Z', otherTrials: [],
        receivedKbPerMin: 209, sentKbPerMin: 41, switchMs: 5100, switchFloorMs: 1000, switchCapped: false,
        switchListRefreshes: [], sendMs: 3050, sendFloorMs: 800, sendCapped: false,
        switchDuringRefreshMs: 11500, switchDuringRefreshCapped: false,
        receivedByEndpoint: { statusPolls: 1201, fullList: 90001 },
        statusPoll: {
          perMinute: 27, answered200: 20, answered304: 3, noWireStatus: 0, bytes200: 5700, bytes304: null,
          changedBodies: 1, unchangedBodies: 18, changedFields: { has_pending_trigger: 2 },
          changedRows: { has_pending_trigger: 1 },
        },
      },
    ],
    held: [
      {
        startedAt: '2026-12-02T01:01:01.431Z', finishedAt: '2026-12-02T01:01:01.431Z', otherTrials: [],
        restoreToRenderedMs: 2000, lastFloorMs: 1000, shownMs: 1000, socketMs: 500, catchupMs: 1500,
        failedRequests: [],
      },
    ],
  },
  units: [],
  view: { rows: 124, rawRowMedianBytes: 3260 },
  statusChurn: { windowMs: 75000, turnFlipsPerWindow: 14, triggerFlipsPerWindow: 51 },
};

test("a normal run's side lines are byte-identical with origin/main's, the calibration line aside", () => {
  assert.equal(formatSide(deriveSide(pinSide)), [
    'side before  commit abcd1234  chrome 150',
    '| metric | median | p90 | raw median | at cap | target | verdict |',
    '|---|---|---|---|---|---|---|',
    '| background.received background, received (KB/min) | 209.0 | 210.0 | - | - | <= 75.0 | FAIL |',
    '| background.sent background, sent (KB/min) | 40.0 | 41.0 | - | - | <= 75.0 | PASS |',
    '| switch switch during background, over floor (ms) | 4.00 s | 4.10 s | 5.00 s | 0 of 2 | <= 1.00 s | FAIL ' +
      '|',
    '| send send during background, over floor (ms) | 2.20 s | 2.25 s | 3.00 s | 0 of 2 | <= 500 ms | FAIL |',
    '| held-blackout held blackout, restore to last switch, over floor (ms) | 1.00 s | 1.00 s | 2.00 s | - | <= ' +
      '2.00 s | PASS |',
    'view: 124 rows, raw median row 3260 B (live view: 124 rows, 3260 B)',
    'status churn per 75 s window: a held turn starts and is cancelled 14 times (11.2 a minute, broadcast), and ' +
      'a delayed trigger appears and is cancelled 51 times (40.8 a minute, silent)',
    'background received by endpoint, KB/min (median): statusPolls 1200.0, fullList 90000.0',
    'background status poll, visible tab (median): 27.0 per min, 20 answered 200 (share 0.87, live 0.72), 3 ' +
      'answered 304, 0 with no wire status; received per answer 5700 B on a 200 and - on a 304; of the 200s, 1 ' +
      'moved a row, 18 repeated the state and undefined answered a row set the tab held no state for; polls per ' +
      'changed field: has_pending_trigger 2; per changed row: has_pending_trigger 1',
    'background switch raw, overlapping a sidebar list refresh: 5.00 s',
    'background switch raw, between sidebar list refreshes: 5.10 s',
    'held repetition 1 (harness abc1234 tree def5678, 2026-12-02T01:01:01.431Z to 2026-12-02T01:01:01.431Z), ' +
      'other trials: none: timed',
    'held recovery (harness abc1234 tree def5678), ms from the restore (median): last switch shown 1.00 s, ' +
      'socket 500 ms, caught up 2.00 s',
    'held recoveries (harness abc1234 tree def5678), ms from the restore (per repetition): 1 2.00 s (shown 1.00 ' +
      's, caught up 1.50 s)',
    'background repetition 1 (2026-12-02T01:00:00.000Z to 2026-12-02T01:01:15.000Z), other trials: none',
    'background repetition 2 (2026-12-02T01:01:15.000Z to 2026-12-02T01:02:30.000Z), other trials: none',
    'live readback: received 206 KB/min; background received median 209.0 KB/min (gap 3.0 KB/min)',
  ].join('\n'));
});

// Two repetitions whose records hold different keys: a key that a repetition does not hold counts as 0 for it. The
// median of two values is the lower one, so each key the other repetition lacks has the cell 0.
test('a background key that one repetition does not hold counts as 0 for it, and the report renders the union', () => {
  const background = [
    { ...pinSide.reps.background[0], receivedByEndpoint: { statusPolls: 1200, fullList: 90000 } },
    { ...pinSide.reps.background[1], receivedByEndpoint: { statusPolls: 1201, rows: 3000 } },
  ];
  const lines = formatSide(deriveSide({ ...pinSide, reps: { ...pinSide.reps, background } })).split('\n');
  assert.ok(
    lines.includes('background received by endpoint, KB/min (median): statusPolls 1200.0, fullList 0.0, rows 0.0'),
    lines.join('\n'),
  );
});

test('the harness class total is listed on its own line, and a run with no harness key lists none', () => {
  const harnessKeys = { 'harness GET /{id}/{id}': 25, 'harness GET /api/{id}': 15 };
  const background = pinSide.reps.background.map((rep) => ({
    ...rep, receivedByEndpoint: { statusPolls: 1200, ...harnessKeys },
  }));
  const withHarness = formatSide(deriveSide({ ...pinSide, reps: { ...pinSide.reps, background } })).split('\n');
  assert.ok(withHarness.includes('background harness class, KB/min (median): 40.0'), withHarness.join('\n'));
  const withoutHarness = formatSide(deriveSide(pinSide)).split('\n');
  assert.ok(!withoutHarness.some((line) => line.includes('harness class')), withoutHarness.join('\n'));
});

// One side with one long-stream row, summarized from one repetition: `socketBytes` over the reply's 8,192 text bytes.
// The row names `definition`; an undefined name is a row written before the name existed.
function longStreamSide(name, definition, socketBytes) {
  const metric = METRICS.find((candidate) => candidate.id === 'long-stream');
  const row = summarize([{ socketBytes, replyTextBytes: 8192 }], metric);
  return {
    side: name,
    commit: 'test',
    chrome: { version: 'test' },
    metrics: { 'long-stream': { ...row, definition } },
    units: [],
  };
}

test('the long-stream row names the definition its text count is made under, and no other row names one', () => {
  const longStream = METRICS.find((metric) => metric.id === 'long-stream');
  const switchMetric = METRICS.find((metric) => metric.id === 'switch');
  const row = summarize([{ socketBytes: 9000, replyTextBytes: 8192 }], longStream);
  assert.equal(row.definition, TURN_END_NOTICE_TEXT_COUNTS_AS_CONTENT);
  assert.equal('definition' in summarize([{ switchMs: 500, switchFloorMs: 400 }], switchMetric), false);
});

test('a long-stream row written by a measured side names the bench commit that counted it', () => {
  const side = deriveSide({
    status: 'measured',
    harnessCommit: 'abc1234',
    reps: { stream: [{ socketBytes: 9000, replyTextBytes: 8192 }] },
  });
  assert.equal(side.metrics['long-stream'].harnessCommit, 'abc1234');
  assert.equal(side.metrics['long-stream'].definition, TURN_END_NOTICE_TEXT_COUNTS_AS_CONTENT);
});

test('unnamed long-stream rows compare with each other, and not with a named row', () => {
  const found = regressions(longStreamSide('before', undefined, 9000), longStreamSide('after', undefined, 12000));
  assert.deepEqual(found.map((metric) => metric.id), ['long-stream']);
  const named = longStreamSide('after', TURN_END_NOTICE_TEXT_COUNTS_AS_CONTENT, 9000);
  assert.throws(
    () => regressions(longStreamSide('before', undefined, 9000), named),
    /the before row names no definition and the after row names definition "turn-end-notice-text/,
  );
});

test('a row under the old definition name is refused against a row under the turn-end definition', () => {
  assert.throws(
    () => regressions(
      longStreamSide('before', 'notice-counts-as-content', 9000),
      longStreamSide('after', TURN_END_NOTICE_TEXT_COUNTS_AS_CONTENT, 12000),
    ),
    /the before row names definition "notice-counts-as-content" and the after row names definition/,
  );
});

test('the cross-side CLI refuses a long-stream comparison between different definitions with a non-zero exit', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-report-'));
  const report = new URL('./report.mjs', import.meta.url).pathname;
  try {
    const beforePath = path.join(dir, 'before.json');
    const afterPath = path.join(dir, 'after.json');
    fs.writeFileSync(beforePath, JSON.stringify(longStreamSide('before', undefined, 9000)));
    fs.writeFileSync(afterPath, JSON.stringify(longStreamSide('after', TURN_END_NOTICE_TEXT_COUNTS_AS_CONTENT, 9000)));
    const run = spawnSync(process.execPath, [report, beforePath, afterPath], { encoding: 'utf8' });
    assert.notEqual(run.status, 0);
    assert.match(run.stderr, /the report refuses to compare rows of different definitions/);
    assert.doesNotMatch(run.stdout, /regressions:/);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
