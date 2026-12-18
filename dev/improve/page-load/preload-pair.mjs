// The navigation-preload legs of one repeat-visit row: a preload-on leg and a preload-off leg, measured in one run
// under the same kit, tree, binary, profile procedure and rep count. The product's service worker enables navigation
// preload when it activates. The preload-on leg keeps that setting, and the preload-off leg turns it off from the
// page, before the measured navigation of each rep. The served product code is the same in both legs.
//
// Each rep of each leg records: whether the service worker's shell was stored in Cache Storage at the start of the
// measured navigation; the time the wait for the stored shell took, outside the measured navigation (shell-wait.mjs);
// the time from the prime navigation's settle to the measured navigation's start, which includes the wait; the
// navigation preload state the page read; the count of navigation-preload requests in the measured navigation's
// NetLog; the document's status and body bytes as the NetLog recorded them; whether the status and the bytes reconcile;
// and the
// cache listing of the rep's profile (cache-listing.mjs).
//
// The checks refuse the run, and no reading is written for it, when a leg's preload state or its navigation-preload
// requests disagree with the leg: the on leg must read preload on and send a navigation-preload request, and the off
// leg must read preload off and send none. A rep that does not reconcile is kept with its raw record, and the row
// gives no value. A leg whose rep has no shell in Cache Storage at navigation start also withholds the row, because a
// repeat visit's reading means a visit that answers from that shell.
import { listProfileCache, shellEntriesOf } from './cache-listing.mjs';
import { MODE } from './navigation-records.mjs';
import { discardFieldsOf, measureRepetitions } from './repetition-retry.mjs';
import { waitForStoredShell } from './shell-wait.mjs';
import { median } from './statistics.mjs';

export const PRELOAD_LEGS = Object.freeze(['on', 'off']);

const SHELL_CACHE_PREFIX = 'last-state-shell-';

// Reads the page's navigation-preload state after the leg's own setting. The off leg disables it first.
const PRELOAD_STATE_SCRIPT = (disable) => `(async () => {
  const registration = await navigator.serviceWorker.ready;
  if (${disable}) await registration.navigationPreload.disable();
  return (await registration.navigationPreload.getState()).enabled;
})()`;

// True when a Cache Storage cache of the service worker holds the origin's shell.
const SHELL_STORED_SCRIPT = `(async () => {
  const shell = new URL('/shell', location.origin).href;
  for (const name of await caches.keys()) {
    if (name.startsWith(${JSON.stringify(SHELL_CACHE_PREFIX)}) && await (await caches.open(name)).match(shell)) {
      return true;
    }
  }
  return false;
})()`;

// Sets the leg's navigation-preload state on the page, and resolves to the state that the page then reads. The off leg
// turns preload off; the on leg leaves the product's setting alone. A state that disagrees with the leg refuses the
// run.
export async function armPreloadLeg(page, leg) {
  const disable = leg === 'off';
  const enabled = await page.evaluate(PRELOAD_STATE_SCRIPT(disable));
  if (enabled !== !disable) {
    throw new Error(`the preload-${leg} leg reads navigation preload ${enabled ? 'on' : 'off'} before its measured `
      + 'navigation');
  }
  return enabled;
}

export function shellStoredIn(page) {
  return page.evaluate(SHELL_STORED_SCRIPT);
}

// Reconciles a document's status with its body bytes. A main-frame 304 hands cached HTML to the navigation and has no
// network body, so it must carry zero bytes. A 200 may be a service worker's answer with no network body, so its bytes
// are not checked. Any other status, or a document with no status, does not reconcile.
export function reconcileDocument({ status, bytes }) {
  if (status !== 200 && status !== 304) {
    return { reconciled: false, reason: `document status ${status}, not 200 or 304` };
  }
  if (status === 304 && bytes !== 0) {
    return { reconciled: false, reason: `status 304 with ${bytes} document bytes` };
  }
  return { reconciled: true, reason: null };
}

// The record of one rep: the visit's page reads, the NetLog's document, and the rep's cache listing. It refuses the run
// when the NetLog's navigation-preload count disagrees with the leg.
export function repRecordOf({ leg, rep, detail, visit, listing }) {
  const { netlog, sample, document, preloadLegs } = detail;
  if (leg === 'on' && preloadLegs === 0) {
    throw new Error(`the preload-on leg's measured navigation in ${netlog} sent no navigation-preload request`);
  }
  if (leg === 'off' && preloadLegs !== 0) {
    throw new Error(`the preload-off leg's measured navigation in ${netlog} sent ${preloadLegs} `
      + 'navigation-preload request(s)');
  }
  const reconciliation = reconcileDocument(document);
  return {
    leg,
    rep,
    netlog,
    shell_stored: visit.shellStored,
    shell_wait_ms: visit.shellWaitMs,
    prime_to_repeat_ms: visit.primeToRepeatMs,
    preload_enabled: visit.preloadEnabled,
    preload_legs: preloadLegs,
    document_status: document.status,
    document_bytes: document.bytes,
    served_without_request: document.servedWithoutRequest,
    reconciled: reconciliation.reconciled,
    reconcile_reason: reconciliation.reason,
    interval_ms: sample.interval_ms,
    bytes: sample.bytes,
    cache: listing,
  };
}

// One leg's result: its reps, the reps the clock check discarded, and the leg's value when no rep is withheld. A
// withheld leg names each rep's reason.
export function legOf(leg, records, discarded) {
  const withheld = [];
  for (const record of records) {
    if (!record.reconciled) {
      withheld.push(`rep ${record.rep} is unreconciled (${record.reconcile_reason}); its raw record is kept`);
    } else if (!record.shell_stored) {
      withheld.push(`rep ${record.rep} had no service-worker shell in Cache Storage at navigation start`);
    }
  }
  const value = withheld.length === 0
    ? { interval_ms: median(records.map((record) => record.interval_ms)), bytes: median(records.map((r) => r.bytes)) }
    : null;
  return { leg, reps: records, value, withheld, discarded };
}

