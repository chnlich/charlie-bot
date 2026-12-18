// The navigation records of the page-load driver. Each navigation that the driver starts leaves one line in
// navigation-attempts.jsonl in the run's output directory, written once its outcome is decided: when it ends with an
// error, or, for a navigation whose Chrome session passes through the clock check, when that check decides it. A
// settle timeout also leaves one line in pending-at-timeout.jsonl, which names each expected entry the wait still held.
// Neither record holds a header, a body, a cookie, a token or a query string, and a failure to write one is logged
// without changing the navigation's outcome.

import fs from 'node:fs';
import path from 'node:path';

import { STATUS_PATH } from './devtools-netlog-correlation.mjs';

export const ATTEMPTS_FILE = 'navigation-attempts.jsonl';
export const PENDING_FILE = 'pending-at-timeout.jsonl';
// The modes of a navigation, named by the sessions that the drives run: a cold session, a warm session's warm-up and
// warm loads, and a repeat session's unmeasured prime and its measured repeat load.
export const MODE = Object.freeze({
  cold: 'cold', warmUp: 'warm-up', warm: 'warm', repeatPrime: 'repeat-prime', repeat: 'repeat',
});
// The idle voice prefetch: the voice module's static files, which the page requests after its load event.
export const VOICE_PREFETCH_PREFIX = '/static/features/voice/';
const STATIC_PREFIX = '/static/';
// The base of a relative entry path. It only lets the URL parser read the path, and no record holds it.
const BASE = 'http://localhost';

// The URL path of an entry, with its query and fragment dropped. An entry is an absolute URL or a path.
export const pathOf = (href) => new URL(href, BASE).pathname;

// The kind of an expected entry, by its URL path: a voice module, the status poll, another static file, or other.
export function kindOfEntry(href) {
  const entryPath = pathOf(href);
  if (entryPath.startsWith(VOICE_PREFETCH_PREFIX)) return 'voice';
  if (entryPath === STATUS_PATH) return 'status';
  if (entryPath.startsWith(STATIC_PREFIX)) return 'static-module';
  return 'other';
}

// The outcome of a navigation that ended with `error`: a settle timeout, or any other error.
export function outcomeOfError(error) {
  return error.settleTimeout === true ? 'settle-timeout' : 'other-error';
}

// The attempt record of one navigation: its run, its mode, its start time, its outcome, and whether its load event had
// fired when it ended. `netlog` is the file name of the Chrome session that ran it; the name carries the label, the
// page and the row, so no record repeats them.
export function attemptRecordOf({ run, netlog, navigation, mode, startedAt, outcome, loadFired }) {
  return {
    run, netlog, navigation, mode, started_at: startedAt, outcome, load_fired: loadFired,
  };
}

// Applies a session's clock check to its attempts before they are written. A clock refusal marks each navigation it
// names clock-gate-failure, and the other navigations keep their outcome. Any other refusal of the check (a navigation
// count that differs, an unreadable netlog) marks each navigation that had succeeded other-error. `checkError` is null
// when the check passed or when no check ran, and then nothing changes.
export function applyCheckOutcomes(attempts, checkError) {
  if (checkError === null) return;
  if (checkError.gate?.kind === 'clock') {
    for (const { navigation } of checkError.gate.refusals) attempts[navigation].outcome = 'clock-gate-failure';
    return;
  }
  for (const attempt of attempts) {
    if (attempt.outcome === 'ok') attempt.outcome = 'other-error';
  }
}

// The pending record of a settle timeout: each entry that the wait still held, with its kind, its path without the
// query, and its request state. `entries` is NavigationWatch's endState().entries.
export function pendingRecordOf({ run, netlog, navigation, entries }) {
  return {
    run, netlog, navigation,
    pending: entries.map(({ href, state }) => ({ kind: kindOfEntry(href), path: pathOf(href), state })),
  };
}

// Appends one record as one JSON line to the file `name` in the run's output directory. A record that cannot be
// written is logged, and the navigation's outcome stands.
export function appendRecord(outDir, name, record) {
  try {
    fs.appendFileSync(path.join(outDir, name), `${JSON.stringify(record)}\n`);
  } catch (error) {
    console.error(`pageloads.mjs: a record was not written to ${name}: ${error.message}`);
  }
}
