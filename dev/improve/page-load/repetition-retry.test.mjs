// The repetition loop of a page-load row (repetition-retry.mjs) and the three row kinds it measures (page-rows.mjs),
// run with the real clock check on fixture NetLogs. A refused session writes the fixture's NetLog, and its DevTools
// times move by SHIFT_MS, so its clock offset lies far beyond the tolerance. No browser runs.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { gateError } from './devtools-netlog-correlation.mjs';
import { verifyClockOffsets } from './pageloads.mjs';
import { measureKinds } from './page-rows.mjs';
import { discardFieldsOf, measureRepetitions } from './repetition-retry.mjs';

const FIXTURES = fileURLToPath(new URL('./fixtures/clock/', import.meta.url));
const SHIFT_MS = 10;
const HOST = { loadavg_1m: 0.5, other_trial_serve_running: false };
const SAMPLES = { cold: 3, warmUp: 1, warm: 1, repeat: 2 };
const URL_OF_LOADS = 'https://localhost:8443/?session=session-1';

const clockRefusal = (refusals) => gateError('clock refused', { kind: 'clock', href: 'h', toleranceMs: 2, refusals });

async function inTempDir(body) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'repetition-retry-test-'));
  try {
    return await body(dir);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

test('a clock refusal discards its repetition, and the loop measures that repetition again', async () => {
  const measured = [];
  const { repetitions, discarded } = await measureRepetitions({
    count: 3,
    bound: 3,
    measure: async (repetition, attempt) => {
      measured.push([repetition, attempt]);
      return { file: `netlog-${repetition}-${attempt}.json` };
    },
    check: (run) => {
      if (run.file === 'netlog-1-0.json') throw clockRefusal([{ navigation: 0, offset_ms: 2.04 }]);
    },
  });
  assert.deepEqual(repetitions.map((run) => run.file), ['netlog-0-0.json', 'netlog-1-1.json', 'netlog-2-0.json']);
  assert.deepEqual(discarded, [{ netlog: 'netlog-1-0.json', refusals: [{ navigation: 0, offset_ms: 2.04 }] }]);
  assert.deepEqual(measured, [[0, 0], [1, 0], [1, 1], [2, 0]]);
});

test('a row stops at its bound: the refusal past the bound ends it with the check\'s own error', async () => {
  const refusal = clockRefusal([{ navigation: 0, offset_ms: 3.44 }]);
  let measures = 0;
  await assert.rejects(measureRepetitions({
    count: 2,
    bound: 2,
    measure: async (repetition, attempt) => {
      measures += 1;
      return { file: `netlog-${repetition}-${attempt}.json` };
    },
    check: () => {
      throw refusal;
    },
  }), (error) => error === refusal);
  assert.equal(measures, 3, 'two discards, each measured once more, then the refusal past the bound');
});

test('a bound of zero ends the row at the first clock refusal, as the row did before the loop', async () => {
  const refusal = clockRefusal([{ navigation: 0, offset_ms: 2.5 }]);
  let measures = 0;
  await assert.rejects(measureRepetitions({
    count: 2,
    bound: 0,
    measure: async (repetition, attempt) => {
      measures += 1;
      return { file: `netlog-${repetition}-${attempt}.json` };
    },
    check: () => {
      throw refusal;
    },
  }), (error) => error === refusal);
  assert.equal(measures, 1);
});

test('a count refusal and every other error end the row at once, without a second measurement', async () => {
  const countGate = gateError('the netlog has 2 navigations', { kind: 'count', href: 'h' });
  const plain = new Error('a navigation failed to settle');
  for (const [failure, where] of [[countGate, 'check'], [plain, 'measure']]) {
    let measures = 0;
    await assert.rejects(measureRepetitions({
      count: 2,
      bound: 5,
      measure: async (repetition, attempt) => {
        measures += 1;
        if (where === 'measure') throw failure;
        return { file: `netlog-${repetition}-${attempt}.json` };
      },
      check: () => {
        if (where === 'check') throw failure;
      },
    }), (error) => error === failure);
    assert.equal(measures, 1, `a refusal from ${where} is not measured again`);
  }
});

test('discardFieldsOf gives the count alone when nothing was discarded, and the refused offsets when it was', () => {
  assert.equal(discardFieldsOf('cold_discarded', []), 'cold_discarded=0');
  const discarded = [
    { netlog: 'a.json', refusals: [{ navigation: 0, offset_ms: 2.04 }] },
    { netlog: 'b.json', refusals: [{ navigation: 0, offset_ms: 3.44 }, { navigation: 1, offset_ms: 2.5 }] },
  ];
  assert.equal(discardFieldsOf('repeat_discarded', discarded),
    'repeat_discarded=2 repeat_discarded_offsets_ms=2.040;3.440,2.500');
});

// The fixture's counting, as the driver builds it for a page whose document is the fixture's.
const countingOf = (fixture) => ({
  origin: fixture.origin, documentPath: fixture.documentPath, counted: [], background: [],
});

// A DevTools trace whose request times move by `ms`, so the clock offset of its navigation moves by -ms.
function shiftedTrace(trace, ms) {
  return {
    ...trace,
    requests: trace.requests.map((request) => ({
      ...request, startMs: request.startMs + ms, endMs: request.endMs + ms,
    })),
  };
}

// A session of one fixture: it writes the fixture's NetLog to the file it is given, and it returns the fixture's
// navigations, each with its host, as the driver's session does. `shiftsOf(name)` names the navigations whose DevTools
// times move in the session file `name`; `navigations` replaces the fixture's list, to test a count refusal.
function sessionOf(fixture, { shiftsOf = () => [], navigations = fixture.navigations, calls }) {
  return async (file) => {
    const name = path.basename(file);
    calls.push(name);
    fs.writeFileSync(file, JSON.stringify(fixture.netlog));
    const shifts = shiftsOf(name);
    return navigations.map((trace, index) => ({
      ...(shifts.includes(index) ? shiftedTrace(trace, SHIFT_MS) : trace), host: HOST,
    }));
  };
}

// The clock check of one run, as the driver runs it: it writes into `deltaRows`, which these tests do not read.
const checkOf = (fixture, dir) => (run) => verifyClockOffsets([run], {
  label: 'lab', page: 'chat', outDir: dir, counting: countingOf(fixture), deltaRows: [],
});

const rowsOf = (fixture, dir, kinds, session) => measureKinds({
  kinds, samples: SAMPLES, label: 'lab', page: 'chat', outDir: dir, url: URL_OF_LOADS, expected: [], session,
  check: checkOf(fixture, dir),
});

const ONE_NAVIGATION = JSON.parse(fs.readFileSync(`${FIXTURES}repeat-7-nav1.json`, 'utf8'));
const TWO_NAVIGATIONS = JSON.parse(fs.readFileSync(`${FIXTURES}repeat-5.json`, 'utf8'));

test('a cold row discards its refused session and measures that sample again', () => inTempDir(async (dir) => {
  const calls = [];
  const session = sessionOf(ONE_NAVIGATION, {
    shiftsOf: (name) => (name === 'netlog-lab-chat-cold-0.json' ? [0] : []), calls,
  });
  const rows = await rowsOf(ONE_NAVIGATION, dir, ['cold'], session);
  assert.equal(rows.cold.repetitions.length, SAMPLES.cold);
  assert.deepEqual(calls, [
    'netlog-lab-chat-cold-0.json', 'netlog-lab-chat-cold-0-retry1.json',
    'netlog-lab-chat-cold-1.json', 'netlog-lab-chat-cold-2.json',
  ]);
  assert.equal(rows.cold.discarded.length, 1);
  assert.equal(rows.cold.discarded[0].netlog, 'netlog-lab-chat-cold-0.json');
  assert.deepEqual(rows.cold.discarded[0].refusals.map((refusal) => refusal.navigation), [0]);
  assert.ok(Math.abs(rows.cold.discarded[0].refusals[0].offset_ms) > 2, 'the refused offset lies beyond 2 ms');
  assert.ok(
    fs.existsSync(path.join(dir, 'gate-dump-lab-chat-cold-0-nav0-clock.json')),
    'the refused session keeps its dump',
  );
  assert.ok(fs.existsSync(path.join(dir, 'netlog-lab-chat-cold-0.json')), 'the refused session keeps its NetLog');
}));

test('a warm row discards its whole session when one warm load is refused', () => inTempDir(async (dir) => {
  const calls = [];
  const session = sessionOf(TWO_NAVIGATIONS, {
    shiftsOf: (name) => (name === 'netlog-lab-chat-warm-0.json' ? [1] : []), calls,
  });
  const rows = await rowsOf(TWO_NAVIGATIONS, dir, ['warm'], session);
  assert.deepEqual(calls, ['netlog-lab-chat-warm-0.json', 'netlog-lab-chat-warm-0-retry1.json']);
  assert.equal(rows.warm.repetitions.length, 1, 'the warm row is one session');
  assert.deepEqual(rows.warm.repetitions[0].loads, [SAMPLES.warmUp], 'its loads are the measured ones');
  assert.deepEqual(rows.warm.discarded.map((entry) => entry.refusals.map((refusal) => refusal.navigation)), [[1]]);
  assert.ok(fs.existsSync(path.join(dir, 'gate-dump-lab-chat-warm-0-nav1-clock.json')));
}));

test('a repeat row discards both loads when its unmeasured load is refused', () => inTempDir(async (dir) => {
  const calls = [];
  const session = sessionOf(TWO_NAVIGATIONS, {
    shiftsOf: (name) => (name === 'netlog-lab-chat-repeat-0.json' ? [0] : []), calls,
  });
  const rows = await rowsOf(TWO_NAVIGATIONS, dir, ['repeat'], session);
  assert.equal(rows.repeat.repetitions.length, SAMPLES.repeat);
  assert.deepEqual(calls, [
    'netlog-lab-chat-repeat-0.json', 'netlog-lab-chat-repeat-0-retry1.json', 'netlog-lab-chat-repeat-1.json',
  ]);
  assert.deepEqual(rows.repeat.discarded.map((entry) => entry.netlog), ['netlog-lab-chat-repeat-0.json']);
  assert.deepEqual(rows.repeat.discarded[0].refusals.map((refusal) => refusal.navigation), [0]);
  assert.deepEqual(rows.repeat.repetitions.map((run) => run.loads), [[1], [1]]);
}));

test('a row whose clock refuses every attempt stops at its bound', () => inTempDir(async (dir) => {
  const calls = [];
  const session = sessionOf(ONE_NAVIGATION, { shiftsOf: () => [0], calls });
  await assert.rejects(rowsOf(ONE_NAVIGATION, dir, ['cold'], session), (error) => error.gate?.kind === 'clock');
  assert.equal(calls.length, SAMPLES.cold + 1, 'the bound allows as many discards as the row has samples, then stops');
}));

test('a count refusal ends the row at once, without another measurement', () => inTempDir(async (dir) => {
  const calls = [];
  const session = sessionOf(TWO_NAVIGATIONS, { navigations: TWO_NAVIGATIONS.navigations.slice(0, 1), calls });
  await assert.rejects(rowsOf(TWO_NAVIGATIONS, dir, ['repeat'], session), (error) => error.gate?.kind === 'count');
  assert.equal(calls.length, 1);
}));
