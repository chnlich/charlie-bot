'use strict';
// The live-corpus scan: the chat files under ~/.charliebot/sessions, read-only.
const fs = require('node:fs');
const path = require('node:path');
const { MAX_STRING_LENGTH } = require('node:buffer').constants;

// The live-corpus root liveChatFiles walks. Exported so a suite can skip hosts that carry no live corpus
// (CI, fresh checkouts).
const LIVE_CHAT_ROOT = path.join(process.env.HOME, '.charliebot', 'sessions');

// Every live session's chat file as { p, size }, skipping the sessions whose
// file is absent or unreadable. The census largestAssistantDraft walks.
function liveChatFiles() {
  const files = [];
  for (const d of fs.readdirSync(LIVE_CHAT_ROOT)) {
    const p = path.join(LIVE_CHAT_ROOT, d, 'data', 'chat_events.jsonl');
    try { files.push({ p, size: fs.statSync(p).size }); } catch { continue; }
  }
  return files;
}

// One chat file's lines, streamed: a single tool_result line can carry ~1 GB,
// past Node's max string length, and a whole-file readFileSync throws
// ERR_STRING_TOO_LONG on the file holding it. Lines ride byte buffers to the
// newline and only complete lines decode, so a chunk boundary never splits a
// UTF-8 character. A line above MAX_STRING_LENGTH bytes is dropped unparsed.
// At or under the cap the char count (bounded by the byte count) always parses,
// and no JSON event line that size holds a body the scan reads.
const CHUNK_BYTES = 1 << 20;

function* chatFileLines(p) {
  const fd = fs.openSync(p, 'r');
  try {
    const buf = Buffer.alloc(CHUNK_BYTES);
    let pieces = [];
    let pending = 0; // bytes accumulated for the line in progress
    let overflow = false;
    for (;;) {
      const n = fs.readSync(fd, buf, 0, CHUNK_BYTES, null);
      if (n === 0) break;
      let start = 0;
      while (start < n) {
        const nl = buf.subarray(start, n).indexOf(10);
        if (nl === -1) {
          if (!overflow) {
            pieces.push(Buffer.from(buf.subarray(start, n)));
            pending += n - start;
            if (pending > MAX_STRING_LENGTH) { pieces = []; overflow = true; }
          }
          start = n;
        } else {
          const end = start + nl;
          if (!overflow) {
            pieces.push(Buffer.from(buf.subarray(start, end)));
            const line = Buffer.concat(pieces);
            if (line.length <= MAX_STRING_LENGTH) yield line.toString('utf8');
          }
          pieces = [];
          pending = 0;
          overflow = false;
          start = end + 1;
        }
      }
    }
    if (!overflow && pieces.length) {
      const line = Buffer.concat(pieces);
      if (line.length <= MAX_STRING_LENGTH) yield line.toString('utf8');
    }
  } finally {
    fs.closeSync(fd);
  }
}

// The largest single assistant text block across live chat files that accept()
// passes; '' when none does. A block cannot exceed its file's size, so files no
// larger than the current best are skipped.
function largestAssistantDraft(accept) {
  const files = liveChatFiles().sort((a, b) => a.size - b.size);
  let best = '';
  for (const f of files) {
    if (f.size <= best.length) continue;
    for (const line of chatFileLines(f.p)) {
      if (!line || line.indexOf('"assistant"') === -1) continue;
      let ev;
      try { ev = JSON.parse(line); } catch { continue; }
      if (ev.type !== 'assistant' || !ev.message) continue;
      const blocks = Array.isArray(ev.message.content) ? ev.message.content : [];
      for (const block of blocks) {
        if (block && block.type === 'text' && typeof block.text === 'string'
            && block.text.length > best.length && accept(block.text)) {
          best = block.text;
        }
      }
    }
  }
  return best;
}

module.exports = {
  LIVE_CHAT_ROOT,
  liveChatFiles,
  largestAssistantDraft,
};
