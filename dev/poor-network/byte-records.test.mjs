// Tests of the byte-attribution records: the bytes of each URL in a window, the frame text record's shape, and the
// credential check that refuses a record text which holds a planted value of each credential class.

import assert from 'node:assert/strict';
import { createHmac } from 'node:crypto';
import { test } from 'node:test';

import { assertNoCredentialTexts, bytesByUrl, frameTextRecords } from './byte-records.mjs';

// The bench's access key, as CHARLIEBOT_SERVE_AUTH_HEADER carries it. The credential check reads the key from that
// variable on every call, so every test in this file runs with this synthetic header.
const SYNTHETIC_ACCESS_KEY = 'synthetic-access-key-7f3a';
process.env.CHARLIEBOT_SERVE_AUTH_HEADER = `Authorization: Bearer ${SYNTHETIC_ACCESS_KEY}`;

// A page whose requests are `[url, finishAt, bytes]`. A request with a null finishAt is still open.
function pageOf(requests) {
  return {
    requests: new Map(requests.map(([url, finishAt, bytes], index) => [String(index), { url, finishAt, bytes }])),
  };
}

test('bytesByUrl sums the bytes that finished in the window by origin and path, over every page', () => {
  const visible = pageOf([
    ['https://front.test/api/sessions/?ids=a&since=1', 10, 100],
    ['https://front.test/api/sessions/?ids=b', 20, 50],
    ['https://front.test/api/sessions/status?filter=all', 30, 40],
    ['https://cdn.test/app.js', 15, 900],
    ['https://other.test/api/sessions/?ids=d', 12, 7],
    ['https://front.test/api/sessions/?ids=old', 9, 999],
    ['https://front.test/api/sessions/?ids=late', 31, 999],
    ['https://front.test/api/sessions/?ids=open', null, 0],
  ]);
  const hidden = pageOf([['https://front.test/api/sessions/?ids=c', 25, 60]]);
  assert.deepEqual(bytesByUrl([visible, hidden], 10, 30), {
    'https://front.test/api/sessions/': 100 + 50 + 60,
    'https://front.test/api/sessions/status': 40,
    'https://cdn.test/app.js': 900,
    'https://other.test/api/sessions/': 7,
  });
});

test('frameTextRecords keeps each frame\'s type, bytes and text, and no other field', () => {
  const text = JSON.stringify({ type: 'message', message: { role: 'agent_message', content: 'synthetic reply' } });
  const frames = [{ at: 1, bytes: Buffer.byteLength(text), type: 'message', text, requestId: 'socket' }];
  assert.deepEqual(frameTextRecords(frames), [{ type: 'message', bytes: Buffer.byteLength(text), text }]);
});

// The frame a stream rep holds for `text`, as the tab keeps it.
function frameOf(text) {
  return [{ at: 1, bytes: Buffer.byteLength(text), type: 'message', text, requestId: 'socket' }];
}

const CLEAN_FRAME_TEXT = JSON.stringify({
  type: 'task_tree_changed',
  session_id: 'synthetic-session',
  note: 'basic setup',
});
const CLEAN_STATUS_TEXT = JSON.stringify({ 'synthetic-session': { has_running_tasks: false } });

// A frame text and a status body text that carry `value`, as a reply or a row would hold it.
const frameTextWith = (value) =>
  JSON.stringify({ type: 'message', message: { content: `synthetic reply ${value} end` } });
const statusTextWith = (value) => JSON.stringify({ 'synthetic-session': { note: value } });

// The error names the entry and the class, and never the matched value.
function recordFailure(error, entry, className, value) {
  assert.ok(error.message.includes(entry), `the error names ${entry}: ${error.message}`);
  assert.ok(error.message.includes(className), `the error names ${className}: ${error.message}`);
  assert.ok(!error.message.includes(value), 'the error names the class, not the matched value');
  return true;
}

