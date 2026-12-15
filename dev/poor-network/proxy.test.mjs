// Tests of the shaping proxy that need no Chrome and no real-time link. Each fetch runs on a fast link, so the test
// stays under the unit-test time gate (dev/check-unit-test-time.mjs). The real-time link is tested in
// proxy.integration.test.mjs.

import assert from 'node:assert/strict';
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { after, before, describe, test } from 'node:test';

import { LINK } from './profile.mjs';
import { ShapingProxy } from './proxy.mjs';
import { LoopbackSynDropper } from './syn-dropper.mjs';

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

// The spike schedule reads performance.now, so the test sets that clock: two navigations of one session, at 26 s and
// at 29 s after one proxy start.
test('a navigation that restarts the spike clock sees no spike in its first 30 s, at 26 s and at 29 s', async (t) => {
  const NAVIGATION_MS = 30_000;
  let now = 100_000;
  t.mock.method(performance, 'now', () => now);
  const proxy = new ShapingProxy({ target: { host: '127.0.0.1', port: 1 } });
  await proxy.start();
  try {
    // The first spike comes 30 s after the start, so the navigation at 26 s meets it without a restart.
    now += 26_000;
    assert.ok(
      proxy.holdEndWithin(now, NAVIGATION_MS) > now,
      'without a restart, the navigation at 26 s meets the spike',
    );
    proxy.restartSpikeClock();
    assert.equal(proxy.holdEndWithin(now, NAVIGATION_MS), 0, 'the navigation at 26 s sees a spike after the restart');
    now += 3_000;
    proxy.restartSpikeClock();
    assert.equal(proxy.holdEndWithin(now, NAVIGATION_MS), 0, 'the navigation at 29 s sees a spike after the restart');
  } finally {
    await proxy.stop();
  }
});

