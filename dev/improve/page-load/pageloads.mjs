// Slow-link page loads of the chat page, the events viewer and the home page through the poor-network shaping relay.
//
//   PAGE_LOAD_DRIVER_COMMIT=<commit> PERF_SIDE_SHA256=<sha256> PERF_MD_COMMIT=<commit> \
//     RELAY_PORT=<relay port> CHARLIEBOT_SERVE_URL=<serve url> \
//     CHARLIEBOT_SERVE_AUTH_HEADER='Authorization: Bearer <key>' node pageloads.mjs <label> <out dir>
//
// The relay is dev/poor-network/relay.mjs, started by the caller on the port RELAY_PORT names. This driver neither
// starts the relay nor changes it. <out dir> holds the requests-<label>-<page>.json files that capture-requests.mjs
// wrote on this side; the driver writes pageloads-<label>.json there and prints one PAGELOAD line per page.
//
// A load is the page's request list in the order the browser asked for it: the document, then its GET API responses
// and static files. Each fetch runs after the one before it, in served order. A load's time runs from the document
// request until the final response byte, and its bytes are every response body the client receives.
//
// Each page takes 10 cold loads first: each fetch opens its own tunnel through the relay. Then 5 warm-up loads and 10
// warm loads share one kept-alive tunnel that is opened before the series, so the warm figures carry no connection
// setup.
//
// Each cold and warm series reports its median and interquartile range (IQR: Q3 minus Q1, inclusive method) over the
// 10 loads. Every response must answer 200, or the run stops.
//
// The output carries a provenance object: the caller's PAGE_LOAD_DRIVER_COMMIT, PERF_SIDE_SHA256 and PERF_MD_COMMIT,
// and the sha256 of the relay.mjs beside this driver. A run with one of the three missing or malformed refuses before
// it reads a capture or writes a row.
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import fs from 'node:fs';
import net from 'node:net';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import { fileURLToPath } from 'node:url';

const ENCODING = 'gzip, deflate, br, zstd';
const PAGES = ['chat', 'events', 'home'];
const COLD_LOADS = 10;
const WARM_UP_LOADS = 5;
const WARM_LOADS = 10;
const TIMEOUT_MS = 900000;
const COMMIT_ID = /^[0-9a-f]{40}$/;
const SHA256 = /^[0-9a-f]{64}$/;
// The relay this driver's checkout holds: the caller starts the relay from the same kit.
const RELAY_FILE = fileURLToPath(new URL('../../poor-network/relay.mjs', import.meta.url));

const round3 = (value) => Math.round(value * 1000) / 1000;
const text = (bytes) => bytes.toString('latin1');

function requiredEnv(env, name) {
  const value = env[name];
  if (value === undefined || value === '') throw new Error(`${name} must be set`);
  return value;
}

function provenanceValue(env, name, pattern, shape) {
  const value = requiredEnv(env, name);
  if (!pattern.test(value)) throw new Error(`${name} must be ${shape}, got ${JSON.stringify(value)}`);
  return value;
}

// The provenance of one run's rows. Nothing has a default: a missing or malformed value throws.
export function provenanceOf(env, relayFile) {
  const driverCommit = provenanceValue(env, 'PAGE_LOAD_DRIVER_COMMIT', COMMIT_ID, 'a 40-hex commit id');
  const perfSideSha256 = provenanceValue(env, 'PERF_SIDE_SHA256', SHA256, 'a 64-hex sha256');
  const perfMdCommit = provenanceValue(env, 'PERF_MD_COMMIT', COMMIT_ID, 'a 40-hex commit id');
  return {
    driver_commit: driverCommit,
    perf_side_sha256: perfSideSha256,
    relay_sha256: createHash('sha256').update(fs.readFileSync(relayFile)).digest('hex'),
    perf_md_commit: perfMdCommit,
  };
}

