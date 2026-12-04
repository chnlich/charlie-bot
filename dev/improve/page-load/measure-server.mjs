// Server-side measures of the chat, events and home pages and the GET routes, run as one serve side's measure step.
//
//   CHARLIEBOT_SERVE_URL=<serve url> CHARLIEBOT_SERVE_AUTH_HEADER='Authorization: Bearer <key>' \
//     CHARLIEBOT_SERVE_PID=<serve pid> node measure-server.mjs <label> <out dir>
//
// Every page request names the browser's Accept-Encoding list, so a page takes the zstd form a browser takes. Each
// latency is the median of 50 requests over one keep-alive connection, after 5 warm-up requests that stay out of the
// samples. The 200-request workload runs the chat page over one keep-alive connection; its pass carries the CPU read
// and a 1 ms statm sampler. The serve process's status, stat and statm files are read under /proc/<pid>/.
//
// The run writes <out dir>/measure-server-<label>.json, prints one ROUTE line per route, one WORKLOAD line and
// MEASURE_CHAT_DONE <label>. Each rounded value is rounded from its exact binary value with ties to even, and a float
// keeps its decimal point (12.0), so every round writes the same formats.
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';

const BROWSER_ENCODING = 'gzip, deflate, br, zstd';
const SESSION = 'e91a5f74-1023-40cf-97a1-f40f876b9402';
const ROUTES = [
  ['chat_page', `/?session=${SESSION}`],
  ['events_page', `/sessions/${SESSION}/events`],
  ['home_page', '/home'],
  ['chat_bootstrap', `/api/sessions/${SESSION}/bootstrap`],
  ['home_first_screen', '/api/sessions/?compact=1&screen=1'],
  ['home_full_list', '/api/sessions/?compact=1'],
  ['search_sidebar', '/api/sessions/search?q=sidebar'],
  ['search_plan', '/api/sessions/search?q=plan'],
  ['search_hydeogen', '/api/sessions/search?q=hydeogen'],
  ['events_tail', `/api/sessions/${SESSION}/events.jsonl?tail=200`],
];
const WARM_REQUESTS = 5;
const SAMPLES = 50;
const WORKLOAD_REQUESTS = 200;
const SAMPLER_INTERVAL_MS = 1;
const TIMEOUT_MS = 900000;
// USER_HZ, the unit of the utime and stime fields in /proc/<pid>/stat. Linux fixes it at 100 on x86-64 and arm64.
const CLOCK_TICKS_PER_SECOND = 100;

// A float in the output. Its JSON text keeps the decimal point, so a whole value reads 12.0.
class PyFloat {
  constructor(value) {
    this.value = value;
  }
}

// The value rounded to `digits` decimals, as its text. An exact tie goes to the even digit. toFixed rounds a tie up,
// so the digits come from the exact expansion that toFixed(100) prints.
function roundedText(value, digits) {
  const [whole, fraction] = value.toFixed(100).split('.');
  const kept = BigInt(whole + fraction.slice(0, digits));
  const dropped = fraction.slice(digits);
  const roundUp = dropped[0] > '5'
    || (dropped[0] === '5' && (/[1-9]/.test(dropped.slice(1)) || kept % 2n === 1n));
  const text = (kept + (roundUp ? 1n : 0n)).toString().padStart(digits + 1, '0');
  return `${text.slice(0, -digits)}.${text.slice(-digits)}`;
}

const roundedFloat = (value, digits) => new PyFloat(Number(roundedText(value, digits)));

// The JSON text of the record, with two-space indents and one entry per line.
function jsonText(value, depth = 0) {
  if (value instanceof PyFloat) {
    return Number.isInteger(value.value) ? `${value.value}.0` : String(value.value);
  }
  if (typeof value !== 'object') return JSON.stringify(value);
  const inner = '  '.repeat(depth + 1);
  const entries = Object.entries(value).map(
    ([key, item]) => `${inner}${JSON.stringify(key)}: ${jsonText(item, depth + 1)}`,
  );
  return `{\n${entries.join(',\n')}\n${'  '.repeat(depth)}}`;
}

function requiredEnv(name) {
  const value = process.env[name];
  if (value === undefined) throw new Error(`${name} must be set`);
  return value;
}

