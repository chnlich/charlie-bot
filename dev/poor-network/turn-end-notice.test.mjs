// Tests of the displayed turn-end notice text: the count reads the text of real turn-end notification frames, and a
// repetition with no such frame stops the count with an error that names the repetition.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import { test } from 'node:test';

import { displayedNoticeBytes } from './turn-end-notice.mjs';

// The frame in fixtures/<name>, as the socket delivered it: its bytes are the file's bytes (fixtures/README.md).
function frameOf(name) {
  const file = new URL(`./fixtures/${name}`, import.meta.url);
  return { type: 'message', text: fs.readFileSync(file, 'utf8') };
}

// The agent_message frame's content is 536 bytes, and the frame is 917. The content holds `&` and `<`, which the page
// escapes and then draws as those characters, so the count is the content's bytes.
test('the displayed text of a real agent_message frame counts its content bytes, not the frame bytes', () => {
  assert.equal(fs.statSync(new URL('./fixtures/agent-message.frame', import.meta.url)).size, 917);
  assert.equal(displayedNoticeBytes([frameOf('agent-message.frame')], 4), 536);
});

test('the displayed text of a real web_reply_notice frame counts its content bytes', () => {
  assert.equal(fs.statSync(new URL('./fixtures/web-reply-notice.frame', import.meta.url)).size, 379);
  assert.equal(displayedNoticeBytes([frameOf('web-reply-notice.frame')], 4), 83);
  assert.equal(displayedNoticeBytes([frameOf('agent-message.frame'), frameOf('web-reply-notice.frame')], 4), 619);
});

// A window with the reply's user echo, its stream and its master_done, and no notice, stops the count and names the
// repetition. An empty window does the same.
test('a repetition with no turn-end notification frame stops the count, naming the repetition', () => {
  const echo = '{"type":"message","message":{"role":"user","content":"pn-long answer","event_index":3}}';
  const frames = [
    { type: 'message', text: echo },
    { type: 'stream', text: '{"type":"stream","delta":"x"}' },
    { type: 'master_done', text: '{"type":"master_done"}' },
  ];
  assert.throws(
    () => displayedNoticeBytes(frames, 3),
    /long-stream repetition 3: no turn-end notification frame arrived between the send and master_done/,
  );
  assert.throws(() => displayedNoticeBytes([], 2), /long-stream repetition 2: no turn-end notification frame/);
});
