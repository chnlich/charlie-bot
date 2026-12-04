// Slow-link page loads of the chat page, the events viewer and the home page, measured in Chromium.
//
//   IMPROVE_KIT_REVISION=<40-hex commit id> CHARLIEBOT_SERVE_URL=<serve url> \
//     CHARLIEBOT_SERVE_AUTH_HEADER='Authorization: Bearer <key>' POOR_NETWORK_CHROME=<chrome> \
//     node pageloads.mjs <label> <out dir>
//
// Each load runs in a Chrome behind the bench's link (browser-load.mjs): the shaping proxy at the bench's LINK profile,
// the TLS front, and the serve. Chrome writes a network log for each session, and netlog-critical-path.mjs reads each
// load's page-load interval from it: the critical path from the document request's start to the final response byte of
// the counted requests. The same method runs on both sides, and each side reads its own netlog.
//
// The sample kinds, each a median over its samples:
//   cold    each sample is a new Chrome session: a new profile, so no cache and no open connection; one load;
//   warm    one session, with warm-up loads and then warm loads in the same browser context;
//   repeat  each sample is a new session with one unmeasured load, which stores the responses, and then one measured
//           load that reuses them.
// The idle voice prefetch is a page's request for the voice module's static files after its load event. It stays in the
// page's load but not in the interval; each cold sample reports its bytes and time as background cost.
//
// <out dir> holds the requests-<label>-<page>.json files that capture-requests.mjs wrote on this side. The driver
// writes netlog-<label>-<page>-<kind>-<n>.json for each session, chrome-<label>.log, and pageloads-<label>.json, and
// prints one PAGELOAD line per page. Each row carries `kit_revision`, the caller's IMPROVE_KIT_REVISION. A run whose
// value is missing or is not a 40-character lowercase hex commit id refuses before it reads a capture or starts a
// browser.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { chromeBinary } from '../../poor-network/chrome.mjs';
import { recordSession, startLink } from './browser-load.mjs';
import { pageLoadFromNetlog } from './netlog-critical-path.mjs';

const PAGES = ['chat', 'events', 'home'];
const SAMPLES = Object.freeze({ cold: 10, warmUp: 5, warm: 10, repeat: 10 });
// The idle voice prefetch: the voice module's static files, which the page requests after its load event.
const VOICE_PREFETCH_PREFIX = '/static/features/voice/';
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
    load_model: 'browser netlog critical path: the document request to the final response byte of the counted '
      + 'requests; cold: a new Chrome session, 10 loads; warm: one session, 5 warm-up and 10 loads; repeat: a new '
      + 'session with one unmeasured and one measured load, 10 loads',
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

function sortedCopy(values) {
  if (values.length === 0) throw new Error('a statistic needs at least one value');
  return [...values].sort((a, b) => a - b);
}