// The relay's port, the serve authority the tunnels name, and the auth header the fetches send.
function serveFromEnv() {
  const relayPort = Number(requiredEnv(process.env, 'RELAY_PORT'));
  if (!Number.isInteger(relayPort) || relayPort <= 0) {
    throw new Error(`RELAY_PORT must be a port number, got ${JSON.stringify(process.env.RELAY_PORT)}`);
  }
  const serveUrl = new URL(requiredEnv(process.env, 'CHARLIEBOT_SERVE_URL'));
  const authHeader = requiredEnv(process.env, 'CHARLIEBOT_SERVE_AUTH_HEADER');
  const colon = authHeader.indexOf(':');
  if (colon < 0) throw new Error('CHARLIEBOT_SERVE_AUTH_HEADER must be "Name: value"');
  return {
    relayPort,
    authority: serveUrl.host,
    authName: authHeader.slice(0, colon),
    authValue: authHeader.slice(colon + 1).trim(),
  };
}

// Reads one socket's bytes in order, as a buffered reader does: a line, an exact count, or everything to the end. Bytes
// stay in chunks until a read needs them, so a large body is joined once.
class SocketReader {
  #chunks = [];
  #length = 0;
  #ended = false;
  #error = null;
  #wake = null;

  constructor(socket) {
    socket.on('data', (chunk) => {
      this.#chunks.push(chunk);
      this.#length += chunk.length;
      this.#notify();
    });
    socket.on('end', () => this.#finish());
    socket.on('close', () => this.#finish());
    socket.on('error', (error) => {
      this.#error = error;
      this.#notify();
    });
  }

  #finish() {
    this.#ended = true;
    this.#notify();
  }

  #notify() {
    const wake = this.#wake;
    this.#wake = null;
    wake?.();
  }

  // Waits for more bytes. Resolves false once the socket has ended, and throws the socket's error when it failed.
  async #more() {
    if (this.#error !== null) throw this.#error;
    if (this.#ended) return false;
    await new Promise((resolve) => {
      this.#wake = resolve;
    });
    return true;
  }

  #merged() {
    if (this.#chunks.length > 1) this.#chunks = [Buffer.concat(this.#chunks, this.#length)];
    return this.#chunks[0] ?? Buffer.alloc(0);
  }

  #take(count) {
    const all = this.#merged();
    const taken = all.subarray(0, count);
    const rest = all.subarray(count);
    this.#chunks = rest.length > 0 ? [rest] : [];
    this.#length = rest.length;
    return taken;
  }

