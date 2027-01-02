// The live sample's candidate scan, one process for every session the launcher selection reads.
// live-sample-select.sh runs it once with the sessions root, the window cutoff, the selection deadline and the
// backward-scan block size. It prints one `<human message epoch><TAB><session id>` row per eligible session on
// stdout; the caller sorts the rows and picks the round's pages.
//
// A session is eligible when its metadata.json parses and its updated_at falls inside the window, and the backward
// scan of its data/chat_events.jsonl finds a human message inside it. The scan reads each file's tail in doubling
// spans, as the shell version did: the first read is the last block of bytes, a read with no decision doubles the
// span, and a span that starts inside a line drops that partial first line. A line is decisive when it is a human
// message (type "user" with string content whose request_id starts with neither switch-check prefix) or its
// timestamp is older than the cutoff; the newest decisive line decides, and an older decisive line ends the file's
// scan.
//
// Exit status 3 means the deadline passed; the caller prints the bound's reason. Any other failure prints its
// reason on stderr and exits 1.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

// The old verdict of a decisive line whose timestamp is older than the cutoff: the scan stops with no human message.
const OLD = 'old';

// The request_id prefixes of the release switch's own checks, owned by SWITCH_PROBE_REQUEST_PREFIX and
// SWITCH_CHAT_CHECK_REQUEST_PREFIX in rust/crates/infra/core/src/event_types.rs; this script runs in a kit without a
// Rust build, so it holds the strings.
const SWITCH_PROBE_REQUEST_PREFIX = 'switch-server-probe:';
const SWITCH_CHAT_CHECK_REQUEST_PREFIX = 'switch-chat-check:';

// jq's `sub("(\\.[0-9]+)?(Z|\\+00:00)$"; "Z")`: Oniguruma's $ also matches before a newline, so the lookahead
// covers a trailing newline the way the shell pattern did.
const ZONE_TAIL = /(\.[0-9]+)?(Z|\+00:00)(?=\n|$)/;
const IS_SPACE = /^[ \t\n\v\f\r]/;
// strptime's "%Y-%m-%dT%H:%M:%SZ" as jq's fromdateiso8601 applies it: whitespace before each number, one to four
// year digits and one to two digits elsewhere, literal separators. The fields' range checks and mktime's
// normalization of overflows (a thirty-second day, second 60) follow below.
const DATE_FIELDS =
  /^[ \t\n\v\f\r]*(\d{1,4})-[ \t\n\v\f\r]*(\d{1,2})-[ \t\n\v\f\r]*(\d{1,2})T[ \t\n\v\f\r]*(\d{1,2}):[ \t\n\v\f\r]*(\d{1,2}):[ \t\n\v\f\r]*(\d{1,2})Z/;

function fail(message) {
  console.error(message);
  process.exit(1);
}

function checkDeadline(deadlineMs) {
  if (Date.now() >= deadlineMs) process.exit(3);
}

// The epoch seconds of an ISO-8601 timestamp in the form jq's sub+fromdateiso8601 accepts, or null where its
// pipeline errors. The zone tail is already normalized to a trailing Z by the caller.
function isoEpoch(text) {
  const match = DATE_FIELDS.exec(text);
  if (!match) return null;
  const rest = text.slice(match[0].length);
  if (rest.length > 0 && !IS_SPACE.test(rest)) return null;
  const year = Number(match[1]);
  const month = Number(match[2]);
  const day = Number(match[3]);
  const hour = Number(match[4]);
  const minute = Number(match[5]);
  const second = Number(match[6]);
  if (month < 1 || month > 12 || day < 1 || day > 31 || hour > 23 || minute > 59 || second > 60) return null;
  const date = new Date(0);
  date.setUTCFullYear(year, month - 1, day);
  date.setUTCHours(hour, minute, second, 0);
  const ms = date.getTime();
  return Number.isNaN(ms) ? null : ms / 1000;
}

// Whether a request_id marks a message of the release switch's own checks rather than a person's: it starts with one
// of the two check prefixes. An absent or non-string request_id is no check.
function isSwitchCheckRequestId(requestId) {
  return (
    typeof requestId === 'string' &&
    (requestId.startsWith(SWITCH_PROBE_REQUEST_PREFIX) ||
      requestId.startsWith(SWITCH_CHAT_CHECK_REQUEST_PREFIX))
  );
}

// The epoch seconds of a chat_events.jsonl event's timestamp, or null where jq's object construction errors: a
// non-object event, a missing or non-string timestamp, or a timestamp the date parser refuses.
function eventEpoch(event) {
  if (event === null || typeof event !== 'object' || Array.isArray(event)) return null;
  const timestamp = event.timestamp;
  if (typeof timestamp !== 'string') return null;
  return isoEpoch(timestamp.replace(ZONE_TAIL, 'Z'));
}

