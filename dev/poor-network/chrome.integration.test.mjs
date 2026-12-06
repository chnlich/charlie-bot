// The Chrome-needing suites stop at load when POOR_NETWORK_CHROME is unset: each run exits non-zero within a minute and
// its error names the variable. The browser teardown tests run a fake DevTools pipe in child processes. Each test is an
// integration test because each run is a child process, which takes longer than the unit-test time gate allows.

import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const BOUND_MS = 60_000;
const ORIGIN = 'https://front.test';

for (const suite of ['open.test.mjs', 'scenarios.test.mjs']) {
  test(`${suite} stops at load without POOR_NETWORK_CHROME, exits non-zero within a minute and names it`, () => {
    // PATH is an empty directory, so no Chrome is found on it either.
    const empty = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-no-chrome-'));
    try {
      const env = { ...process.env, PATH: empty };
      delete env.POOR_NETWORK_CHROME;
      const started = Date.now();
      const run = spawnSync(process.execPath, [path.join(HERE, suite)], { env, encoding: 'utf8', timeout: BOUND_MS });
      const elapsed = Date.now() - started;
      assert.equal(run.signal, null, `${suite} was still running at the ${BOUND_MS} ms bound`);
      assert.notEqual(run.status, 0, `${suite} exited 0 with no Chrome`);
      assert.ok(elapsed < BOUND_MS, `${suite} took ${elapsed} ms to stop`);
      assert.match(run.stderr, /POOR_NETWORK_CHROME/);
    } finally {
      fs.rmSync(empty, { recursive: true, force: true });
    }
  });
}

// The bench side of a run: a Tabs with one call still pending when the side ends. The call is the worker's
// Network.enable ('teardown', 'pipe-closes') or the constructor's Target.setDiscoverTargets ('discover-pending').
// 'teardown' and 'discover-pending' close the browser on purpose; 'pipe-closes' leaves the close to the fake Chrome's
// own exit. The two sides are written to files from these functions, so the run's exit status is the bench's own.
async function benchSide(mode, fakeChromePath, logPath) {
  const { Browser, CdpConnection } = await import(CHROME_URL);
  const { Tabs } = await import(TABS_URL);
  const child = spawn(process.execPath, [fakeChromePath, mode], {
    detached: true,
    stdio: ['ignore', 'ignore', 'pipe', 'pipe', 'pipe'],
  });
  const exited = new Promise((resolve) => {
    child.once('exit', resolve);
    child.once('error', resolve);
  });
  // The fake's first stderr line says its SIGTERM handler is set. A close before that line would end it by the default
  // action, and its pipe would reset instead of closing.
  const fakeReady = new Promise((resolve) => child.stderr.once('data', resolve));
  const cdp = new CdpConnection(child.stdio[3], child.stdio[4]);
  const browser = new Browser(child, cdp, exited, fs.openSync(logPath, 'a'));
  const pendingMethod = mode === 'discover-pending' ? 'Target.setDiscoverTargets' : 'Network.enable';
  const pendingSent = new Promise((resolve) => {
    const send = browser.send.bind(browser);
    const sendTo = browser.sendTo.bind(browser);
    browser.send = (method, params) => {
      if (method === pendingMethod) {
        resolve();
      }
      return send(method, params);
    };
    browser.sendTo = (sessionId, method, params) => {
      if (method === pendingMethod) {
        resolve();
      }
      return sendTo(sessionId, method, params);
    };
  });
  await fakeReady;
  if (mode === 'shutdown') {
    await browser.shutdown();
    return;
  }
  new Tabs({ browser, assets: new Map(), accessKey: '', origin: ORIGIN, cdn: 'link' });
  await pendingSent;
  if (mode !== 'pipe-closes') {
    await browser.close();
  }
}

