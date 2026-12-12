// The usage stub of a mock-home read: a loopback HTTPS proxy that answers the Claude usage endpoint with one fixed
// reading.
//
// The server reaches the two Anthropic OAuth hosts through HTTPS_PROXY, and trusts SSL_CERT_FILE for them. The stub is
// that proxy. It accepts a CONNECT to either host, terminates TLS with a test CA, and answers each request itself.
// Nothing is forwarded: the stub opens no outbound connection.
//
//   GET  api.anthropic.com/api/oauth/usage    200, the fixed reading in both windows (STUB_USAGE_PERCENT)
//   POST platform.claude.com/v1/oauth/token   400 invalid_grant, so no token renewal can succeed
//   anything else                             403
//
// Each request writes one log line, `<time> <method> <host> <path> <status>`. A CONNECT line carries `-` as its path,
// and a TLS handshake that the client refuses writes `<time> TLS - - <code>`, so a client that does not trust the test
// CA shows in the log and not as an absence of lines.
//
// Run as a program, the stub prints `LISTENING <port>` once it accepts connections, and runs until SIGTERM:
//   node dev/improve/usage-stub.mjs --log <file> --ca-dir <dir> [--port <n>]
// usage-stub-env.sh starts it that way for a read, and usage-read-check.sh reads its log back.

import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import https from 'node:https';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

// The one fixed reading. Both windows carry it, so the row and its summary show this number whichever window it reads.
export const STUB_USAGE_PERCENT = 42;
export const USAGE_HOST = 'api.anthropic.com';
export const USAGE_PATH = '/api/oauth/usage';
export const TOKEN_HOST = 'platform.claude.com';
export const TOKEN_PATH = '/v1/oauth/token';

const LISTEN_HOST = '127.0.0.1';
const STUB_HOSTS = new Set([USAGE_HOST, TOKEN_HOST]);
const FIVE_HOURS_MS = 5 * 60 * 60 * 1000;
const SEVEN_DAYS_MS = 7 * 24 * 60 * 60 * 1000;

/** The usage body: the fixed utilization in each window, with a reset time ahead of `now`. */
export function usageBody(now = new Date()) {
  const window = (lengthMs) => ({
    utilization: STUB_USAGE_PERCENT,
    resetsAt: new Date(now.getTime() + lengthMs).toISOString(),
  });
  return JSON.stringify({ fiveHour: window(FIVE_HOURS_MS), sevenDay: window(SEVEN_DAYS_MS) });
}

/** The response for one request: its status, content type and body. */
export function route(method, host, pathname) {
  if (method === 'GET' && host === USAGE_HOST && pathname === USAGE_PATH) {
    return { status: 200, type: 'application/json', body: usageBody() };
  }
  if (host === TOKEN_HOST && pathname === TOKEN_PATH) {
    return {
      status: 400,
      type: 'application/json',
      body: '{"error":"invalid_grant","error_description":"usage stub refuses token renewal"}',
    };
  }
  return { status: 403, type: 'text/plain', body: 'usage stub refuses this request\n' };
}

/** Writes the test CA and a leaf certificate for both hosts into `dir`, and returns the CA's certificate path. */
export function makeTestCa(dir) {
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  const curve = ['-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-nodes'];
  const caKey = path.join(dir, 'ca.key');
  const caCert = path.join(dir, 'ca.pem');
  const leafKey = path.join(dir, 'leaf.key');
  const leafCsr = path.join(dir, 'leaf.csr');
  const leafCert = path.join(dir, 'leaf.pem');
  const extFile = path.join(dir, 'leaf.ext');
  fs.writeFileSync(
    extFile,
    [
      'basicConstraints=critical,CA:FALSE',
      'keyUsage=critical,digitalSignature,keyEncipherment',
      'extendedKeyUsage=serverAuth',
      `subjectAltName=DNS:${USAGE_HOST},DNS:${TOKEN_HOST}`,
      '',
    ].join('\n'),
  );
  openssl([
    'req', '-x509', ...curve,
    '-keyout', caKey, '-out', caCert, '-days', '2', '-subj', '/CN=usage stub test CA',
    '-addext', 'basicConstraints=critical,CA:TRUE',
    '-addext', 'keyUsage=critical,keyCertSign,cRLSign',
  ]);
  openssl(['req', ...curve, '-keyout', leafKey, '-out', leafCsr, '-subj', `/CN=${USAGE_HOST}`]);
  openssl([
    'x509', '-req', '-in', leafCsr, '-CA', caCert, '-CAkey', caKey, '-CAcreateserial',
    '-out', leafCert, '-days', '2', '-extfile', extFile,
  ]);
  return { caCert, key: fs.readFileSync(leafKey, 'utf8'), cert: fs.readFileSync(leafCert, 'utf8') };
}

