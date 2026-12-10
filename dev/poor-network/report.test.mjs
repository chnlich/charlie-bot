// Tests of the report's side tables, probe flags and cross-side verdict.

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { BACKGROUND_ROWS_DEFINITION } from './background-definition.mjs';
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

// The background rows of one repetition, as backgroundRows gives them, for a 75 s window.
function rowsOf({ installKb, transfers, fromMs, toMs, received, sent, preReceived }) {
  return {
    definition: BACKGROUND_ROWS_DEFINITION,
    install: { kbByTab: { 'service worker': installKb }, totalKb: installKb, transfers, spanMs: { fromMs, toMs } },
    steady: { startMs: 40000, minutes: 0.58, receivedKbPerMin: received, sentKbPerMin: sent },
    preInstall: { endMs: 40000, minutes: 0.67, receivedKbPerMin: preReceived },
  };
}

// The rows the seed home declares for the pinned side: a count other than the live view's, so the pin shows the declared
// count and not a constant of the report.
const HOME_ROWS = 288;

// The pin of one side's report, byte for byte: every line the report prints for the side's own scenarios, apart from
// the calibration line and the JSON `calibration` field, which the report does not pin. The background lines are the
// rows of the install-split-r1 definition.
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
        switchMs: 5000, switchFloorMs: 1000, switchCapped: false,
        switchListRefreshes: ['2026-12-02T01:00:10.000Z'], sendMs: 3000, sendFloorMs: 800, sendCapped: false,
        switchDuringRefreshMs: 11000, switchDuringRefreshCapped: false,
        backgroundRows: rowsOf({
          installKb: 1.2, transfers: 2, fromMs: 300, toMs: 1400, received: 210, sent: 40, preReceived: 150,
        }),
        statusPoll: {
          perMinute: 27, answered200: 20, answered304: 3, noWireStatus: 0, bytes200: 5700, bytes304: null,
          changedBodies: 1, unchangedBodies: 18, changedFields: { has_pending_trigger: 2 },
          changedRows: { has_pending_trigger: 1 },
        },
      },
      {
        startedAt: '2026-12-02T01:01:15.000Z', finishedAt: '2026-12-02T01:02:30.000Z', otherTrials: [],
        switchMs: 5100, switchFloorMs: 1000, switchCapped: false,
        switchListRefreshes: [], sendMs: 3050, sendFloorMs: 800, sendCapped: false,
        switchDuringRefreshMs: 11500, switchDuringRefreshCapped: false,
        backgroundRows: rowsOf({
          installKb: 1.3, transfers: 2, fromMs: 310, toMs: 1500, received: 209, sent: 41, preReceived: 151,
        }),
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
  view: { rows: HOME_ROWS, declaredRows: HOME_ROWS, rawRowMedianBytes: 3260, live: { rawRowMedianBytes: 3260 } },
  statusChurn: { windowMs: 75000, turnFlipsPerWindow: 14, triggerFlipsPerWindow: 51 },
};

test("a side's lines are pinned byte for byte, the calibration line aside", () => {
  assert.equal(formatSide(deriveSide(pinSide)), [
    'side before  commit abcd1234  chrome 150',
    'background rows: definition install-split-r1; a row of another definition is not compared with these',
    '| metric | median | p90 | raw median | at cap | target | verdict |',
    '|---|---|---|---|---|---|---|',
    '| background.install background, install bytes per page load, all streams (KB) | 1.2 | 1.3 | - | - | - | - |',
    '| background.steady.received background after the last install on the window clock, received (KB/min) | 209.0 | ' +
      '210.0 | - | - | <= 75.0 | FAIL |',
    '| background.steady.sent background after the last install on the window clock, sent (KB/min) | 40.0 | 41.0 | ' +
      '- | - | <= 75.0 | PASS |',
    '| background.pre-install background before the last install ends on the window clock, non-install, received ' +
      '(KB/min) | 150.0 | 151.0 | - | - | - | - |',
    '| switch switch during background, over floor (ms) | 4.00 s | 4.10 s | 5.00 s | 0 of 2 | <= 1.00 s | FAIL ' +
      '|',
    '| send send during background, over floor (ms) | 2.20 s | 2.25 s | 3.00 s | 0 of 2 | <= 500 ms | FAIL |',
    '| held-blackout held blackout, restore to last switch, over floor (ms) | 1.00 s | 1.00 s | 2.00 s | - | <= ' +
      '2.00 s | PASS |',
    `view: ${HOME_ROWS} rows (the seed home declares ${HOME_ROWS}), raw median row 3260 B (live view: 3260 B)`,
    'status churn per 75 s window: a held turn starts and is cancelled 14 times (11.2 a minute, broadcast), and ' +
      'a delayed trigger appears and is cancelled 51 times (40.8 a minute, silent)',
    'background (a) install bytes per page load, definition install-split-r1, KB (median): service worker 1.2; total ' +
      '1.2; 2 transfers; span 300 ms to 1400 ms on the page-load clock',
    'background (a) install bytes per page load, definition install-split-r1, per repetition: 1 1.2 KB (service ' +
      'worker 1.2; 2 transfers; span 300 ms to 1400 ms on the page-load clock), 2 1.3 KB (service worker 1.3; 2 ' +
      'transfers; span 310 ms to 1500 ms on the page-load clock)',
    'background (b) after the last install on the window clock, definition install-split-r1, KB/min (median): ' +
      'received 209.0 KB/min over 0.58 min, sent 40.0 KB/min over 0.58 min',
    'background (b) after the last install on the window clock, definition install-split-r1, per repetition: ' +
      '1 received 210.0 KB/min over 0.58 min, sent 40.0 KB/min over 0.58 min, 2 received 209.0 KB/min over 0.58 min, ' +
      'sent 41.0 KB/min over 0.58 min',
    'background (c) before the last install ends on the window clock, non-install, definition install-split-r1, ' +
      'KB/min (median): received 150.0 KB/min over 0.67 min',
    'background (c) before the last install ends on the window clock, non-install, definition install-split-r1, ' +
      'per repetition: 1 received 150.0 KB/min over 0.67 min, 2 received 151.0 KB/min over 0.67 min',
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
    'live readback: received 206 KB/min; background after the last install on the window clock, received median ' +
      '209.0 KB/min (gap 3.0 KB/min)',
  ].join('\n'));
});