  // The next line through its LF, or the bytes left when the socket ends first; empty at the end.
  async readLine() {
    for (;;) {
      const end = this.#merged().indexOf(0x0a);
      if (end >= 0) return this.#take(end + 1);
      if (!(await this.#more())) return this.#take(this.#length);
    }
  }

  // Exactly `count` bytes, or fewer when the socket ends first.
  async readExact(count) {
    while (this.#length < count) {
      if (!(await this.#more())) break;
    }
    return this.#take(count);
  }

  // Every byte up to the end of the socket.
  async readToEnd() {
    let more = true;
    while (more) more = await this.#more();
    return this.#take(this.#length);
  }
}

// Opens a tunnel to the serve authority through the relay. Throws when the relay refuses it.
async function openTunnel(serve) {
  const socket = net.createConnection({ host: '127.0.0.1', port: serve.relayPort });
  socket.setTimeout(TIMEOUT_MS, () => socket.destroy(new Error(`the relay socket was idle for ${TIMEOUT_MS} ms`)));
  const reader = new SocketReader(socket);
  await once(socket, 'connect');
  socket.write(Buffer.from(`CONNECT ${serve.authority} HTTP/1.1\r\nHost: ${serve.authority}\r\n\r\n`, 'latin1'));
  const status = text(await reader.readLine());
  if (!status.startsWith('HTTP/1.1 200')) throw new Error(`the relay refused the tunnel: ${JSON.stringify(status)}`);
  await readHeaders(reader);
  return { socket, reader };
}

// Reads header lines up to the blank line or the end. Returns them keyed by lower-case name; a repeated name keeps its
// last value.
async function readHeaders(reader) {
  const headers = new Map();
  for (;;) {
    const line = text(await reader.readLine());
    if (line === '' || line === '\r\n') return headers;
    const colon = line.indexOf(':');
    const name = colon < 0 ? line : line.slice(0, colon);
    headers.set(name.trim().toLowerCase(), colon < 0 ? '' : line.slice(colon + 1).trim());
  }
}

// Reads a chunked body and returns its length in bytes.
async function readChunked(reader) {
  let total = 0;
  for (;;) {
    const sizeLine = text(await reader.readLine());
    const hex = sizeLine.split(';')[0].trim();
    if (!/^[0-9a-fA-F]+$/.test(hex)) throw new Error(`a chunk size is not hex: ${JSON.stringify(sizeLine)}`);
    const size = parseInt(hex, 16);
    if (size === 0) {
      await readHeaders(reader);
      return total;
    }
    const chunk = await reader.readExact(size);
    if (chunk.length !== size) throw new Error(`a chunk came up short: ${chunk.length} of ${size} bytes`);
    total += size;
    await reader.readLine();
  }
}

// Sends one GET on the connection and reads its response in full. Returns the status code, the headers and the body
// length.
async function fetchOn(conn, serve, requestPath) {
  const request = `GET ${requestPath} HTTP/1.1\r\nHost: ${serve.authority}\r\n${serve.authName}: ${serve.authValue}\r\n`
    + `Accept: */*\r\nAccept-Encoding: ${ENCODING}\r\nConnection: keep-alive\r\n\r\n`;
  conn.socket.write(Buffer.from(request, 'latin1'));
  const statusLine = text(await conn.reader.readLine());
  if (statusLine === '') throw new Error(`no response line for ${requestPath}`);
  const token = statusLine.trim().split(/\s+/)[1] ?? '';
  if (!/^\d+$/.test(token)) throw new Error(`no status code in ${JSON.stringify(statusLine)} for ${requestPath}`);
  const code = Number(token);
  const headers = await readHeaders(conn.reader);
  let bytes;
  if ((headers.get('transfer-encoding') ?? '').toLowerCase() === 'chunked') {
    bytes = await readChunked(conn.reader);
  } else if (headers.has('content-length')) {
    const declared = headers.get('content-length');
    if (!/^\d+$/.test(declared)) {
      throw new Error(`${requestPath} has a bad content-length: ${JSON.stringify(declared)}`);
    }
    const expected = Number(declared);
    bytes = (await conn.reader.readExact(expected)).length;
    if (bytes !== expected) throw new Error(`${requestPath} came up short: ${bytes} of ${expected} bytes`);
  } else {
    bytes = (await conn.reader.readToEnd()).length;
  }
  return { code, headers, bytes };
}

// Runs one load's fetches in served order. `connectFor` gives each fetch its connection and says whether the fetch
// closes it. A fetch's time covers its connection's setup and its close.
async function fetchInOrder(items, start, serve, connectFor) {
  const fetches = [];
  for (const item of items) {
    const began = performance.now();
    const { conn, closeAfter } = await connectFor();
    const { code, headers, bytes } = await fetchOn(conn, serve, item.path);
    if (closeAfter) conn.socket.destroy();
    const ended = performance.now();
    if (code !== 200) throw new Error(`the GET ${item.path} answers ${code}`);
    fetches.push({
      path: item.path,
      type: item.type,
      status: code,
      bytes,
      content_encoding: headers.get('content-encoding') ?? 'identity',
      ms: round3(ended - began),
      end_ms: round3(ended - start),
    });
  }
  return fetches;
}

function loadRecord(start, fetches) {
  return {
    total_ms: round3(performance.now() - start),
    document_ms: fetches[0].end_ms,
    bytes: fetches.reduce((sum, fetch) => sum + fetch.bytes, 0),
    fetches,
  };
}

async function coldLoad(items, serve) {
  const start = performance.now();
  const fetches = await fetchInOrder(items, start, serve, async () => ({
    conn: await openTunnel(serve),
    closeAfter: true,
  }));
  return loadRecord(start, fetches);
}

async function warmLoad(conn, items, serve) {
  const start = performance.now();
  const fetches = await fetchInOrder(items, start, serve, async () => ({ conn, closeAfter: false }));
  return loadRecord(start, fetches);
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

// One series' statistics, each rounded to three decimals: the median, the quartiles, the IQR and the extremes.
export function summarize(values) {
  const [q1, , q3] = quartiles(values);
  return {
    n: values.length,
    median: round3(median(values)),
    q1: round3(q1),
    q3: round3(q3),
    iqr: round3(q3 - q1),
    min: round3(Math.min(...values)),
    max: round3(Math.max(...values)),
  };
}

function seriesSummary(loads) {
  return {
    total_ms: summarize(loads.map((load) => load.total_ms)),
    document_ms: summarize(loads.map((load) => load.document_ms)),
    bytes: summarize(loads.map((load) => load.bytes)),
    fetch_count: loads[0].fetches.length,
    samples_total_ms: loads.map((load) => load.total_ms),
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

export async function main(argv) {
  const [label, outDir] = argv;
  if (!label || !outDir) {
    console.error('usage: node pageloads.mjs <label> <out dir>');
    return 2;
  }
  const provenance = provenanceOf(process.env, RELAY_FILE);
  const serve = serveFromEnv();
  const results = {
    label,
    provenance,
    link:'poor-network shaping relay, default profile (CONNECT tunnels, one connection per cold fetch)',
    load_model: 'served order; cold: one connection per fetch, 10 loads; warm: one kept-alive connection, '
      + '5 warm-up and 10 loads',
    pages: {},
  };
  for (const page of PAGES) {
    const capture = JSON.parse(fs.readFileSync(path.join(outDir, `requests-${label}-${page}.json`), 'utf8'));
    const items = fetchListFromCapture(capture);
    const cold = [];
    for (let i = 0; i < COLD_LOADS; i += 1) cold.push(await coldLoad(items, serve));
    const conn = await openTunnel(serve);
    const warm = [];
    try {
      for (let i = 0; i < WARM_UP_LOADS; i += 1) await warmLoad(conn, items, serve);
      for (let i = 0; i < WARM_LOADS; i += 1) warm.push(await warmLoad(conn, items, serve));
    } finally {
      conn.socket.destroy();
    }
    results.pages[page] = {
      fetch_list: items.map((item) => item.path),
      cold: { ...seriesSummary(cold), reps: cold },
      warm: { ...seriesSummary(warm), reps: warm },
    };
    const coldSummary = results.pages[page].cold;
    const warmSummary = results.pages[page].warm;
    console.log(`PAGELOAD ${label} ${page} fetches=${items.length} `
      + `cold_median_ms=${coldSummary.total_ms.median} cold_iqr_ms=${coldSummary.total_ms.iqr} `
      + `cold_doc_median_ms=${coldSummary.document_ms.median} cold_bytes=${coldSummary.bytes.median} `
      + `warm_median_ms=${warmSummary.total_ms.median} warm_iqr_ms=${warmSummary.total_ms.iqr} `
      + `warm_bytes=${warmSummary.bytes.median}`);
  }
  fs.writeFileSync(path.join(outDir, `pageloads-${label}.json`), `${JSON.stringify(results, null, 2)}\n`);
  console.log(`PAGELOADS_DONE ${label}`);
  return 0;
}

if (process.argv[1] && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  process.exitCode = await main(process.argv.slice(2));
}
