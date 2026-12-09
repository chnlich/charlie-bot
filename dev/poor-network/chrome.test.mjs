// Tests of the browser teardown: closing a browser fails its unanswered DevTools calls and destroys the pipe streams,
// so a dead browser leaves the bench no handle to wait on. The network-log tests check that the log a launch wrote is
// redacted when the browser closes, and left as it was when the launch fails.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { PassThrough } from 'node:stream';
import { test } from 'node:test';

import { BrowserTeardownError, CdpConnection, launchBrowser } from './chrome.mjs';
import { redactNetLog } from './netlog-redact.mjs';

test('closing the connection rejects the pending call and destroys both pipe streams', async () => {
  const readable = new PassThrough();
  const writable = new PassThrough();
  const connection = new CdpConnection(writable, readable);
  const pending = connection.send('Browser.getVersion');
  connection.close();
  await assert.rejects(pending, BrowserTeardownError);
  assert.equal(writable.destroyed, true);
  assert.equal(readable.destroyed, true);
});

test('closing the connection stops feeding the listener', async () => {
  const readable = new PassThrough();
  const writable = new PassThrough();
  const connection = new CdpConnection(writable, readable);
  const seen = [];
  connection.onMessage((message) => seen.push(message));
  connection.close();
  readable.write(`${JSON.stringify({ method: 'x' })}\0`);
  assert.deepEqual(seen, []);
});

// A scratch directory that the test removes when it ends.
function scratchDir(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'netlog-redact-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
}

// A network log with one event per URL, each URL in the event's parameters, as Chrome writes them.
function netLogOf(...urls) {
  return { events: urls.map((url, index) => ({ time: `${index}`, params: { url } })) };
}

// Writes `body` (an object, or text as it is) to `name` in `dir` and returns the path.
function writeFixture(dir, name, body) {
  const file = path.join(dir, name);
  fs.writeFileSync(file, typeof body === 'string' ? body : JSON.stringify(body));
  return file;
}

function readText(file) {
  return fs.readFileSync(file, 'utf8');
}

function urlsOf(netlog) {
  return netlog.events.map((event) => event.params.url);
}

test('a token query value is replaced by REDACTED, and the file is left at mode 0600', (t) => {
  const file = writeFixture(scratchDir(t), 'netlog.json', netLogOf('https://front.test/api/sessions/s1?token=abc123'));
  redactNetLog(file);
  assert.deepEqual(urlsOf(JSON.parse(readText(file))), ['https://front.test/api/sessions/s1?token=REDACTED']);
  assert.equal(fs.statSync(file).mode & 0o777, 0o600);
  assert.deepEqual(fs.readdirSync(path.dirname(file)), ['netlog.json']);
});

test('a token among other parameters changes only its own value', (t) => {
  const file = writeFixture(scratchDir(t), 'netlog.json',
    netLogOf('wss://front.test/ws?session=s1&token=abc123&v=2#frag'));
  redactNetLog(file);
  assert.deepEqual(urlsOf(JSON.parse(readText(file))), ['wss://front.test/ws?session=s1&token=REDACTED&v=2#frag']);
});

test('a log without a token keeps every value', (t) => {
  const body = netLogOf('https://front.test/api/sessions/s1?session=s1', 'https://front.test/static/app.js?v=3');
  const file = writeFixture(scratchDir(t), 'netlog.json', body);
  redactNetLog(file);
  assert.deepEqual(JSON.parse(readText(file)), body);
});

test('two tokens in one log are both replaced, including one in a nested string', (t) => {
  const body = {
    events: [
      { params: { url: 'https://front.test/api/a?token=first' } },
      { params: { headers: ['Referer: https://front.test/page?token=second'] } },
    ],
  };
  const file = writeFixture(scratchDir(t), 'netlog.json', body);
  redactNetLog(file);
  assert.deepEqual(JSON.parse(readText(file)), {
    events: [
      { params: { url: 'https://front.test/api/a?token=REDACTED' } },
      { params: { headers: ['Referer: https://front.test/page?token=REDACTED'] } },
    ],
  });
});

test('an encoded token value is replaced whole', (t) => {
  const file = writeFixture(scratchDir(t), 'netlog.json',
    netLogOf('https://front.test/api?token=ab%2Bc%2Fd%3D%3D&next=/x'));
  redactNetLog(file);
  assert.deepEqual(urlsOf(JSON.parse(readText(file))), ['https://front.test/api?token=REDACTED&next=/x']);
  assert.doesNotMatch(readText(file), /ab%2B|%3D/);
});