function openssl(args) {
  try {
    execFileSync('openssl', args, { stdio: ['ignore', 'ignore', 'pipe'] });
  } catch (error) {
    throw new Error(`openssl ${args[0]} failed: ${error.stderr}`, { cause: error });
  }
}

/** Appends one log line. The write is synchronous, so the line is in the file when the response leaves. */
function logLine(logPath, method, host, pathname, status) {
  fs.appendFileSync(logPath, `${new Date().toISOString()} ${method} ${host} ${pathname} ${status}\n`);
}

/**
 * Starts the stub on loopback. `port` 0 takes a free port. Resolves to `{ address, port, caCert, logPath, stop }`;
 * `stop` closes the proxy and its open connections.
 */
export async function startUsageStub({ logPath, caDir, port = 0 }) {
  const ca = makeTestCa(caDir);
  // The log exists from the start, so a read that sends no request still has an empty log to count.
  fs.closeSync(fs.openSync(logPath, 'a'));
  const tlsServer = https.createServer({ key: ca.key, cert: ca.cert }, (req, res) => {
    const host = hostOf(req.headers.host);
    const pathname = req.url.split('?')[0];
    // The request body is read to its end before the answer, so a POST's body never stays unread on the socket.
    req.resume();
    req.on('end', () => {
      const { status, type, body } = route(req.method, host, pathname);
      logLine(logPath, req.method, host, pathname, status);
      res.writeHead(status, { 'content-type': type, 'content-length': Buffer.byteLength(body), connection: 'close' });
      res.end(body);
    });
  });
  tlsServer.on('tlsClientError', (error) => {
    logLine(logPath, 'TLS', '-', '-', error.code ?? error.message);
  });

  const tunnelSockets = new Set();
  const proxy = http.createServer((req, res) => {
    logLine(logPath, req.method, hostOf(req.headers.host), req.url.split('?')[0], 403);
    res.writeHead(403, { 'content-type': 'text/plain', connection: 'close' });
    res.end('usage stub accepts only CONNECT tunnels\n');
  });
  proxy.on('connect', (req, clientSocket, head) => {
    const separator = req.url.lastIndexOf(':');
    const host = req.url.slice(0, separator);
    const tunnelPort = req.url.slice(separator + 1);
    if (!STUB_HOSTS.has(host) || tunnelPort !== '443') {
      logLine(logPath, 'CONNECT', host, '-', 403);
      clientSocket.end('HTTP/1.1 403 Forbidden\r\nconnection: close\r\ncontent-length: 0\r\n\r\n');
      return;
    }
    logLine(logPath, 'CONNECT', host, '-', 200);
    clientSocket.write('HTTP/1.1 200 Connection Established\r\n\r\n');
    if (head.length > 0) {
      clientSocket.unshift(head);
    }
    tunnelSockets.add(clientSocket);
    clientSocket.once('close', () => tunnelSockets.delete(clientSocket));
    // The tunnel carries the client's TLS handshake, so the TLS server takes the socket as a new connection.
    tlsServer.emit('connection', clientSocket);
  });
  proxy.on('clientError', (error, socket) => {
    process.stderr.write(`usage stub: client error: ${error.message}\n`);
    socket.destroy();
  });

  await new Promise((resolve, reject) => {
    proxy.once('error', reject);
    proxy.listen(port, LISTEN_HOST, resolve);
  });
  return {
    address: proxy.address().address,
    port: proxy.address().port,
    caCert: ca.caCert,
    logPath,
    stop: () =>
      new Promise((resolve) => {
        proxy.close(resolve);
        proxy.closeAllConnections();
        for (const socket of tunnelSockets) {
          socket.destroy();
        }
      }),
  };
}

/** The host of a Host header, without its port. */
function hostOf(header) {
  return (header ?? '').split(':')[0];
}

function parseArgs(argv) {
  const options = { logPath: null, caDir: null, port: 0 };
  for (let index = 0; index < argv.length; index += 2) {
    const value = argv[index + 1];
    if (value === undefined) {
      throw new Error(`${argv[index]} takes a value`);
    }
    if (argv[index] === '--log') options.logPath = value;
    else if (argv[index] === '--ca-dir') options.caDir = value;
    else if (argv[index] === '--port') options.port = Number(value);
    else throw new Error(`unknown option ${argv[index]}`);
  }
  if (!options.logPath || !options.caDir) {
    throw new Error('usage: usage-stub.mjs --log <file> --ca-dir <dir> [--port <n>]');
  }
  return options;
}

async function main() {
  const options = parseArgs(process.argv.slice(2));
  const stub = await startUsageStub(options);
  process.stdout.write(`LISTENING ${stub.port}\n`);
  const shutdown = () => stub.stop().then(() => process.exit(0));
  process.on('SIGTERM', shutdown);
  process.on('SIGINT', shutdown);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch((error) => {
    process.stderr.write(`usage stub: ${error.stack}\n`);
    process.exit(1);
  });
}
