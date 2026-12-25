// Slow-link page loads of the chat page, the events viewer and the home page, measured in Chromium.
//
//   IMPROVE_KIT_REVISION=<40-hex commit id> CHARLIEBOT_SERVE_URL=<serve url> \
//     CHARLIEBOT_SERVE_AUTH_HEADER='Authorization: Bearer <key>' POOR_NETWORK_CHROME=<chrome> \
//     node pageloads.mjs [--code-block-transient] [--preload-pair] [--only-row NAME] <label> <out dir>
//
// --only-row NAME measures one row: one page's sample kind, named page-kind (chat-repeat, events-cold, home-warm, ...).
// Only that page's captured requests load, only that kind's samples are taken, and the PAGELOAD line and the JSON hold
// that kind alone. An unknown NAME exits 1 and lists the rows. Without the flag every page and kind is measured.
// --code-block-transient adds each load's code-block record to its sample as `code_block_transient` in the JSON, read
// by code-block-transient.mjs. Each load's page clock also goes to the output directory when its navigation ends,
// before the load's check (page-clock-record.mjs). Without the flag no observer is added and the output is unchanged.
// --preload-pair measures a repeat row (--only-row NAME with a repeat kind) as two legs in this one run: a
// preload-on leg and a preload-off leg, each of the row's repeat reps, with the navigation preload off on the harness
// side for the off leg (preload-pair.mjs). Each rep's record and each cache listing go to the JSON and to PRELOAD_REP
// and PRELOAD_CACHE lines; a row that gives no value exits 1 after the records are written. A match refusal of the
// pair writes preload-refused-<label>-<page>.json instead: each finished rep of each leg that ran, marked refused, with
// the refused leg, rep and refusal text, and no row value (keepingFinishedReps). Without the flag the output is
// unchanged. The switches come in either order, before the label and the out dir; an unknown flag, or an argument
// after the out dir, exits 2.
//
// Each load runs in a Chrome behind the bench's link (browser-load.mjs): the shaping proxy at the bench's LINK profile,
// the TLS front, and the serve. Chrome writes a network log for each session, and netlog-page-load-interval.mjs reads
// each load's page-load interval from it; that module's header states the definition. The same method runs on both
// sides, and each side reads its own netlog.
//
// The sample kinds, each a median over its samples:
//   cold    each sample is a new Chrome session: a new profile, so no cache and no open connection; one load;
//   warm    one session, with warm-up loads and then warm loads in the same browser context;
//   repeat  each sample is a new session with one unmeasured load, which stores the responses, then a wait until the
//           page shell of the running release is stored (shell-wait.mjs; `shell_wait_ms` records it, outside the
//           measured load), and then one measured load that reuses them. Repeat rows measured before this wait are
//           not comparable with rows measured after it.
// The idle voice prefetch is a page's request for the voice module's static files after its load event. It stays in the
// page's load but not in the interval; each cold sample reports its bytes and time as background cost.
//
// <out dir> holds the requests-<label>-<page>.json files that capture-requests.mjs wrote on this side. The driver
// writes netlog-<label>-<page>-<kind>-<n>.json for each session, chrome-<label>.log, pageloads-<label>.json and
// matching-deltas-<label>.json, and prints one PAGELOAD line per page and one CLOCK line per netlog. A navigation
// count, clock or request-start refusal first writes a gate-dump file there, named by gate-evidence.mjs. A clock
// refusal discards its repetition and measures it again from its start state, up to as many discards per row as the
// row has samples (repetition-retry.mjs). A discarded attempt's netlog and dump stay in the out dir, named with its
// attempt number. Each row's discards and their offsets are in its PAGELOAD or PRELOAD_LEG fields and in the JSON. The
// matching-deltas file holds each navigation's clock (its median offset, its pair count, the offset it used and the
// pooled pair count), its DevTools requests and DevTools-NetLog pairs (pair-record.mjs), each counted request's match,
// and one row for each DevTools request of another loader. The offset used is the navigation's own median, or the
// netlog's pooled median when the navigation has fewer than MIN_CLOCK_PAIRS pairs. Each row carries `kit_revision`,
// the caller's IMPROVE_KIT_REVISION. A run whose value is missing or is not a 40-character lowercase hex commit id
// refuses before it reads a capture or starts a browser.
// Each versioned static path of a fetch list carries the asset token that the serve names on its /static answers, and
// the capture's own token is replaced by it. The list is checked before the page's first navigation (asset-token.mjs).
// Each navigation the driver starts leaves one line in navigation-attempts.jsonl in the out dir, written once its
// outcome is decided (navigation-records.mjs). The line holds the run (the index of its Chrome session in the page, a
// retry included), the session's netlog file (its name carries the label, the page and the row), the navigation's index
// in the session, its mode (cold, warm-up, warm, repeat-prime or repeat), its start time in UTC, its outcome (ok,
// settle-timeout, clock-gate-failure or other-error), and whether its load event had fired when it ended. Each settle
// timeout also leaves one line in pending-at-timeout.jsonl: the same run, netlog and navigation, and `pending`, one
// entry for each expected entry the wait still held, with its kind (static-module, status, voice or other), its path
// without the query, and its request state (not-requested, requested-not-finished or finished-not-matched). Neither
// file holds a header, a body, a cookie, a token or a query string.
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { chromeBinary } from '../../poor-network/chrome.mjs';
import { checkExpectedTokens, servedAssetTokenOf, servedItemsOf } from './asset-token.mjs';
import { recordSession, startLink } from './browser-load.mjs';
import { assertChatBlocksShown, withCodeBlockTransient } from './code-block-transient.mjs';
import {
  clockOffsetsOf, DEVTOOLS_CLOCK_TOLERANCE_MS, gateError, MIN_CLOCK_PAIRS, PAIRING_TOLERANCE_MS,
} from './devtools-netlog-correlation.mjs';
import { clockRowOf, writeGateDump, writeMatchingDeltas } from './gate-evidence.mjs';
import {
  ATTEMPTS_FILE, appendRecord, applyCheckOutcomes, attemptRecordOf, outcomeOfError, PENDING_FILE, pendingRecordOf,
  VOICE_PREFETCH_PREFIX,
} from './navigation-records.mjs';
import { excludedLoaderRowsOf } from './pair-record.mjs';
import { readHostState } from './host-state.mjs';
import { readLoadFromNetlog, requestsOf } from './netlog-page-load-interval.mjs';
import { keepPageClockThenCheck } from './page-clock-record.mjs';
import { NEWEST_MESSAGE_SOURCE, paintInterval, paintRows } from './newest-message.mjs';
import { measureKinds, netlogPath } from './page-rows.mjs';
import { measurePreloadLegs, preloadLinesOf } from './preload-pair.mjs';
import { discardFieldsOf } from './repetition-retry.mjs';
import { withShellWait } from './shell-wait.mjs';
import { median, sortedCopy } from './statistics.mjs';

