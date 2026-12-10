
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
  const inboundUpdateLabel = Chat.inboundUpdateLabel;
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
// new toggle does not appear before an open one.
function carryOpenBlocks(from, to) {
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
function describeTurn(nodes) {
  const messages = nodes.filter(isStableRenderedMessage);
  const separator = messages[messages.length - 1];
  const body = messages.slice(0, -1);
  const split = splitTurnSpan(body, renderedMessageRole);
  if (!split.head) return null;
  return {
    nodes,
    head: split.head,
    conclusion: split.conclusion,
    separator,
    foldRange: split.fold,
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
  installTurnFold(wrap, turn.foldRange, turnFoldKey(turn));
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
  setTurnFoldExpanded(btn, turnFoldContent(btn).classList.contains('hidden'));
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

  // A Run's turn (stimulus-free, headed by its header line) reads Run. Every
  // other head normalizes through the role table.
  const label = spec.headRole === 'system' && spec.headKind === 'run_header'
    ? 'Run'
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
    headText: messageSourceText(turn.head),
    headTs: turn.head.dataset.messageTs || null,
    conclusionText: turn.conclusion ? messageSourceText(turn.conclusion) : null,
    foldCount: turn.foldRange.length,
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
  const list = messages || [];
  const parts = list.map(msg => globalThis.renderMessage(msg, sessionId));
  container.innerHTML = parts.join('') + streamHtml;
  globalThis.postProcessRenderedMessages(container);
  globalThis.applyTurnOutline(container);
}

// Separator buttons follow core's Clone and Elon-e buttons on each separator line, in
// registration order: render(sessionId, eventIndex) returns one button's HTML. A package
// registers its renderer when its script loads.
const separatorButtons = [];

function registerSeparatorButton(render, repaint) {
  if (typeof render !== 'function') throw new Error('Invalid separator button registration');
  if (arguments.length > 1 && typeof repaint !== 'function') {
    throw new Error('Invalid separator button repaint');
  }
  if (separatorButtons.some((button) => button.render === render)) throw new Error('Duplicate separator button');
  separatorButtons.push({render, repaint: repaint || null});
}

function roundButtonsHtml(sessionId, msg) {
  if (!sessionId || msg.kind === 'run_end') return '';
  let buttons = '';
  if (msg.event_index != null) {
    buttons = separatorButtons.map((button) => button.render(sessionId, msg.event_index)).join('');
  }
  if (msg.id != null) buttons += renderRoundRatingButtons(sessionId, msg.id);
  return buttons;
}

// One round's button group: the five round buttons plus the round marker — the
// end event's index and the round id. The Everything separator (renderMessage)
// and the For-you bubble (turn-engine.js) host the same group. Explain and the
// tests find the round's one group on the page through the marker.
const ROUND_GROUP_CLASS = 'round-buttons flex items-center gap-3';

function roundButtonGroupHtml(sessionId, msg) {
  const buttons = roundButtonsHtml(sessionId, msg);
  if (!buttons) return '';
  const eventIndexAttr = msg.event_index != null
    ? ' data-round-event-index="' + escapeHtmlAttr(msg.event_index) + '"' : '';
  const roundIdAttr = msg.id != null ? ' data-round-id="' + escapeHtmlAttr(msg.id) + '"' : '';
  return '<div class="' + ROUND_GROUP_CLASS + '"' + eventIndexAttr + roundIdAttr + '>' + buttons + '</div>';
}

// The group as an element, for the views that place nodes (turn-engine.js): the
// For-you projection appends a fresh group to the round's last reply bubble.
function buildRoundButtonGroup(sessionId, msg) {
  const group = document.createElement('div');
  group.className = ROUND_GROUP_CLASS;
  if (msg.event_index != null) group.dataset.roundEventIndex = String(msg.event_index);
  if (msg.id != null) group.dataset.roundId = String(msg.id);
  group.innerHTML = roundButtonsHtml(sessionId, msg);
  return group;
}

// The round separator's row class.
const SEPARATOR_ROW_CLASS = 'flex items-center gap-3 py-2 px-4 separator-line group/sep';

// The row's inner markup. A run-end row keeps its label between the hairlines.
// An ordinary round separator carries the round's button group and no text.
// separator-hairline and separator-label are the phone layout's hooks
// (styles.css): a phone hides a labelled row's hairlines and stacks its label
// above the controls.
function separatorRowInnerHtml(sessionId, msg) {
  const hairline = '<div class="flex-1 border-t border-slate-600/40 separator-hairline"></div>';
  if (msg.kind === 'run_end') {
    // The end of one Run: its duration, no rating and no clone buttons.
    const sepLabel = 'run ended' + (msg.thinking_seconds != null
      ? ' &middot; ' + formatRunDuration(msg.thinking_seconds) : '');
    return hairline
      + '<span class="text-xs text-slate-500 whitespace-nowrap separator-label">' + sepLabel + '</span>'
      + hairline;
  }
  return hairline + roundButtonGroupHtml(sessionId, msg) + hairline;
}

function repaintRoundButtons(root) {
  Chat.refreshAllRoundRatingButtons(root);
  separatorButtons.forEach((button) => {
    if (button.repaint) button.repaint(root);
  });
}

// Message post-processors run over each freshly rendered root in registration order, after
// core's math and file-link passes and before code highlighting. A package registers its
// processor when its script loads.
const messagePostProcessors = [];

function registerMessagePostProcessor(processor) {
  if (typeof processor !== 'function') throw new Error('Invalid message post-processor registration');
  if (messagePostProcessors.includes(processor)) throw new Error('Duplicate message post-processor');
  messagePostProcessors.push(processor);
}

function postProcessRenderedMessages(root) {
  root.querySelectorAll('.prose-msg').forEach(renderChatMath);
  markFileLinks(root);
  messagePostProcessors.forEach((processor) => processor(root));
  scheduleCodeHighlightFlush(root);
  root.querySelectorAll('.bubble-time[data-ts]').forEach(el => {
    el.textContent = formatBubbleTime(el.dataset.ts);
  });
  root.querySelectorAll('.rounded-full[title]').forEach(el => {
    const t = el.getAttribute('title');
    if (t && t.includes('T')) el.title = formatBubbleTime(t);
  });
}

function renderMessagesToDetachedContainer(messages, sessionId) {
  const tempDiv = document.createElement('div');
  tempDiv.innerHTML = (messages || []).map(msg => globalThis.renderMessage(msg, sessionId)).join('');
  globalThis.postProcessRenderedMessages(tempDiv);
  return tempDiv;
}

// The delivery banner's evidence links. A host-absolute ref rides the
// file-server route.
function evidenceHref(ref) {
  return typeof ref === 'string' && ref.startsWith('/') ? '/absolute_filepath' + ref : null;
}

// The banner's package links follow core's three, in registration order. A
// package registers {label, href} when its script loads: href(msg, sessionId)
// returns the link's URL, or null for a gray label.
const deliveryLinks = [];

function registerDeliveryLink(link) {
  if (!link || !link.label || typeof link.href !== 'function') throw new Error('Invalid delivery link registration');
  if (deliveryLinks.some((existing) => existing.label === link.label)) {
    throw new Error('Duplicate delivery link: ' + link.label);
  }
  deliveryLinks.push(link);
}

// The package delivery links: the delivery banner's tail and the worker
// summary card's Diff link.
function deliveryLinksHtml(msg, sessionId) {
  return deliveryLinks.map((link) => evidenceLinkHtml(link.label, link.href(msg, sessionId))).join('');
}

// A passage folds behind a button when it runs past three lines, or past a
// weight of 360 where each wide (CJK) code point counts 2. That is the child
// report card's rule, and the worker summary card's closing passages share it.
function isLongPassage(text) {
  let weight = 0;
  for (const ch of String(text)) weight += wc2chIsWide(ch.codePointAt(0)) ? 2 : 1;
  return String(text).split('\n').length > 3 || weight > 360;
}

// A worker transcript's per-Run header (a system line of kind run_header)
// shows kind · backend · state. The state dot keeps the colors the retired
// leaf card used: a queued Run amber, a failed one red. Beneath the line sit
// a failed Run's own error text in full, a launch-failed Run's no-output-log
// note, and the task spec / launch prompt link row. Missing refs show gray
// placeholders there.
const RUN_HEADER_DOT_COLORS = {
  running: 'text-blue-500', success: 'text-green-500', completed: 'text-green-500',
  queued: 'text-amber-400', withheld: 'text-amber-400',
  failed: 'text-red-500', interrupted: 'text-red-500', attention: 'text-red-500',
};

function runHeaderNoteHtml(msg, runId) {
  if (!msg.launch_failed) return '';
  return '<div id="run-note-' + runId + '" class="text-slate-400 text-xs max-w-[85%]">'
    + 'Worker never started, so this Run has no output log.</div>';
}

// A run's error text renders its first line. The remaining lines fold behind
// one "N more lines" button, and that button swaps the hidden block in. A
// dead process's hundred-line stderr stays one line until the reader opens it.
function errorLinesToggleHtml(text) {
  const full = String(text || '');
  if (!full.includes('\n')) return wrapWideChars(escapeHtml(full));
  const head = full.slice(0, full.indexOf('\n'));
  const rest = full.slice(head.length + 1);
  const restLines = rest.split('\n').length;
  const id = 'errl-' + Math.random().toString(36).slice(2);
  return wrapWideChars(escapeHtml(head))
    + '<span id="' + id + '-short"> &hellip; <button type="button"'
    + ' onclick="document.getElementById(\'' + id + '-short\').style.display=\'none\';'
    + 'document.getElementById(\'' + id + '-full\').style.display=\'inline\'"'
    + ' class="text-blue-400 hover:underline text-xs">' + restLines + ' more lines</button></span>'
    + '<span id="' + id + '-full" style="display:none"'
    + ' class="whitespace-pre-wrap break-words">' + wrapWideChars(escapeHtml(rest)) + '</span>';
}

function runHeaderLinksHtml(msg, runId) {
  const taskSpecLabel = msg.task_spec_ref ? 'Task spec' : 'Task spec (not recorded)';
  const launchPromptLabel = msg.launch_prompt_ref
    ? 'Launch prompt'
    : (msg.launched ? 'Launch prompt (not recorded)' : 'Launch prompt (not assembled)');
  const links = [
    evidenceLinkHtml(taskSpecLabel, evidenceHref(msg.task_spec_ref)),
    evidenceLinkHtml(launchPromptLabel, evidenceHref(msg.launch_prompt_ref)),
  ];
  return '<p id="run-links-' + runId + '" class="text-xs flex flex-wrap gap-3 max-w-[85%]">' + links.join('') + '</p>';
}

function runHeaderHtml(msg) {
  const runId = escapeHtmlAttr(String(msg.run_id || ''));
  const state = String(msg.state || '');
  const dot = RUN_HEADER_DOT_COLORS[state] || 'text-slate-500';
  const titleAttr = msg.timestamp ? ' title="' + formatBubbleTime(msg.timestamp) + '"' : '';
  const error = msg.error
    ? '<div id="run-error-' + runId + '" class="text-red-400 text-xs max-w-[85%]">'
      + '<span class="whitespace-pre-wrap break-words">' + errorLinesToggleHtml(msg.error) + '</span></div>'
    : '';
  return openMessageWrapper('flex flex-col items-center gap-1', msg)
    + '<div id="run-header-' + runId + '" data-run-state="' + escapeHtmlAttr(state) + '"'
    + ' class="flex items-center gap-2 bg-slate-700/50 text-slate-400 text-xs px-3 py-1.5 rounded-full max-w-[85%] overflow-hidden"' + titleAttr + '>'
    + cbIcon('dot', 8, 'flex-shrink-0 ' + dot, 'id="run-dot-' + escapeHtmlAttr(runId) + '"')
    + '<span class="truncate">' + escapeHtml(msg.content) + '</span></div>'
    + runHeaderNoteHtml(msg, runId) + error + runHeaderLinksHtml(msg, runId) + '</div>';
}

function evidenceLinkHtml(label, href) {
  if (!href) return '<span class="text-slate-500">' + label + '</span>';
  return '<a class="text-blue-400 hover:underline" href="' + escapeHtmlAttr(href) + '" target="_blank" rel="noopener">' + label + '</a>';
}

function displayMetadataValue(value, emptyText) {
  if (value === null || value === undefined || value === '') return emptyText;
  return String(value);
}

function renderMetadataRow(label, value) {
  return '<div class="grid grid-cols-[9rem_minmax(0,1fr)] gap-3">'
    + '<span class="text-slate-500">' + escapeHtml(label) + '</span>'
    + '<span class="min-w-0 break-words">' + escapeHtml(value) + '</span>'
    + '</div>';
}

// The backend/model cell of a delegation card, from the event's own fields. A pool delegation carries `pool`, and its
// member reads through `msg.backend` (the server-filtered member, never `invocation.backend`, which names the pool the
// caller asked for); an event without a pool shows its member as it always did.
function delegateBackendModel(invocation, msg) {
  const member = msg.pool
    ? (msg.backend || '')
    : ((invocation && invocation.backend) || msg.backend || msg.resolved_backend || '');
  const model = displayMetadataValue(msg.model || msg.resolved_model, '');
  const backend = msg.pool
    ? sessionModelLabel(msg.pool, member || null, null, 'full')
    : displayMetadataValue(member, '(none)');
  return model ? backend + ' / ' + model : backend;
}

// Where the delegated child lives: new-style delegations name the child
// session. A legacy delegation left only a thread id, which no longer resolves
// to a view, so it renders no link.
function delegateChildHref(msg) {
  return msg.child_session_id ? '/?session=' + encodeURIComponent(msg.child_session_id) : null;
}

function delegateChildLinkHtml(msg) {
  const href = delegateChildHref(msg);
  if (!href) return '';
  return '<a class="text-blue-400 hover:underline break-all" href="' + escapeHtmlAttr(href) + '">'
    + escapeHtml(msg.child_session_id) + '</a>';
}

// The live line the 3 s status poll paints into the card. A new-style card
// reads the child session's own status. A legacy delegation has no session id
// for the poll to resolve, so its line follows the owning session's status.
function delegateLiveStateHtml(msg, sessionId) {
  const child = msg.child_session_id || '';
  const tracked = child || sessionId || '';
  if (!tracked) return '';
  const attr = child ? 'data-delegate-session' : 'data-delegate-parent-session';
  const member = msg.pool
    ? (msg.backend || '')
    : (msg.backend || (msg.delegate_invocation && msg.delegate_invocation.backend) || '');
  const backend = sessionModelLabel(msg.pool || member, msg.pool ? member : null, null, 'compact');
  return '<span class="delegate-live-state" ' + attr + '="' + escapeHtmlAttr(tracked) + '"'
    + ' data-delegate-backend="' + escapeHtmlAttr(backend) + '"></span>';
}

function renderDelegateMetadata(msg, sessionId) {
  const invocation = msg.delegate_invocation;
  // The rendered session owns the message: its id anchors the live-state
  // line's poll scope.
  sessionId = sessionId || (typeof SESSION_ID !== 'undefined' ? SESSION_ID : '');
  const liveState = delegateLiveStateHtml(msg, sessionId);
  const childLink = delegateChildLinkHtml(msg);
  let rows = [];
  if (invocation) {
    const taskType = displayMetadataValue(invocation.task_type || msg.task_type, '(unknown)');
    const repoLess = taskType === 'verify' || taskType === 'cold-read';
    const repoEmpty = repoLess ? '(none)' : '(unknown)';
    const baseEmpty = repoLess ? '(none)' : '(unknown)';
    rows = [
      ['task type', taskType],
      ['thread id', displayMetadataValue(msg.thread_id, '(unknown)')],
      ['repo', displayMetadataValue(invocation.repo_path, repoEmpty)],
      ['base', displayMetadataValue(invocation.base_branch, baseEmpty)],
      ['task spec file', displayMetadataValue(invocation.task_spec_file, '(unknown)')],
      ...(invocation.reviewer_context_file ? [['reviewer context file', invocation.reviewer_context_file]] : []),
      ['backend/model', delegateBackendModel(invocation, msg)],
      ['keep worktree', invocation.keep_worktree ? 'true' : 'false'],
    ];
  } else {
    rows = [
      ['thread id', displayMetadataValue(msg.thread_id, '(unknown)')],
    ];
    const backendModel = delegateBackendModel(null, msg);
    if (backendModel !== '(none)') rows.push(['backend/model', backendModel]);
  }
  let html = '<div class="font-mono text-xs leading-5 bg-slate-950/35 border border-amber-700/20 rounded-lg px-3 py-2 space-y-1">'
    + rows.map(row => renderMetadataRow(row[0], row[1])).join('');
  if (msg.route && typeof msg.route === 'object') {
    const routeBackends = msg.route.backends.length ? msg.route.backends.join(', ') : 'pool';
    html += '<div class="grid grid-cols-[9rem_minmax(0,1fr)] gap-3"><span class="text-slate-500 not-italic font-sans">route</span>'
      + '<span class="min-w-0 break-words font-sans not-italic">' + escapeHtml(routeBackends)
      + (msg.route.reason ? ' &middot; ' + escapeHtml(msg.route.reason) : '')
      + '</span></div>';
  }
  if (liveState || childLink) {
    html += '<div class="grid grid-cols-[9rem_minmax(0,1fr)] gap-3"><span class="text-slate-500 not-italic font-sans">state</span>'
      + '<span class="min-w-0 break-words font-sans not-italic">' + liveState
      + (liveState && childLink ? ' &middot; ' : '')
      + childLink + '</span></div>';
  }
  return html + '</div>';
}

// Every rendered message wrapper carries messageIdentityAttrs: the turn fold,
// scroll anchoring, and the render harnesses address rows through the
// data-message-* hooks. A role branch must not hand-build the open tag.
function openMessageWrapper(layoutClass, msg) {
  return '<div class="' + layoutClass + '"' + messageIdentityAttrs(msg) + '>';
}

// The one markdown bubble body: chat bubbles and a separator panel's answer body
// render through the same escape + renderProseMarkdown + data-raw round-trip.
function mdDiv(text) {
  const raw = escapeHtml(text || '').replace(/"/g, '&quot;');
  return '<div class="prose-msg" data-raw="' + raw + '">' + renderProseMarkdown(text || '') + '</div>';
}

// The markdown bubbles' time line. The slate-300 tone reads at 6.97:1 on the slate-700
// bubble and 9.85:1 on a slate-800 card. That clears the 4.5:1 floor for 10px text and
// stays quieter than the message body. A card that keeps its own tone passes an override
// that clears the same floor.
const BUBBLE_TIME_CLASS = 'text-slate-300';
// A system line's pill and a web reply notice's: a rounded rectangle that wraps its text. The radius is a fixed 1rem,
// not a full round, so a long notice keeps every line clear of the box's corners.
const SYSTEM_PILL_CLASS = 'bg-slate-700/50 text-slate-400 text-xs px-3 py-1.5 rounded-2xl max-w-[85%] '
  + 'whitespace-normal break-words text-center';

// Message roles a package renders. A registered role takes the whole message and returns its HTML. The core roles
// below keep their own branches. A package registers its renderer when its script loads.
const messageRoleRenderers = new Map();

function registerMessageRoleRenderer(role, render) {
  if (typeof role !== 'string' || role === '') throw new Error('Invalid message role registration');
  if (typeof render !== 'function') throw new Error('Invalid message role renderer');
  if (messageRoleRenderers.has(role)) throw new Error('Duplicate message role renderer: ' + role);
  messageRoleRenderers.set(role, render);
}

// Set a role's renderer, replacing the one a deferred module's loader put in place. A module that a page fetches
// after a placeholder took its role calls this when it lands, so the role renders through the module from then on.
function replaceMessageRoleRenderer(role, render) {
  if (typeof role !== 'string' || role === '') throw new Error('Invalid message role registration');
  if (typeof render !== 'function') throw new Error('Invalid message role renderer');
  messageRoleRenderers.set(role, render);
}

function renderMessage(msg, sessionId) {
  const roleRenderer = messageRoleRenderers.get(msg.role);
  if (roleRenderer) return roleRenderer(msg, sessionId);

  function timeDiv(colorClass) {
    if (!msg.timestamp) return '';
    const cls = colorClass || BUBBLE_TIME_CLASS;
    return '<div class="text-[10px] ' + cls + ' mt-1">' + formatBubbleTime(msg.timestamp) + '</div>';
  }

  // The web-reply bubble's time row: time on the left, the round's button
  // group on the right once the For-you projection hangs it there. The
  // bubble-time-row class is the projection's hook into the row.
  function webReplyTimeRow() {
    const time = msg.timestamp
      ? '<span>' + formatBubbleTime(msg.timestamp) + '</span>' : '';
    return '<div class="text-[10px] ' + BUBBLE_TIME_CLASS + ' mt-1 flex items-center justify-between bubble-time-row">'
      + time + '</div>';
  }

  if (msg.role === 'user') {
    return openMessageWrapper('flex justify-end', msg)
      + renderUserMessageBubble(
          msg.content, msg.input_mode, msg.timestamp, msg.uploaded_files, msg.request_id, msg.delivery_status) + '</div>';
  }
  if (msg.role === 'assistant') {
    const content = msg.content || '';
    const contentHtml = content.trimStart().startsWith('<tool_call>')
      ? renderRawBackendOutput(content)
      : mdDiv(content);
    const toolsHtml = renderToolActivity(msg.tools);
    let thinkingHtml = '';
    if (msg.thinking) {
      const thinkId = 'think-' + (msg.id || Math.random().toString(36).slice(2));
      thinkingHtml = thinkingToggleHtml(thinkId, msg.thinking);
    }
    return openMessageWrapper('flex justify-start', msg) + '<div class="max-w-[90%] overflow-hidden bg-slate-700 rounded-2xl rounded-bl-md px-4 py-2.5 text-sm">'
      + thinkingHtml + contentHtml + toolsHtml + timeDiv() + '</div></div>';
  }
  if (msg.role === 'system' && msg.kind === 'run_header') {
    return runHeaderHtml(msg);
  }
  if (msg.role === 'system' && msg.kind === 'run_error') {
    // A Run's failed-event line: first line visible, the rest behind one
    // "N more lines" button, the full text always in the markup.
    return openMessageWrapper('flex justify-start', msg)
      + '<div class="max-w-[90%] overflow-hidden bg-red-900/20 border border-red-700/30 rounded-lg px-3 py-1.5 text-xs text-red-400">'
      + '<span class="whitespace-pre-wrap break-words">' + errorLinesToggleHtml(msg.content) + '</span>'
      + '</div></div>';
  }
  // A failed turn's error row (isErrorRow): left-aligned in the run_error palette, with the whole text
  // kept on its line breaks and scrolled inside the row past about twelve lines. A run_error row
  // takes the branch above, so it never reaches this one.
  if (isErrorRow(msg)) {
    const titleAttr = msg.timestamp ? ' title="' + formatBubbleTime(msg.timestamp) + '"' : '';
    return openMessageWrapper('flex justify-start', msg)
      + '<div class="max-w-[90%] max-h-48 overflow-y-auto bg-red-900/20 border border-red-700/30 rounded-lg px-3 py-1.5 text-xs text-red-400"'
      + titleAttr + '>'
      + '<span class="whitespace-pre-wrap break-words">' + escapeHtml(msg.content) + '</span></div></div>';
  }
  // A `cold_read_check` line records the audit of one check's text. A reply check's findings ride on the reply, so
  // its marker draws nothing; the legacy `web_reply_check` line draws nothing the same way.
  if (msg.role === 'cold_read_check' && msg.name === 'reply') return '';
  // A reply a chat thread received: the agent's text, under a badge that names the platform. A legacy `Posted to
  // <Platform>:` system line reads as the same reply.
  const threadReply = threadReplyOf(msg);
  if (threadReply) {
    return openMessageWrapper('flex justify-start', msg) + '<div class="max-w-[90%] overflow-hidden bg-slate-700 rounded-2xl rounded-bl-md px-4 py-2.5 text-sm">'
      + '<div class="flex items-center gap-2 text-[10px] font-semibold tracking-wider text-slate-400 mb-1">'
      + platformBadgeHtml(threadReply.platform)
      + '<span>Posted to ' + escapeHtml(platformLabel(threadReply.platform)) + ' thread</span></div>'
      + mdDiv(threadReply.content) + timeDiv() + '</div></div>';
  }
  // A message from a platform thread that summoned this session: the thread's own text, under its platform badge.
  const summonPlatform = summonPlatformOf(msg);
  if (summonPlatform) {
    return openMessageWrapper('flex justify-start', msg) + '<div class="max-w-[90%] overflow-hidden bg-slate-800 border border-slate-700 rounded-2xl rounded-bl-md px-4 py-2.5 text-sm text-slate-200">'
      + '<div class="flex items-center gap-2 mb-1 text-xs text-slate-400">'
      + platformBadgeHtml(summonPlatform)
      + '<span>' + inboundUpdateLabel(msg, summonPlatform) + '</span></div>'
      + '<div class="whitespace-pre-wrap break-words">' + escapeHtml(msg.content) + '</div>' + timeDiv() + '</div></div>';
  }
  // A web_status change and a cold read of a waiting item read as a system line. The For you view folds both instead.
  if (msg.role === 'system' || msg.role === 'web_status' || msg.role === 'web_ask_check' || msg.role === 'cold_read_check') {
    const titleAttr = msg.timestamp ? ' title="' + formatBubbleTime(msg.timestamp) + '"' : '';
    const handlerMark = Object.hasOwn(HANDLER_MARK_ICONS, msg.kind) ? cbIcon(HANDLER_MARK_ICONS[msg.kind], 12) + ' ' : '';
    const pillClass = msg.role === 'cold_read_check'
      ? 'bg-slate-700/50 text-slate-400 text-xs px-3 py-1.5 rounded-full max-w-[85%] overflow-hidden truncate'
      : SYSTEM_PILL_CLASS;
    return openMessageWrapper('flex justify-center', msg) + '<div class="' + pillClass + '"' + titleAttr + '>'
      + handlerMark + escapeHtml(msg.content) + '</div></div>';
  }
  if (msg.role === 'task_delegated') {
    return openMessageWrapper('flex justify-start', msg) + '<div class="max-w-[90%] overflow-hidden bg-amber-900/30 border border-amber-700/30 rounded-2xl rounded-bl-md px-4 py-2.5 text-sm text-slate-300">'
      + '<div class="flex items-center gap-2 text-amber-400 text-xs font-semibold mb-2">'
      + cbIcon('delegated', 14)
      + 'Delegated</div>'
      + renderDelegateMetadata(msg, sessionId) + timeDiv() + '</div></div>';
  }
  if (msg.role === 'run_delivery') {
    // The worker transcript's close: the delivery summary and the evidence
    // links.
    const delivered = msg.completed;
    const palette = delivered ? 'border-green-500/50 bg-green-500/10' : 'border-slate-600 bg-slate-800';
    const labelClass = delivered ? 'text-green-300' : 'text-slate-400';
    const stateLabel = delivered ? 'Delivered' : 'Task ' + (msg.task_state || 'closed');
    const links = [
      evidenceLinkHtml('Raw log', evidenceHref(msg.raw_log_ref)),
      evidenceLinkHtml('Events', evidenceHref(msg.events_ref)),
      evidenceLinkHtml('Result', evidenceHref(msg.result_ref)),
    ].join('') + deliveryLinksHtml(msg, sessionId);
    let refsHtml = '';
    const refs = Array.isArray(msg.result_refs) ? msg.result_refs : [];
    if (refs.length) {
      refsHtml = '<div class="mt-1 pt-1 border-t border-slate-700/50 text-xs text-slate-400/70 space-y-0.5">'
        + refs.map(function(ref) { return '<div class="break-all">' + escapeHtml(String(ref)) + '</div>'; }).join('')
        + '</div>';
    }
    return openMessageWrapper('flex justify-start', msg) + '<div class="max-w-[90%] overflow-hidden rounded-xl border ' + palette + ' px-4 py-3 space-y-1 text-sm">'
      + '<p class="text-xs font-semibold uppercase tracking-wider ' + labelClass + '">' + escapeHtml(stateLabel) + '</p>'
      + (msg.content ? '<p class="text-slate-200 whitespace-pre-wrap">' + escapeHtml(String(msg.content)) + '</p>' : '')
      + '<p class="text-xs flex flex-wrap gap-3">' + links + '</p>'
      + refsHtml + timeDiv() + '</div></div>';
  }
  if (msg.role === 'child_report') {
    const reportOutcome = String(msg.outcome || 'completed');
    // Literal classes only: the Tailwind scanner never sees composed names.
    const outcomeColorCls = (reportOutcome === 'completed' || reportOutcome === 'archived') ? 'text-emerald-400' : (reportOutcome === 'cancelled' ? 'text-slate-400' : 'text-amber-400');
    const reportText = String(msg.content || '');
    const refs = Array.isArray(msg.result_refs) ? msg.result_refs : [];
    // A report folds behind a button when it is a long passage or it has refs.
    const longText = isLongPassage(reportText);
    const foldable = longText || refs.length > 0;
    let refsHtml = '';
    if (refs.length) {
      refsHtml = '<div class="child-report-refs mt-2 pt-2 border-t border-emerald-700/30 text-xs text-emerald-400/50">'
        + refs.map(function(ref) { return '<div>' + escapeHtml(String(ref)) + '</div>'; }).join('')
        + '</div>';
    }
    const moreLabel = (longText ? 'Show full report' : 'Show')
      + (refs.length ? (longText ? ' · ' : ' ') + refs.length + ' ref' + (refs.length === 1 ? '' : 's') : '');
    // The fold state lives on the card node only: a page reload folds the card again.
    const toggleHtml = foldable
      ? `<button type="button" class="child-report-toggle" aria-expanded="false" onclick="const c=this.closest('.child-report');const o=c.dataset.folded==='true';c.dataset.folded=o?'false':'true';this.setAttribute('aria-expanded',String(o))">`
        + '<span class="child-report-more">' + escapeHtml(moreLabel) + ' ' + cbIcon('disclosure', 12) + '</span>'
        + '<span class="child-report-less">Show less ' + cbIcon('disclosure-open', 12) + '</span></button>'
      : '';
    return openMessageWrapper('flex justify-start', msg)
      + '<div class="child-report max-w-[90%] overflow-hidden bg-emerald-900/40 border border-emerald-700/30 rounded-2xl rounded-bl-md px-4 py-2.5 text-sm text-slate-300"'
      + (foldable ? ' data-folded="true"' : '') + '>'
      + '<div class="flex items-center gap-2 ' + outcomeColorCls + ' text-xs font-semibold mb-2">'
      + '<span class="px-1.5 py-0.5 rounded bg-emerald-900 text-[10px] tracking-wide">CHILD ' + escapeHtml(reportOutcome.toUpperCase()) + '</span>'
      + '<a href="/?session=' + encodeURIComponent(msg.child_session_id || '') + '" class="text-emerald-400/50 underline truncate">'
      + escapeHtml(msg.child_session_id || '') + '</a></div>'
      + '<div class="' + (longText ? 'child-report-clamp ' : '') + 'whitespace-pre-wrap break-words">' + escapeHtml(reportText) + '</div>'
      + refsHtml + toggleHtml + timeDiv() + '</div></div>';
  }
  if (msg.role === 'worker_summary') {
    let originFooter = '';
    if (msg.origin_session_id && msg.thread_id && msg.origin_session_id !== sessionId) {
      originFooter = '<div class="mt-2 pt-2 border-t border-emerald-700/30 text-xs text-emerald-400/50">'
        + 'Ran in session <a href="/?session=' + encodeURIComponent(msg.origin_session_id)
        + '" class="text-emerald-400/50 underline">'
        + escapeHtml(msg.origin_session_id) + '</a> &middot; thread ' + escapeHtml(msg.thread_id)
        + '</div>';
    }
    return openMessageWrapper('flex justify-start', msg) + '<div class="max-w-[90%] overflow-hidden bg-emerald-900/40 border border-emerald-700/30 rounded-2xl rounded-bl-md px-4 py-2.5 text-sm text-slate-300">'
      + mdDiv(msg.content) + timeDiv('text-emerald-400') + originFooter + '</div></div>';
  }
  if (msg.role === 'plan') {
    return openMessageWrapper('flex justify-start', msg) + '<div class="max-w-[90%] overflow-hidden bg-slate-800 border border-blue-500/30 rounded-2xl px-4 py-3 text-sm">'
      + '<div class="flex items-center gap-2 text-blue-400 text-xs font-semibold mb-2">'
      + cbIcon('plan', 14)
      + 'Plan</div>'
      + mdDiv(msg.content) + timeDiv() + '</div></div>';
  }
  if (msg.role === 'clone_start') {
    return openMessageWrapper('flex items-center gap-3 py-3 px-4', msg)
      + '<div class="flex-1 border-t border-purple-500/40"></div>'
      + '<div class="flex items-center gap-2 text-purple-400 text-xs">'
      + CLONE_SVG
      + '<span>Cloned from <a href="/?session=' + encodeURIComponent(msg.parent_session_id || '')
      + '" class="text-purple-300 hover:text-purple-200 underline">'
      + escapeHtml(msg.content || '') + '</a></span></div>'
      + '<div class="flex-1 border-t border-purple-500/40"></div></div>';
  }
  if (msg.role === 'scheduled_trigger') {
    return openMessageWrapper('flex justify-start', msg) + '<div class="w-full bg-slate-700/40 border border-slate-600/30 rounded-lg px-4 py-2 text-xs text-slate-400 whitespace-pre-wrap break-words">'
      + escapeHtml(msg.content) + timeDiv() + '</div></div>';
  }
  if (msg.role === 'agent_message') {
    return openMessageWrapper('flex justify-start', msg) + '<div class="w-full bg-slate-700/40 border border-slate-600/30 rounded-lg px-4 py-2 text-xs text-slate-300">'
      + '<div class="flex items-center gap-2 mb-1 text-indigo-300 font-semibold">'
      + '<span class="px-1.5 py-0.5 rounded bg-indigo-900 text-[10px] tracking-wide">AGENT</span>'
      + '<span class="truncate" title="' + escapeHtmlAttr(msg.from_session_name || '') + '">'
      + escapeHtml(msg.from_session_name || '') + '</span>'
      + '</div>'
      + '<div class="whitespace-pre-wrap break-words">' + escapeHtml(msg.content) + '</div>'
      + timeDiv() + '</div></div>';
  }
  if (msg.role === 'web_reply') {
    // The agent's message to the user: an agent-side bubble with the markdown
    // body. The bubble's time row is the flex line the For-you projection
    // hangs the round's button group on (time left, buttons right). It renders
    // even when the reply carries no timestamp.
    const threadPlatform = globalThis.getDisplayedSessionPlatform();
    const replyHeader = threadPlatform !== null
      ? '<div class="flex items-center gap-2 text-[10px] font-semibold tracking-wider text-slate-400 mb-1">'
        + webBadgeHtml() + '<span>Web reply · private, not posted to '
        + escapeHtml(platformLabel(threadPlatform)) + '</span></div>'
      : '<div class="text-[10px] font-semibold tracking-wider text-slate-400 mb-1">Reply</div>';
    return openMessageWrapper('flex justify-start', msg) + '<div class="max-w-[90%] overflow-hidden bg-slate-700 rounded-2xl rounded-bl-md px-4 py-2.5 text-sm">'
      + replyHeader
      + mdDiv(msg.content) + webReplyTimeRow() + '</div></div>';
  }
  if (msg.role === 'web_reply_notice') {
    return openMessageWrapper('flex justify-center', msg) + '<div class="' + SYSTEM_PILL_CLASS + '">'
      + escapeHtml(msg.content) + '</div></div>';
  }
  // A `web_reply_check` line records the audit of one reply's text. The reply and its findings carry what the reader
  // needs, so the marker draws nothing.
  if (msg.role === 'web_reply_check') return '';
  if (msg.role === SEPARATOR_ROLE) {
    const eventIndexAttr = msg.event_index != null ? ' data-event-index="' + msg.event_index + '"' : '';
    return '<div class="' + SEPARATOR_ROW_CLASS + '"'
      + messageIdentityAttrs(msg) + eventIndexAttr + '>'
      + separatorRowInnerHtml(sessionId, msg) + '</div>';
  }
  // A role outside the core branches and the registry has no renderer, so the page cannot show the message
  // whole. The branch names the missing role instead of dropping the message.
  throw new Error('Unknown message role: ' + msg.role);
}

// A live message appends to the engine's store when the container is hosted.
// The engine renders it synchronously, like the legacy path, then materializes
// the projection and pins the bottom when the reader is there.
function ingestLiveMessage(msg, sessionId, forceScroll) {
  const container = document.getElementById('messages');
  const engine = Chat.activeTurnEngineFor(container);
  if (engine) {
    engine.appendMessage(msg, forceScroll);
    return true;
  }
  return false;
}

function _appendRenderedMessage(html, forceScroll) {
  const container = document.getElementById('messages');
  const wasAtBottom = shouldAutoScroll(container);
  const wrapper = document.createElement('div');
  wrapper.innerHTML = html;
  globalThis.postProcessRenderedMessages(wrapper);
  const el = wrapper.firstElementChild || wrapper;
  const streamEl = document.getElementById('streaming-msg');
  container.insertBefore(el, streamEl);
  // A landed separator finishes a turn: derive so it becomes a wrapper and the
  // turn before it folds.
  if (renderedMessageRole(el) === SEPARATOR_ROLE) globalThis.applyTurnOutline(container);
  restoreBottomPin(container, wasAtBottom, forceScroll);
}

function appendMessageObject(msg, sessionId, forceScroll) {
  // Default: a user message follows (the local send path). Callers that
  // deliver messages the reader did not produce — a WS arrival from another
  // client, a catch-up page — pass false. The engine's pin intent then makes
  // the follow decision.
  const follow = forceScroll !== undefined ? forceScroll : msg.role === 'user';
  if (ingestLiveMessage(msg, sessionId, follow)) return;
  _appendRenderedMessage(globalThis.renderMessage(msg, sessionId || SESSION_ID), follow);
}

function appendMessage(role, content, inputMode, timestamp, uploadedFiles, requestId) {
  const msg = {
    role: role,
    content: content || '',
    input_mode: inputMode || null,
    timestamp: timestamp || null,
    uploaded_files: uploadedFiles || null,
  };
  if (requestId !== undefined) {
    msg.id = requestId;
    msg.request_id = requestId;
    msg.delivery_status = 'Sending…';
  }
  if (!ingestLiveMessage(msg, SESSION_ID, role === 'user')) {
    _appendRenderedMessage(globalThis.renderMessage(msg, SESSION_ID), role === 'user');
  }
  return msg;
}

function setMessageDeliveryStatus(msg, status) {
  msg.delivery_status = status;
  const marker = document.getElementById('message-delivery-' + msg.request_id);
  if (!marker) return;
  marker.textContent = status;
}

const GLOBALS = {
  mdDiv,
  toggleToolCalls,
  renderMessage,
  renderMessagesIntoContainer,
  postProcessRenderedMessages,
  renderMessagesToDetachedContainer,
  appendMessageObject,
  appendMessage,
  setMessageDeliveryStatus,
  applyTurnOutline,
};
// Turn primitives the window engine builds wraps from and drives through Chat.
// The fold bar's click handler closes over the module scope. Legacy callers go
// through wrapTurn / applyTurnOutline above and never touch these directly.
const CHAT_ONLY = {
  registerMessagePostProcessor,
  registerMessageRoleRenderer,
  replaceMessageRoleRenderer,
  openMessageWrapper,
  registerSeparatorButton,
  buildRoundButtonGroup,
  repaintRoundButtons,
  registerDeliveryLink,
  CLONE_SVG,
  buildTurnRowFromSpec,
  installTurnFold,
  installTurnCollapseControl,
  setTurnFoldExpanded,
  toggleTurnFold,
  carryOpenBlocks,
  evidenceLinkHtml,
  evidenceHref,
  deliveryLinksHtml,
  isLongPassage,
  formatTurnDuration,
  formatRunDuration,
};
Chat.wire(GLOBALS, CHAT_ONLY);

})();