// Plants `value` in a frame text and in a status body text. Each record field fails the rep and names itself and the
// class; clean text of both fields passes.
function assertPlantedValueFailsRecords(value, className) {
  assert.throws(
    () => frameTextRecords(frameOf(frameTextWith(value))),
    (error) => recordFailure(error, 'frameTexts[0]', className, value),
  );
  assert.throws(
    () => assertNoCredentialTexts('statusPoll.unchangedBodyTexts', [statusTextWith(value)]),
    (error) => recordFailure(error, 'statusPoll.unchangedBodyTexts[0]', className, value),
  );
  assert.equal(frameTextRecords(frameOf(CLEAN_FRAME_TEXT)).length, 1, 'clean frame text passes');
  assert.doesNotThrow(() => assertNoCredentialTexts('statusPoll.unchangedBodyTexts', [CLEAN_STATUS_TEXT]));
}

// The synthetic values, one per class. Each is built at run time from pieces, so no literal in this file reads as a
// live credential. The run token is signed as rust/crates/infra/core/src/run_token.rs signs one: the payload is the
// compact, key-sorted JSON of the three claims, and the signature is HMAC-SHA256 over the payload's base64url text.
const SYNTHETIC_RUN_TOKEN = (() => {
  const payload = Buffer.from(
    JSON.stringify({ agent: 'synthetic-agent', run_id: 'synthetic-run', session_id: 'synthetic-session' }),
  ).toString('base64url');
  return `${payload}.${createHmac('sha256', 'synthetic-signing-key').update(payload).digest('base64url')}`;
})();

test('an Authorization header value in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords('Authorization: Bearer synthetic-bearer-token', 'authorization-header');
});

test('a CharlieBot run token in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords(SYNTHETIC_RUN_TOKEN, 'charliebot-run-token');
});

test('a GitHub token in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords('ghp_' + 'Q'.repeat(36), 'github-token');
});

test('a Slack token in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords('xoxb-' + 'synthetic-slack-token', 'slack-token');
});

test('an Anthropic key in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords('sk-ant-' + 'synthetic-anthropic-key', 'anthropic-key');
});

test('an AWS access key ID in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords('AKIA' + '0123456789ABCDEF', 'aws-access-key-id');
});

test('the bench access key in a record text fails the rep and names its class, and clean text passes', () => {
  assertPlantedValueFailsRecords(SYNTHETIC_ACCESS_KEY, 'charliebot-access-key');
});

test('the credential check throws, and does not skip, when the access key cannot be read', () => {
  const header = process.env.CHARLIEBOT_SERVE_AUTH_HEADER;
  try {
    delete process.env.CHARLIEBOT_SERVE_AUTH_HEADER;
    assert.throws(() => assertNoCredentialTexts('frameTexts', [CLEAN_FRAME_TEXT]), /CHARLIEBOT_SERVE_AUTH_HEADER/);
    process.env.CHARLIEBOT_SERVE_AUTH_HEADER = '';
    assert.throws(() => assertNoCredentialTexts('frameTexts', [CLEAN_FRAME_TEXT]), /CHARLIEBOT_SERVE_AUTH_HEADER/);
    process.env.CHARLIEBOT_SERVE_AUTH_HEADER = 'Authorization:';
    assert.throws(() => assertNoCredentialTexts('frameTexts', [CLEAN_FRAME_TEXT]), /CHARLIEBOT_SERVE_AUTH_HEADER/);
  } finally {
    process.env.CHARLIEBOT_SERVE_AUTH_HEADER = `Authorization: Bearer ${SYNTHETIC_ACCESS_KEY}`;
  }
});

test('bare Basic text that is not an Authorization header passes the rep', () => {
  assert.doesNotThrow(() => frameTextRecords(frameOf(frameTextWith('Basic setup for the bench'))));
  assert.doesNotThrow(() =>
    assertNoCredentialTexts('statusPoll.unchangedBodyTexts', [statusTextWith('Basic setup for the bench')]),
  );
});

test('an Authorization Basic header value in a record text fails the rep and names its class', () => {
  const credentials = Buffer.from('synthetic-user:synthetic-password').toString('base64');
  assertPlantedValueFailsRecords(`Authorization: Basic ${credentials}`, 'authorization-header');
});
