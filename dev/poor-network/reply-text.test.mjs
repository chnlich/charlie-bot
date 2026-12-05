// Tests of the long-stream reply text count: the reply's own text counts, the events the reader never sees do not, and
// the count stops on a definition name or an event type that it does not know.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { replyTextBytes, TURN_END_NOTICE_TEXT_COUNTS_AS_CONTENT } from './reply-text.mjs';

// Counts a stream the way the bench does: the events are written as reply-0.ndjson, and replyTextBytes reads that file.
function countStream(events, definition) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-reply-text-'));
  try {
    fs.writeFileSync(path.join(dir, 'reply-0.ndjson'), events.map((event) => `${JSON.stringify(event)}\n`).join(''));
    return replyTextBytes(dir, definition);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

// A reply stream with events the reader never sees: a session id, a context reading, a compaction marker and a result
// whose own text is not shown. Only the reply's text counts: 22 bytes.
test('text the reader never sees does not count', () => {
  const events = [
    { type: 'session', session_id: 'c-session-7' },
    { type: 'thought', text: 'The reply says hello.\n' },
    {
      type: 'context', model: 'hidden-model', prompt_tokens: 1200, context_window: 200000,
      compact_threshold: 180000,
    },
    { type: 'compact', trigger: 'auto', pre_tokens: 180000 },
    { type: 'result', result: 'hidden final text', usage: { input_tokens: 1000, output_tokens: 2000 } },
  ];
  assert.equal(countStream(events, TURN_END_NOTICE_TEXT_COUNTS_AS_CONTENT), 22);
});

// A chat notice is not a turn-end notification frame, so a stream that carries one stops the count under this name.
test('a chat notice in the reply stream stops the count', () => {
  assert.throws(
    () => countStream([{ type: 'error', message: 'rate limit' }], TURN_END_NOTICE_TEXT_COUNTS_AS_CONTENT),
    /event type "error" has no chat view/,
  );
  assert.throws(
    () => countStream(
      [{ type: 'command_progress', id: 'c-9', killed: false, elapsed_seconds: 5, pid: 42 }],
      TURN_END_NOTICE_TEXT_COUNTS_AS_CONTENT,
    ),
    /event type "command_progress" has no chat view/,
  );
});

test('an unknown definition name stops the count', () => {
  assert.throws(
    () => countStream([{ type: 'thought', text: 'x' }], 'thought-only'),
    /unknown long-stream definition "thought-only"/,
  );
});

test('an event type that has no chat view stops the count', () => {
  assert.throws(
    () => countStream([{ type: 'status', text: 'unclassified' }], TURN_END_NOTICE_TEXT_COUNTS_AS_CONTENT),
    /event type "status" has no chat view/,
  );
});