// The serve process, its HTTP target, and the auth header that every request sends.
function serveFromEnv() {
  const url = new URL(requiredEnv('CHARLIEBOT_SERVE_URL'));
  const header = requiredEnv('CHARLIEBOT_SERVE_AUTH_HEADER');
  const colon = header.indexOf(':');
  if (colon < 0) throw new Error('CHARLIEBOT_SERVE_AUTH_HEADER must be "Name: value"');
  return {
    pid: requiredEnv('CHARLIEBOT_SERVE_PID'),
    host: url.hostname.replace(/^\[(.*)\]$/, '$1'),
    port: url.port === '' ? 80 : Number(url.port),
    authName: header.slice(0, colon),
    authValue: header.slice(colon + 1).trim(),
  };
}

// The system page size, from the auxiliary vector's AT_PAGESZ entry (type 6), which sysconf(_SC_PAGESIZE) also reads.
// Each entry is two 64-bit words.
function pageSizeBytes() {
  const auxv = fs.readFileSync('/proc/self/auxv');
  for (let offset = 0; offset + 16 <= auxv.length; offset += 16) {
    if (auxv.readBigUInt64LE(offset) === 6n) return Number(auxv.readBigUInt64LE(offset + 8));
  }
  throw new Error('/proc/self/auxv has no AT_PAGESZ entry');
}

function procText(pid, file) {
  return fs.readFileSync(`/proc/${pid}/${file}`, 'utf8');
}

// One line of /proc/<pid>/status by its field name, such as VmRSS, as its number (kB).
function readStatusField(pid, field) {
  const line = procText(pid, 'status').split('\n').find((text) => text.startsWith(`${field}:`));
  if (line === undefined) throw new Error(`/proc/${pid}/status has no ${field}`);
  return Number(line.split(/\s+/)[1]);
}

// The user and system ticks of /proc/<pid>/stat, which are its fields 14 and 15.
function readStatFields(pid) {
  const fields = procText(pid, 'stat').trim().split(/\s+/);
  return [Number(fields[13]), Number(fields[14])];
}

// The resident page count: the second field of /proc/<pid>/statm.
function readStatmResident(pid) {
  return Number(procText(pid, 'statm').trim().split(/\s+/)[1]);
}

function sortedNumbers(values) {
  return [...values].sort((a, b) => a - b);
}

// The median: the middle value, or the mean of the two middle values when the count is even.
function median(values) {
  const sorted = sortedNumbers(values);
  const middle = Math.floor(sorted.length / 2);
  return sorted.length % 2 === 1 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
}

// A single connection carries a pass of requests: every request of the pass reuses its socket.
function keepAliveAgent() {
  return new http.Agent({ keepAlive: true, maxSockets: 1 });
}

// One GET on the agent's connection. Resolves with the status, the Content-Encoding (identity when absent) and the
// body.
function getOn(serve, agent, requestPath) {
  return new Promise((resolve, reject) => {
    const req = http.request({
      host: serve.host,
      port: serve.port,
      method: 'GET',
      path: requestPath,
      agent,
      headers: { [serve.authName]: serve.authValue, 'Accept-Encoding': BROWSER_ENCODING },
    }, (res) => {
      const chunks = [];
      res.on('data', (chunk) => chunks.push(chunk));
      res.on('error', reject);
      res.on('end', () => resolve({
        status: res.statusCode,
        encoding: res.headers['content-encoding'] || 'identity',
        body: Buffer.concat(chunks),
      }));
    });
    req.setTimeout(TIMEOUT_MS, () => req.destroy(new Error(`GET ${requestPath} was idle for ${TIMEOUT_MS} ms`)));
    req.on('error', reject);
    req.end();
  });
}