test('a token in a request line ends at the space or the escape, and the rest of the line stays', (t) => {
  const lines = ['GET /api/ws?session=s1&token=abc123 HTTP/1.1\r\nHost: front.test\r\n', 'GET /x?token=def456\r\n'];
  const file = writeFixture(scratchDir(t), 'netlog.json', { events: [{ params: { headers: lines } }] });
  redactNetLog(file);
  const expected = [
    'GET /api/ws?session=s1&token=REDACTED HTTP/1.1\r\nHost: front.test\r\n',
    'GET /x?token=REDACTED\r\n',
  ];
  assert.deepEqual(JSON.parse(readText(file)), { events: [{ params: { headers: expected } }] });
});

test('a log that is missing throws', (t) => {
  assert.throws(() => redactNetLog(path.join(scratchDir(t), 'absent.json')), { code: 'ENOENT' });
});

test('a truncated log is redacted as text: its tokens go and its cut stays', (t) => {
  const file = writeFixture(scratchDir(t), 'cut.json',
    '{"events": [{"params": {"url": "https://front.test/?token=abc123"}}, ' +
    '{"params": {"url": "https://front.test/b?token=de');
  redactNetLog(file);
  assert.equal(readText(file),
    '{"events": [{"params": {"url": "https://front.test/?token=REDACTED"}}, ' +
    '{"params": {"url": "https://front.test/b?token=REDACTED');
  assert.equal(fs.statSync(file).mode & 0o777, 0o600);
});

// A fake Chrome for launchBrowser: a shell script that answers Browser.getVersion on its DevTools pipe (fd 3 in, fd 4
// out). On SIGTERM it completes its network log, as Chrome does while it exits, by copying exitLog over netLog.
function fakeChrome(netLog, exitLog) {
  return `#!/usr/bin/env bash
trap 'cp "${exitLog}" "${netLog}"; exit 0' TERM
re='"id":([0-9]+)'
while IFS= read -r -d '' message <&3; do
  if [[ $message =~ $re ]]; then
    printf '{"id":%s,"result":{"product":"HeadlessChrome/fake"}}\\0' "\${BASH_REMATCH[1]}" >&4
  fi
done
`;
}

function writeExecutable(dir, name, body) {
  const file = path.join(dir, name);
  fs.writeFileSync(file, body, { mode: 0o755 });
  return file;
}

test('a launch redacts its network log once its browser closes, after the browser has exited', async (t) => {
  const dir = scratchDir(t);
  const netLogPath = writeFixture(dir, 'netlog.json', netLogOf('https://front.test/api?token=abc123'));
  // The log Chrome completes as it exits. Its token is written only at the exit, so a redaction
  // that ran before the exit would leave it.
  const exitLogPath = writeFixture(dir, 'exit-netlog.json', netLogOf('https://front.test/api?token=at-exit'));
  const binary = writeExecutable(dir, 'fake-chrome', fakeChrome(netLogPath, exitLogPath));
  const browser = await launchBrowser({
    binary, proxyPort: 1, userDataDir: path.join(dir, 'profile'), logPath: path.join(dir, 'chrome.log'),
    trustedSpki: 'spki', netLogPath,
  });
  assert.equal(browser.version, 'HeadlessChrome/fake');
  await browser.close();
  assert.deepEqual(urlsOf(JSON.parse(readText(netLogPath))), ['https://front.test/api?token=REDACTED']);
  // A repeated close does not redact again: a log written after the first close keeps its text.
  fs.writeFileSync(netLogPath, JSON.stringify(netLogOf('https://front.test/api?token=later')));
  await browser.close();
  assert.match(readText(netLogPath), /token=later/);
});

test('a failed launch leaves its network log unredacted', async (t) => {
  const dir = scratchDir(t);
  // Reads the first DevTools call before it exits, as Chrome does: an unread call would reset the pipe under the bench.
  const binary = writeExecutable(dir, 'exits-now', '#!/usr/bin/env bash\nread -r -d "" _ <&3\nexit 3\n');
  const netLogPath = writeFixture(dir, 'netlog.json', netLogOf('https://front.test/api?token=abc123'));
  await assert.rejects(launchBrowser({
    binary, proxyPort: 1, userDataDir: path.join(dir, 'profile'), logPath: path.join(dir, 'chrome.log'),
    trustedSpki: 'spki', netLogPath,
  }), /Chrome exited \(3\)|DevTools pipe closed/);
  assert.match(readText(netLogPath), /token=abc123/);
});

test('a Chrome that exits with a call unread fails the launch, and its pipe reset does not crash', async (t) => {
  const dir = scratchDir(t);
  // Exits at once and never reads its pipe, so the bench's first call is unread when the child closes its end.
  const binary = writeExecutable(dir, 'exits-unread', '#!/usr/bin/env bash\nexit 3\n');
  await assert.rejects(launchBrowser({
    binary, proxyPort: 1, userDataDir: path.join(dir, 'profile'), logPath: path.join(dir, 'chrome.log'),
    trustedSpki: 'spki',
  }), /Chrome exited \(3\)|DevTools pipe/);
});
