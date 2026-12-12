// Tests of the usage stub (dev/improve/usage-stub.mjs). Each case starts the stub on loopback with a test CA in a
// scratch directory, then reaches it the way the server does: a CONNECT through the proxy, a TLS handshake that trusts
// only the test CA, and one HTTP request inside the tunnel. A case therefore sees the same route, status and log line
// that a read of the mock home produces. A log line is compared after its time field: method, host, path and status.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import tls from 'node:tls';
import { after, before, test } from 'node:test';

import {
  STUB_USAGE_PERCENT,
  TOKEN_HOST,
  TOKEN_PATH,
  USAGE_HOST,
  USAGE_PATH,
  startUsageStub,
  usageBody,
} from './usage-stub.mjs';

const SCRATCH = fs.mkdtempSync(path.join(os.tmpdir(), 'usage-stub-test-'));
const LOG_PATH = path.join(SCRATCH, 'usage-stub.log');
const CA_DIR = path.join(SCRATCH, 'ca');
const TIMEOUT_MS = 20000;

let stub;

before(async () => {
  stub = await startUsageStub({ logPath: LOG_PATH, caDir: CA_DIR, port: 0 });
});

after(async () => {
  await stub.stop();
  fs.rmSync(SCRATCH, { recursive: true, force: true });
});

/**
 * One request through the stub, the way the server sends it: CONNECT to the host on port 443, then a TLS handshake that
 * trusts only the stub's CA, then the request inside the tunnel. Resolves to `{ status, body }`.
 */
function requestThroughStub(host, method, requestPath) {
  return new Promise((resolve, reject) => {
    const connect = http.request({
      host: '127.0.0.1',
      port: stub.port,
      method: 'CONNECT',
      path: `${host}:443`,
      headers: { host: `${host}:443` },
      timeout: TIMEOUT_MS,
    });
    connect.on('error', reject);
    connect.on('connect', (response, socket, head) => {
      if (response.statusCode !== 200) {
        socket.destroy();
        reject(new Error(`CONNECT ${host} answered ${response.statusCode}`));
        return;
      }
      if (head.length > 0) socket.unshift(head);
      const secure = tls.connect({ socket, servername: host, ca: fs.readFileSync(stub.caCert) }, () => {
        secure.write(`${method} ${requestPath} HTTP/1.1\r\nhost: ${host}\r\nconnection: close\r\n\r\n`);
      });
      secure.on('error', reject);
      const chunks = [];
      secure.on('data', (chunk) => chunks.push(chunk));
      secure.on('end', () => {
        const [head, ...bodyParts] = Buffer.concat(chunks).toString('utf8').split('\r\n\r\n');
        resolve({ status: Number(head.split(' ')[1]), body: bodyParts.join('\r\n\r\n') });
      });
    });
    connect.end();
  });
}

/** The log lines written so far, each as `[method, host, path, status]`. */
function logged() {
  const text = fs.existsSync(LOG_PATH) ? fs.readFileSync(LOG_PATH, 'utf8') : '';
  return text
    .split('\n')
    .filter((line) => line !== '')
    .map((line) => line.split(' '))
    .map((fields) => {
      assert.equal(fields.length, 5, `a log line has five fields: ${fields.join(' ')}`);
      assert.ok(!Number.isNaN(Date.parse(fields[0])), `the first field is a time: ${fields[0]}`);
      return fields.slice(1);
    });
}

test('the fixed reading is one number, and both usage windows carry it', () => {
  assert.equal(STUB_USAGE_PERCENT, 42);
  const body = JSON.parse(usageBody());
  assert.equal(body.fiveHour.utilization, STUB_USAGE_PERCENT);
  assert.equal(body.sevenDay.utilization, STUB_USAGE_PERCENT);
  assert.ok(Date.parse(body.fiveHour.resetsAt) > Date.now(), 'the five-hour window resets in the future');
});

