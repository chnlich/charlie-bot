// ---------------------------------------------------------------------------
// Headless Chrome for the browser integration suites: launch the binary that
// CHARLIEBOT_TEST_CHROME_BIN names over its DevTools pipe, and stop it with its
// process group. The protocol client is dev/poor-network/chrome.mjs.
//
// Every wait on the launched browser ends within a stated bound, and a bound that fires rejects by name:
//   - each protocol call (launch, navigation, evaluation, input) answers within CDP_CALL_BOUND_MS (see boundCalls);
//   - the browser's process exit after stopChrome comes within EXIT_BOUND_MS (see awaitExit).
// A failure carries the browser's stderr tail, which the browser writes to STDERR_FILE in its profile directory, and
// the protocol calls pending at that time. A call that answers in time reads nothing from that file and prints nothing.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. launchChrome throws when it is unset or names no file.
// ---------------------------------------------------------------------------
const fs = require('node:fs');
const path = require('node:path');
const {spawn} = require('node:child_process');

const CDP_CALL_BOUND_MS = 15000;
const EXIT_BOUND_MS = 10000;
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

// Bounds each call on the connection. A call that does not answer in CDP_CALL_BOUND_MS rejects with its method and the
// expression or URL it carried, and with timeoutEvidence, so a page promise that never settles ends the test as a named
// failure. A call stays in `pending` until the browser answers it, so a later timeout on the same connection lists it.
function boundCalls(cdp, stderrPath) {
  const send = cdp.send.bind(cdp);
  const pending = new Map();
  let calls = 0;
  cdp.send = (method, params, sessionId) => {
    const carried = params?.expression ?? params?.url ?? '';
    const what = carried ? `${method} (${carried.slice(0, 120)})` : method;
    const key = ++calls;
    pending.set(key, {what, started: Date.now()});
    const call = send(method, params, sessionId);
    const answered = () => pending.delete(key);
    call.then(answered, answered);
    let timer = null;
    const bound = new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(
        `${what} did not answer within ${CDP_CALL_BOUND_MS} ms\n${timeoutEvidence(pending, stderrPath)}`)),
      CDP_CALL_BOUND_MS);
    });
    return Promise.race([call, bound]).finally(() => clearTimeout(timer));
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
// readable after the caller removes the profile directory. Callers do not await the result: a browser that has not
// exited by the bound rejects as an unhandled rejection, which fails the test file.
function stopChrome(chrome) {
  const {child, cdp, stderrPath} = chrome;
  const tail = stderrTail(stderrPath);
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
  const child = spawn(binary, args, {detached: true, stdio: ['ignore', 'ignore', stderrFd, 'pipe', 'pipe']});
  fs.closeSync(stderrFd);
  const chrome = {child, cdp: boundCalls(new CdpConnection(child.stdio[3], child.stdio[4]), stderrPath), stderrPath};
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
    // The browser of a failed launch is stopped before the failure goes out, so its process cannot outlive the file.
    await stopChrome(chrome).catch((stopErr) => {
      throw new AggregateError([err, stopErr], 'the browser did not answer its launch, and it did not exit');
    });
    throw err;
  }
  child.removeListener('exit', onExit);
  return chrome;
}

module.exports = {launchChrome, stopChrome};