const PAGES = ['chat', 'events', 'home'];
const SAMPLES = Object.freeze({ cold: 10, warmUp: 5, warm: 10, repeat: 10 });
const KINDS = ['cold', 'warm', 'repeat'];
// The rows that --only-row names: each page's sample kinds, as page-kind.
const ROW_NAMES = PAGES.flatMap((page) => KINDS.map((kind) => `${page}-${kind}`));
const KIT_REVISION = /^[0-9a-f]{40}$/;
const round3 = (value) => Math.round(value * 1000) / 1000;

function requiredEnv(env, name) {
  const value = env[name];
  if (value === undefined || value === '') throw new Error(`${name} must be set`);
  return value;
}

// The round's kit revision, which every row carries. Nothing has a default: a missing or malformed value throws.
export function kitRevisionOf(env) {
  const value = requiredEnv(env, 'IMPROVE_KIT_REVISION');
  if (!KIT_REVISION.test(value)) {
    throw new Error(`IMPROVE_KIT_REVISION must be 40 lowercase hex characters, got ${JSON.stringify(value)}`);
  }
  return value;
}

// The header of one run's output: the label, the kit revision, and the link and load model that every row shares.
export function resultsHeader(label, env) {
  return {
    label,
    kit_revision: kitRevisionOf(env),
    link: 'poor-network shaping proxy (dev/poor-network/proxy.mjs, LINK profile) in front of the TLS front '
      + '(dev/poor-network/front.mjs), one Chrome session per sample',
    load_model: 'browser netlog page-load interval (dev/improve/perf.md, M3); cold: a new Chrome session, 10 loads; '
      + 'warm: one session, 5 warm-up and 10 loads; repeat: a new session with one unmeasured and one measured '
      + 'load, 10 loads',
  };
}

// The serve's target for the TLS front, and the access key that the Authorization header carries.
export function serveFromEnv(env) {
  const url = new URL(requiredEnv(env, 'CHARLIEBOT_SERVE_URL'));
  if (url.port === '') throw new Error(`CHARLIEBOT_SERVE_URL needs a port, got ${url.href}`);
  const authHeader = requiredEnv(env, 'CHARLIEBOT_SERVE_AUTH_HEADER');
  const match = /^Authorization:\s*Bearer\s+(\S+)\s*$/i.exec(authHeader);
  if (match === null) {
    throw new Error('CHARLIEBOT_SERVE_AUTH_HEADER must be "Authorization: Bearer <key>"');
  }
  return { target: { host: url.hostname, port: Number(url.port) }, accessKey: match[1] };
}