// The loopback SYN dropper with an injected iptables runner: no test runs sudo or changes the host's rules.
describe('the loopback SYN dropper, with an injected iptables runner', () => {
  const TAG_PREFIX = 'charliebot-syn-drop';
  const SELF = process.pid;
  const SELF_START = '777000111';
  const HANDLED = ['exit', 'SIGINT', 'SIGTERM', 'SIGHUP'];

  let savedPath;
  let stubDir;
  before(() => {
    // A `sudo` stub on PATH fails any call that bypasses the injection, so such a call fails its test instead of
    // reaching the firewall.
    stubDir = mkdtempSync(path.join(os.tmpdir(), 'syn-dropper-unit-'));
    writeFileSync(path.join(stubDir, 'sudo'), '#!/bin/sh\necho "unit test reached real sudo: $*" >&2\nexit 1\n');
    chmodSync(path.join(stubDir, 'sudo'), 0o755);
    savedPath = process.env.PATH;
    process.env.PATH = `${stubDir}${path.delimiter}${savedPath}`;
  });
  after(() => {
    process.env.PATH = savedPath;
    rmSync(stubDir, { recursive: true, force: true });
  });

  // The SYN match for one port: the arguments the insert, the existence check and the delete share.
  function match(port) {
    return ['-p', 'tcp', '-d', '127.0.0.1/32', '--dport', String(port), '--tcp-flags', 'SYN,RST,ACK', 'SYN'];
  }

  function taggedRule(port, pid, startTime) {
    return [...match(port), '-m', 'comment', '--comment', `${TAG_PREFIX}:pid=${pid}:start=${startTime}`, '-j', 'DROP'];
  }

  function untaggedRule(port) {
    return [...match(port), '-m', 'comment', '--comment', 'hand made', '-j', 'DROP'];
  }

  // A fake OUTPUT chain. Rules are token lists. -D matches a rule token for token, as iptables does, so a tagged rule
  // does not match a spec without its comment. -S quotes a comment that holds a space, as iptables does.
  function fakeChain() {
    const rules = [];
    const calls = [];
    const render = (tokens) => tokens
      .map((token, i) => (tokens[i - 1] === '--comment' && token.includes(' ') ? `"${token}"` : token))
      .join(' ');
    const same = (a, b) => a.length === b.length && a.every((token, i) => token === b[i]);
    const run = (args) => {
      calls.push(args);
      if (args[0] === '-L' || args[0] === '-S') {
        const lines = rules.map((rule) => `-A OUTPUT ${render(rule)}`);
        return { status: 0, stdout: ['-P OUTPUT ACCEPT', ...lines].join('\n') + '\n', stderr: '' };
      }
      if (args[0] === '-I') {
        rules.unshift(args.slice(3));
        return { status: 0, stdout: '', stderr: '' };
      }
      const index = rules.findIndex((rule) => same(rule, args.slice(2)));
      if (args[0] === '-D') {
        if (index < 0) {
          return { status: 1, stdout: '', stderr: 'Bad rule (does a matching rule exist in that chain?).\n' };
        }
        rules.splice(index, 1);
        return { status: 0, stdout: '', stderr: '' };
      }
      throw new Error(`fake iptables: unexpected arguments ${args.join(' ')}`);
    };
    return { rules, calls, run };
  }

  // Owner processes by pid. A pid absent from the table has no process; the test's own pid is always alive.
  function fakeOwners(entries) {
    const table = new Map([[SELF, { state: 'S', startTime: SELF_START }], ...entries]);
    return (pid) => table.get(Number(pid)) ?? null;
  }

  function dropOptions(chain, { owners = [], logs = [] } = {}) {
    return { runIptables: chain.run, readOwner: fakeOwners(owners), log: (line) => logs.push(line) };
  }

  function handlerCounts() {
    return Object.fromEntries(HANDLED.map((event) => [event, process.listenerCount(event)]));
  }

  const portsOf = (rules) => rules.map((rule) => rule[rule.indexOf('--dport') + 1]);

  test('drop() inserts one DROP rule for the port, tagged with its owner pid and start time', () => {
    const chain = fakeChain();
    const dropper = new LoopbackSynDropper(40002, dropOptions(chain));
    dropper.drop();
    try {
      assert.equal(chain.rules.length, 1);
      const [rule] = chain.rules;
      assert.deepEqual(portsOf(chain.rules), ['40002']);
      const comment = rule[rule.indexOf('--comment') + 1];
      assert.ok(comment?.startsWith(TAG_PREFIX), `the inserted rule's comment "${comment}" lacks the owner tag`);
      assert.ok(comment.includes(`pid=${SELF}:`), `the comment "${comment}" does not name pid ${SELF}`);
      assert.ok(comment.includes(`start=${SELF_START}`), `the comment "${comment}" does not name the start time`);
      assert.equal(rule.at(-1), 'DROP');
    } finally {
      dropper.restore();
    }
  });

  test('restore() deletes exactly the rule that drop() inserted', () => {
    const chain = fakeChain();
    const dropper = new LoopbackSynDropper(40002, dropOptions(chain));
    dropper.drop();
    dropper.restore();
    assert.equal(chain.rules.length, 0);
    const inserted = chain.calls.find((args) => args[0] === '-I');
    const deleted = chain.calls.find((args) => args[0] === '-D');
    assert.deepEqual(deleted.slice(2), inserted.slice(3));
  });

  test('drop() deletes tagged rules whose owner has exited, and logs each port and owner', () => {
    const chain = fakeChain();
    chain.rules.push(taggedRule(40001, 999991, '555'));
    chain.rules.push(taggedRule(40004, 999993, '333'));
    const logs = [];
    const owners = [[999993, { state: 'Z', startTime: '333' }]];
    const dropper = new LoopbackSynDropper(40002, dropOptions(chain, { owners, logs }));
    dropper.drop();
    try {
      assert.deepEqual(portsOf(chain.rules), ['40002'], 'the rules of exited owners were not removed');
      assert.equal(logs.length, 2, `expected one log line per deletion, got ${JSON.stringify(logs)}`);
      assert.ok(logs.some((line) => line.includes('40001') && line.includes('999991')), JSON.stringify(logs));
      assert.ok(logs.some((line) => line.includes('40004') && line.includes('999993')), JSON.stringify(logs));
    } finally {
      dropper.restore();
    }
  });

  test('drop() deletes a tagged rule whose pid now runs another process (start time differs)', () => {
    const chain = fakeChain();
    chain.rules.push(taggedRule(40001, 999992, '111'));
    const logs = [];
    const owners = [[999992, { state: 'S', startTime: '222' }]];
    const dropper = new LoopbackSynDropper(40002, dropOptions(chain, { owners, logs }));
    dropper.drop();
    try {
      assert.deepEqual(portsOf(chain.rules), ['40002']);
      assert.equal(logs.length, 1);
      assert.ok(logs[0].includes('40001') && logs[0].includes('999992'), logs[0]);
    } finally {
      dropper.restore();
    }
  });

  test('drop() keeps an untagged rule and a tagged rule whose owner is alive', () => {
    const chain = fakeChain();
    chain.rules.push(untaggedRule(40003));
    chain.rules.push(taggedRule(40005, 999994, '444'));
    const logs = [];
    const owners = [[999994, { state: 'S', startTime: '444' }]];
    const dropper = new LoopbackSynDropper(40002, dropOptions(chain, { owners, logs }));
    dropper.drop();
    try {
      assert.deepEqual(portsOf(chain.rules), ['40002', '40003', '40005']);
      assert.deepEqual(logs, []);
    } finally {
      dropper.restore();
    }
  });

  test('drop() refuses a port with an untagged drop rule already in place, and inserts nothing', () => {
    const chain = fakeChain();
    chain.rules.push([...match(40002), '-j', 'DROP']);
    const dropper = new LoopbackSynDropper(40002, dropOptions(chain));
    assert.throws(() => dropper.drop(), /already exists/);
    assert.equal(chain.rules.length, 1);
  });

  test('drop() inserts beside a UDP drop rule on the same port number, which is not a TCP duplicate', () => {
    const chain = fakeChain();
    chain.rules.push(['-p', 'udp', '-d', '127.0.0.1/32', '--dport', '40002', '-j', 'DROP']);
    const dropper = new LoopbackSynDropper(40002, dropOptions(chain));
    dropper.drop();
    try {
      assert.equal(chain.rules.length, 2);
    } finally {
      dropper.restore();
    }
  });

  test('drop() refuses a port that a tagged rule of a live owner already drops, and inserts nothing', () => {
    const chain = fakeChain();
    chain.rules.push(taggedRule(40002, 999995, '666'));
    const owners = [[999995, { state: 'S', startTime: '666' }]];
    const dropper = new LoopbackSynDropper(40002, dropOptions(chain, { owners }));
    assert.throws(() => dropper.drop(), /already exists/);
    assert.equal(chain.rules.length, 1);
  });

  test('a second drop() throws without a second rule, and restore() without a drop() throws', () => {
    const chain = fakeChain();
    const dropper = new LoopbackSynDropper(40002, dropOptions(chain));
    assert.throws(() => dropper.restore(), /is not active/);
    dropper.drop();
    try {
      assert.throws(() => dropper.drop(), /is already active/);
      assert.equal(chain.rules.length, 1);
    } finally {
      dropper.restore();
    }
  });

  test('a restore() whose delete fails keeps the drop active, so a later restore() removes the rule', () => {
    const chain = fakeChain();
    const baseline = handlerCounts();
    const dropper = new LoopbackSynDropper(40002, dropOptions(chain));
    dropper.drop();
    const inserted = chain.rules.splice(0);
    assert.throws(() => dropper.restore(), /exited 1/);
    assert.deepEqual(
      handlerCounts(),
      Object.fromEntries(HANDLED.map((event) => [event, baseline[event] + 1])),
      'the failed restore() removed the handlers of a drop that is still active',
    );
    chain.rules.push(...inserted);
    dropper.restore();
    assert.equal(chain.rules.length, 0);
    assert.deepEqual(handlerCounts(), baseline);
  });

  test('exit and signal handlers exist only while a rule is active', () => {
    const chain = fakeChain();
    const baseline = handlerCounts();
    const dropper = new LoopbackSynDropper(40002, dropOptions(chain));
    dropper.drop();
    try {
      assert.deepEqual(handlerCounts(), Object.fromEntries(HANDLED.map((event) => [event, baseline[event] + 1])));
    } finally {
      dropper.restore();
    }
    assert.deepEqual(handlerCounts(), baseline);
  });
});
