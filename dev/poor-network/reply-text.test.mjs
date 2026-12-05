// Tests of the long-stream reply text count: the notices the reader sees count, the events the reader never sees do
// not, and the count stops on a definition name or an event type that it does not know.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { NOTICE_COUNTS_AS_CONTENT, replyTextBytes } from './reply-text.mjs';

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

// Fixture A: a reply whose stream carries two notices the chat view shows, an error line and a progress line. The
// progress line quotes the command that the stream named under the same id. The byte counts are the UTF-8 lengths of
// the lines as the chat view shows them: 22 + 61 + 30 + 19.
test('a notice the reader sees counts as reply content, at the byte count of the line the chat view shows', () => {
  const events = [
    { type: 'thought', text: 'The reply says hello.\n' },
    { type: 'command', id: 'c-1', command: 'make   build\nall' },
    { type: 'command_progress', id: 'c-1', killed: false, elapsed_seconds: 75, pid: 42 },
    { type: 'error', message: 'rate limit: retry later' },
    { type: 'thought', text: 'Retry in a minute.\n' },
  ];
  assert.equal(countStream(events, NOTICE_COUNTS_AS_CONTENT), 132);
});

// Fixture B: a reply stream with events the reader never sees: a session id, a context reading, a compaction marker
// and a result whose own text is not shown. Only the reply's text counts: 22 bytes, the same count as before notices
// counted.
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
  assert.equal(countStream(events, NOTICE_COUNTS_AS_CONTENT), 22);
});

// A progress line says whether the command was killed, its elapsed time in seconds below one minute and in minutes
// from one minute up, and its pid. Without a command under the id, it names no command.
test('a progress line states its state and time as the translator writes them', () => {
  const progress = (fields) => countStream(
    [{ type: 'command_progress', id: 'c-9', pid: 42, ...fields }],
    NOTICE_COUNTS_AS_CONTENT,
  );
  assert.equal(progress({ killed: true, elapsed_seconds: 5 }), 37); // "Command terminated after 5 s (pid 42)"
  assert.equal(progress({ killed: false, elapsed_seconds: 0.5 }), 42); // "Command still running after 0.5 s (pid 42)"
  assert.equal(progress({ killed: false, elapsed_seconds: 3600 }), 43); // "Command still running after 60 min (pid 42)"
});

test('an unknown definition name stops the count', () => {
  assert.throws(
    () => countStream([{ type: 'thought', text: 'x' }], 'thought-only'),
    /unknown long-stream definition "thought-only"/,
  );
});

test('an event type that has no chat view stops the count', () => {
  assert.throws(
    () => countStream([{ type: 'status', text: 'unclassified' }], NOTICE_COUNTS_AS_CONTENT),
    /event type "status" has no chat view/,
  );
});
