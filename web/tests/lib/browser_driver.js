// ---------------------------------------------------------------------------
// Headless Chrome for the browser integration suites: launch the binary that
// CHARLIEBOT_TEST_CHROME_BIN names over its DevTools pipe, and stop it with its
// process group. The protocol client is dev/poor-network/chrome.mjs.
//
// Every protocol call on the launched browser answers within CDP_CALL_BOUND_MS, or rejects by name (see boundCalls).
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. launchChrome throws when it is unset or names no file.
// ---------------------------------------------------------------------------
const fs = require('node:fs');
const {spawn} = require('node:child_process');

const CDP_CALL_BOUND_MS = 15000;

// Bounds each call on the connection. A call that does not answer in CDP_CALL_BOUND_MS rejects with its method and the
// expression or URL it carried, so a page promise that never settles ends the test as a named failure.
function boundCalls(cdp) {
  const send = cdp.send.bind(cdp);
  cdp.send = (method, params, sessionId) => {
    const carried = params?.expression ?? params?.url ?? '';
    const what = carried ? `${method} (${carried.slice(0, 120)})` : method;
    let timer = null;
    const bound = new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(`${what} did not answer within ${CDP_CALL_BOUND_MS} ms`)),
        CDP_CALL_BOUND_MS);
    });
    return Promise.race([send(method, params, sessionId), bound]).finally(() => clearTimeout(timer));
  };
  return cdp;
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
  ];
  if (windowSize !== null) args.push(`--window-size=${windowSize}`);
  args.push(...extraArgs, 'about:blank');
  const child = spawn(binary, args, {detached: true, stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe']});
  const exited = new Promise((_, reject) => {
    child.once('exit', (code, signal) => reject(new Error(`Chrome exited (${code ?? signal}) before it answered`)));
  });
  const cdp = boundCalls(new CdpConnection(child.stdio[3], child.stdio[4]));
  await Promise.race([cdp.send('Browser.getVersion'), exited]);
  return {child, cdp};
}

function stopChrome({child, cdp}) {
  cdp.close();
  try {
    process.kill(-child.pid, 'SIGKILL');
  } catch (err) {
    if (err.code !== 'ESRCH') throw err;
  }
}

module.exports = {launchChrome, stopChrome};