// Q1, Q2 and Q3 by the inclusive method: quartile i sits at position (n-1)*i/4 of the sorted values, linearly
// interpolated between the two values on either side of that position.
export function quartiles(values) {
  if (values.length < 2) throw new Error(`quartiles need at least two values, got ${values.length}`);
  const sorted = sortedCopy(values);
  const last = sorted.length - 1;
  return [1, 2, 3].map((quarter) => {
    const scaled = quarter * last;
    const low = Math.floor(scaled / 4);
    const weight = scaled - 4 * low;
    return (sorted[low] * (4 - weight) + sorted[low + 1] * weight) / 4;
  });
}

// One series' statistics, each rounded to three decimals: the median, the quartiles, the IQR and the extremes. A single
// value has no quartiles, so its IQR is null.
export function summarize(values) {
  const [q1, , q3] = values.length >= 2 ? quartiles(values) : [null, null, null];
  return {
    n: values.length,
    median: round3(median(values)),
    q1: q1 === null ? null : round3(q1),
    q3: q3 === null ? null : round3(q3),
    iqr: q1 === null ? null : round3(q3 - q1),
    min: round3(Math.min(...values)),
    max: round3(Math.max(...values)),
  };
}

// A row's summary: its accepted reps, and the repetitions the clock check discarded (repetition-retry.mjs).
function seriesSummary(reps, discarded) {
  return {
    interval_ms: summarize(reps.map((rep) => rep.interval_ms)),
    document_ms: summarize(reps.map((rep) => rep.document_ms)),
    bytes: summarize(reps.map((rep) => rep.bytes)),
    reps,
    discarded,
  };
}

// A page's fetch list: the capture's requests in the order the browser asked for them. A capture with no requests is
// refused, because the run has no document to load.
export function fetchListFromCapture(capture) {
  const requests = capture?.requests;
  if (!Array.isArray(requests) || requests.length === 0) {
    throw new Error('the capture has no requests: the page has no fetch list');
  }
  return requests.map((request) => {
    if (typeof request.path !== 'string' || typeof request.type !== 'string') {
      throw new Error(`a capture request has no path and type: ${JSON.stringify(request)}`);
    }
    return { path: request.path, type: request.type };
  });
}

// The counted paths and the idle voice prefetch's paths of a fetch list. The voice prefetch stays out of the count.
export function countedAndBackground(items) {
  const isVoice = (item) => item.path.startsWith(VOICE_PREFETCH_PREFIX);
  return {
    counted: items.filter((item) => !isVoice(item)).map((item) => item.path),
    background: items.filter(isVoice).map((item) => item.path),
  };
}

// The number of requests in a capture: the length of its request list. perf-side.sh prints it for each page.
export function requestCount(capture) {
  if (!Array.isArray(capture?.requests)) throw new Error('the capture has no request list');
  return capture.requests.length;
}

// The page and sample kind that a row name holds. A name that is not a row throws, and the error lists the rows.
export function rowOf(name) {
  if (!ROW_NAMES.includes(name)) {
    throw new Error(`--only-row ${name} is not a row; the rows are: ${ROW_NAMES.join(' ')}`);
  }
  const [page, kind] = name.split('-');
  return { page, kind };
}

// The PAGELOAD line of one page: the fields of each kind it measured, then the voice prefetch when it has cold samples.
export function pageLoadLine(label, page, fetches, measured) {
  const fields = [`PAGELOAD ${label} ${page} fetches=${fetches}`];
  if (measured.cold !== undefined) {
    const { cold } = measured;
    fields.push(`cold_median_ms=${cold.interval_ms.median} cold_iqr_ms=${cold.interval_ms.iqr} `
      + `cold_doc_median_ms=${cold.document_ms.median} cold_bytes=${cold.bytes.median} `
      + discardFieldsOf('cold_discarded', cold.discarded));
  }
  if (measured.warm !== undefined) {
    const { warm } = measured;
    fields.push(`warm_median_ms=${warm.interval_ms.median} warm_iqr_ms=${warm.interval_ms.iqr} `
      + `warm_bytes=${warm.bytes.median} ${discardFieldsOf('warm_discarded', warm.discarded)}`);
  }
  if (measured.repeat !== undefined) {
    const { repeat } = measured;
    fields.push(`repeat_median_ms=${repeat.interval_ms.median} repeat_iqr_ms=${repeat.interval_ms.iqr} `
      + `repeat_bytes=${repeat.bytes.median} ${discardFieldsOf('repeat_discarded', repeat.discarded)}`);
  }
  if (measured.voice_prefetch !== undefined) {
    const { voice_prefetch: voice } = measured;
    fields.push(`voice_bytes=${voice.bytes.median} voice_ms=${voice.ms.median}`);
  }
  return fields.join(' ');
}