// One route: 5 warm-up requests, then 50 timed requests. Prints its ROUTE line and returns its record.
async function survey(runLabel, name, serve, requestPath) {
  const agent = keepAliveAgent();
  for (let i = 0; i < WARM_REQUESTS; i += 1) await getOn(serve, agent, requestPath);
  const times = [];
  let last;
  for (let i = 0; i < SAMPLES; i += 1) {
    const start = performance.now();
    last = await getOn(serve, agent, requestPath);
    times.push(performance.now() - start);
  }
  agent.destroy();
  const medianMs = median(times);
  console.log(`ROUTE ${runLabel} ${name} status=${last.status} wire=${last.encoding}:${last.body.length} `
    + `median_ms=${roundedText(medianMs, 3)} n=${SAMPLES}`);
  return {
    path: requestPath,
    status: last.status,
    content_encoding: last.encoding,
    wire_bytes: last.body.length,
    median_ms: roundedFloat(medianMs, 3),
    p90_ms: roundedFloat(sortedNumbers(times)[Math.trunc(0.9 * SAMPLES) - 1], 3),
    n: SAMPLES,
  };
}

// Reads the resident page count of /proc/<pid>/statm about every 1 ms until stopped, and keeps the peak.
class StatmSampler {
  peakPages = 0;
  samples = 0;
  #stopped = false;
  #loop = null;

  constructor(pid) {
    this.pid = pid;
  }

  start() {
    this.#loop = (async () => {
      while (!this.#stopped) {
        const resident = readStatmResident(this.pid);
        this.samples += 1;
        this.peakPages = Math.max(this.peakPages, resident);
        await sleep(SAMPLER_INTERVAL_MS);
      }
    })();
  }

  async stop() {
    this.#stopped = true;
    await this.#loop;
  }
}

// The workload: 200 requests for the chat page over a single connection, with the CPU ticks and the sampled peak.
async function workload(runLabel, serve, requestPath, pageSize) {
  const { pid } = serve;
  const preVmrss = readStatusField(pid, 'VmRSS');
  const [utime, stime] = readStatFields(pid);
  const sampler = new StatmSampler(pid);
  sampler.start();
  const agent = keepAliveAgent();
  for (let i = 0; i < WORKLOAD_REQUESTS; i += 1) await getOn(serve, agent, requestPath);
  agent.destroy();
  await sampler.stop();
  const [utime1, stime1] = readStatFields(pid);
  const userTicks = utime1 - utime;
  const systemTicks = stime1 - stime;
  const cpuSeconds = (userTicks + systemTicks) / CLOCK_TICKS_PER_SECOND;
  const peakRssKb = Math.round((sampler.peakPages * pageSize) / 1024);
  const postVmrss = readStatusField(pid, 'VmRSS');
  const vmhwm = readStatusField(pid, 'VmHWM');
  console.log(`WORKLOAD ${runLabel} route=${requestPath} n=${WORKLOAD_REQUESTS} cpu_s=${roundedText(cpuSeconds, 4)} `
    + `sampled_peak_rss_kb=${peakRssKb} samples=${sampler.samples} vmhwm_kb=${vmhwm}`);
  return {
    route: requestPath,
    n: WORKLOAD_REQUESTS,
    cpu_user_s: roundedFloat(userTicks / CLOCK_TICKS_PER_SECOND, 4),
    cpu_system_s: roundedFloat(systemTicks / CLOCK_TICKS_PER_SECOND, 4),
    cpu_s: roundedFloat(cpuSeconds, 4),
    sampled_peak_rss_kb: peakRssKb,
    sampler_samples: sampler.samples,
    sampler_interval_ms: SAMPLER_INTERVAL_MS,
    pre_workload_vmrss_kb: preVmrss,
    post_workload_vmrss_kb: postVmrss,
    vmhwm_kb: vmhwm,
    page_size_bytes: pageSize,
  };
}

export async function main(argv) {
  const [label, outDir] = argv;
  if (label === undefined || outDir === undefined) {
    throw new Error('usage: node measure-server.mjs <label> <out dir>');
  }
  const serve = serveFromEnv();
  const pageSize = pageSizeBytes();
  fs.mkdirSync(outDir, { recursive: true });
  const results = { label, encoding: BROWSER_ENCODING, routes: {}, workload: {} };
  for (const [name, requestPath] of ROUTES) {
    results.routes[name] = await survey(label, name, serve, requestPath);
  }
  results.workload = await workload(label, serve, ROUTES[0][1], pageSize);
  fs.writeFileSync(path.join(outDir, `measure-server-${label}.json`), `${jsonText(results)}\n`);
  console.log(`MEASURE_CHAT_DONE ${label}`);
}

if (process.argv[1] && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await main(process.argv.slice(2));
}
