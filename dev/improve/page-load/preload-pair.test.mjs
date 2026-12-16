// Tests of preload-pair.mjs: the leg's navigation-preload setting on the page, the document's reconciliation, the rep
// record's refusals, and a leg's value. Each check has a case that fails when the check is removed. The pages and the
// NetLog details are fakes, so no browser starts.
//   node --test dev/improve/page-load/preload-pair.test.mjs

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { gateError } from './devtools-netlog-correlation.mjs';
import {
  armPreloadLeg, legOf, measurePreloadLegs, reconcileDocument, repRecordOf, withholdRow,
} from './preload-pair.mjs';

// A page whose navigation-preload state reads `enabled`, whatever the leg's script sets.
function pageReading(enabled) {
  return { evaluate: async () => enabled };
}

const EMPTY_LISTING = { entries: [], indexFiles: 0 };
const VISIT = { shellStored: true, primeToRepeatMs: 1500, preloadEnabled: true };

// The NetLog detail of one measured navigation: the sample, the document as the NetLog recorded it, and the count of
// navigation-preload legs that the navigation sent.
function detailOf({ preloadLegs = 1, status = 200, bytes = 1200 } = {}) {
  return {
    netlog: 'repeat-0.netlog',
    sample: { interval_ms: 320, bytes: 1200 },
    document: { status, bytes },
    preloadLegs,
  };
}

test('the off leg turns navigation preload off before its measured navigation, and reads it off', async () => {
  assert.equal(await armPreloadLeg(pageReading(false), 'off'), false);
});

test('an off leg whose page still reads navigation preload on is refused before its navigation', async () => {
  await assert.rejects(armPreloadLeg(pageReading(true), 'off'), /the preload-off leg reads navigation preload on/);
});

test('an on leg whose page reads navigation preload off is refused before its navigation', async () => {
  await assert.rejects(armPreloadLeg(pageReading(false), 'on'), /the preload-on leg reads navigation preload off/);
});

test('a main-frame 304 with body bytes does not reconcile, and the reason names the bytes', () => {
  // The 2026-12-11 probe: status 304 with 418,028 document bytes.
  assert.deepEqual(reconcileDocument({ status: 304, bytes: 418028 }), {
    reconciled: false, reason: 'status 304 with 418028 document bytes',
  });
});

test('a 304 with no body bytes and a 200 reconcile, and any other status does not', () => {
  assert.equal(reconcileDocument({ status: 304, bytes: 0 }).reconciled, true);
  assert.equal(reconcileDocument({ status: 200, bytes: 1200 }).reconciled, true);
  assert.equal(reconcileDocument({ status: 204, bytes: 0 }).reconciled, false);
  assert.equal(reconcileDocument({ status: null, bytes: 0 }).reconciled, false);
});

