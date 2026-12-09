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
    return await fetchVia(proxyPort, upstreamPort);
  } finally {
    await proxy.stop();
  }
}

// One CONNECT and one GET through the proxy listening on `proxyPort`. Resolves with the body bytes the browser side
// received, at the stream's end.
function fetchVia(proxyPort, upstreamPort) {
  return new Promise((resolve) => {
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

// Waits until `check` returns a truthy value and returns it. Fails after `timeoutMs`.
async function pollUntil(check, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const value = check();
    if (value) {
      return value;
    }
    if (Date.now() > deadline) {
      throw new Error(`timed out after ${timeoutMs} ms`);
    }
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
}

// Fetches the body through `proxyPort` as one tunnel to `authority`, and resolves with the bytes the browser side sent
// and the bytes it read in full, the CONNECT answer included.
function tunnelFetch(proxyPort, authority) {
  return new Promise((resolve, reject) => {
    const request = Buffer.from('GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n', 'latin1');
    const socket = net.connect(proxyPort, '127.0.0.1');
    let read = Buffer.alloc(0);
    let tunnelOpen = false;
    socket.on('data', (chunk) => {
      read = Buffer.concat([read, chunk]);
      if (!tunnelOpen && read.indexOf('\r\n\r\n') >= 0) {
        tunnelOpen = true;
        socket.write(request);
      }
    });
    socket.on('error', reject);
    socket.on('close', () => resolve({ sent: request.length, read: read.length }));
    socket.write(`CONNECT ${authority} HTTP/1.1\r\nHost: ${authority}\r\n\r\n`);
  });
}

// One tunnel's record, once it has closed: its target as the browser named it, its two times, and its two byte counts,
// which equal the bytes the browser side sent and read through it. The proxy's own counts equal the tunnel's.
async function assertTunnelRecord({ authority, upstreamPort, routes = {} }) {
  const proxy = new ShapingProxy({
    target: { host: '127.0.0.1', port: upstreamPort }, routes, link: FAST_LINK,
  });
  const proxyPort = await proxy.start();
  try {
    const before = Date.now();
    const fetched = await tunnelFetch(proxyPort, authority);
    const after = Date.now();
    const [tunnel] = await pollUntil(() => {
      const tunnels = proxy.tunnels();
      return tunnels.length === 1 && tunnels[0].endAt !== null ? tunnels : null;
    }, 5000);
    assert.equal(tunnel.target, authority, 'the record names the target the browser asked for');
    assert.ok(tunnel.startAt >= before && tunnel.startAt <= after, 'the tunnel starts inside the fetch');
    assert.ok(tunnel.endAt >= tunnel.startAt, 'the tunnel ends after it starts');
    assert.equal(tunnel.upstreamBytes, fetched.sent, 'the upstream bytes are the request the browser sent');
    assert.equal(tunnel.downstreamBytes, fetched.read, 'the downstream bytes are the CONNECT answer and the body');
    assert.deepEqual(proxy.counters(), { sent: tunnel.upstreamBytes, received: tunnel.downstreamBytes });
  } finally {
    await proxy.stop();
  }
}

test('a tunnel record carries its target host:port, two times and two byte counts', { timeout: 30000 }, async () => {
  const upstream = await startUpstream();
  try {
    const port = upstream.address().port;
    await assertTunnelRecord({ authority: `127.0.0.1:${port}`, upstreamPort: port });
  } finally {
    await new Promise((resolve) => upstream.close(resolve));
  }
});

// bytesBetween reads the quanta the link started, by their wall-clock start: over the whole run they give the counters,
// and a span that lies outside the traffic reads 0.
test('bytesBetween sums to the counters, and reads 0 outside the traffic', { timeout: 30000 }, async () => {
  const upstream = await startUpstream();
  const port = upstream.address().port;
  const proxy = new ShapingProxy({ target: { host: '127.0.0.1', port }, link: FAST_LINK });
  const proxyPort = await proxy.start();
  const startedAt = Date.now();
  try {
    await fetchVia(proxyPort, port);
    const endedAt = Date.now();
    const counters = proxy.counters();
    for (const dir of ['sent', 'received']) {
      assert.ok(counters[dir] > 0, `${dir} carried no bytes`);
      assert.equal(proxy.bytesBetween(dir, 0, Infinity), counters[dir], `${dir} spans do not sum to its counter`);
      assert.equal(proxy.bytesBetween(dir, 0, startedAt - 1000), 0, `${dir} counted bytes before the proxy started`);
      assert.equal(proxy.bytesBetween(dir, endedAt + 1000, Infinity), 0, `${dir} counted bytes after the fetch`);
    }
  } finally {
    await proxy.stop();
    await new Promise((resolve) => upstream.close(resolve));
  }
});

test('a tunnel record names the CONNECT authority, not the server the route reaches', { timeout: 30000 }, async () => {
  const upstream = await startUpstream();
  try {
    const port = upstream.address().port;
    await assertTunnelRecord({
      authority: 'alias.test:80', upstreamPort: port, routes: { 'alias.test:80': { host: '127.0.0.1', port } },
    });
  } finally {
    await new Promise((resolve) => upstream.close(resolve));
  }
});