// The page-load sample and the matching of each counted request, read from one netlog file. The sample carries the
// load's excluded requests, each with its source id and reason. A clock or request-start refusal writes its dump before
// it is rethrown. A refusal names the file, whose name carries the class and the session, and the reader names the
// navigation.
function sampleOf({ netlog, file, load, kind, traces, counting, evidence, countServiceWorkerNavigations }) {
  try {
    const { sample, matches, excluded, document, preloadLegs } = readLoadFromNetlog(netlog, {
      ...counting, load, devtoolsNavigations: traces, clockToleranceMs: DEVTOOLS_CLOCK_TOLERANCE_MS,
      countServiceWorkerNavigations,
    });
    return { sample: { ...sample, netlog: path.basename(file), excluded }, matches, document, preloadLegs };
  } catch (error) {
    if (error.gate !== undefined) {
      writeGateDump({
        ...evidence,
        kind,
        file: path.basename(file),
        netlog,
        traces,
        origin: counting.origin,
        documentPath: counting.documentPath,
        countServiceWorkerNavigations,
        navigation: error.gate.kind === 'clock' ? error.gate.navigation : load,
        gate: error.gate,
        message: error.message,
      });
    }
    throw new Error(`${path.basename(file)}: ${error.message}`, { cause: error });
  }
}

function readNetlog(file) {
  return JSON.parse(fs.readFileSync(file, 'utf8'));
}

// A navigation's own median as the log prints it, or 'none' when the navigation has no own pair.
function ownMedianOf(clock) {
  return clock.ownOffsetMs === null ? 'none' : clock.ownOffsetMs.toFixed(3);
}

// The clock gate of one navigation: the message that refuses it, or null when it passes. A navigation with
// MIN_CLOCK_PAIRS pairs of its own passes when its own median is within the tolerance. A navigation with fewer takes
// the pooled offset of its netlog file, and it passes only when the pooled pair count is at least MIN_CLOCK_PAIRS, the
// pooled offset is within the tolerance, and each of its own pairs lies within PAIRING_TOLERANCE_MS of the pooled
// offset. The refusal names each failing condition with its numbers, after the navigation's own pair count.
function clockRefusalOf(clock, where, base) {
  if (clock.pairCount >= MIN_CLOCK_PAIRS) {
    if (Math.abs(clock.offsetMs) > DEVTOOLS_CLOCK_TOLERANCE_MS) {
      return `${where}: median ${clock.ownOffsetMs.toFixed(3)} ms over ${clock.pairCount} pairs, beyond `
        + `${DEVTOOLS_CLOCK_TOLERANCE_MS} ms`;
    }
    return null;
  }
  const failures = [];
  if (clock.pooledPairCount < MIN_CLOCK_PAIRS) {
    failures.push(`the pooled offset of ${base} rests on ${clock.pooledPairCount} pairs, fewer than `
      + `${MIN_CLOCK_PAIRS}`);
  }
  if (Math.abs(clock.pooledOffsetMs) > DEVTOOLS_CLOCK_TOLERANCE_MS) {
    failures.push(`the pooled median ${clock.pooledOffsetMs.toFixed(3)} ms over ${clock.pooledPairCount} pairs `
      + `is beyond ${DEVTOOLS_CLOCK_TOLERANCE_MS} ms`);
  }
  for (const pair of clock.pairs) {
    const deviationMs = pair.rawMs - clock.offsetMs;
    if (Math.abs(deviationMs) > PAIRING_TOLERANCE_MS) {
      failures.push(`its pair ${pair.href} ${pair.method} has a raw delta of ${pair.rawMs.toFixed(3)} ms, `
        + `${Math.abs(deviationMs).toFixed(3)} ms from the pooled offset ${clock.offsetMs.toFixed(3)} ms, beyond `
        + `${PAIRING_TOLERANCE_MS} ms`);
    }
  }
  if (failures.length === 0) return null;
  return `${where} has ${clock.pairCount} pairs, fewer than ${MIN_CLOCK_PAIRS}, so it takes the pooled offset: `
    + failures.join('; ');
}

