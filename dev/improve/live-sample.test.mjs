// Tests of the live read-only sample in the pinned Chrome. live-sample.mjs captures a fixture session page and a fixture
// HTML artifact at each window size, through the read guard, against a local server that answers as the access gate and
// the app do. The browser-free shell cases are in live-sample.test.sh. ci.yml's node-integration-support job runs this file with the
// pinned Chrome installed, and the build host runs it through dev/remote-run/run.sh with IMPROVE_BROWSER set to its
// pinned Chrome.
//   IMPROVE_BROWSER=<pinned Chrome> node --test dev/improve/live-sample.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

import { main } from './live-sample.mjs';
import { WINDOW_SIZES } from './ux-input-profile.mjs';
import { pinnedBrowser } from './ux-shot.mjs';

// Read at load: without the pinned Chrome the file throws here, before any case starts, so no case runs or passes.
pinnedBrowser();

const KEY = 'live-sample-test-key';
const FIXTURES = path.join(path.dirname(fileURLToPath(import.meta.url)), 'fixtures', 'live-sample');
const SESSION_ID = '11111111-aaaa-4aaa-8aaa-000000000001';
const OTHER_ID = '22222222-bbbb-4bbb-8bbb-000000000002';
const ARTIFACT_PATH = '/absolute_filepath/fixture/plan%20v2.html';

// A local server that answers as the access gate and the app do: the session page, its bootstrap answer and an HTML
// artifact answer 2xx to the key and 401 to anything else. It records each request as `<method> <path>`. The session
// page embeds the data of the session that EMBEDDED_ID names for the requested one, or none when it names null, and
// the server answers the bootstrap with BOOTSTRAP_STATUS.
function fixtureServer({ bootstrapStatus = 200, embeddedId = (id) => id } = {}) {
  const received = [];
  const session = fs.readFileSync(path.join(FIXTURES, 'pages', 'session.html'), 'utf8');
  const artifact = fs.readFileSync(path.join(FIXTURES, 'pages', 'artifact.html'));
  const server = http.createServer((request, response) => {
    const { pathname } = new URL(request.url, 'http://fixture');
    received.push(`${request.method} ${pathname}`);
    if (request.headers.authorization !== `Bearer ${KEY}`) {
      response.writeHead(401);
      response.end();
    } else if (pathname === '/') {
      response.writeHead(200, { 'content-type': 'text/html' });
      const id = embeddedId(new URL(request.url, 'http://fixture').searchParams.get('session'));
      const data = id === null ? 'null' : JSON.stringify({ session: { id } });
      response.end(session.replace('__SESSION_BOOTSTRAP__', data));
    } else if (pathname.startsWith('/absolute_filepath/')) {
      response.writeHead(200, { 'content-type': 'text/html' });
      response.end(artifact);
    } else if (pathname.endsWith('/bootstrap')) {
      response.writeHead(bootstrapStatus, { 'content-type': 'application/json' });
      response.end('{}');
    } else if (pathname.endsWith('/read')) {
      response.writeHead(200);
      response.end();
    } else {
      response.writeHead(404);
      response.end();
    }
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      resolve({ server, received, origin: `http://127.0.0.1:${server.address().port}` });
    });
  });
}

// Runs the command with the access key in its environment and its console output captured. Returns the exit status and
// the output the command printed, so a case can check what reached the console.
async function sample(argv, { profileDir, key = KEY }) {
  const lines = [];
  const log = console.log;
  const error = console.error;
  const previous = process.env.LIVE_SAMPLE_ACCESS_KEY;
  console.log = (...args) => lines.push(args.join(' '));
  console.error = (...args) => lines.push(args.join(' '));
  process.env.LIVE_SAMPLE_ACCESS_KEY = key;
  try {
    const status = await main(argv, { profileDir, settleMs: 0 });
    return { status, output: lines.join('\n') };
  } finally {
    console.log = log;
    console.error = error;
    if (previous === undefined) delete process.env.LIVE_SAMPLE_ACCESS_KEY;
    else process.env.LIVE_SAMPLE_ACCESS_KEY = previous;
  }
}

// Writes a selection file with the given rows and returns its path.
function writeSelection(dir, rows) {
  const file = path.join(dir, 'selection.tsv');
  fs.writeFileSync(file, rows.map((row) => `${row.join('\t')}\n`).join(''));
  return file;
}

