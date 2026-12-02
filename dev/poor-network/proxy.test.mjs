// Tests of the shaping proxy that need no Chrome and no real-time link. Each fetch runs on a fast link, so the test
// stays under the unit-test time gate (dev/check-unit-test-time.mjs). The real-time link is tested in
// proxy.integration.test.mjs.

import assert from 'node:assert/strict';
import http from 'node:http';
import net from 'node:net';
import { test } from 'node:test';

import { LINK } from './profile.mjs';
import { ShapingProxy } from './proxy.mjs';

// The body of a `Connection: close` answer. The response, head and body together, is not a whole number of 1 KB
// quanta, so its last quantum is a partial one.
const BODY = Buffer.alloc(35973);
for (let i = 0; i < BODY.length; i++) {
  BODY[i] = (i * 31 + 7) & 0xff;
}

// 10 MB/s with a 20 ms round trip. The link's quanta leave about a millisecond apart, so one fetch takes about 80 ms,
// under the time gate. The race between the end marker and the last quantum is timer-order dependent: a fetch on this
// link loses its last quantum in most runs of the unfixed proxy, so each test is one independent fetch.
const FAST_LINK = { ...LINK, bytesPerSecond: 10_000_000, roundTripMs: 20 };
const FETCHES = 10;

function startUpstream() {
  return new Promise((resolve) => {
    const server = http.createServer((request, response) => {
      response.writeHead(200, {
        'Content-Type': 'application/octet-stream',
        'Content-Length': BODY.length,
        Connection: 'close',
      });
      response.end(BODY);
    });
    server.listen(0, '127.0.0.1', () => resolve(server));
  });
}

// Fetches the body through a proxy of its own: a CONNECT tunnel, then one GET with `Connection: close`. Resolves with
// the body bytes the browser side received, which are fewer when the proxy ends the stream early.
async function fetchThroughProxy(upstreamPort) {
  const proxy = new ShapingProxy({ target: { host: '127.0.0.1', port: upstreamPort }, link: FAST_LINK });
  const proxyPort = await proxy.start();
  try {
    return await new Promise((resolve) => {
      const socket = net.connect(proxyPort, '127.0.0.1');
      let received = Buffer.alloc(0);
      let tunnelOpen = false;
      socket.on('data', (chunk) => {
        received = Buffer.concat([received, chunk]);
        if (tunnelOpen) {
          return;
        }
        const end = received.indexOf('\r\n\r\n');
        if (end >= 0) {
          tunnelOpen = true;
          received = received.subarray(end + 4);
          socket.write('GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n');
        }
      });
      socket.on('error', () => {});
      socket.on('close', () => {
        const head = received.indexOf('\r\n\r\n');
        resolve(head < 0 ? Buffer.alloc(0) : received.subarray(head + 4));
      });
      socket.write(`CONNECT 127.0.0.1:${upstreamPort} HTTP/1.1\r\nHost: 127.0.0.1:${upstreamPort}\r\n\r\n`);
    });
  } finally {
    await proxy.stop();
  }
}

for (let fetch = 1; fetch <= FETCHES; fetch++) {
  test(`a Connection: close body (fetch ${fetch}) arrives whole through the proxy`, { timeout: 30000 }, async () => {
    const upstream = await startUpstream();
    try {
      const body = await fetchThroughProxy(upstream.address().port);
      assert.equal(BODY.length - body.length, 0, `${BODY.length - body.length} of ${BODY.length} bytes missing`);
      assert.ok(body.equals(BODY), 'the fetched body differs from the body the upstream sent');
    } finally {
      await new Promise((resolve) => upstream.close(resolve));
    }
  });
}
