// Tests of the byte-attribution records: the bytes of each URL in a window, and the frame text record's shape.

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { bytesByUrl, frameTextRecords } from './byte-records.mjs';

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