// The clock check of every navigation of the runs. A navigation's own median is the median of its raw start deltas, and
// its gate is clockRefusalOf: a navigation with fewer than MIN_CLOCK_PAIRS pairs takes its netlog's pooled offset. A
// refusal names the navigation and the condition it failed, and it writes that navigation's gate dump as it is found.
// A run whose netlog and DevTools navigation counts differ writes its count dump. Each navigation adds its load row and
// its excluded-loader rows to `deltaRows` before the check decides, so a refused run keeps the clocks it measured. A
// run that cannot be read is named in the stop message and writes no dump: it is not a gate refusal.
// The error the check throws says what stops the run. A count refusal, or an unreadable run, is a gate error of kind
// count or a plain error, and the row stops. Only clock refusals make a gate error of kind clock, whose `refusals` list
// each refused navigation with its offset. The repetition loop discards and measures again only those
// (repetition-retry.mjs).
export function verifyClockOffsets(runs, { label, page, outDir, counting, deltaRows }) {
  const documentHref = new URL(counting.documentPath, counting.origin).href;
  const observed = [];
  const failures = [];
  const refusals = [];
  let countGate = null;
  let unreadable = false;
  for (const { kind, file, traces, countServiceWorkerNavigations } of runs) {
    const base = path.basename(file);
    let netlog;
    let requests;
    let clocks;
    try {
      netlog = readNetlog(file);
      requests = requestsOf(netlog);
      clocks = clockOffsetsOf(requests, {
        origin: counting.origin,
        documentPath: counting.documentPath,
        devtoolsNavigations: traces,
        countServiceWorkerNavigations,
      });
    } catch (error) {
      // The navigation count is the one gate that clockOffsetsOf refuses: its dump names both navigation lists.
      if (error.gate !== undefined) {
        writeGateDump({
          outDir,
          label,
          page,
          kind,
          file: base,
          netlog,
          traces,
          origin: counting.origin,
          documentPath: counting.documentPath,
          countServiceWorkerNavigations,
          navigation: null,
          gate: error.gate,
          message: error.message,
        });
        countGate = error.gate;
      } else {
        unreadable = true;
      }
      failures.push(`${kind} ${base}: ${error.message}`);
      continue;
    }
    const medians = clocks.map((clock) => ownMedianOf(clock)).join(',');
    const pairCounts = clocks.map((clock) => clock.pairCount).join(',');
    console.log(`CLOCK ${base} median_ms=${medians} pair_counts=${pairCounts} `
      + `tolerance_ms=${DEVTOOLS_CLOCK_TOLERANCE_MS}`);
    for (const clock of clocks) {
      const trace = traces[clock.navigation];
      if (trace.paintEpochMs !== undefined) trace.paintMs = paintInterval(trace, clock);
      deltaRows.push(clockRowOf({ page, kind, file, clock, host: trace.host, netlog, requests, trace }));
      deltaRows.push(...excludedLoaderRowsOf({ page, kind, file, netlog, requests, clock, trace }));
      const where = `${kind} navigation ${clock.navigation} in ${base}`;
      observed.push(`${where}: median ${ownMedianOf(clock)} ms over ${clock.pairCount} pairs`);
      const failure = clockRefusalOf(clock, where, base);
      if (failure !== null) {
        failures.push(failure);
        refusals.push({ navigation: clock.navigation, offset_ms: round3(clock.offsetMs) });
        writeGateDump({
          outDir,
          label,
          page,
          kind,
          file: base,
          netlog,
          traces,
          origin: counting.origin,
          documentPath: counting.documentPath,
          countServiceWorkerNavigations,
          navigation: clock.navigation,
          gate: {
            kind: 'clock', navigation: clock.navigation, href: documentHref, toleranceMs: DEVTOOLS_CLOCK_TOLERANCE_MS,
          },
          message: failure,
        });
      }
    }
  }
  if (failures.length > 0) {
    const message = `the NetLog and DevTools clock check failed at tolerance ${DEVTOOLS_CLOCK_TOLERANCE_MS} ms: `
      + `${failures.join('; ')}. Observed clocks: ${observed.join('; ') || 'none'}`;
    if (countGate !== null) throw gateError(message, countGate);
    if (unreadable) throw new Error(message);
    throw gateError(message, {
      kind: 'clock', href: documentHref, toleranceMs: DEVTOOLS_CLOCK_TOLERANCE_MS, refusals,
    });
  }
}

// Reads one page's samples from its recorded runs, each { kind, file, traces, loads, countServiceWorkerNavigations },
// which have passed the clock check. The last is the preload-off leg's flag; a run without it refuses a count
// difference as before. A cold run and a repeat run read their one load, and a warm run reads its measured loads.
// Each read counted request adds its matching delta and its load's host state to `deltaRows`. The samples return by
// class. `onSample`, when given, receives each read load's { file, sample, document, preloadLegs } in run order, for
// the preload legs' per-rep records.
export function readPageSamples({ page, label, outDir, counting, runs, deltaRows, onSample = null }) {
  const evidence = { outDir, label, page };
  const byKind = { cold: [], warm: [], repeat: [] };
  for (const run of runs) {
    const netlog = readNetlog(run.file);
    for (const load of run.loads) {
      const { sample, matches, document, preloadLegs } = sampleOf({
        netlog, file: run.file, load, kind: run.kind, traces: run.traces, counting, evidence,
        countServiceWorkerNavigations: run.countServiceWorkerNavigations,
      });
      if (onSample !== null) onSample({ file: run.file, sample, document, preloadLegs });
      byKind[run.kind].push(withShellWait(withCodeBlockTransient(sample, run.traces[load]), run.traces[load]));
      const { host } = run.traces[load];
      for (const match of matches) {
        deltaRows.push({
          record: 'request',
          page,
          class: run.kind,
          netlog: path.basename(run.file),
          load,
          ...match,
          host_loadavg_1m: host.loadavg_1m,
          other_trial_serve_running: host.other_trial_serve_running,
        });
      }
    }
  }
  return byKind;
}