test('a preload-on rep whose measured navigation sent no navigation-preload request is refused', () => {
  assert.throws(() => repRecordOf({
    leg: 'on', rep: 0, detail: detailOf({ preloadLegs: 0 }), visit: VISIT, listing: EMPTY_LISTING,
  }), /the preload-on leg's measured navigation in repeat-0\.netlog sent no navigation-preload request/);
});

test('a preload-off rep whose measured navigation sent a navigation-preload request is refused', () => {
  assert.throws(() => repRecordOf({
    leg: 'off', rep: 0, detail: detailOf({ preloadLegs: 1 }), visit: VISIT, listing: EMPTY_LISTING,
  }), /the preload-off leg's measured navigation in repeat-0\.netlog sent 1 navigation-preload request\(s\)/);
});

test('a rep record keeps the raw document of a 304 with body bytes, unreconciled', () => {
  const record = repRecordOf({
    leg: 'on',
    rep: 2,
    detail: detailOf({ status: 304, bytes: 418028 }),
    visit: VISIT,
    listing: EMPTY_LISTING,
  });
  assert.equal(record.document_status, 304);
  assert.equal(record.document_bytes, 418028);
  assert.equal(record.reconciled, false);
  assert.equal(record.shell_stored, true);
  assert.equal(record.prime_to_repeat_ms, 1500);
});

test('a leg with an unreconciled rep gives no value, and names the rep and its reason', () => {
  const unreconciled = detailOf({ status: 304, bytes: 418028 });
  const records = [
    repRecordOf({ leg: 'on', rep: 0, detail: detailOf(), visit: VISIT, listing: EMPTY_LISTING }),
    repRecordOf({ leg: 'on', rep: 1, detail: unreconciled, visit: VISIT, listing: EMPTY_LISTING }),
  ];
  const leg = legOf('on', records, []);
  assert.equal(leg.value, null);
  assert.equal(leg.withheld.length, 1);
  assert.match(leg.withheld[0], /rep 1 is unreconciled \(status 304 with 418028 document bytes\)/);
  assert.equal(leg.reps.length, 2, 'the leg keeps every rep record');
});

test('an unreconciled rep in one leg withholds the other leg\'s value too, so the row gives none', () => {
  const on = legOf('on', [repRecordOf({
    leg: 'on', rep: 0, detail: detailOf(), visit: VISIT, listing: EMPTY_LISTING,
  })], []);
  const off = legOf('off', [repRecordOf({
    leg: 'off',
    rep: 0,
    detail: detailOf({ preloadLegs: 0, status: 304, bytes: 418028 }),
    visit: VISIT,
    listing: EMPTY_LISTING,
  })], []);
  assert.notEqual(on.value, null, 'the on leg alone has a value');
  const row = withholdRow({ on, off });
  assert.equal(row.on.value, null);
  assert.equal(row.off.value, null);
  assert.deepEqual(row.on.withheld, ['the other leg withholds the row']);
  assert.match(row.off.withheld[0], /rep 0 is unreconciled \(status 304 with 418028 document bytes\)/);
  assert.equal(row.on.reps.length, 1, 'the other leg keeps its rep record');
});

test('measurePreloadLegs withholds the on leg\'s value when the off leg has an unreconciled rep', async () => {
  let leg = 'on';
  // The page carries no shell, so its shell wait is null.
  const page = {
    evaluate: async (script) => (script.includes('getState') ? leg === 'on' : !script.includes('outerHTML')),
  };
  const row = await measurePreloadLegs({
    label: 'row',
    page: 'chat',
    samples: { repeat: 1 },
    url: 'http://127.0.0.1/',
    expected: ['/'],
    fileOf: (legLabel) => {
      leg = legLabel.endsWith('-off') ? 'off' : 'on';
      return `${legLabel}.netlog`;
    },
    session: async (file, drive) => drive(async () => ({}), page),
    check: () => {},
    readLeg: (legLabel) => [legLabel.endsWith('-off')
      ? detailOf({ preloadLegs: 0, status: 304, bytes: 418028 })
      : detailOf()],
  });
  assert.equal(row.on.value, null);
  assert.equal(row.off.value, null);
  assert.deepEqual(row.on.withheld, ['the other leg withholds the row']);
  assert.match(row.off.withheld[0], /rep 0 is unreconciled/);
});

test('the off leg\'s runs carry the service-worker count flag, and the on leg\'s runs do not', async () => {
  let leg = 'on';
  // The page carries no shell, so its shell wait is null.
  const page = {
    evaluate: async (script) => (script.includes('getState') ? leg === 'on' : !script.includes('outerHTML')),
  };
  const runsByLeg = {};
  await measurePreloadLegs({
    label: 'row',
    page: 'chat',
    samples: { repeat: 1 },
    url: 'http://127.0.0.1/',
    expected: ['/'],
    fileOf: (legLabel) => {
      leg = legLabel.endsWith('-off') ? 'off' : 'on';
      return `${legLabel}.netlog`;
    },
    session: async (file, drive) => drive(async () => ({}), page),
    check: () => {},
    readLeg: (legLabel, runs) => {
      runsByLeg[legLabel.endsWith('-off') ? 'off' : 'on'] = runs;
      return [legLabel.endsWith('-off')
        ? detailOf({ preloadLegs: 0, status: 304, bytes: 418028 })
        : detailOf()];
    },
  });
  assert.deepEqual(runsByLeg.off.map((run) => run.countServiceWorkerNavigations), [true]);
  assert.deepEqual(runsByLeg.on.map((run) => run.countServiceWorkerNavigations), [false]);
});

test('a preload leg discards a rep that its clock check refuses, and measures that rep again', async () => {
  let leg = 'on';
  const measured = [];
  // The page carries no shell, so its shell wait is null.
  const page = {
    evaluate: async (script) => (script.includes('getState') ? leg === 'on' : !script.includes('outerHTML')),
  };
  const row = await measurePreloadLegs({
    label: 'row',
    page: 'chat',
    samples: { repeat: 2 },
    url: 'http://127.0.0.1/',
    expected: ['/'],
    fileOf: (legLabel, rep, attempt) => {
      leg = legLabel.endsWith('-off') ? 'off' : 'on';
      measured.push(`${legLabel}-${rep}-${attempt}`);
      return `${legLabel}-${rep}-${attempt}.netlog`;
    },
    session: async (file, drive) => drive(async () => ({}), page),
    check: (legLabel, run) => {
      if (run.file === 'row-preload-on-0-0.netlog') {
        throw gateError('the clock refused', {
          kind: 'clock', href: 'h', toleranceMs: 2, refusals: [{ navigation: 1, offset_ms: 2.5 }],
        });
      }
    },
    readLeg: (legLabel, runs) => runs.map(() => (legLabel.endsWith('-off')
      ? detailOf({ preloadLegs: 0 })
      : detailOf())),
  });
  assert.deepEqual(measured, [
    'row-preload-on-0-0', 'row-preload-on-0-1', 'row-preload-on-1-0',
    'row-preload-off-0-0', 'row-preload-off-1-0',
  ]);
  assert.equal(row.on.reps.length, 2, 'the on leg keeps its full sample count');
  assert.deepEqual(row.on.discarded.map((entry) => entry.netlog), ['row-preload-on-0-0.netlog']);
  assert.deepEqual(row.on.discarded[0].refusals, [{ navigation: 1, offset_ms: 2.5 }]);
  assert.equal(row.off.reps.length, 2);
  assert.deepEqual(row.off.discarded, []);
});

test('a rep record marks a navigation that the service worker served without a document request', () => {
  const detail = {
    ...detailOf({ preloadLegs: 0 }),
    document: { status: 200, bytes: 0, servedWithoutRequest: true },
  };
  const record = repRecordOf({ leg: 'off', rep: 0, detail, visit: VISIT, listing: EMPTY_LISTING });
  assert.equal(record.served_without_request, true);
  assert.equal(record.document_bytes, 0);
  assert.equal(record.reconciled, true);
});

test('a leg whose rep had no shell in Cache Storage at navigation start gives no value', () => {
  const records = [repRecordOf({
    leg: 'off',
    rep: 0,
    detail: detailOf({ preloadLegs: 0 }),
    visit: { ...VISIT, shellStored: false },
    listing: EMPTY_LISTING,
  })];
  const leg = legOf('off', records, []);
  assert.equal(leg.value, null);
  assert.match(leg.withheld[0], /rep 0 had no service-worker shell in Cache Storage at navigation start/);
});

test('a leg whose every rep reconciles and holds its shell gives the medians of its intervals and bytes', () => {
  const records = [0, 1, 2].map((rep) => repRecordOf({
    leg: 'off',
    rep,
    detail: { ...detailOf({ preloadLegs: 0 }), sample: { interval_ms: 300 + rep * 10, bytes: 1000 + rep } },
    visit: VISIT,
    listing: EMPTY_LISTING,
  }));
  assert.deepEqual(legOf('off', records, []).value, { interval_ms: 310, bytes: 1001 });
});

test('prime_to_repeat_ms starts at the prime navigation\'s settle, so it covers the shell wait', async () => {
  // The shell reports its warm 100 ms after the test starts, so the rep's wait is real and the prime settles before it.
  const reportAt = Date.now() + 100;
  let leg = 'on';
  const page = {
    evaluate: async (script) => {
      if (script.includes('outerHTML')) return true;
      if (script.includes('__warmReport')) return Date.now() >= reportAt ? { stored: true } : null;
      if (script.includes('__filesStored')) return { stored: true };
      return script.includes('getState') ? leg === 'on' : true;
    },
  };
  const row = await measurePreloadLegs({
    label: 'row',
    page: 'chat',
    samples: { repeat: 1 },
    url: 'http://127.0.0.1/',
    expected: ['/'],
    fileOf: (legLabel) => {
      leg = legLabel.endsWith('-off') ? 'off' : 'on';
      return `${legLabel}.netlog`;
    },
    session: async (file, drive) => drive(async () => ({}), page),
    check: () => {},
    readLeg: (legLabel) => [legLabel.endsWith('-off')
      ? detailOf({ preloadLegs: 0 })
      : detailOf()],
  });
  const [rep] = row.on.reps;
  assert.ok(rep.shell_wait_ms > 0, `the shell wait is ${rep.shell_wait_ms} ms`);
  assert.ok(
    rep.prime_to_repeat_ms >= rep.shell_wait_ms,
    `prime_to_repeat_ms ${rep.prime_to_repeat_ms} omits the shell wait ${rep.shell_wait_ms}`,
  );
});