// The median: the middle value, or the mean of the two middle values when the count is even.
export function median(values) {
  const sorted = sortedCopy(values);
  const middle = Math.floor(sorted.length / 2);
  return sorted.length % 2 === 1 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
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

function seriesSummary(reps) {
  return {
    interval_ms: summarize(reps.map((rep) => rep.interval_ms)),
    document_ms: summarize(reps.map((rep) => rep.document_ms)),
    bytes: summarize(reps.map((rep) => rep.bytes)),
    reps,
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

function netlogPath(outDir, label, page, kind, index) {
  return path.join(outDir, `netlog-${label}-${page}-${kind}-${index}.json`);
}

// The page-load interval and the rest of one load, read from one netlog file.
function sampleOf(netlog, file, load, counting) {
  return { ...pageLoadFromNetlog(netlog, { ...counting, load }), netlog: path.basename(file) };
}

function readNetlog(file) {
  return JSON.parse(fs.readFileSync(file, 'utf8'));
}

// Measures one page's cold, warm and repeat samples. Each session's profile is fresh and removed after the session.
async function measurePage({ page, label, outDir, link, binary, accessKey, items, samples, scratch }) {
  if (items[0].type !== 'Document') throw new Error(`the capture of ${page} does not start with its document`);
  const { counted, background } = countedAndBackground(items);
  const counting = { origin: link.origin, documentPath: items[0].path, counted, background };
  const url = new URL(items[0].path, link.origin).href;
  const expected = items.map((item) => item.path);
  const session = async (file, drive) => {
    const profileDir = fs.mkdtempSync(path.join(scratch, 'profile-'));
    await recordSession({
      link, binary, accessKey, profileDir, logPath: path.join(outDir, `chrome-${label}.log`), netLogPath: file,
    }, drive);
  };

  const cold = [];
  for (let i = 0; i < samples.cold; i += 1) {
    const file = netlogPath(outDir, label, page, 'cold', i);
    await session(file, async (navigate) => navigate(url, expected));
    cold.push(sampleOf(readNetlog(file), file, 0, counting));
  }

  const warmLoads = samples.warmUp + samples.warm;
  const warmFile = netlogPath(outDir, label, page, 'warm', 0);
  await session(warmFile, async (navigate) => {
    for (let i = 0; i < warmLoads; i += 1) await navigate(url, expected);
  });
  const warmNetlog = readNetlog(warmFile);
  const warm = [];
  for (let load = samples.warmUp; load < warmLoads; load += 1) {
    warm.push(sampleOf(warmNetlog, warmFile, load, counting));
  }

  const repeat = [];
  for (let i = 0; i < samples.repeat; i += 1) {
    const file = netlogPath(outDir, label, page, 'repeat', i);
    await session(file, async (navigate) => {
      await navigate(url, expected);
      await navigate(url, expected);
    });
    repeat.push(sampleOf(readNetlog(file), file, 1, counting));
  }

  return {
    fetch_list: expected,
    cold: seriesSummary(cold),
    warm: seriesSummary(warm),
    repeat: seriesSummary(repeat),
    voice_prefetch: {
      bytes: summarize(cold.map((rep) => rep.voice_bytes)),
      ms: summarize(cold.map((rep) => rep.voice_ms)),
    },
  };
}

export async function main(argv, { pages = PAGES, samples = SAMPLES } = {}) {
  if (argv[0] === '--request-count') {
    if (argv.length !== 2) {
      console.error('usage: node pageloads.mjs --request-count <capture file>');
      return 2;
    }
    console.log(requestCount(JSON.parse(fs.readFileSync(argv[1], 'utf8'))));
    return 0;
  }
  const [label, outDir] = argv;
  if (!label || !outDir) {
    console.error('usage: node pageloads.mjs <label> <out dir>');
    return 2;
  }
  const results = { ...resultsHeader(label, process.env), pages: {} };
  const binary = chromeBinary();
  const { target, accessKey } = serveFromEnv(process.env);
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'page-load-'));
  try {
    const link = await startLink({ serve: target, dir: path.join(scratch, 'tls') });
    try {
      for (const page of pages) {
        const capture = JSON.parse(fs.readFileSync(path.join(outDir, `requests-${label}-${page}.json`), 'utf8'));
        const items = fetchListFromCapture(capture);
        const measured = await measurePage({ page, label, outDir, link, binary, accessKey, items, samples, scratch });
        results.pages[page] = measured;
        const { cold, warm, repeat, voice_prefetch: voice } = measured;
        console.log(`PAGELOAD ${label} ${page} fetches=${items.length} `
          + `cold_median_ms=${cold.interval_ms.median} cold_iqr_ms=${cold.interval_ms.iqr} `
          + `cold_doc_median_ms=${cold.document_ms.median} cold_bytes=${cold.bytes.median} `
          + `warm_median_ms=${warm.interval_ms.median} warm_iqr_ms=${warm.interval_ms.iqr} `
          + `warm_bytes=${warm.bytes.median} `
          + `repeat_median_ms=${repeat.interval_ms.median} repeat_iqr_ms=${repeat.interval_ms.iqr} `
          + `repeat_bytes=${repeat.bytes.median} `
          + `voice_bytes=${voice.bytes.median} voice_ms=${voice.ms.median}`);
      }
    } finally {
      await link.close();
    }
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
  fs.writeFileSync(path.join(outDir, `pageloads-${label}.json`), `${JSON.stringify(results, null, 2)}\n`);
  console.log(`PAGELOADS_DONE ${label}`);
  return 0;
}

if (process.argv[1] && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main(process.argv.slice(2)).then(
    (code) => {
      process.exitCode = code;
    },
    (error) => {
      console.error(`pageloads.mjs: ${error.message}`);
      process.exitCode = 1;
    },
  );
}