test('a sample captures a session page and an artifact at each size, sends only GETs, and counts the refused write', {
  timeout: 240000,
}, async () => {
  const { server, received, origin } = await fixtureServer();
  const work = fs.mkdtempSync(path.join(os.tmpdir(), 'live-sample-test-'));
  const profileDir = path.join(work, 'profile');
  fs.mkdirSync(profileDir, { recursive: true });
  fs.writeFileSync(path.join(profileDir, 'stale-marker'), 'stale');
  try {
    const selection = writeSelection(work, [
      [SESSION_ID, `${origin}/?session=${SESSION_ID}`],
      [SESSION_ID, `${origin}${ARTIFACT_PATH}`],
      [OTHER_ID, `${origin}/?session=${OTHER_ID}`],
    ]);
    const out = path.join(work, 'out');
    const { status, output } = await sample([selection, out], { profileDir });
    assert.equal(status, 0, output);
    assert.ok(received.length > 0, 'the server received requests');
    assert.ok(received.every((entry) => entry.startsWith('GET ')), `a non-GET reached the server: ${received}`);
    assert.equal(received.some((entry) => entry.endsWith('/bootstrap')), false, 'the embedded data needs no request');
    assert.equal(output.includes(KEY), false, 'the console output names no key');
    assert.equal(process.argv.join(' ').includes(KEY), false, 'process.argv names no key');

    const pngs = fs.readdirSync(out).filter((name) => name.endsWith('.png'));
    assert.equal(pngs.length, 3 * WINDOW_SIZES.length, pngs.join(', '));
    // The session page opens first and cannot scroll, so the artifact gives the run's one scrolled picture.
    const scrolled = output.split('\n').filter((line) => line.endsWith('(scrolled one screen down)'));
    assert.equal(scrolled.length, 1, output);
    assert.match(scrolled[0], /11111111-artifact-/);
    const moves = received.filter((entry) => entry.startsWith('GET /static/scrolled-'));
    assert.deepEqual(moves, [`GET /static/scrolled-${WINDOW_SIZES[0].height}-${WINDOW_SIZES[0].height}`]);
    assert.ok(pngs.includes(`11111111-session-${WINDOW_SIZES[0].width}x${WINDOW_SIZES[0].height}.png`), pngs.join(', '));
    assert.ok(pngs.includes(`11111111-artifact-${WINDOW_SIZES[0].width}x${WINDOW_SIZES[0].height}.png`), pngs.join(', '));

    const tsvText = fs.readFileSync(path.join(out, 'live-sample.tsv'), 'utf8');
    assert.equal(tsvText.includes(KEY), false, 'live-sample.tsv names no key');
    const rows = tsvText.trim().split('\n').map((line) => line.split('\t'));
    assert.deepEqual(rows.map((row) => [row[0], row[1], row[3]]), [
      [SESSION_ID, `/?session=${SESSION_ID}`, 'ok'],
      [SESSION_ID, ARTIFACT_PATH, 'ok'],
      [OTHER_ID, `/?session=${OTHER_ID}`, 'ok'],
    ]);
    assert.ok(Number(rows[0][2]) >= 1, `the read receipt POST is refused and counted: ${rows[0]}`);
    assert.equal(fs.existsSync(profileDir), false, 'the profile directory is removed at the end');
  } finally {
    server.close();
    fs.rmSync(work, { recursive: true, force: true });
  }
});

test('a page that answers 401 to the key fails the sample, prints no key, and writes no TSV', {
  timeout: 120000,
}, async () => {
  const { server, origin } = await fixtureServer();
  const work = fs.mkdtempSync(path.join(os.tmpdir(), 'live-sample-test-'));
  const profileDir = path.join(work, 'profile');
  const wrongKey = 'not-the-access-key';
  try {
    const selection = writeSelection(work, [[SESSION_ID, `${origin}/?session=${SESSION_ID}`]]);
    const out = path.join(work, 'out');
    const { status, output } = await sample([selection, out], { profileDir, key: wrongKey });
    assert.equal(status, 1);
    assert.match(output, /the view answered 401, not 200|the navigation failed: net::ERR_HTTP_RESPONSE_CODE_FAILURE/);
    assert.equal(output.includes(wrongKey), false, 'the console output names no key');
    assert.equal(fs.existsSync(path.join(out, 'live-sample.tsv')), false);
    assert.equal(fs.existsSync(profileDir), false, 'the profile directory is removed on failure');
  } finally {
    server.close();
    fs.rmSync(work, { recursive: true, force: true });
  }
});

test('a session page that embeds no data passes on its bootstrap request', { timeout: 120000 }, async () => {
  const { server, received, origin } = await fixtureServer({ embeddedId: () => null });
  const work = fs.mkdtempSync(path.join(os.tmpdir(), 'live-sample-test-'));
  try {
    const selection = writeSelection(work, [[SESSION_ID, `${origin}/?session=${SESSION_ID}`]]);
    const { status, output } = await sample([selection, path.join(work, 'out')], {
      profileDir: path.join(work, 'profile'),
    });
    assert.equal(status, 0, output);
    assert.ok(received.includes(`GET /api/sessions/${SESSION_ID}/bootstrap`), 'the session page loaded its bootstrap');
  } finally {
    server.close();
    fs.rmSync(work, { recursive: true, force: true });
  }
});

test('a session page that embeds the data of another session fails the sample', { timeout: 120000 }, async () => {
  const { server, origin } = await fixtureServer({ embeddedId: () => OTHER_ID });
  const work = fs.mkdtempSync(path.join(os.tmpdir(), 'live-sample-test-'));
  try {
    const selection = writeSelection(work, [[SESSION_ID, `${origin}/?session=${SESSION_ID}`]]);
    const out = path.join(work, 'out');
    const { status, output } = await sample([selection, out], { profileDir: path.join(work, 'profile') });
    assert.equal(status, 1);
    assert.match(output, new RegExp(`embeds the data of ${OTHER_ID}`));
    assert.equal(fs.existsSync(path.join(out, 'live-sample.tsv')), false);
  } finally {
    server.close();
    fs.rmSync(work, { recursive: true, force: true });
  }
});

test("a session page whose bootstrap answers non-2xx fails the sample, with the answer's status", {
  timeout: 120000,
}, async () => {
  const { server, origin } = await fixtureServer({ bootstrapStatus: 500, embeddedId: () => null });
  const work = fs.mkdtempSync(path.join(os.tmpdir(), 'live-sample-test-'));
  try {
    const selection = writeSelection(work, [[SESSION_ID, `${origin}/?session=${SESSION_ID}`]]);
    const out = path.join(work, 'out');
    const { status, output } = await sample([selection, out], { profileDir: path.join(work, 'profile') });
    assert.equal(status, 1);
    assert.match(output, /its bootstrap answered 500, not 2xx/);
    assert.equal(fs.existsSync(path.join(out, 'live-sample.tsv')), false);
  } finally {
    server.close();
    fs.rmSync(work, { recursive: true, force: true });
  }
});