test('the usage endpoint answers 200 with the fixed reading and logs it', { timeout: TIMEOUT_MS }, async () => {
  const response = await requestThroughStub(USAGE_HOST, 'GET', USAGE_PATH);
  assert.equal(response.status, 200);
  const body = JSON.parse(response.body);
  assert.equal(body.fiveHour.utilization, STUB_USAGE_PERCENT);
  assert.equal(body.sevenDay.utilization, STUB_USAGE_PERCENT);
  assert.deepEqual(
    logged().filter((line) => line[2] === USAGE_PATH),
    [['GET', USAGE_HOST, USAGE_PATH, '200']],
  );
});

test('the token endpoint is refused, so no renewal succeeds', { timeout: TIMEOUT_MS }, async () => {
  const response = await requestThroughStub(TOKEN_HOST, 'POST', TOKEN_PATH);
  assert.equal(response.status, 400);
  assert.match(response.body, /invalid_grant/);
  assert.deepEqual(
    logged().filter((line) => line[2] === TOKEN_PATH),
    [['POST', TOKEN_HOST, TOKEN_PATH, '400']],
  );
});

test('any other path on a stub host is refused and logged', { timeout: TIMEOUT_MS }, async () => {
  const response = await requestThroughStub(USAGE_HOST, 'GET', '/api/oauth/other');
  assert.equal(response.status, 403);
  assert.deepEqual(
    logged().filter((line) => line[2] === '/api/oauth/other'),
    [['GET', USAGE_HOST, '/api/oauth/other', '403']],
  );
});

test('a CONNECT to any other host is refused and logged, and no tunnel opens', { timeout: TIMEOUT_MS }, async () => {
  const refused = await new Promise((resolve, reject) => {
    const connect = http.request({
      host: '127.0.0.1',
      port: stub.port,
      method: 'CONNECT',
      path: 'example.invalid:443',
      headers: { host: 'example.invalid:443' },
      timeout: TIMEOUT_MS,
    });
    connect.on('error', reject);
    connect.on('connect', (response, socket) => {
      socket.destroy();
      resolve(response.statusCode);
    });
    connect.end();
  });
  assert.equal(refused, 403);
  assert.deepEqual(
    logged().filter((line) => line[1] === 'example.invalid'),
    [['CONNECT', 'example.invalid', '-', '403']],
  );
});

test('stop closes an open CONNECT tunnel', { timeout: TIMEOUT_MS }, async () => {
  const tunnelStub = await startUsageStub({
    logPath: path.join(SCRATCH, 'open-tunnel.log'),
    caDir: path.join(SCRATCH, 'open-tunnel-ca'),
    port: 0,
  });
  let tunnelSocket;
  let stopPromise;
  let stopped = false;
  try {
    tunnelSocket = await new Promise((resolve, reject) => {
      const connect = http.request({
        host: '127.0.0.1',
        port: tunnelStub.port,
        method: 'CONNECT',
        path: `${USAGE_HOST}:443`,
        headers: { host: `${USAGE_HOST}:443` },
        timeout: TIMEOUT_MS,
      });
      connect.on('error', reject);
      connect.on('connect', (response, socket) => {
        if (response.statusCode !== 200) {
          socket.destroy();
          reject(new Error(`CONNECT ${USAGE_HOST} answered ${response.statusCode}`));
          return;
        }
        resolve(socket);
      });
      connect.end();
    });

    stopPromise = tunnelStub.stop();
    let timeout;
    stopped = await Promise.race([
      stopPromise.then(() => true),
      new Promise((resolve) => {
        timeout = setTimeout(() => resolve(false), TIMEOUT_MS / 2);
      }),
    ]);
    clearTimeout(timeout);
  } finally {
    tunnelSocket?.destroy();
    if (stopPromise) {
      await stopPromise;
    } else {
      await tunnelStub.stop();
    }
  }
  assert.equal(stopped, true, 'stop resolves while the client still holds the CONNECT tunnel');
});

test('the stub binds loopback only', () => {
  assert.equal(stub.address, '127.0.0.1');
});
