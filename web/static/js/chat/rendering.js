(function() {
  const Chat = globalThis.Chat;
  const formatBubbleTime = Chat.formatBubbleTime;
  const escapeHtmlAttr = Chat.escapeHtmlAttr;
  const messageIdentityAttrs = Chat.messageIdentityAttrs;
  const renderRoundRatingButtons = Chat.renderRoundRatingButtons;
  const markFileLinks = Chat.markFileLinks;
  const toolInputSummary = Chat.toolInputSummary;
  const isErrorRow = Chat.isErrorRow;
  const threadReplyOf = Chat.threadReplyOf;
  const summonPlatformOf = Chat.summonPlatformOf;
  const noteMentionName = Chat.noteMentionName;
  const mentionNamesHtml = Chat.mentionNamesHtml;
  const mentionNamesText = Chat.mentionNamesText;
  const platformBadgeHtml = Chat.platformBadgeHtml;
  const platformLabel = Chat.platformLabel;
  const webBadgeHtml = Chat.webBadgeHtml;
  const SEPARATOR_ROLE = Chat.SEPARATOR_ROLE;

// The one branch glyph: the clone_start banner's "Cloned from" marker below
// and the separator's "Clone to here" button (sidebar/modals.js).
const CLONE_SVG = cbIcon('clone', 14);

// A handler result line's mark: the check for a handler that succeeded, the cross for one that failed.
// A row stored before the kind field has no mark; its text keeps the mark it was stored with.
const HANDLER_MARK_ICONS = {handler_ok: 'done', handler_error: 'failed'};

function renderToolActivity(tools) {
  if (!Array.isArray(tools) || !tools.length) return '';
  const rows = renderToolRows(tools);
  const label = tools.length + ' tool call' + (tools.length !== 1 ? 's' : '');
  return '<div class="mt-2 border border-slate-600/30 rounded-lg overflow-hidden">'
    + '<button onclick="toggleToolCalls(this)" class="w-full flex items-center justify-between px-3 py-1.5'
    + ' bg-slate-800/50 hover:bg-slate-800 transition-colors text-xs text-slate-400">'
    + '<span>' + label + '</span>'
    + cbIcon('disclosure', 12, 'tool-calls-mark')
    + '</button>'
    + '<div class="hidden bg-slate-800/30 px-3 py-2">' + rows + '</div>'
    + '</div>';
}

// The tool-call toggle: shows or hides the rows after it and swaps the mark to match.
function toggleToolCalls(btn) {
  const rows = btn.nextElementSibling;
  const open = !rows.classList.toggle('hidden');
  btn.querySelector('.tool-calls-mark').outerHTML = Chat.disclosureIcon(open, 12, 'tool-calls-mark');
}

// The rows of one tool list. A row that started a subagent carries the subagent's card under its header.
function renderToolRows(tools) {
  return tools.map(function(tool, i) {
    const summary = toolInputSummary(tool.name, tool.input);
    const text = summary.text;
    const limit = summary.limit;
    let summaryHtml;
    if (limit > 0 && text.length > limit) {
      const sid = 'ts-' + Math.random().toString(36).slice(2);
      summaryHtml = escapeHtml(text.substring(0, limit))
        + showMoreToggleHtml(sid, escapeHtml(text.substring(limit)));
    } else {
      summaryHtml = escapeHtml(text);
    }
    let outputHtml = '';
    if (tool.output) {
      const outText = String(tool.output);
      const colorCls = tool.is_error ? 'text-red-400' : 'text-slate-400';
      if (outText.length > 500) {
        const oid = 'to-' + Math.random().toString(36).slice(2);
        outputHtml = '<pre class="mt-1 text-xs ' + colorCls + ' whitespace-pre-wrap break-words">'
          + wrapWideChars(escapeHtml(outText.substring(0, 500)))
          + showMoreToggleHtml(oid, wrapWideChars(escapeHtml(outText.substring(500))))
          + '</pre>';
      } else {
        outputHtml = '<pre class="mt-1 text-xs ' + colorCls + ' whitespace-pre-wrap break-words">' + wrapWideChars(escapeHtml(outText)) + '</pre>';
      }
      if (tool.output_truncated) {
        outputHtml += '<div class="mt-1 text-xs text-slate-500">output truncated &mdash; full text in the session\'s raw events</div>';
      }
    }
    if (tool.input_truncated) {
      outputHtml += '<div class="mt-1 text-xs text-slate-500">input truncated &mdash; full text in the session\'s raw events</div>';
    }
    const borderCls = i > 0 ? 'border-t border-slate-600/50 ' : '';
    const truncCls = (limit > 0 && text.length > limit) ? '' : 'truncate ';
    const subagentHtml = tool.subagent ? renderSubagentCard(tool.subagent) : '';
    return '<div class="' + borderCls + 'py-1.5">'
      + '<div class="flex items-center gap-2">'
      + toolNameChipHtml(tool.name || '')
      + '<span class="text-xs text-slate-400 ' + truncCls + 'flex-1 min-w-0">' + summaryHtml + '</span>'
      + '</div>'
      + subagentHtml
      + outputHtml
      + '</div>';
  }).join('');
}

const SUBAGENT_STATUS_CLASS = {
  running: 'text-amber-400',
  completed: 'text-emerald-400',
  failed: 'text-red-400',
  stopped: 'text-slate-400',
};

// The color class of one subagent status. The store emits only the table's four values, so a status outside it
// breaches that contract: the lookup throws rather than painting a card with no class.
function subagentStatusClass(status) {
  if (!Object.hasOwn(SUBAGENT_STATUS_CLASS, status)) {
    throw new Error('Unknown subagent status: ' + status);
  }
  return SUBAGENT_STATUS_CLASS[status];
}

// The card of a subagent under the Agent row that started it. The header stays visible. The subagent's own rows
// fold below it. The row count in the header is the subagent's tool uses, so the parent's count never includes them.
function renderSubagentCard(subagent) {
  const statusCls = subagentStatusClass(subagent.status);
  const uses = subagent.tool_uses == null ? ''
    : '<span class="text-slate-500 whitespace-nowrap">' + subagent.tool_uses + ' tool call'
      + (subagent.tool_uses !== 1 ? 's' : '') + '</span>';
  const time = subagent.duration_ms == null ? ''
    : '<span class="text-slate-500 whitespace-nowrap">' + (subagent.duration_ms / 1000).toFixed(1) + 's</span>';
  let body = '';
  if (subagent.tools.length) {
    body = '<button onclick="this.nextElementSibling.classList.toggle(\'hidden\')" class="mt-1 text-xs text-slate-400 hover:text-slate-300">'
      + subagent.tools.length + ' row' + (subagent.tools.length !== 1 ? 's' : '') + '</button>'
      + '<div class="hidden">' + renderToolRows(subagent.tools) + '</div>';
  }
  return '<div class="mt-2 ml-2 px-3 border-l border-slate-600/50">'
    + '<div class="flex items-center gap-2 text-xs">'
    + '<span class="text-slate-300 whitespace-nowrap">' + escapeHtml(subagent.type) + '</span>'
    + '<span class="text-slate-300 truncate flex-1 min-w-0">' + escapeHtml(subagent.description) + '</span>'
    + '<span class="' + statusCls + ' whitespace-nowrap">' + escapeHtml(subagent.status) + '</span>'
    + uses + time
    + '</div>'
    + body
    + '</div>';
}

// A message that a live update re-renders keeps the blocks its reader opened. A toggle is a button whose next
// sibling is the block it shows or hides. Toggles pair up by their order under the message, which holds while a
// new toggle does not appear before an open one. A pull request card's Details pair up the same way.
function carryOpenBlocks(from, to) {
  const details = to.querySelectorAll('.pr-details');
  from.querySelectorAll('.pr-details').forEach((block, i) => {
    if (i < details.length) details[i].open = block.open;
  });
  const toggles = (root) => Array.from(root.querySelectorAll('button')).filter((button) => button.nextElementSibling);
  const targets = toggles(to);
  toggles(from).forEach((button, i) => {
    if (i >= targets.length) return;
    const block = targets[i].nextElementSibling;
    if (button.nextElementSibling.classList.contains('hidden')) block.classList.add('hidden');
    else block.classList.remove('hidden');
  });
}

function renderRawBackendOutput(text) {
  // Keep literal protocol paths inert during the file-link post-processing.
  return '<details class="prose-msg border border-slate-600/30 rounded-lg overflow-hidden">'
    + '<summary class="cursor-pointer flex items-center justify-between gap-3 px-3 py-2 bg-slate-800/50 text-xs text-slate-300">'
    + '<span class="font-medium">Raw backend output</span>'
    + '<span class="text-slate-500 whitespace-nowrap">' + text.length + ' characters</span>'
    + '</summary>'
    + '<div class="code-block">'
    + '<div class="code-header"><span class="code-lang">literal text</span><button class="copy-btn" onclick="copyCode(this)">Copy</button></div>'
    + '<pre style="max-height:24rem;overflow:auto"><code data-embedded="1">' + wrapWideChars(escapeHtml(text)) + '</code></pre>'
    + '</div>'
    + '</details>';
}

function renderedMessageId(el) {
  return el && el.dataset ? (el.dataset.messageId || '') : '';
}

function renderedMessageRole(el) {
  return el && el.dataset ? (el.dataset.messageRole || '') : '';
}

function isStableRenderedMessage(el) {
  return Boolean(renderedMessageId(el) && renderedMessageRole(el));
}

// The two log indexes that messageIdentityAttrs writes on a message wrapper; null when the message has none.
function renderedEventIndex(el) {
  return el.dataset.eventIndex == null ? null : Number(el.dataset.eventIndex);
}

function renderedReceivedIndex(el) {
  return el.dataset.receivedIndex == null ? null : Number(el.dataset.receivedIndex);
}

function isReceivedRenderedMessage(el) {
  return renderedReceivedIndex(el) !== null;
}

// ---------------------------------------------------------------------------
// Turn outline fold
//
// Every finished turn (one stimulus-to-answer round, ending in a separator)
// lives in one `.turn-wrap`: that span's own nodes in their original order,
// plus one `.turn-row`. Folded shows the row and hides the span. Open does the
// reverse. Nothing is ever unwrapped. After wrapping, the only nodes that ever
// move are a span's carried inputs, queued for the next round. So a
// reader-expanded `N steps` bar, an open separator panel and embedded package
// iframes all survive every later derive.
// ---------------------------------------------------------------------------
const TURN_TYPE_LABELS = {user: 'You', scheduled_trigger: 'Trigger', agent_message: 'Agent', worker_summary: 'Worker', child_report: 'Report'};
const TEXT_NODE = 3;

// #streaming-msg and #load-more-sentinel are container fixtures owned by no
// turn — the sentinel sits at the top of a paginated page, exactly where a
// span would otherwise start.
function isTurnSpanNode(el) {
  return el.id !== 'streaming-msg' && el.id !== 'load-more-sentinel';
}

// One pass over the container's flat runs, wrapping each finished turn as
// its separator lands. An existing wrapper is a settled turn: its span can
// no longer change, so it only ends the run before it. Wrapping in run order
// — not after collecting every span — lets one span's carried inputs join
// the next span inside this same derive. wrapTurn moves them to just after
// the new wrapper, and the run continues from there.
function collectTurns(root) {
  let nodes = [];

  Array.from(root.children).forEach(el => {
    if (el.classList.contains('turn-wrap')) {
      nodes = [];
      return;
    }
    if (!isTurnSpanNode(el)) return;
    nodes.push(el);
    if (isStableRenderedMessage(el) && renderedMessageRole(el) === SEPARATOR_ROLE) {
      const turn = describeTurn(nodes);
      nodes = turn ? turn.carried.slice() : [];
      if (turn) wrapTurn(root, turn);
    }
  });
}

// The parts of one finished turn — computed by the one shared span rule
// (shared.js) over the rendered elements. Null for a span that stays flat: a
// bare separator with an empty body. `carried` lists the span's queued
// inputs. wrapTurn moves their nodes to just after the wrapper.
// The span's nodes in drawing order: each received input moves to its receipt point. The separator closes the span
// and stays last.
function describeTurn(nodes) {
  const ordered = placeReceivedInputs(nodes.slice(0, -1), renderedReceivedIndex, renderedEventIndex)
    .concat(nodes.slice(-1));
  const messages = ordered.filter(isStableRenderedMessage);
  const separator = messages[messages.length - 1];
  const body = messages.slice(0, -1);
  const split = splitTurnSpan(body, renderedMessageRole, isReceivedRenderedMessage);
  if (!split.head) return null;
  return {
    nodes: ordered,
    head: split.head,
    conclusion: split.conclusion,
    separator,
    foldGroups: split.folds,
    carried: split.carried,
  };
}

function turnFoldKey(turn) {
  return [
    renderedMessageId(turn.head),
    turn.conclusion ? renderedMessageId(turn.conclusion) : '',
    renderedMessageId(turn.separator),
  ].join('|');
}

function turnFoldLabel(count) {
  return count + ' step' + (count === 1 ? '' : 's');
}

// The bar's content: its label and the collapsed disclosure chevron. The bar's aria-expanded turns the
// chevron open in styles.css, so the chevron element stays put and its turn animates.
function turnFoldBarHtml(count) {
  return '<span class="turn-fold-label">' + turnFoldLabel(count) + '</span>'
    + cbIcon('disclosure', 14, 'turn-fold-chevron');
}

function setTurnFoldBarExpanded(btn, expanded) {
  btn.setAttribute('aria-expanded', String(expanded));
  btn.setAttribute('title', expanded ? 'Collapse steps' : 'Expand steps');
}

function buildTurnFoldBar(turnKey, count) {
  const btn = document.createElement('button');
  btn.type = 'button';
  btn.className = 'turn-fold-bar';
  btn.dataset.turnFoldKey = turnKey;
  btn.onclick = function() { toggleTurnFold(this); };
  btn.innerHTML = turnFoldBarHtml(count);
  setTurnFoldBarExpanded(btn, false);
  return btn;
}

// The `N steps` band: the stable messages between head and conclusion. New
// bands start collapsed. Expand all opens them from the derive. The engine
// drives this with already-rendered elements. The legacy derive drives it
// with its DOM turn.
function installTurnFold(wrap, foldRange, turnKey) {
  if (!foldRange.length) return;

  const content = document.createElement('div');
  content.className = 'turn-fold-content space-y-3 hidden';
  content.dataset.turnFoldKey = turnKey;

  const bar = buildTurnFoldBar(content.dataset.turnFoldKey, foldRange.length);
  const ref = foldRange[0];
  wrap.insertBefore(bar, ref);
  wrap.insertBefore(content, ref);
  foldRange.forEach(el => content.appendChild(el));
}

function installTurnFoldFromTurn(wrap, turn) {
  const key = turnFoldKey(turn);
  turn.foldGroups.forEach(group => installTurnFold(wrap, group, key));
}

function turnFoldContent(btn) {
  const content = btn.nextElementSibling;
  if (!content || !content.classList.contains('turn-fold-content')) {
    throw new Error('Turn fold content missing');
  }
  return content;
}

function setTurnFoldExpanded(btn, expanded) {
  turnFoldContent(btn).classList.toggle('hidden', !expanded);
  setTurnFoldBarExpanded(btn, expanded);
}

function toggleTurnFold(btn) {
  const wrap = btn.closest && btn.closest('.turn-wrap');
  const engine = turnEngineForWrap(wrap);
  if (engine) {
    engine.toggleNSteps(btn);
    return;
  }
  const expanded = turnFoldContent(btn).classList.contains('hidden');
  wrap.querySelectorAll('.turn-fold-bar').forEach(bar => setTurnFoldExpanded(bar, expanded));
}

// ---------------------------------------------------------------------------
// Fold row: six derived fields, all read off the turn's own messages
// ---------------------------------------------------------------------------

// Rendered nodes read back with element boundaries as line breaks, so a
// trailing time div can never merge into the first line.
function renderedNodeText(node) {
  if (node.nodeType === TEXT_NODE) return node.textContent;
  return Array.from(node.childNodes).map(renderedNodeText).join('\n');
}

// `.prose-msg[data-raw]` carries the message's own unrendered markdown. A plain
// bubble keeps its text in `.whitespace-pre-wrap`, which also leaves the
// input-mode badge and the time div out of the first line.
function messageSourceText(el) {
  // A pull request card titles its turn by the pull request's name line.
  const pullTitle = el.querySelector('.pr-title');
  if (pullTitle) return pullTitle.textContent;
  const prose = el.querySelector('.prose-msg');
  if (prose) return prose.dataset.raw != null ? prose.dataset.raw : renderedNodeText(prose);
  const plain = el.querySelector('.whitespace-pre-wrap');
  if (plain) return renderedNodeText(plain);
  return renderedNodeText(el);
}

// The markdown a one-line field cannot show is dropped from a text run. The dropped parts are a
// heading's #, a list marker, a link's target, emphasis markers and the backticks around inline code.
// Inline code keeps its own text, so `__init__.py` keeps its underscores.
function stripInlineMarkdown(sample) {
  return sample
    .replace(/^(?:#{1,6}|[-*+>]|\d+[.)])\s+/, '')
    .replace(/\[([^\]]*)\]\([^)]*\)/g, '$1')
    .split(/(`[^`]*`)/)
    .map((part) => (part.length > 1 && part.startsWith('`') && part.endsWith('`')
      ? part.slice(1, -1)
      : part.replace(/\*\*|__/g, '').replace(/`/g, '')))
    .join('')
    .trim();
}

