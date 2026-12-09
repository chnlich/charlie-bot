// Tests of the improve-ux screenshot driver, ux-shot.mjs, against a fake page that follows the pinned Chromium's
// answers, as ux-input-profile.test.mjs does, and a local server that applies the access gate. The pinned-Chrome cases
// are in ux-shot-browser.test.mjs. A test file's name ends in .test.mjs, so the bench-lock naming check reads it as a
// test.
//   node --test dev/improve/ux-shot.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import vm from 'node:vm';
import { test } from 'node:test';

import { DESKTOP, sizeKey, TOUCH } from './ux-input-profile-expected.mjs';
import { INPUT_BROWSER_ARGS, WINDOW_SIZES } from './ux-input-profile.mjs';
import { KEY, gatedServer, originOf } from './ux-shot-fixture.mjs';
import { main, shootView, writeCaptures } from './ux-shot.mjs';

// main takes the key from the environment, as shoot-side.sh exports it.
process.env.CHARLIEBOT_ACCESS_KEY = KEY;
const DESKTOP_SIZE = WINDOW_SIZES.find((size) => !size.touch);
const TOUCH_SIZE = WINDOW_SIZES.find((size) => size.touch);

// The answers that a page gives for a mouse-driven desktop, a touch device, and a browser with no input.
const READINGS = {
  mouse: DESKTOP,
  touch: TOUCH,
  none: {
    '(hover: hover)': false,
    '(hover: none)': true,
    '(pointer: fine)': false,
    '(pointer: coarse)': false,
  },
};

// The answers that each size's page should give, by the size's device.
function expectedFor(size) {
  return size.touch ? READINGS.touch : READINGS.mouse;
}

// A PNG's signature and IHDR chunk, with the width and height that the driver reads back.
function fakePng(width, height) {
  const png = Buffer.alloc(33);
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]).copy(png, 0);
  png.writeUInt32BE(13, 8);
  png.write('IHDR', 12, 'latin1');
  png.writeUInt32BE(width, 16);
  png.writeUInt32BE(height, 20);
  return png;
}

// A fake page. Touch emulation gives a coarse pointer with no hover; a browser started with INPUT_BROWSER_ARGS gives a
// fine pointer that hovers; a browser that ignores touch emulation keeps its launch answers. The page keeps the
// viewport and the touch state that the Emulation calls set, and it captures a PNG of the viewport's size.
class FakePage {
  constructor({ launchArgs, honorsTouch }) {
    this.mouse = INPUT_BROWSER_ARGS.every((arg) => launchArgs.includes(arg));
    this.honorsTouch = honorsTouch;
    this.viewport = null;
    this.touch = false;
    this.methods = [];
    this.context = vm.createContext({
      matchMedia: (query) => ({ matches: this.matches(query) }),
      document: {
        readyState: 'complete',
        getElementById: () => null,
        querySelector: () => null,
        createElement: () => ({}),
        documentElement: { appendChild: () => {} },
        getAnimations: () => [],
      },
    });
  }

  matches(query) {
    if (this.touch) return READINGS.touch[query];
    return (this.mouse ? READINGS.mouse : READINGS.none)[query];
  }

  async send(method, params = {}) {
    this.methods.push(method);
    switch (method) {
      case 'Emulation.setEmulatedMedia':
        return {};
      case 'Emulation.setDeviceMetricsOverride':
        this.viewport = { width: params.width, height: params.height, mobile: params.mobile };
        return {};
      case 'Emulation.setTouchEmulationEnabled':
        if (this.honorsTouch) this.touch = params.enabled;
        return {};
      case 'Runtime.evaluate': {
        const value = vm.runInContext(params.expression, this.context);
        return { result: { value: JSON.parse(JSON.stringify(value)) } };
      }
      case 'Page.captureScreenshot':
        return { data: fakePng(this.viewport.width, this.viewport.height).toString('base64') };
      default:
        throw new Error(`the fake page has no ${method}`);
    }
  }
}

// The browser of the fake pages. Each openPage returns a document handle over a new FakePage, and the pages list keeps
// each page for the test to read.
class FakeBrowser {
  constructor({ launchArgs = INPUT_BROWSER_ARGS, honorsTouch = true } = {}) {
    this.launchArgs = launchArgs;
    this.honorsTouch = honorsTouch;
    this.pages = [];
  }

  async openPage() {
    const page = new FakePage({ launchArgs: this.launchArgs, honorsTouch: this.honorsTouch });
    this.pages.push(page);
    return {
      send: (method, params) => page.send(method, params),
      navigate: async () => 200,
      close: async () => {},
    };
  }