// The three background rows print per repetition, and each row names the definition. The whole-window endpoint row and
// its harness line are gone: no line of the side names them.
test('the background rows print per repetition, each naming the definition, and the whole-window row is gone', () => {
  const lines = formatSide(deriveSide(pinSide)).split('\n');
  const definition = BACKGROUND_ROWS_DEFINITION;
  assert.ok(
    lines.includes(`background (a) install bytes per page load, definition ${definition}, per repetition: ` +
      '1 1.2 KB (service worker 1.2; 2 transfers; span 300 ms to 1400 ms on the page-load clock), ' +
      '2 1.3 KB (service worker 1.3; 2 transfers; span 310 ms to 1500 ms on the page-load clock)'),
    lines.join('\n'),
  );
  assert.ok(
    lines.includes(`background (b) after the last install on the window clock, definition ${definition}, ` +
      'per repetition: 1 received 210.0 KB/min over 0.58 min, sent 40.0 KB/min over 0.58 min, ' +
      '2 received 209.0 KB/min over 0.58 min, sent 41.0 KB/min over 0.58 min'),
    lines.join('\n'),
  );
  assert.ok(
    lines.includes(`background (c) before the last install ends on the window clock, non-install, ` +
      `definition ${definition}, per repetition: 1 received 150.0 KB/min over 0.67 min, ` +
      '2 received 151.0 KB/min over 0.67 min'),
    lines.join('\n'),
  );
  assert.ok(lines.includes(
    `background rows: definition ${definition}; a row of another definition is not compared with these`,
  ));
  const oldRow = /received by endpoint|harness class|background, received|background, sent/;
  assert.ok(!lines.some((line) => oldRow.test(line)), lines.join('\n'));
});

// A repetition written before the rows existed holds none: the side prints no row line for it and does not fail.
test('a repetition without background rows prints no row line, and its side has no rows header', () => {
  const unmeasured = { ...pinSide.reps.background[0], backgroundRows: undefined };
  const lines = formatSide(deriveSide({ ...pinSide, reps: { ...pinSide.reps, background: [unmeasured] } })).split('\n');
  assert.ok(!lines.some((line) => line.includes('definition')), lines.join('\n'));
});

test('only the steady received and sent rows carry a target, at 75 KB/min', () => {
  const targetOf = (id) => METRICS.find((metric) => metric.id === id)?.target;
  assert.equal(targetOf('background.steady.received'), 75);
  assert.equal(targetOf('background.steady.sent'), 75);
  assert.equal(targetOf('background.install'), null);
  assert.equal(targetOf('background.pre-install'), null);
});

// A row of an earlier definition is refused against a row of this one, as every named definition is. A side with no
// rows of its own has nothing to compare.
test('a row of an earlier definition is refused against a row of this definition', () => {
  // deriveSide fills its side in place, so the earlier side is a copy.
  const before = deriveSide(structuredClone(pinSide));
  before.metrics['background.steady.received'] = {
    ...before.metrics['background.steady.received'], definition: 'install-split-r0',
  };
  const after = deriveSide(pinSide);
  assert.throws(
    () => regressions(before, after),
    /background\.steady\.received.*refuses to compare rows of different definitions/,
  );
  const unrun = { startedAt: 'x', finishedAt: 'y' };
  const noRows = deriveSide({ ...pinSide, reps: { ...pinSide.reps, background: [unrun] } });
  assert.deepEqual(regressions(noRows, after), [], 'a side with no rows has nothing to compare');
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
