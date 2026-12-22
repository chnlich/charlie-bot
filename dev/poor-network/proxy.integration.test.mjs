// Tests of the shaping proxy against a loopback server, in real time. Each transfer is sized so one test takes seconds.
// The tolerance: a transfer may run 15% longer than its link time plus 300 ms, which covers the connect and the timer
// resolution; it may not run shorter than 90% of its link time.

import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import net from 'node:net';
import readline from 'node:readline';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { LINK } from './profile.mjs';
import { ShapingProxy } from './proxy.mjs';
import { LoopbackSynDropper } from './syn-dropper.mjs';

const BPS = LINK.bytesPerSecond;
const RELAY = fileURLToPath(new URL('./relay.mjs', import.meta.url));

// A blackout and the SYN dropper change the host's firewall through `sudo -n iptables`. Each test that reaches either
// one skips, with the reason, where that command does not work: a command of dev/remote-run cannot gain privileges.
const SUDO_PROBE = spawnSync('sudo', ['-n', 'iptables', '-w', '-S', 'OUTPUT'], { encoding: 'utf8' });
const SUDO_SKIP = SUDO_PROBE.status === 0
  ? false
  : `sudo -n iptables -w -S OUTPUT does not work here (status ${SUDO_PROBE.status}: `
    + `${SUDO_PROBE.error?.message ?? SUDO_PROBE.stderr.trim()})`;

