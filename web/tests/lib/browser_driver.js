// ---------------------------------------------------------------------------
// Headless Chrome for the browser integration suites: launch the binary that
// CHARLIEBOT_TEST_CHROME_BIN names over its DevTools pipe, and stop it with its
// process group. The protocol client is dev/poor-network/chrome.mjs.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. launchChrome throws when it is unset or names no file.
// ---------------------------------------------------------------------------
const fs = require('node:fs');
const {spawn} = require('node:child_process');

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
    `--user-data-dir=${profileDir}`,
    '--remote-debugging-pipe',
  ];
  if (windowSize !== null) args.push(`--window-size=${windowSize}`);
  args.push(...extraArgs, 'about:blank');
  const child = spawn(binary, args, {detached: true, stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe']});
  const exited = new Promise((_, reject) => {
    child.once('exit', (code, signal) => reject(new Error(`Chrome exited (${code ?? signal}) before it answered`)));
  });
  const cdp = new CdpConnection(child.stdio[3], child.stdio[4]);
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
