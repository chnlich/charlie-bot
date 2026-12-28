(function() {
  const Chat = globalThis.Chat;

// ---------------------------------------------------------------------------
// The line under the Thinking row: the newest text block the running turn's main agent wrote, in a manager
// session's For you view. It reads what the page already holds: the streamed draft (stream-draft.js), which is the
// block still open, and the engine's committed assistant messages. A sub-agent's text is in neither.
//
// Only text after the newest user message and the last round's end counts, by log index. A send that the server has
// not echoed has no index yet, so it clears the line on its own. A user message makes the server commit the open
// draft, so a draft the page holds was written after every indexed user message.
// ---------------------------------------------------------------------------

// The head of a block that two lines can show, so a stream frame never re-reads a long block.
const SOURCE_LIMIT = 2000;

function newestText(entries) {
  let floor = -1;
  for (const {msg} of entries) {
    if (msg.role === 'user') {
      if (!msg.refused_send && pendingUserRequestIds.has(msg.request_id)) return '';
    } else if (msg.role !== Chat.SEPARATOR_ROLE) {
      continue;
    }
    if (msg.event_index != null) floor = Math.max(floor, msg.event_index);
  }
  const draft = takeStreamedDraft().content;
  if (draft) return draft;
  const written = entries.findLast(({msg}) => msg.role === 'assistant' && msg.content && msg.event_index > floor);
  return written ? String(written.msg.content) : '';
}

// Markdown as running plain text: fence, heading, list, table and emphasis marks go, code keeps its characters.
function plainText(markdown) {
  let inFence = false;
  const lines = [];
  for (const raw of markdown.slice(0, SOURCE_LIMIT).split('\n')) {
    const line = raw.trim();
    if (/^(?:`{3,}|~{3,})/.test(line)) {
      inFence = !inFence;
    } else if (inFence) {
      lines.push(line);
    } else if (!/^\|?[\s:|-]*-{3}[\s:|-]*$/.test(line)) {
      lines.push(line.startsWith('|') && line.endsWith('|') ? Chat.tableRowText(line) : Chat.stripInlineMarkdown(line)
          .replace(/(^|[^\w*])\*(?=\S)([^*]*[^\s*])\*(?![\w*])/g, '$1$2'));
    }
  }
  return lines.filter(Boolean).join(' ');
}

// Writes the line for what the page holds now. The bar's own visibility hides the line between turns.
function refreshThinkingText() {
  const line = document.getElementById('thinking-text');
  if (!line) return;
  const engine = Chat.activeTurnEngineFor(document.getElementById('messages'));
  const text = engine && Chat.ForYou.showsManagerForYou() ? plainText(newestText(engine.entries)) : '';
  if (line.textContent !== text) line.textContent = text;
}

Chat.registerThinkingText(refreshThinkingText);

})();
