// ---------------------------------------------------------------------------
// Headless Chrome for the browser integration suites: launch the binary that
// CHARLIEBOT_TEST_CHROME_BIN names over its DevTools pipe, and stop it with its
// process group. The protocol client is dev/poor-network/chrome.mjs.
//
// Every wait on the launched browser ends within a stated bound, and a bound that fires rejects by name:
//   - each call sent before the browser's launch call answers, the launch call itself included, answers within
//     LAUNCH_BOUND_MS (see boundCalls);
//   - each later protocol call (navigation, evaluation, input) answers within CDP_CALL_BOUND_MS (see boundCalls);
//   - the browser's process exit after stopChrome comes within EXIT_BOUND_MS (see awaitExit).
// A failure carries the browser's stderr tail, which the browser writes to STDERR_FILE in its profile directory, the
// protocol calls pending at that time, and the start's durations (see startLine). A call that answers in time reads
// nothing from that file. A browser whose launch takes over SLOW_START_MS prints one start line when it stops (see
// stopChrome).
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. launchChrome throws when it is unset or names no file.
// ---------------------------------------------------------------------------
const fs = require('node:fs');
const path = require('node:path');
const {spawn} = require('node:child_process');

// The bound on each call sent before the browser's first answer, from the spawn on. On a build host the launch of
// artifact_comment_tray.integration.test.js, run alone, answers in 271 to 677 ms (72 launches, median 310 ms). On a
// GitHub runner that file's launch was unanswered at CDP_CALL_BOUND_MS (15 s) in a failing run, and in passing runs its
// first test took 14.4 to 16.9 s in total, so the launch gets twice the call bound. The GitHub start is not measured
// yet; the browser start lines of a run show it.
const LAUNCH_BOUND_MS = 30000;
const CDP_CALL_BOUND_MS = 15000;
const EXIT_BOUND_MS = 10000;
// A launch that takes longer than this, and each first call of a method that takes longer, is reported by stopChrome.
const SLOW_START_MS = 5000;
const STDERR_FILE = 'chrome-stderr.log';
// The number of the browser's last stderr lines that a failure reports.
const STDERR_TAIL_LINES = 30;

// The browser's last stderr lines, as a failure message carries them.
function stderrTail(stderrPath) {
  const stderr = fs.readFileSync(stderrPath, 'utf8').trimEnd();
  const tail = stderr === '' ? ['  (the browser wrote nothing to stderr)']
    : stderr.split('\n').slice(-STDERR_TAIL_LINES).map((line) => `  ${line}`);
  return [`Browser stderr, last ${STDERR_TAIL_LINES} lines:`, ...tail].join('\n');
}

// What a timed-out call reports besides its own name: every call the browser has not answered, with its age, and the
// browser's last stderr lines.
function timeoutEvidence(pending, stderrPath) {
  const now = Date.now();
  const calls = [...pending.values()].map((call) => `  ${call.what}, sent ${now - call.started} ms ago`);
  return [`Calls the browser has not answered (${calls.length}):`, ...calls, stderrTail(stderrPath)].join('\n');
}

// The start's durations as one line: the time from the spawn to the launch call's answer, or to the failure at
// `endedAt` when no answer came, and each first call of a method that took over SLOW_START_MS.
function startLine(timing, endedAt) {
  const file = path.basename(process.argv[1]);
  const launch = timing.launchedAt === null
    ? `no first answer, spawn to failure ${endedAt - timing.spawnedAt} ms`
    : `spawn to first answer ${timing.launchedAt - timing.spawnedAt} ms`;
  const slow = [...timing.firstCalls]
    .filter(([, ms]) => ms > SLOW_START_MS)
    .map(([method, ms]) => `${method} ${ms} ms`);
  const listed = slow.length ? slow.join(', ') : 'none';
  return `browser start: ${file}: ${launch}; first calls over ${SLOW_START_MS} ms: ${listed}`;
}

// Bounds each call on the connection. A call that does not answer within its bound rejects with its method and the
// expression or URL it carried, and with timeoutEvidence, so a page promise that never settles ends the test as a named
// failure. A call sent before the launch answered takes LAUNCH_BOUND_MS, and each later call takes CDP_CALL_BOUND_MS.
// A call stays in `pending` until the browser answers it, so a later timeout on the same connection lists it. The first
// call of each method sent after the launch records its duration in timing.firstCalls once it answers.
function boundCalls(cdp, stderrPath, timing) {
  const send = cdp.send.bind(cdp);
  const pending = new Map();
  let calls = 0;
  cdp.send = (method, params, sessionId) => {
    const carried = params?.expression ?? params?.url ?? '';
    const what = carried ? `${method} (${carried.slice(0, 120)})` : method;
    const bound = timing.launchedAt === null ? LAUNCH_BOUND_MS : CDP_CALL_BOUND_MS;
    const key = ++calls;
    const started = Date.now();
    const first = timing.launchedAt !== null && !timing.firstCalls.has(method);
    if (first) timing.firstCalls.set(method, null);
    pending.set(key, {what, started});
    const call = send(method, params, sessionId);
    const answered = () => pending.delete(key);
    call.then(() => {
      answered();
      if (first) timing.firstCalls.set(method, Date.now() - started);
    }, answered);
    let timer = null;
    const boundCall = new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(
        `${what} did not answer within ${bound} ms\n${timeoutEvidence(pending, stderrPath)}`)),
      bound);
    });
    return Promise.race([call, boundCall]).finally(() => clearTimeout(timer));
  };
  return cdp;
}