// The record of a match refusal: each finished rep of each leg that ran, and the refused leg, its rep and the refusal
// text. It is marked refused and has no row value, so no reader takes it as a finished row (window-report.mjs refuses
// it). `legsRead` holds each leg as readLeg read it, in order: { leg, runs, details }, where details holds the reps
// read so far. The refused leg is the last one, and its refused rep is the first one that was not read.
export function preloadRefusalRecordOf({ label, page, legsRead, error }) {
  const refused = legsRead[legsRead.length - 1];
  return {
    label,
    page,
    refused: true,
    refusal: { leg: refused.leg, rep: refused.details.length, message: error.message },
    reps: legsRead.flatMap(({ leg, runs, details }) => details.map((detail, rep) => ({
      leg,
      rep,
      shell_stored: runs[rep].visit.shellStored,
      prime_to_repeat_ms: runs[rep].visit.primeToRepeatMs,
      document_bytes: detail.document.bytes,
    }))),
  };
}

// Runs a pair's measurement. A match refusal writes its refusal record before the refusal is rethrown unchanged; a
// record that cannot be written is logged, and it does not replace the refusal. Any other error is rethrown as raised.
export async function keepingFinishedReps({ outDir, label, page, legsRead }, measure) {
  try {
    return await measure();
  } catch (error) {
    if (error.cause?.gate?.kind !== 'match') throw error;
    const record = preloadRefusalRecordOf({ label, page, legsRead, error });
    const file = path.join(outDir, `preload-refused-${label}-${page}.json`);
    try {
      fs.writeFileSync(file, `${JSON.stringify(record, null, 2)}\n`);
    } catch (writeError) {
      console.error(`pageloads.mjs: the refusal record ${path.basename(file)} was not written: ${writeError.message}`);
    }
    throw error;
  }
}