// The verdict of the newest decisive line among the last n bytes of the file on fd, which is size bytes long:
// a human message's epoch, OLD, or null when the span decides nothing. A span that starts inside a line drops
// that partial first line; the next, larger span reads it again.
function scanTail(fd, size, n, file, cutoff) {
  const buffer = Buffer.allocUnsafe(n);
  try {
    fs.readSync(fd, buffer, 0, n, size - n);
  } catch {
    fail(`live-sample-select: cannot read ${file}`);
  }
  let start = 0;
  if (n < size) {
    const firstNewline = buffer.indexOf(0x0a);
    if (firstNewline === -1) return null;
    start = firstNewline + 1;
  }
  // Each line is decoded on its own: a span can exceed the longest string node holds.
  let end = n;
  while (end > start) {
    const newline = buffer.lastIndexOf(0x0a, end - 1);
    const line = buffer.toString('utf8', Math.max(newline + 1, start), end);
    end = newline;
    if (line.length === 0) continue;
    let event;
    try {
      event = JSON.parse(line);
    } catch {
      fail(`live-sample-select: cannot read ${file}`);
    }
    const timestamp = eventEpoch(event);
    if (timestamp === null) fail(`live-sample-select: cannot read ${file}`);
    const human =
      event.type === 'user' &&
      typeof event.content === 'string' &&
      !isSwitchCheckRequestId(event.request_id);
    if (human || timestamp < cutoff) return timestamp < cutoff ? OLD : timestamp;
  }
  return null;
}

// The epoch of the file's latest human message inside the window, or null. The scan reads the file backward in
// doubling spans and stops at the first decisive line or at an event older than the window.
function latestHuman(file, cutoff, deadlineMs, blockBytes) {
  let fd;
  try {
    fd = fs.openSync(file, 'r');
  } catch {
    fail(`live-sample-select: cannot read ${file}`);
  }
  let size;
  try {
    size = fs.fstatSync(fd).size;
  } catch {
    fail(`live-sample-select: cannot stat ${file}`);
  }
  try {
    let span = blockBytes;
    while (size > 0) {
      checkDeadline(deadlineMs);
      const n = Math.min(span, size);
      const verdict = scanTail(fd, size, n, file, cutoff);
      checkDeadline(deadlineMs);
      if (verdict === OLD) return null;
      if (verdict !== null) return verdict;
      if (n === size) return null;
      span *= 2;
    }
    return null;
  } finally {
    fs.closeSync(fd);
  }
}

// The rows of the candidate scan: `<human epoch><TAB><session id>` per eligible session. metadata.json files are
// all parsed before any chat_events.jsonl is read, as the shell version's two phases did, so a parse failure in
// the records is reported before a read failure in an event log.
export function scan(root, cutoff, deadlineMs, blockBytes) {
  // find -mindepth 2 reaches nothing below a starting point that is no directory, and does not follow a symlink
  // given without a trailing slash; lstat keeps that distinction, so such a root selects nothing.
  let rootStat;
  try {
    rootStat = fs.lstatSync(root);
  } catch {
    fail(`live-sample-select: cannot read the session records under ${root}`);
  }
  if (!rootStat.isDirectory()) return [];
  let entries;
  try {
    entries = fs.readdirSync(root, { withFileTypes: true });
  } catch {
    fail(`live-sample-select: cannot read the session records under ${root}`);
  }
  const candidates = [];
  for (const entry of entries) {
    if (!entry.isDirectory()) continue;
    const dir = path.join(root, entry.name);
    let names;
    try {
      names = fs.readdirSync(dir);
    } catch {
      fail(`live-sample-select: cannot read the session records under ${root}`);
    }
    if (!names.includes('metadata.json')) continue;
    let metadata;
    try {
      const text = fs.readFileSync(path.join(dir, 'metadata.json'), 'utf8');
      // jq reads no value from an empty record, so the shell version skipped it.
      if (text.trim() === '') continue;
      metadata = JSON.parse(text);
    } catch {
      fail(`live-sample-select: cannot parse the session records under ${root}`);
    }
    // `.updated_at` on a scalar or an array errors in jq; on null it selects nothing.
    if (metadata === null) continue;
    if (typeof metadata !== 'object' || Array.isArray(metadata)) {
      fail(`live-sample-select: cannot parse the session records under ${root}`);
    }
    if (metadata.updated_at == null) continue;
    const updated =
      typeof metadata.updated_at === 'string'
        ? isoEpoch(metadata.updated_at.replace(ZONE_TAIL, 'Z'))
        : null;
    if (updated === null) fail(`live-sample-select: cannot parse the session records under ${root}`);
    if (updated >= cutoff) candidates.push({ id: entry.name, dir });
  }
  const rows = [];
  for (const candidate of candidates) {
    checkDeadline(deadlineMs);
    const human = latestHuman(path.join(candidate.dir, 'data', 'chat_events.jsonl'), cutoff, deadlineMs, blockBytes);
    if (human !== null) rows.push(`${human}\t${candidate.id}`);
  }
  return rows;
}

// The command: scans the sessions root and prints the eligible rows. Returns the exit status.
export function main(argv) {
  const [root, cutoffText, deadlineText, blockText, ...rest] = argv;
  const cutoff = Number(cutoffText);
  const deadlineMs = Number(deadlineText) * 1000;
  const blockBytes = Number(blockText);
  if (
    !root ||
    rest.length > 0 ||
    !Number.isFinite(cutoff) ||
    !Number.isFinite(deadlineMs) ||
    !Number.isInteger(blockBytes) ||
    blockBytes <= 0
  ) {
    console.error(
      'usage: live-sample-select.mjs <sessions root> <cutoff epoch> <deadline epoch> <block bytes>',
    );
    return 2;
  }
  checkDeadline(deadlineMs);
  const rows = scan(root, cutoff, deadlineMs, blockBytes);
  if (rows.length > 0) process.stdout.write(`${rows.join('\n')}\n`);
  return 0;
}

// node resolves the main module's symlinks in import.meta.url and leaves them in argv[1].
if (process.argv[1] && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  process.exitCode = main(process.argv.slice(2));
}
