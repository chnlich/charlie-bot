// The late-launch case of browser_driver_bound.integration.test.js, run under node --test: a suite whose browser
// answers its launch call after the call bound and before the launch bound, and then launches with no error. It has the
// shape of the browser suites: the launch is in the try, and the teardown stops the browser when the launch returned.
// The binary comes from CHARLIEBOT_TEST_CHROME_BIN.
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');

const {launchChrome, stopChrome} = require('../lib/browser_driver');

test('a browser that answers its launch call late', async () => {
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'browser-late-launch-probe-'));
  let chrome = null;
  try {
    chrome = await launchChrome(profileDir, null);
  } finally {
    if (chrome) stopChrome(chrome);
    fs.rmSync(profileDir, {recursive: true, force: true});
  }
});