// A table row read as text: its cells, each with its own inline markdown dropped.
function tableRowText(line) {
  return line.split('|').slice(1, -1)
    .map((cell) => stripInlineMarkdown(cell))
    .filter((cell) => cell)
    .join(' · ');
}

// The one-line field drops the markdown it cannot show: a heading's #, a list marker, a link's
// target, inline code's backticks and emphasis markers. A fenced block contributes its first code
// line, not the fence's language tag. A table contributes its first data row's cells, not the
// header or the delimiter row.
function turnFirstLine(text) {
  const lines = String(text).split('\n');
  let inFence = false;
  // 'none' outside a table, 'header' after its header row, 'data' from its delimiter row on.
  let tableRow = 'none';
  for (const raw of lines) {
    const line = raw.trim();
    if (!line) {
      tableRow = 'none';
      continue;
    }
    if (/^(?:`{3,}|~{3,})/.test(line)) {
      inFence = !inFence;
      continue;
    }
    if (inFence) return line;
    if (line.startsWith('|') && line.endsWith('|')) {
      if (tableRow === 'none') {
        tableRow = 'header';
        continue;
      }
      if (tableRow === 'header') {
        tableRow = 'data';
        if (/^\|[\s:|-]+\|$/.test(line)) continue;
      }
      return tableRowText(line);
    }
    tableRow = 'none';
    const cleaned = stripInlineMarkdown(line);
    if (cleaned) return cleaned;
  }
  return '';
}

// A worker summary titles itself by the worker it reports on. Every other head
// titles itself by its first line.
function turnRowTitleFromText(role, text) {
  if (role === 'worker_summary') {
    const workerId = /`([0-9a-f]{6,})`/.exec(text);
    if (workerId) return workerId[1];
  }
  return turnFirstLine(text);
}

function formatTurnDuration(seconds) {
  if (!seconds) return '';
  const total = Number(seconds);
  if (total < 60) return total + 's';
  return Math.floor(total / 60) + 'm' + String(total % 60).padStart(2, '0') + 's';
}

// A Run's whole-second duration: the turn row's words, except that a Run
// shorter than one second reads 0s.
function formatRunDuration(seconds) {
  return Number(seconds) === 0 ? '0s' : formatTurnDuration(seconds);
}

function turnRowField(className, text) {
  const span = document.createElement('span');
  span.className = className;
  span.textContent = text;
  return span;
}

// The row built from raw fields rather than rendered nodes — the engine's
// descriptor and the legacy DOM turn produce the same row through this
// single builder.
function buildTurnRowFromSpec(spec) {
  const row = document.createElement('button');
  row.type = 'button';
  row.className = 'turn-row';
  row.setAttribute('title', 'Open this turn');
  row.onclick = function() { setTurnOverride(this.parentNode, true); };

  // A Run's turn (stimulus-free, headed by its header line) reads Run. A chat-platform
  // summon reads as its platform. Every other head normalizes through the role table.
  const label = spec.headRole === 'system' && spec.headKind === 'run_header'
    ? 'Run'
    : spec.headPlatform
      ? platformLabel(spec.headPlatform)
      : (TURN_TYPE_LABELS[spec.headRole] || 'Turn');
  row.appendChild(turnRowField('turn-row-tag turn-row-tag-' + label.toLowerCase(), label));
  const title = turnRowTitleFromText(spec.headRole, spec.headText);
  row.appendChild(turnRowField('turn-row-title', title));
  // A turn with no conclusion drops the column instead of leaving it empty, so
  // the title keeps the width its text needs (styles.css).
  const conclusion = spec.conclusionText != null ? turnFirstLine(spec.conclusionText) : '';
  row.classList.toggle('turn-row-no-conclusion', conclusion === '');
  // The arrow leads the conclusion text. The text is set first, so the field's text
  // reads the same with or without the mark.
  const conclusionField = turnRowField('turn-row-conclusion', conclusion);
  if (conclusion !== '') {
    const arrow = document.createElement('span');
    arrow.innerHTML = cbIcon('leads-to', 12, 'turn-row-arrow');
    conclusionField.insertBefore(arrow, conclusionField.firstChild);
  }
  row.appendChild(conclusionField);

  const meta = document.createElement('span');
  meta.className = 'turn-row-meta';
  meta.appendChild(turnRowField('turn-row-steps',
      spec.foldCount ? turnFoldLabel(spec.foldCount) : ''));
  // The row states the turn's instant in the label the chat's bubbles print (utils.js
  // formatTimeLabel), so the row and the bubble under it read alike. The day is part of that
  // label: without it the two rows whose turn crosses local midnight read as one minute.
  const time = turnRowField('turn-row-time', formatTimeLabel(spec.headTs));
  meta.appendChild(time);
  row.appendChild(meta);

  // A folded turn is a button, and a phone has no hover or title tooltip to show it. The row ends in
  // the disclosure caret the fold bar and the events rows carry, so a reader sees it opens. The row
  // hides while the turn is open, so the caret always shows the closed state.
  const caret = turnRowField('turn-row-caret', '');
  caret.innerHTML = cbIcon('disclosure', 10);
  caret.setAttribute('aria-hidden', 'true');
  row.appendChild(caret);

  return row;
}

function buildTurnRow(turn) {
  return buildTurnRowFromSpec({
    headRole: renderedMessageRole(turn.head),
    headKind: turn.head.dataset.messageKind || null,
    headPlatform: turn.head.dataset.summonPlatform || null,
    headText: messageSourceText(turn.head),
    headTs: turn.head.dataset.messageTs || null,
    conclusionText: turn.conclusion ? messageSourceText(turn.conclusion) : null,
    foldCount: turn.foldGroups.flat().length,
  });
}

// The fold-back control shares the separator line with clone-to-here, Elon-e,
// the package separator buttons and the round rating.
function installTurnCollapseControl(separator) {
  if (separator.querySelector('.turn-collapse')) return;
  const btn = document.createElement('button');
  btn.type = 'button';
  btn.className = 'turn-collapse';
  btn.setAttribute('title', 'Collapse this turn into one row');
  btn.textContent = 'Collapse';
  btn.onclick = function() { setTurnOverride(this.closest('.turn-wrap'), false); };
  separator.insertBefore(btn, separator.lastElementChild);
}

// ---------------------------------------------------------------------------
// Wrapping, open/folded state, derive
// ---------------------------------------------------------------------------
function wrapTurn(root, turn) {
  const wrap = document.createElement('div');
  wrap.className = 'turn-wrap';
  root.insertBefore(wrap, turn.nodes[0]);
  wrap.appendChild(buildTurnRow(turn));
  turn.nodes.forEach(node => wrap.appendChild(node));
  installTurnFoldFromTurn(wrap, turn);
  installTurnCollapseControl(turn.separator);
  // Move the span's carried inputs, queued for a later round, to just after
  // this wrapper. That is the same moment the fold nodes move into the band,
  // so the next span opens with them.
  if (turn.carried.length) {
    const afterWrap = wrap.nextSibling;
    turn.carried.forEach(node => root.insertBefore(node, afterWrap));
  }
  return wrap;
}

function turnWrappers(root) {
  return Array.from(root.children).filter(el => el.classList.contains('turn-wrap'));
}

function setTurnOpen(wrap, open) {
  wrap.dataset.turnOpen = String(open);
}

// open(turn) = override ?? isLastWrapper: the reader's choice wins. With no
// choice, only the newest finished turn is open.
function turnIsOpen(wrap, isLast) {
  const override = wrap.dataset.turnOverride;
  if (override) return override === 'open';
  return isLast;
}

// Engine-hosted wraps route open/fold through the engine's registry. Legacy
// wraps keep the dataset implementation.
function turnEngineForWrap(wrap) {
  if (!wrap || !wrap.dataset || !wrap.dataset.turnKey) return null;
  return Chat.activeTurnEngineFor(document.getElementById('messages'));
}

function setTurnOverride(wrap, open) {
  const engine = turnEngineForWrap(wrap);
  if (engine) {
    engine.setOverride(wrap.dataset.turnKey, open);
    return;
  }
  wrap.dataset.turnOverride = open ? 'open' : 'folded';
  setTurnOpen(wrap, open);
}

// The derive: wrap every newly finished turn, then set every wrapper's state to
// open(turn). Runs at session load, at pagination, and when a separator lands.
function applyTurnOutline(root) {
  if (!root) return;

  // Hold the reader's place: folding a turn above the viewport changes the
  // height above it, so keep the distance to the bottom (or stay pinned).
  const wasAtBottom = shouldAutoScroll(root);
  const bottomOffset = root.scrollHeight - root.scrollTop;

  collectTurns(root);

  const wrappers = turnWrappers(root);
  wrappers.forEach((wrap, i) => setTurnOpen(wrap, turnIsOpen(wrap, i === wrappers.length - 1)));

  root.scrollTop = wasAtBottom ? root.scrollHeight : root.scrollHeight - bottomOffset;
}

function renderMessagesIntoContainer(container, messages, sessionId) {
  const streamEl = document.getElementById('streaming-msg');
  const streamHtml = streamEl ? streamEl.outerHTML : '';
  const list = (messages || []).filter(msg => !Chat.isModelSwitchNotice(msg));
  const parts = list.map(msg => globalThis.renderMessage(msg, sessionId));
  container.innerHTML = parts.join('') + streamHtml;
  globalThis.postProcessRenderedMessages(container);
  globalThis.applyTurnOutline(container);
}

  Chat.renderingParts = {
    renderRoundRatingButtons, escapeHtmlAttr, formatRunDuration, markFileLinks, formatBubbleTime,
    messageIdentityAttrs, renderRawBackendOutput, renderToolActivity, isErrorRow, threadReplyOf,
    platformBadgeHtml, platformLabel, summonPlatformOf, noteMentionName, mentionNamesHtml, mentionNamesText, HANDLER_MARK_ICONS, CLONE_SVG, webBadgeHtml,
    SEPARATOR_ROLE, renderedMessageRole, toggleToolCalls, renderMessagesIntoContainer, applyTurnOutline,
    buildTurnRowFromSpec, installTurnFold, installTurnCollapseControl, setTurnFoldExpanded, toggleTurnFold,
    carryOpenBlocks, formatTurnDuration
  };
})();
