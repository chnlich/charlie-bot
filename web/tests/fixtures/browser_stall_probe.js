// The one test browser_driver_bound.integration.test.js runs under node --test: a suite that launches the test browser
// and whose browser never answers its first call. It has the shape of the browser suites: the launch is in the try, and
// the teardown stops the browser when the launch returned. The binary comes from CHARLIEBOT_TEST_CHROME_BIN.
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');

const {launchChrome, stopChrome} = require('../lib/browser_driver');

test('a browser that never answers its launch call', async () => {
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'browser-stall-probe-'));
  let chrome = null;
  try {
    chrome = await launchChrome(profileDir, null);
    await chrome.cdp.send('Page.navigate', {url: 'http://127.0.0.1/'});
  } finally {
    if (chrome) stopChrome(chrome);
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
});