  async close() {}
}

// The width and height that a PNG buffer's IHDR chunk names.
function pngDimensions(png) {
  return { width: png.readUInt32BE(16), height: png.readUInt32BE(20) };
}

function emptyDirectory() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'ux-shot-test-'));
}

// The fake pages carry no load delay, so each case passes a zero settle.
const NO_SETTLE_MS = 0;

test('each window size captures under its own profile, and each capture is that size', async () => {
  const server = await gatedServer();
  const browser = new FakeBrowser();
  try {
    const captures = await shootView(
      () => browser.openPage(),
      `${originOf(server)}/?session=s1`,
      WINDOW_SIZES,
      NO_SETTLE_MS,
    );
    assert.deepEqual(captures.map((capture) => capture.size), WINDOW_SIZES);
    captures.forEach((capture) => {
      assert.deepEqual(capture.readings, expectedFor(capture.size), JSON.stringify(capture.size));
      assert.deepEqual(pngDimensions(capture.png), { width: capture.size.width, height: capture.size.height });
    });
    browser.pages.forEach((page, index) => {
      const size = WINDOW_SIZES[index];
      assert.deepEqual(page.viewport, { width: size.width, height: size.height, mobile: size.touch });
      assert.equal(page.touch, size.touch, JSON.stringify(size));
      // The freeze runs before each capture, so the capture at this size shows the frozen page.
      const frozen = page.methods.indexOf('Emulation.setEmulatedMedia');
      assert.ok(frozen !== -1 && frozen < page.methods.indexOf('Page.captureScreenshot'), JSON.stringify(size));
    });
  } finally {
    server.close();
  }
});

test('a desktop size whose browser lacks the input arguments refuses the run and writes no PNG', async (t) => {
  const server = await gatedServer();
  const directory = emptyDirectory();
  const errors = t.mock.method(console, 'error', () => {});
  try {
    const status = await main(
      [originOf(server), '/?session=s1', path.join(directory, 'chat-before')],
      async () => new FakeBrowser({ launchArgs: [] }),
      NO_SETTLE_MS,
    );
    assert.equal(status, 1);
    const message = errors.mock.calls.map((call) => call.arguments.join(' ')).join('\n');
    assert.ok(message.includes(sizeKey(DESKTOP_SIZE)), message);
    assert.match(message, /\(pointer: fine\) false/, 'the page reading is named');
    assert.deepEqual(fs.readdirSync(directory), []);
  } finally {
    server.close();
  }
});

test('a touch size whose page misses its profile refuses the run; no size writes a PNG', async (t) => {
  const server = await gatedServer();
  const directory = emptyDirectory();
  const errors = t.mock.method(console, 'error', () => {});
  try {
    const status = await main(
      [originOf(server), '/?session=s1', path.join(directory, 'chat-after')],
      async () => new FakeBrowser({ honorsTouch: false }),
      NO_SETTLE_MS,
    );
    assert.equal(status, 1);
    const message = errors.mock.calls.map((call) => call.arguments.join(' ')).join('\n');
    assert.ok(message.includes(sizeKey(TOUCH_SIZE)), message);
    assert.deepEqual(fs.readdirSync(directory), [], 'the desktop captures before the touch size are not written');
  } finally {
    server.close();
  }
});

test('a run whose every size passes writes one PNG per size, named by its size', async (t) => {
  const server = await gatedServer();
  const directory = emptyDirectory();
  t.mock.method(console, 'log', () => {});
  try {
    const status = await main(
      [originOf(server), '/?session=s1', path.join(directory, 'chat-before')],
      async () => new FakeBrowser(),
      NO_SETTLE_MS,
    );
    assert.equal(status, 0);
    const expected = WINDOW_SIZES.map(({ width, height }) => `chat-before-${width}x${height}.png`).sort();
    assert.deepEqual(fs.readdirSync(directory).sort(), expected);
  } finally {
    server.close();
  }
});

test('writeCaptures names each file by its size and returns the file it wrote', () => {
  const directory = emptyDirectory();
  const captures = [{ size: TOUCH_SIZE, png: fakePng(TOUCH_SIZE.width, TOUCH_SIZE.height), readings: READINGS.touch }];
  const [written] = writeCaptures(captures, path.join(directory, 'chat-x'));
  assert.equal(written.file, path.join(directory, `chat-x-${sizeKey(TOUCH_SIZE)}.png`));
  const { width, height } = TOUCH_SIZE;
  assert.deepEqual(pngDimensions(fs.readFileSync(written.file)), { width, height });
});