// A loopback server. A tunnel names itself with its first line, `ID <label>`, and the server counts the bytes after it
// per label. A `GET <n>` request in the data gets n bytes back on the same connection.
async function startTarget() {
  const received = new Map();
  const server = net.createServer((socket) => {
    let label = null;
    let head = '';
    socket.on('data', (chunk) => {
      let body = chunk;
      if (label === null) {
        head += chunk.toString('latin1');
        const end = head.indexOf('\n');
        if (end < 0) {
          return;
        }
        label = head.slice(3, end).trim();
        body = Buffer.from(head.slice(end + 1), 'latin1');
        head = '';
        received.set(label, 0);
      }
      received.set(label, received.get(label) + body.length);
      const match = /GET (\d+)/.exec(body.toString('latin1'));
      if (match) {
        socket.write(Buffer.alloc(Number(match[1]), 0x78));
      }
    });
    socket.on('error', () => {});
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return {
    port: server.address().port,
    received,
    close: () => new Promise((resolve) => server.close(resolve)),
  };
}

// Opens a tunnel through the proxy to the target and names it. Resolves with the socket once the proxy answers 200.
function tunnel(proxyPort, targetPort, label) {
  return tunnelTo(proxyPort, `127.0.0.1:${targetPort}`, label);
}

// Opens a tunnel through the proxy to `authority` (`host:port`) and names it. Resolves with the socket once the proxy
// answers 200; rejects when the proxy refuses the authority.
function tunnelTo(proxyPort, authority, label) {
  return new Promise((resolve, reject) => {
    const socket = net.connect(proxyPort, '127.0.0.1');
    socket.once('error', reject);
    socket.write(`CONNECT ${authority} HTTP/1.1\r\nHost: ${authority}\r\n\r\n`);
    let head = Buffer.alloc(0);
    const onData = (chunk) => {
      head = Buffer.concat([head, chunk]);
      const end = head.indexOf('\r\n\r\n');
      if (end < 0) {
        return;
      }
      socket.off('data', onData);
      if (!head.subarray(0, end).toString('latin1').startsWith('HTTP/1.1 200')) {
        reject(new Error('the proxy refused the tunnel'));
        return;
      }
      socket.write(`ID ${label}\n`);
      resolve(socket);
    };
    socket.on('data', onData);
  });
}

// Resolves with the time when the target has counted `bytes` for `label`.
function untilReceived(target, label, bytes) {
  return new Promise((resolve) => {
    const check = () => {
      if ((target.received.get(label) ?? 0) >= bytes) {
        resolve(performance.now());
        return;
      }
      setTimeout(check, 10);
    };
    check();
  });
}

function assertWithin(actualMs, expectedMs, label) {
  const low = expectedMs * 0.9;
  const high = expectedMs * 1.15 + 300;
  assert.ok(
    actualMs >= low && actualMs <= high,
    `${label}: ${actualMs.toFixed(0)} ms outside [${low.toFixed(0)}, ${high.toFixed(0)}]`,
  );
}

// Starts the relay entry against a target. Resolves with the child and the port of the address the relay printed.
async function startRelay(targetPort) {
  const child = spawn(process.execPath, [RELAY, '--target', `http://127.0.0.1:${targetPort}`], {
    stdio: ['ignore', 'pipe', 'inherit'],
  });
  const lines = readline.createInterface({ input: child.stdout });
  const [first] = await once(lines, 'line');
  lines.close();
  return { child, port: Number(new URL(first).port) };
}

test('a route reaches its own server over the same link; other authorities are refused', { timeout: 60000 }, async () => {
  const target = await startTarget();
  const asset = await startTarget();
  const proxy = new ShapingProxy({
    target: { host: '127.0.0.1', port: target.port },
    routes: { 'cdn.example:443': { host: '127.0.0.1', port: asset.port } },
  });
  const proxyPort = await proxy.start();
  try {
    const socket = await tunnelTo(proxyPort, 'cdn.example:443', 'asset');
    socket.write('GET 10');
    await untilReceived(asset, 'asset', 6);
    assert.equal(target.received.has('asset'), false, 'the route does not reach the bench server');
    socket.destroy();
    await assert.rejects(tunnelTo(proxyPort, 'other.example:443', 'refused'));
  } finally {
    await proxy.stop();
    await target.close();
    await asset.close();
  }
});

test('a scheduled reset window resets the open tunnels when it starts', { skip: SUDO_SKIP, timeout: 60000 }, async () => {
  const target = await startTarget();
  const proxy = new ShapingProxy({ target: { host: '127.0.0.1', port: target.port } });
  const proxyPort = await proxy.start();
  try {
    const socket = await tunnel(proxyPort, target.port, 'scheduled');
    const reset = new Promise((resolve) => socket.once('error', resolve));
    const scheduledAt = performance.now();
    proxy.schedule([{ at: 300, seconds: 1, mode: 'reset' }]);
    const error = await reset;
    assert.equal(error.code, 'ECONNRESET');
    assert.ok(performance.now() - scheduledAt >= 280, 'the reset waits for its start');
  } finally {
    await proxy.stop();
    await target.close();
  }
});

test('the relay entry carries a tunnel over the bench link and stops on SIGTERM', { timeout: 60000 }, async () => {
  const target = await startTarget();
  const { child, port } = await startRelay(target.port);
  const exited = once(child, 'exit');
  try {
    const bytes = 25000;
    const socket = await tunnel(port, target.port, 'relay');
    await new Promise((resolve) => setTimeout(resolve, 100));
    const start = performance.now();
    socket.write(Buffer.alloc(bytes, 0x61));
    const done = await untilReceived(target, 'relay', bytes);
    assertWithin(done - start, (bytes / BPS) * 1000 + LINK.roundTripMs / 2, '25 KB through the relay');
    socket.destroy();
    child.kill('SIGTERM');
    const [code] = await exited;
    assert.equal(code, 0);
    await assert.rejects(tunnel(port, target.port, 'late'));
  } finally {
    child.kill('SIGKILL');
    await target.close();
  }
});

test('the relay entry refuses a target without an http port and prints no address', { timeout: 60000 }, async () => {
  const child = spawn(process.execPath, [RELAY, '--target', 'http://127.0.0.1'], { stdio: 'pipe' });
  let stdout = '';
  let stderr = '';
  child.stdout.on('data', (chunk) => {
    stdout += chunk;
  });
  child.stderr.on('data', (chunk) => {
    stderr += chunk;
  });
  const [code] = await once(child, 'close');
  assert.notEqual(code, 0);
  assert.notEqual(stderr, '');
  assert.equal(stdout, '');
});

// A proxy on the bench link, torn down on every path.
async function withProxy(body) {
  const target = await startTarget();
  const proxy = new ShapingProxy({ target: { host: '127.0.0.1', port: target.port } });
  const port = await proxy.start();
  try {
    return await body({ proxy, port, target });
  } finally {
    await proxy.stop();
    await target.close();
  }
}

test('a blackout drops the SYN until the client TCP stack retries after restore', { skip: SUDO_SKIP, timeout: 70000 }, async () => {
  await withProxy(async ({ proxy, port, target }) => {
    const blackoutSeconds = LINK.blackoutSeconds;
    const started = performance.now();
    proxy.schedule([{ at: 250, seconds: blackoutSeconds, mode: 'hold' }]);
    await new Promise((resolve) => setTimeout(resolve, 350));
    const socket = net.connect(port, '127.0.0.1');
    const retryDeadline = setTimeout(() => {
      socket.destroy(new Error('the client did not connect on its first post-restore TCP retry'));
    }, (blackoutSeconds + 20) * 1000);
    try {
      await once(socket, 'connect');
    } finally {
      clearTimeout(retryDeadline);
    }
    const elapsedMs = performance.now() - started;
    assert.ok(
      elapsedMs >= (blackoutSeconds + 0.25) * 1000,
      `the client's TCP handshake completed before restore at ${elapsedMs.toFixed(0)} ms`,
    );
    assert.ok(
      elapsedMs < (blackoutSeconds + 20.25) * 1000,
      `the client's first post-restore retry connected at ${elapsedMs.toFixed(0)} ms`,
    );
    const answer = once(socket, 'data');
    socket.write(`CONNECT 127.0.0.1:${target.port} HTTP/1.1\r\nHost: 127.0.0.1:${target.port}\r\n\r\n`);
    const [response] = await answer;
    assert.ok(response.toString('latin1').startsWith('HTTP/1.1 200'));
    socket.destroy();
  });
});

test('a hold blackout keeps an established tunnel and delivers its bytes at the restore', { skip: SUDO_SKIP, timeout: 30000 }, async () => {
  await withProxy(async ({ proxy, port, target }) => {
    const socket = await tunnel(port, target.port, 'held');
    proxy.blackout({ seconds: 1, mode: 'hold' });
    const started = performance.now();
    socket.write(Buffer.alloc(4000, 0x61));
    const doneAt = await untilReceived(target, 'held', 4000);
    assert.ok(doneAt - started >= 1000, `delivered after ${(doneAt - started).toFixed(0)} ms, before the restore`);
    socket.destroy();
  });
});

test('the link reports the hold a step window would run into, and none for a clear window', { skip: SUDO_SKIP, timeout: 30000 }, async () => {
  const target = await startTarget();
  // A short period keeps the check quick: the first spike starts half a period after the proxy starts.
  const proxy = new ShapingProxy({
    target: { host: '127.0.0.1', port: target.port },
    link: { ...LINK, spikeEverySeconds: 4, spikeSeconds: 1 },
  });
  await proxy.start();
  try {
    const started = performance.now();
    // A window that ends before the first spike is clear.
    assert.equal(proxy.holdEndWithin(started, 500), 0);
    // A window that reaches the first spike waits for the spike's end.
    const end = proxy.holdEndWithin(started, 4000);
    assert.ok(end > started + 2500, `the window over the first spike ends ${(end - started).toFixed(0)} ms out`);
    // The window past that spike is clear again.
    assert.equal(proxy.holdEndWithin(end + 100, 500), 0);
    // A window that starts clear and reaches the next spike waits for that spike too: spikes start at 2 s and 6 s.
    assert.equal(proxy.holdEndWithin(started + 3500, 500), 0);
    const next = proxy.holdEndWithin(started + 3500, 3000);
    assert.ok(next > started + 6500, `the window reaching the second spike ends ${(next - started).toFixed(0)} ms out`);
    // A blackout is a hold like a spike.
    proxy.blackout({ seconds: 1, mode: 'hold' });
    assert.ok(proxy.holdEndWithin(performance.now(), 100) > 0, 'a blackout window reports no hold');
  } finally {
    await proxy.stop();
    await target.close();
  }
});

test('a reset blackout resets an established tunnel', { skip: SUDO_SKIP, timeout: 30000 }, async () => {
  await withProxy(async ({ proxy, port, target }) => {
    const socket = await tunnel(port, target.port, 'reset');
    socket.on('error', () => {});
    // `events.once` rejects on an error, and a reset is the event under test: wait for the close itself.
    const closed = new Promise((resolve) => socket.once('close', resolve));
    proxy.blackout({ seconds: 1, mode: 'reset' });
    await closed;
  });
});

// A body that ends mid-quantum: 5,000 bytes are four full quanta and a 904-byte tail. Its last byte arrives on the
// link's schedule, 400 ms after the CONNECT answer (5,000 bytes at the link's rate), and the end of the stream follows.
test('a body ending mid-quantum arrives on schedule, its end after the last byte', { timeout: 30000 }, async () => {
  const bodyBytes = 5000;
  const target = net.createServer((socket) => {
    socket.on('error', () => {});
    socket.resume();
    socket.end(Buffer.alloc(bodyBytes, 0x61));
  });
  await new Promise((resolve) => target.listen(0, '127.0.0.1', resolve));
  const proxy = new ShapingProxy({ target: { host: '127.0.0.1', port: target.address().port } });
  const port = await proxy.start();
  try {
    const socket = await tunnelTo(port, `127.0.0.1:${target.address().port}`, 'mid-quantum');
    const connectedAt = performance.now();
    const arrivals = [];
    let endedAt = null;
    socket.on('data', (chunk) => arrivals.push({ at: performance.now(), bytes: chunk.length }));
    socket.on('end', () => {
      endedAt = performance.now();
    });
    await once(socket, 'close');
    const received = arrivals.reduce((sum, arrival) => sum + arrival.bytes, 0);
    assert.equal(received, bodyBytes, 'the body arrives whole');
    const lastAt = arrivals[arrivals.length - 1].at;
    assert.ok(endedAt !== null && endedAt >= lastAt, 'the end of the stream arrived before the body was complete');
    const scheduleMs = (bodyBytes * 1000) / LINK.bytesPerSecond;
    const elapsedMs = lastAt - connectedAt;
    assertWithin(elapsedMs, scheduleMs, 'the last byte after the CONNECT answer');
  } finally {
    await proxy.stop();
    await new Promise((resolve) => target.close(resolve));
  }
});

// The loopback SYN dropper against the host's OUTPUT chain, through `sudo -n iptables`. Each case runs a child process
// that drops SYNs to a free loopback port, then checks the rule the child leaves or removes.
const DROP_URL = new URL('./syn-dropper.mjs', import.meta.url).href;
const DROP_CASE = { skip: SUDO_SKIP, timeout: 30000 };

// The child drops SYNs to the port in argv and prints `ready`. In `exit` mode it then returns, so the process exits
// normally; in `wait` mode it stays alive until a signal ends it.
const DROP_CHILD = `
const [port, mode, url] = process.argv.slice(1);
const { LoopbackSynDropper } = await import(url);
new LoopbackSynDropper(Number(port)).drop();
console.log('ready');
if (mode === 'wait') {
  setInterval(() => {}, 1000);
}
`;

async function waitFor(check, what) {
  const deadline = Date.now() + 10000;
  while (!check()) {
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for ${what}`);
    }
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
}

function startDropChild(port, mode) {
  const args = ['--input-type=module', '-e', DROP_CHILD, String(port), mode, DROP_URL];
  const child = spawn(process.execPath, args, { stdio: ['ignore', 'pipe', 'pipe'] });
  const lines = [];
  readline.createInterface({ input: child.stdout }).on('line', (line) => lines.push(line));
  return { child, lines };
}

function stopDropChild(child) {
  if (child.exitCode === null && child.signalCode === null) {
    child.kill('SIGKILL');
  }
}

function dropIptables(args) {
  const result = spawnSync('sudo', ['-n', 'iptables', '-w', ...args], { encoding: 'utf8' });
  if (result.error) {
    throw result.error;
  }
  return result;
}

// The OUTPUT rules, as `iptables -S` lists them, that drop SYNs to `port`.
function dropRulesFor(port) {
  const listing = dropIptables(['-S', 'OUTPUT']);
  if (listing.status !== 0) {
    throw new Error(`sudo iptables -S OUTPUT exited ${listing.status}: ${listing.stderr.trim()}`);
  }
  const onPort = new RegExp(`--dport ${port}(\\s|$)`);
  return listing.stdout.split('\n').filter((line) => line.startsWith('-A OUTPUT ') && onPort.test(line));
}

// Deletes every OUTPUT rule for one of `ports`, whatever its comment, so a failed case leaves no rule behind.
function removeDropRules(ports) {
  for (const port of ports) {
    for (const line of dropRulesFor(port)) {
      const spec = line.slice('-A OUTPUT '.length).replace(/"/g, '').split(' ');
      const result = dropIptables(['-D', 'OUTPUT', ...spec]);
      if (result.status !== 0) {
        throw new Error(`could not remove the test rule "${line}": ${result.stderr.trim()}`);
      }
    }
  }
}

async function freeLoopbackPort() {
  const server = net.createServer();
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const { port } = server.address();
  await new Promise((resolve) => server.close(resolve));
  return port;
}

for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  test(`a child that ${signal} ends inside a drop removes its rule and ends by ${signal}`, DROP_CASE, async () => {
    const port = await freeLoopbackPort();
    const { child, lines } = startDropChild(port, 'wait');
    try {
      await waitFor(() => lines.includes('ready'), 'the child to drop');
      assert.equal(dropRulesFor(port).length, 1, 'the child did not insert its rule');
      child.kill(signal);
      const [code, received] = await once(child, 'close');
      assert.equal(received, signal, `the child closed with code ${code}, not by ${signal}`);
      assert.deepEqual(dropRulesFor(port), [], `the rule for port ${port} survived ${signal}`);
    } finally {
      stopDropChild(child);
      removeDropRules([port]);
    }
  });
}

test('a child that exits normally inside a drop removes its rule', DROP_CASE, async () => {
  const port = await freeLoopbackPort();
  const { child, lines } = startDropChild(port, 'exit');
  try {
    const [code, signal] = await once(child, 'close');
    assert.ok(lines.includes('ready'), 'the child did not reach its drop');
    assert.equal(code, 0);
    assert.equal(signal, null);
    assert.deepEqual(dropRulesFor(port), [], 'the rule survived a normal exit');
  } finally {
    stopDropChild(child);
    removeDropRules([port]);
  }
});

test('a child killed with SIGKILL leaves its tagged rule, and the next drop() removes it', DROP_CASE, async () => {
  const killedPort = await freeLoopbackPort();
  const nextPort = await freeLoopbackPort();
  const { child, lines } = startDropChild(killedPort, 'wait');
  const logs = [];
  const next = new LoopbackSynDropper(nextPort, { log: (line) => logs.push(line) });
  let nextDropped = false;
  try {
    await waitFor(() => lines.includes('ready'), 'the child to drop');
    child.kill('SIGKILL');
    const [, signal] = await once(child, 'close');
    assert.equal(signal, 'SIGKILL');
    const [left] = dropRulesFor(killedPort);
    assert.ok(
      left?.includes('charliebot-syn-drop') && left.includes(`pid=${child.pid}:`),
      `no tagged rule for the killed child is left: ${left}`,
    );
    next.drop();
    nextDropped = true;
    assert.deepEqual(dropRulesFor(killedPort), [], 'the next drop() did not remove the dead owner\'s rule');
    assert.ok(
      logs.some((line) => line.includes(String(killedPort)) && line.includes(String(child.pid))),
      `no log line names the removed rule: ${JSON.stringify(logs)}`,
    );
  } finally {
    stopDropChild(child);
    if (nextDropped) {
      next.restore();
    }
    removeDropRules([killedPort, nextPort]);
  }
});