// Resolves once the browser process has exited. Rejects, with its pid and the stderr tail taken at the stop, when no
// exit comes within EXIT_BOUND_MS.
async function awaitExit(child, stderrTailText) {
  if (child.exitCode !== null || child.signalCode !== null) return;
  const exit = new Promise((resolve) => child.once('exit', resolve));
  let timer = null;
  const bound = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(
      `Chrome process ${child.pid} did not exit within ${EXIT_BOUND_MS} ms\n${stderrTailText}`)), EXIT_BOUND_MS);
  });
  try {
    await Promise.race([exit, bound]);
  } finally {
    clearTimeout(timer);
  }
}

// Stops the browser and returns once its process has exited: it closes the DevTools pipe, kills the browser's process
// group with SIGKILL, and awaits the exit within EXIT_BOUND_MS. The stderr tail is taken before the kill, so it stays
// readable after the caller removes the profile directory. A browser whose launch took over SLOW_START_MS prints its
// start line here. Callers do not await the result: a browser that has not exited by the bound rejects as an unhandled
// rejection, which fails the test file.
function stopChrome(chrome) {
  const {child, cdp, stderrPath, timing} = chrome;
  const tail = stderrTail(stderrPath);
  if (timing.launchedAt !== null && timing.launchedAt - timing.spawnedAt > SLOW_START_MS) {
    console.log(startLine(timing, Date.now()));
  }
  cdp.close();
  try {
    process.kill(-child.pid, 'SIGKILL');
  } catch (err) {
    if (err.code !== 'ESRCH') throw err;
  }
  return awaitExit(child, tail);
}

// windowSize is the --window-size value a suite lays out at (e.g. '1280,900'); null keeps the default window.
// extraArgs are the switches one suite adds on top of the shared set.
async function launchChrome(profileDir, windowSize, extraArgs = []) {
  const binary = process.env.CHARLIEBOT_TEST_CHROME_BIN;
  if (!binary) throw new Error('CHARLIEBOT_TEST_CHROME_BIN must name a headless Chrome binary');
  if (!fs.existsSync(binary)) throw new Error(`CHARLIEBOT_TEST_CHROME_BIN names a missing file: ${binary}`);
  const {CdpConnection} = await import('../../../dev/poor-network/chrome.mjs');
  const args = [
    '--headless=new',
    '--no-sandbox',
    '--disable-gpu',
    '--no-first-run',
    '--no-default-browser-check',
    // The basic store keeps the browser off the desktop keyring. On host3 the keyring has no login collection, and
    // each navigation waited about 25 s for it before its request began.
    '--password-store=basic',
    `--user-data-dir=${profileDir}`,
    '--remote-debugging-pipe',
    // Warnings and info lines go to stderr beside the errors Chrome always prints there.
    '--enable-logging=stderr',
  ];
  if (windowSize !== null) args.push(`--window-size=${windowSize}`);
  args.push(...extraArgs, 'about:blank');
  const stderrPath = path.join(profileDir, STDERR_FILE);
  const stderrFd = fs.openSync(stderrPath, 'w');
  const timing = {spawnedAt: Date.now(), launchedAt: null, firstCalls: new Map()};
  const child = spawn(binary, args, {detached: true, stdio: ['ignore', 'ignore', stderrFd, 'pipe', 'pipe']});
  fs.closeSync(stderrFd);
  const chrome = {
    child,
    cdp: boundCalls(new CdpConnection(child.stdio[3], child.stdio[4]), stderrPath, timing),
    stderrPath,
    timing,
  };
  // The exit listener lives only through the launch. A browser that exits after the launch is read by stopChrome, after
  // the caller may have removed the profile directory that holds its stderr file.
  let onExit = null;
  const exited = new Promise((_, reject) => {
    onExit = (code, signal) => reject(new Error(
      `Chrome exited (${code ?? signal}) before it answered\n${stderrTail(stderrPath)}`));
    child.once('exit', onExit);
  });
  try {
    await Promise.race([chrome.cdp.send('Browser.getVersion'), exited]);
  } catch (err) {
    child.removeListener('exit', onExit);
    const failure = new Error(`${err.message}\n${startLine(timing, Date.now())}`, {cause: err});
    // The browser of a failed launch is stopped before the failure goes out, so its process cannot outlive the file.
    await stopChrome(chrome).catch((stopErr) => {
      throw new AggregateError([failure, stopErr], 'the browser did not answer its launch, and it did not exit');
    });
    throw failure;
  }
  timing.launchedAt = Date.now();
  child.removeListener('exit', onExit);
  return chrome;
}

// Writes the page's picture to the file that CHARLIEBOT_PROOF_SCREENSHOT names (dev/web-bug-proof.mjs sets it), and
// does nothing when it is unset. A test calls it on the page state its assertion reads, before it asserts. A second
// call in one run throws: the picture would be of another test, so the run must name its one test.
async function saveProofScreenshot(page) {
  const file = process.env.CHARLIEBOT_PROOF_SCREENSHOT;
  if (!file) return;
  const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
  fs.writeFileSync(file, Buffer.from(data, 'base64'), {flag: 'wx'});
}

module.exports = {launchChrome, saveProofScreenshot, stopChrome};