// Measures one page's samples of the kinds that `kinds` names. Each session's profile is fresh and removed after it.
// With `preloadPair` the one kind is the repeat kind, measured as the two navigation-preload legs (preload-pair.mjs).
async function measurePage({
  page, label, outDir, link, binary, accessKey, items, servedToken, samples, kinds, scratch, deltaRows,
  enableCodeBlockTransient, preloadPair,
}) {
  if (items[0].type !== 'Document') throw new Error(`the capture of ${page} does not start with its document`);
  // The counted paths and the expected paths both name the served token: a DevTools request of the page carries it.
  const served = servedItemsOf(items, servedToken);
  const { counted, background } = countedAndBackground(served);
  const counting = { origin: link.origin, documentPath: items[0].path, counted, background };
  const url = new URL(items[0].path, link.origin).href;
  const expected = checkExpectedTokens(served.map((item) => item.path), servedToken);
  // The navigation attempts of each session, by its NetLog file, until writeAttempts writes them.
  const attemptsByFile = new Map();
  let sessionsStarted = 0;
  // Writes a session's attempt records once their outcomes are decided. `checkError` is the session's clock check
  // error, or null when the check passed or when no check ran because the session ended with an error.
  const writeAttempts = (file, checkError) => {
    const attempts = attemptsByFile.get(file);
    attemptsByFile.delete(file);
    applyCheckOutcomes(attempts, checkError);
    for (const attempt of attempts) appendRecord(outDir, ATTEMPTS_FILE, attempt);
  };
  // Each navigation's trace carries the host state read when the navigation settled, for its matching-delta rows.
  // `drive` receives the tab's page as its second argument; `afterShutdown` reads the profile before it is removed.
  // Each navigation's mode comes from the drive that runs it (navigation-records.mjs).
  const measurePaint = page === 'chat' && !preloadPair && process.env.ENABLE_NEWEST_MESSAGE !== '0';
  const session = async (file, drive, afterShutdown = null) => {
    const profileDir = fs.mkdtempSync(path.join(scratch, 'profile-'));
    const run = sessionsStarted;
    sessionsStarted += 1;
    const netlog = path.basename(file);
    const attempts = [];
    attemptsByFile.set(file, attempts);
    try {
      return await recordSession({
        link, binary, accessKey, profileDir, logPath: path.join(outDir, `chrome-${label}.log`), netLogPath: file,
        enableCodeBlockTransient, afterShutdown,
      }, async (navigate, tab) => drive(async (url, expected, mode) => {
        const navigation = attempts.length;
        const startedAt = new Date().toISOString();
        const attemptOf = (outcome, loadFired) => attemptRecordOf({
          run, netlog, navigation, mode, startedAt, outcome, loadFired,
        });
        // A failed attempt is recorded with its outcome; a settle timeout also writes the entries it still waited for.
        const endAttempt = (error, loadFired) => {
          attempts.push(attemptOf(outcomeOfError(error), loadFired));
          if (error.settleTimeout === true) {
            appendRecord(outDir, PENDING_FILE, pendingRecordOf({
              run, netlog, navigation, entries: error.navigationEnd.entries,
            }));
          }
        };
        let trace;
        try {
          if (measurePaint && navigation === 0) {
            await tab.send('Page.addScriptToEvaluateOnNewDocument', { source: NEWEST_MESSAGE_SOURCE });
          }
          trace = await navigate(url, expected);
          if (measurePaint) trace.paintEpochMs = await tab.evaluate('globalThis.__readNewestMessage()');
        } catch (error) {
          endAttempt(error, error.navigationEnd?.loadFired ?? Boolean(trace));
          throw error;
        }
        // The page clock is kept before the check, so a refused check loses no value of the load.
        if (enableCodeBlockTransient) {
          try {
            keepPageClockThenCheck({
              outDir, netlogFile: file, navigation, trace,
              check: () => {
                if (page === 'chat') assertChatBlocksShown(trace, `${label} ${url}`);
              },
            });
          } catch (error) {
            // The navigation resolved, so its load event had fired before the check failed.
            endAttempt(error, true);
            throw error;
          }
        }
        attempts.push(attemptOf('ok', true));
        return { ...trace, host: readHostState() };
      }, tab));
    } catch (error) {
      writeAttempts(file, null);
      throw error;
    }
  };

  // The clock check of one repetition's run runs right after its session, outside every measured time. Its clock and
  // excluded-loader rows go to deltaRows whether the check passes or not. Its outcome decides the session's attempt
  // records.
  const clockCheckOf = (checkLabel) => (run) => {
    try {
      verifyClockOffsets([run], { label: checkLabel, page, outDir, counting, deltaRows });
    } catch (error) {
      writeAttempts(run.file, error);
      throw error;
    }
    writeAttempts(run.file, null);
  };
  if (preloadPair) {
    // Each leg as readLeg reads it, so that a match refusal can write the reps read before it (keepingFinishedReps).
    const legsRead = [];
    const pair = await keepingFinishedReps({ outDir, label, page, legsRead }, () => measurePreloadLegs({
      label,
      page,
      samples,
      url,
      expected,
      fileOf: (legLabel, rep, attempt) => netlogPath(outDir, legLabel, page, 'repeat', rep, attempt),
      session,
      check: (legLabel, run) => clockCheckOf(legLabel)(run),
      readLeg: (legLabel, legRuns) => {
        // The leg's name is the label's last part: `<label>-preload-on` or `<label>-preload-off`.
        const leg = { leg: legLabel.slice(legLabel.lastIndexOf('-') + 1), runs: legRuns, details: [] };
        legsRead.push(leg);
        readPageSamples({
          page, label: legLabel, outDir, counting, runs: legRuns, deltaRows,
          onSample: (detail) => leg.details.push({ ...detail, netlog: path.basename(detail.file) }),
        });
        return leg.details;
      },
    }));
    return { fetch_list: expected, preload_pair: pair };
  }

  const rows = await measureKinds({
    kinds, samples, label, page, outDir, url, expected, session, check: clockCheckOf(label),
  });
  const runs = KINDS.filter((kind) => rows[kind] !== undefined).flatMap((kind) => rows[kind].repetitions);
  const byKind = readPageSamples({ page, label, outDir, counting, runs, deltaRows });
  if (measurePaint) {
    const file = path.join(outDir, `newest-message-${label}.json`);
    fs.writeFileSync(file, JSON.stringify(paintRows(runs), null, 2) + '\n');
  }
  const result = { fetch_list: expected };
  if (kinds.includes('cold')) result.cold = seriesSummary(byKind.cold, rows.cold.discarded);
  if (kinds.includes('warm')) result.warm = seriesSummary(byKind.warm, rows.warm.discarded);
  if (kinds.includes('repeat')) result.repeat = seriesSummary(byKind.repeat, rows.repeat.discarded);
  if (kinds.includes('cold')) {
    result.voice_prefetch = {
      bytes: summarize(byKind.cold.map((rep) => rep.voice_bytes)),
      ms: summarize(byKind.cold.map((rep) => rep.voice_ms)),
    };
  }
  return result;
}

const USAGE =
  'usage: node pageloads.mjs [--code-block-transient] [--preload-pair] [--only-row NAME] <label> <out dir>';

