// ---------------------------------------------------------------------------
// Usage display helpers
// ---------------------------------------------------------------------------
function formatTokens(n) {
  return Math.round(n / 1000) + 'k';
}

function formatUsageCostValue(cost) {
  return cost == null ? 'N/A' : '$' + cost.toFixed(2);
}

// Each stream delta carries the whole accumulated draft; the paint re-renders
// it on a coalesced cadence (the incremental parse in markdown-renderer.js
// re-lexes only the tail after the last safe block boundary). The leading
// edge keeps first paint immediate, the trailing edge lands the last draft.
const STREAM_RENDER_MS = 200;
let streamRenderedAt = -STREAM_RENDER_MS;
let streamRenderTimer = null;
let streamPendingDraft = null;

// session-view.js (loaded after this file) registers whether the streaming
// node paints a worker transcript's tool activity; before that, any draft
// paints the plain text path.
let streamDraftTranscriptMode = null;

function setStreamDraftModeSupplier(fn) {
  streamDraftTranscriptMode = fn;
}

Chat.wire({setStreamDraftModeSupplier}, {});

function paintStreamDraft(draft) {
  const el = document.getElementById('streaming-msg');
  const inner = document.getElementById('streaming-content');
  const container = document.getElementById('messages');
  // A reader parked inside the 150px geometry band is still reading: under
  // the turn engine the follow decision is the engine's shouldFollow() — the
  // pin intent, or the follow the open deferred to the next turn.
  const engine = Chat.activeTurnEngineFor(container);
  const wasAtBottom = engine ? engine.shouldFollow() : shouldAutoScroll(container);
  el.classList.remove('hidden');
  const content = (draft && draft.content) || '';
  const thinking = (draft && draft.thinking) || '';
  const transcriptMode = streamDraftTranscriptMode ? streamDraftTranscriptMode() : null;
  var html = '';
  if (thinking) {
    html += thinkingToggleHtml('streaming-thinking', thinking);
  }
  // The parse below must see the recording window only, and a parse that
  // throws must not leave it set into later renders.
  streamPaintCodeTokens = [];
  try {
    html += parseStreamDraft(fixNestedFences(content));
  } finally {
    streamPaintCodeTokens = null;
  }
  if (transcriptMode) {
    // Each worker tool call is one flat row: its chip and one-line input
    // summary, with neither output nor a toggle. Text and thinking retain the
    // usual draft presentation above the tool rows.
    const tools = (draft && draft.tools) || [];
    html += tools.map(function(tool) {
      const summary = Chat.toolInputSummary(tool.name, tool.input);
      return '<div class="flex items-center gap-2 py-1">'
        + toolNameChipHtml(tool.name || '')
        + '<span class="text-xs text-slate-400 truncate flex-1 min-w-0">'
        + escapeHtml(String(summary.text || '')) + '</span></div>';
    }).join('');
  }
  inner.innerHTML = html;
  // The draft text is the walk's source; renderChatMath skips its full-text
  // KaTeX scan when it carries no math delimiter, and concatenation can only
  // create a delimiter across the seam, never remove one.
  renderChatMath(inner, content + thinking);
  restoreBottomPin(container, wasAtBottom, false);
}

function flushStreamDraft() {
  streamRenderTimer = null;
  const draft = streamPendingDraft;
  streamPendingDraft = null;
  if (draft === null) return;
  streamRenderedAt = Date.now();
  paintStreamDraft(draft);
}

function showStreaming(draft) {
  if (streamRenderTimer === null && Date.now() - streamRenderedAt >= STREAM_RENDER_MS) {
    streamRenderedAt = Date.now();
    paintStreamDraft(draft);
    return;
  }
  streamPendingDraft = draft;
  if (streamRenderTimer === null) streamRenderTimer = setTimeout(flushStreamDraft, STREAM_RENDER_MS);
}

function hideStreaming() {
  // A pending trailing paint must not land after a hide: callers hide from
  // end-of-turn or context-switch paths (committed bubble, error, session swap).
  if (streamRenderTimer !== null) {
    clearTimeout(streamRenderTimer);
    streamRenderTimer = null;
  }
  streamPendingDraft = null;
  // The incremental parse state survives the hide: parseStreamDraft reuses it
  // only when the next draft's fixed text extends the parsed prefix and parses
  // fresh otherwise, so a switch's re-show of the same pending draft re-parses
  // only the appended tail instead of the whole accumulated draft.
  // A hide of an already hidden, empty holder writes nothing: each write to the holder is a mutation of the list that
  // the catch-up of an open watches (every commit and error hides it).
  const holder = document.getElementById('streaming-msg');
  if (!holder.classList.contains('hidden')) holder.classList.add('hidden');
  const content = document.getElementById('streaming-content');
  if (content.firstChild !== null) content.innerHTML = '';
}
