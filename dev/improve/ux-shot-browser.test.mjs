// Tests of the improve-ux screenshot driver in the pinned Chrome. Each case starts the Chrome that IMPROVE_BROWSER
// names, captures a view at each size against the access gate's server, and reads the page's answers. The
// browser-free cases are in ux-shot.test.mjs. The Integration workflow runs this file with the pinned Chrome installed,
// and the build host runs it through dev/remote-run/run.sh with IMPROVE_BROWSER set to its pinned Chrome.
//   IMPROVE_BROWSER=<pinned Chrome> node --test dev/improve/ux-shot-browser.test.mjs

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { DESKTOP, PHONE } from './ux-input-profile-expected.mjs';
import { WINDOW_SIZES } from './ux-input-profile.mjs';
import { KEY, gatedServer, originOf } from './ux-shot-fixture.mjs';
import { launchChrome, pinnedBrowser, shootView } from './ux-shot.mjs';

// Read at load: without the pinned Chrome the file throws here, before any case starts, so no case runs or passes.
const PINNED_BROWSER = pinnedBrowser();

const DESKTOP_SIZE = WINDOW_SIZES.find((size) => !size.touch);
const PHONE_SIZE = WINDOW_SIZES.find((size) => size.touch);

// The width and height that a PNG buffer's IHDR chunk names.
function pngDimensions(png) {
  return { width: png.readUInt32BE(16), height: png.readUInt32BE(20) };
}

// Runs BODY with the pinned Chrome and the gate's server, and closes both when BODY ends or when the browser does not
// start. A listening server would keep the test process alive, so it closes on every path.
async function withPinnedChrome(body) {
  const server = await gatedServer();
  try {
    const browser = await launchChrome(PINNED_BROWSER);
    try {
      return await body(browser, originOf(server));
    } finally {
      await browser.close();
    }
  } finally {
    server.close();
  }
}

test('the pinned Chrome captures a desktop size and the phone size, each under its checked answers', {
  timeout: 120000,
}, () => withPinnedChrome(async (browser, origin) => {
  const captures = await shootView(
    () => browser.openPage({ origin, key: KEY }),
    `${origin}/?session=s1`,
    [DESKTOP_SIZE, PHONE_SIZE],
  );
  assert.deepEqual(captures.map((capture) => capture.readings), [DESKTOP, PHONE]);
  assert.deepEqual(captures.map((capture) => pngDimensions(capture.png)), [
    { width: DESKTOP_SIZE.width, height: DESKTOP_SIZE.height },
    { width: PHONE_SIZE.width, height: PHONE_SIZE.height },
  ]);
}));

test('the pinned Chrome gives the desktop size its fine pointer after the phone size', {
  timeout: 120000,
}, () => withPinnedChrome(async (browser, origin) => {
  const captures = await shootView(
    () => browser.openPage({ origin, key: KEY }),
    `${origin}/?session=s1`,
    [PHONE_SIZE, DESKTOP_SIZE],
  );
  assert.deepEqual(captures.map((capture) => capture.readings), [PHONE, DESKTOP]);
}));