// The fake Chrome: a DevTools pipe on fd 3 (calls in) and fd 4 (answers out). It answers the browser's discovery and
// the worker's attach, and it announces one service worker. The worker's Network.enable stays unanswered, and in
// discover-pending mode so does the discovery call. On SIGTERM it closes its end of the pipe and keeps running until
// the bench's SIGKILL, so the pipe closes before the process exits, the order a real Chrome's shutdown shows. In
// pipe-closes mode it exits on the worker's call instead. Once the SIGTERM handler is set it writes one line to stderr.
function fakeChrome(mode) {
  const out = fs.createWriteStream(null, { fd: 4 });
  const send = (message) => out.write(`${JSON.stringify(message)}\0`);
  let buffered = '';
  fs.createReadStream(null, { fd: 3, encoding: 'utf8' }).on('data', (chunk) => {
    buffered += chunk;
    for (let end = buffered.indexOf('\0'); end >= 0; end = buffered.indexOf('\0')) {
      const request = JSON.parse(buffered.slice(0, end));
      buffered = buffered.slice(end + 1);
      if (request.method === 'Target.setDiscoverTargets' && mode !== 'discover-pending') {
        send({ id: request.id, result: {} });
        const targetInfo = {
          targetId: 'worker-1',
          type: 'service_worker',
          url: `${ORIGIN}/offline-shell-worker.js`,
        };
        send({ method: 'Target.targetCreated', params: { targetInfo } });
      } else if (request.method === 'Target.attachToTarget') {
        send({ id: request.id, result: { sessionId: 'worker-session' } });
      } else if (request.method === 'Browser.close' && mode === 'shutdown') {
        process.exit(0);
      } else if (request.method === 'Network.enable' && mode === 'pipe-closes') {
        process.exit(0);
      }
    }
  });
  process.on('SIGTERM', () => out.end());
  process.stderr.write('ready\n');
}

const BENCH_HEADER = [
  "import fs from 'node:fs';",
  "import { spawn } from 'node:child_process';",
  `const CHROME_URL = ${JSON.stringify(pathToFileURL(path.join(HERE, 'chrome.mjs')).href)};`,
  `const TABS_URL = ${JSON.stringify(pathToFileURL(path.join(HERE, 'tabs.mjs')).href)};`,
  `const ORIGIN = ${JSON.stringify(ORIGIN)};`,
].join('\n');

// Runs the bench side in a child process, with the fake Chrome from a second file in the same scratch directory.
function runBench(mode) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-teardown-'));
  try {
    const benchPath = path.join(dir, 'bench.mjs');
    const fakePath = path.join(dir, 'fake-chrome.mjs');
    const benchMain = 'const [mode, fakePath, logPath] = process.argv.slice(2);\n'
      + 'await benchSide(mode, fakePath, logPath);\n';
    fs.writeFileSync(benchPath, `${BENCH_HEADER}\n${benchSide}\n${benchMain}`);
    const fakeHeader = `import fs from 'node:fs';\nconst ORIGIN = ${JSON.stringify(ORIGIN)};\n`;
    fs.writeFileSync(fakePath, `${fakeHeader}${fakeChrome}\nfakeChrome(process.argv[2]);\n`);
    return spawnSync(process.execPath, [benchPath, mode, fakePath, path.join(dir, 'chrome.log')],
      { encoding: 'utf8', timeout: BOUND_MS });
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

test('a bench close fails the worker call still pending at it with one named line, and the run exits 0', () => {
  const run = runBench('teardown');
  assert.equal(run.signal, null, `the run was still going at the ${BOUND_MS} ms bound`);
  assert.equal(run.status, 0, run.stderr);
  assert.deepEqual(run.stderr.trim().split('\n'), ['service worker target worker-1 closed during Network.enable']);
});

test('a bench close fails the discovery call still pending at it with one named line, and the run exits 0', () => {
  const run = runBench('discover-pending');
  assert.equal(run.signal, null, `the run was still going at the ${BOUND_MS} ms bound`);
  assert.equal(run.status, 0, run.stderr);
  assert.deepEqual(run.stderr.trim().split('\n'), ['Target.setDiscoverTargets closed during the bench teardown']);
});

test('shutdown logs the Browser.close teardown error when Chrome closes its pipe before replying', () => {
  const run = runBench('shutdown');
  assert.equal(run.signal, null, `the run was still going at the ${BOUND_MS} ms bound`);
  assert.equal(run.status, 0, run.stderr);
  assert.deepEqual(run.stderr.trim().split('\n'), [
    'Browser.close: the browser was closed by the bench teardown; close() stops the browser',
  ]);
});

test('a pipe that closes outside a bench close still fails the run with the pending call\'s error', () => {
  const run = runBench('pipe-closes');
  assert.equal(run.signal, null, `the run was still going at the ${BOUND_MS} ms bound`);
  assert.notEqual(run.status, 0, run.stderr);
  assert.match(run.stderr, /Network\.enable: the browser's DevTools pipe closed before it answered/);
});