// The row's legs with the row's value withheld when any leg gives none: a row value is the pair's, so a withheld rep in
// one leg leaves no value for the other leg either. The other leg keeps its reps and names why it has no value.
export function withholdRow(legs) {
  if (PRELOAD_LEGS.every((leg) => legs[leg].value !== null)) return legs;
  const withheld = {};
  for (const leg of PRELOAD_LEGS) {
    const own = legs[leg];
    withheld[leg] = own.value === null
      ? own
      : { ...own, value: null, withheld: ['the other leg withholds the row'] };
  }
  return withheld;
}

// Measures both legs of one repeat row. `session(file, drive, afterShutdown)` runs one Chrome session and resolves to
// drive's result; drive receives navigate and the tab's page. `fileOf(legLabel, rep, attempt)` names each attempt's
// NetLog file. `check(legLabel, run)` runs the clock check of one attempt's run, and a clock refusal discards that rep
// and measures it again (repetition-retry.mjs), up to samples.repeat discards per leg. `readLeg(legLabel, runs)` reads
// the accepted runs' samples and returns one detail per run, in order: { netlog, sample, document, preloadLegs }.
// Returns { on, off }, each a legOf result after withholdRow. A refusal that ends the leg throws.
export async function measurePreloadLegs({
  label, page: pageName, samples, url, expected, fileOf, session, check, readLeg,
}) {
  const legs = {};
  for (const leg of PRELOAD_LEGS) {
    const legLabel = `${label}-preload-${leg}`;
    const { repetitions: visits, discarded } = await measureRepetitions({
      count: samples.repeat,
      bound: samples.repeat,
      check: (run) => check(legLabel, run),
      measure: async (rep, attempt) => {
        const file = fileOf(legLabel, rep, attempt);
        let listing = null;
        const drive = async (navigate, tab) => {
          const unmeasured = await navigate(url, expected, MODE.repeatPrime);
          const primedAt = Date.now();
          const shellWaitMs = await waitForStoredShell(tab, `${legLabel} rep ${rep}`);
          const shellStored = await shellStoredIn(tab);
          const preloadEnabled = await armPreloadLeg(tab, leg);
          const repeatStartedAt = Date.now();
          const measured = await navigate(url, expected, MODE.repeat);
          return {
            traces: [unmeasured, measured],
            shellStored,
            shellWaitMs,
            preloadEnabled,
            primeToRepeatMs: repeatStartedAt - primedAt,
          };
        };
        const visit = await session(file, drive, (profileDir) => {
          listing = listProfileCache(profileDir);
        });
        return {
          kind: 'repeat', file, traces: visit.traces, loads: [1], countServiceWorkerNavigations: leg === 'off',
          visit, listing,
        };
      },
    });
    const details = readLeg(legLabel, visits);
    const records = visits.map(({ visit, listing }, rep) => repRecordOf({
      leg, rep, detail: details[rep], visit, listing,
    }));
    legs[leg] = legOf(leg, records, discarded);
  }
  return { page: pageName, ...withholdRow(legs) };
}

const flag = (value) => (value ? 1 : 0);

// The output lines of a measured pair: one PRELOAD_REP line per rep, its PRELOAD_CACHE line, then each leg's
// PRELOAD_LEG line, which names its value or the reason it gives none.
export function preloadLinesOf(label, pair) {
  const lines = [];
  for (const leg of PRELOAD_LEGS) {
    const result = pair[leg];
    for (const record of result.reps) {
      lines.push(`PRELOAD_REP ${label} ${pair.page} leg=${leg} rep=${record.rep} `
        + `shell_stored=${flag(record.shell_stored)} shell_wait_ms=${record.shell_wait_ms} `
        + `prime_to_repeat_ms=${record.prime_to_repeat_ms} `
        + `preload_enabled=${flag(record.preload_enabled)} preload_legs=${record.preload_legs} `
        + `status=${record.document_status} document_bytes=${record.document_bytes} `
        + `served_without_request=${flag(record.served_without_request)} `
        + `reconciled=${flag(record.reconciled)} interval_ms=${record.interval_ms} bytes=${record.bytes} `
        + `netlog=${record.netlog}`);
      const byRoot = {};
      for (const entry of record.cache.entries) byRoot[entry.root] = (byRoot[entry.root] ?? 0) + 1;
      const rootCounts = Object.entries(byRoot).map(([root, count]) => `${root}:${count}`).join(',');
      const shellKeys = shellEntriesOf(record.cache).map((entry) => entry.key).join(',');
      lines.push(`PRELOAD_CACHE ${label} ${pair.page} leg=${leg} rep=${record.rep} entries=${rootCounts} `
        + `index_files=${record.cache.indexFiles} shell_keys=${shellKeys || 'none'}`);
    }
    const discards = discardFieldsOf('discarded', result.discarded);
    if (result.value === null) {
      lines.push(`PRELOAD_LEG ${label} ${pair.page} leg=${leg} ${discards} value=withheld `
        + `reasons=${result.withheld.join(' | ')}`);
    } else {
      lines.push(`PRELOAD_LEG ${label} ${pair.page} leg=${leg} ${discards} reps=${result.reps.length} `
        + `median_interval_ms=${result.value.interval_ms} median_bytes=${result.value.bytes}`);
    }
  }
  return lines;
}
