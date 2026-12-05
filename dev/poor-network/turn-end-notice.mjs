// The displayed turn-end notice text of one long-stream repetition. reply-text.mjs adds it to the reply's own text, so
// the long-stream metric's denominator holds the notice text that the reader sees and not the frames' envelopes.
//
// A turn-end notification frame is a socket `message` frame whose chat row has the role `agent_message` or
// `web_reply_notice`. The row's `content` is the notice text; socket_frames keeps the row's content as it is
// (rust/crates/runtime/store/src/streaming.rs).
//
// The page draws the content as the row's text: the agent_message bubble writes escapeHtml(msg.content) into its body
// (web/static/js/chat/rendering.js:1154), and the web_reply_notice pill writes it into the pill (rendering.js:1174).
// escapeHtml round-trips the characters through the DOM, so the reader sees the content's characters. The count is the
// content's UTF-8 bytes, not the length of its escaped HTML. The agent bubble also draws the AGENT label and the
// sender's name (rendering.js:1150-1152). Those are labels, not notice text, so the count leaves them out.
//
// The socket row does not name the check that wrote an agent_message, so the count takes every such row in the window
// that the caller passes: the frames from a repetition's send to its master_done, the window of its socket bytes.

// The chat roles that carry a turn-end notice on the socket.
const NOTICE_ROLES = new Set(['agent_message', 'web_reply_notice']);

// The UTF-8 bytes of the displayed notice text in `frames`, each frame with its `text` as it arrived. A repetition with
// no notification frame is an error: the count reads no other source for it.
export function displayedNoticeBytes(frames, repetition) {
  let bytes = 0;
  let notices = 0;
  for (const frame of frames) {
    if (frame.type !== 'message') {
      continue;
    }
    // A `message` frame with no chat row carries no notice. The sidebar's broadcast has that shape (streaming.rs).
    const row = JSON.parse(frame.text).message;
    if (row === undefined || !NOTICE_ROLES.has(row.role)) {
      continue;
    }
    if (typeof row.content !== 'string') {
      throw new Error(`long-stream repetition ${repetition}: the ${row.role} frame has no string content`);
    }
    bytes += Buffer.byteLength(row.content);
    notices += 1;
  }
  if (notices === 0) {
    throw new Error(
      `long-stream repetition ${repetition}: no turn-end notification frame arrived between the send and master_done ` +
        '(a message frame whose row has the role agent_message or web_reply_notice)',
    );
  }
  return bytes;
}
