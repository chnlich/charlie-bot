// Records the netlog fixture that netlog-page-load-interval.test.mjs reads: one cold load of a small page, through
// the same link and session the driver uses (browser-load.mjs), against a synthetic serve on loopback.
//
//   POOR_NETWORK_CHROME=<chrome> node dev/improve/page-load/record-netlog-fixture.mjs
//
// The page loads a stylesheet, a script, two GET API routes (gzip-coded), and the voice module's file after its load
// event, as the chat page does. The network log's DNS search domains, which name the recording host's network, are
// replaced with a reserved name; the parser never reads them. The network log is gzipped into
// fixtures/netlog/cold-load.netlog.json.gz, and the run prints the counted paths and the values
// netlog-page-load-interval.mjs reads from it, which the test pins.
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import zlib from 'node:zlib';
import { fileURLToPath } from 'node:url';

import { chromeBinary } from '../../poor-network/chrome.mjs';
import { recordSession, startLink } from './browser-load.mjs';
import { DEVTOOLS_CLOCK_TOLERANCE_MS } from './devtools-netlog-correlation.mjs';
import { pageLoadFromNetlog } from './netlog-page-load-interval.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const FIXTURE = path.join(HERE, 'fixtures', 'netlog', 'cold-load.netlog.json.gz');
const COUNTED = ['/', '/static/a.css', '/static/app.js', '/api/sessions/status', '/api/events?tail=1'];
const BACKGROUND = ['/static/features/voice/voice-input.js'];

const PAGE = `<!doctype html><html><head><link rel="stylesheet" href="/static/a.css"></head><body>
<script src="/static/app.js"></script>
<script>
fetch('/api/sessions/status');
setTimeout(() => fetch('/api/events?tail=1'), 50);
window.addEventListener('load', () => requestIdleCallback(() => {
  fetch('/static/features/voice/voice-input.js');
}));
</script></body></html>`;

function serve() {
  const gzipped = zlib.gzipSync(Buffer.alloc(20000, 'a'));
  return http.createServer((req, res) => {
    if (req.url === '/') {
      res.writeHead(200, { 'content-type': 'text/html', 'cache-control': 'no-cache' }).end(PAGE);
    } else if (req.url.startsWith('/api/')) {
      setTimeout(() => {
        res.writeHead(200, {
          'content-type': 'application/json', 'content-encoding': 'gzip', 'cache-control': 'no-cache',
        }).end(gzipped);
      }, 100);
    } else {
      res.writeHead(200, { 'content-type': 'application/octet-stream', 'cache-control': 'no-cache' })
        .end(Buffer.alloc(5000, 'x'));
    }
  });
}

// Every DNS search domain in the log, in the resolver metadata and in the DNS config events, becomes a reserved name.
function redactSearchDomains(value) {
  if (Array.isArray(value)) return value.map(redactSearchDomains);
  if (value === null || typeof value !== 'object') return value;
  return Object.fromEntries(Object.entries(value).map(([key, inner]) => [
    key,
    key === 'search' && Array.isArray(inner) ? inner.map(() => 'example.invalid') : redactSearchDomains(inner),
  ]));
}

async function main() {
  const binary = chromeBinary();
  const server = serve();
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'netlog-fixture-'));
  const netLogPath = path.join(scratch, 'cold-load.netlog.json');
  try {
    const target = { host: '127.0.0.1', port: server.address().port };
    const link = await startLink({ serve: target, dir: path.join(scratch, 'tls') });
    try {
      const [devtoolsNavigation] = await recordSession({
        link,
        binary,
        accessKey: crypto.randomBytes(8).toString('hex'),
        profileDir: path.join(scratch, 'profile'),
        logPath: path.join(scratch, 'chrome.log'),
        netLogPath,
      }, async (navigate) => {
        const url = new URL('/', link.origin).href;
        return [await navigate(url, [...COUNTED, ...BACKGROUND])];
      });
      const netlog = redactSearchDomains(JSON.parse(fs.readFileSync(netLogPath, 'utf8')));
      const values = pageLoadFromNetlog(netlog, {
        origin: link.origin, documentPath: '/', counted: COUNTED, background: BACKGROUND, load: 0,
        devtoolsNavigations: [devtoolsNavigation], clockToleranceMs: DEVTOOLS_CLOCK_TOLERANCE_MS,
      });
      fs.mkdirSync(path.dirname(FIXTURE), { recursive: true });
      const redacted = Buffer.from(JSON.stringify(netlog));
      fs.writeFileSync(FIXTURE, zlib.gzipSync(redacted, { level: 9 }));
      console.log(`FIXTURE ${path.relative(HERE, FIXTURE)} bytes=${fs.statSync(FIXTURE).size} `
        + `raw_bytes=${redacted.length} events=${netlog.events.length} origin=${link.origin}`);
      console.log(`VALUES ${JSON.stringify(values)}`);
    } finally {
      await link.close();
    }
  } finally {
    server.close();
    fs.rmSync(scratch, { recursive: true, force: true });
  }
}

await main();