// Reads main's argv: the switches --code-block-transient, --preload-pair and --only-row NAME, each at most once and in
// either order, then the label and the out dir. Returns { enableCodeBlockTransient, preloadPair, onlyRow, label,
// outDir }, or { usage } with the message to print. A flag that is not one of the switches is refused, and so is any
// argument after the out dir: a flag that was not read would otherwise leave the run to measure every row.
export function parseArgs(argv) {
  let enableCodeBlockTransient = false;
  let preloadPair = false;
  let onlyRow = null;
  let i = 0;
  while (i < argv.length && argv[i].startsWith('-')) {
    if (argv[i] === '--code-block-transient' && !enableCodeBlockTransient) {
      enableCodeBlockTransient = true;
      i += 1;
    } else if (argv[i] === '--preload-pair' && !preloadPair) {
      preloadPair = true;
      i += 1;
    } else if (argv[i] === '--only-row' && onlyRow === null) {
      if (argv[i + 1] === undefined) return { usage: `--only-row needs a row name; ${USAGE}` };
      onlyRow = argv[i + 1];
      i += 2;
    } else {
      return { usage: `unknown or repeated flag ${argv[i]}; ${USAGE}` };
    }
  }
  const [label, outDir, ...extra] = argv.slice(i);
  if (extra.length > 0) return { usage: `flags go before the label, and no argument follows the out dir; ${USAGE}` };
  if (!label || !outDir) return { usage: USAGE };
  return { enableCodeBlockTransient, preloadPair, onlyRow, label, outDir };
}

export async function main(argv, { pages = PAGES, samples = SAMPLES, kinds = KINDS } = {}) {
  if (argv[0] === '--request-count') {
    if (argv.length !== 2) {
      console.error('usage: node pageloads.mjs --request-count <capture file>');
      return 2;
    }
    console.log(requestCount(JSON.parse(fs.readFileSync(argv[1], 'utf8'))));
    return 0;
  }
  const parsed = parseArgs(argv);
  if (parsed.usage !== undefined) {
    console.error(parsed.usage);
    return 2;
  }
  const { enableCodeBlockTransient, preloadPair, onlyRow, label, outDir } = parsed;
  let runPages = pages;
  let runKinds = kinds;
  if (onlyRow !== null) {
    const row = rowOf(onlyRow);
    runPages = [row.page];
    runKinds = [row.kind];
  }
  if (preloadPair && (runKinds.length !== 1 || runKinds[0] !== 'repeat')) {
    console.error(`--preload-pair needs --only-row NAME with a repeat row; ${USAGE}`);
    return 2;
  }
  // A pair whose row gives no value still writes its records, and the run then exits 1.
  let withheld = false;
  const results = { ...resultsHeader(label, process.env), pages: {} };
  // The matching deltas of every read request, written to the side's output directory whether the run passes or stops.
  const deltaRows = [];
  const binary = chromeBinary();
  const { target, accessKey } = serveFromEnv(process.env);
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'page-load-'));
  try {
    const link = await startLink({ serve: target, dir: path.join(scratch, 'tls') });
    try {
      for (const page of runPages) {
        const capture = JSON.parse(fs.readFileSync(path.join(outDir, `requests-${label}-${page}.json`), 'utf8'));
        const items = fetchListFromCapture(capture);
        const servedToken = await servedAssetTokenOf({ target, accessKey }, items);
        const measured = await measurePage({
          page, label, outDir, link, binary, accessKey, items, servedToken, samples, kinds: runKinds, scratch,
          deltaRows, enableCodeBlockTransient, preloadPair,
        });
        results.pages[page] = measured;
        if (preloadPair) {
          for (const line of preloadLinesOf(label, measured.preload_pair)) console.log(line);
          if (measured.preload_pair.on.value === null || measured.preload_pair.off.value === null) withheld = true;
        } else {
          console.log(pageLoadLine(label, page, items.length, measured));
        }
      }
    } finally {
      await link.close();
      // The TLS front forwards each request on the global agent. The front's close ends the browser's sockets but not a
      // forwarded request the browser abandoned, and that request's socket to the serve stays open until the serve
      // answers it. Destroying the agent ends that socket, so the run leaves no socket open after its last page.
      http.globalAgent.destroy();
    }
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
    writeMatchingDeltas(outDir, label, deltaRows);
  }
  fs.writeFileSync(path.join(outDir, `pageloads-${label}.json`), `${JSON.stringify(results, null, 2)}\n`);
  console.log(`PAGELOADS_DONE ${label}`);
  return withheld ? 1 : 0;
}

// The run ends with its process. main has written its results and PAGELOADS_DONE by the time it resolves, and a handle
// it leaves open must not keep the process, and the bench lock it holds, alive after that.
if (process.argv[1] && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main(process.argv.slice(2)).then(
    (code) => {
      process.exit(code);
    },
    (error) => {
      console.error(`pageloads.mjs: ${error.message}`);
      process.exit(1);
    },
  );
}
