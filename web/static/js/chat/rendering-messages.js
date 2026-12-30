(function() {
  const Chat = globalThis.Chat;
  const inboundUpdateLabel = Chat.inboundUpdateLabel;
  const inboundWriterHtml = Chat.inboundWriterHtml;
  const {
    renderRoundRatingButtons, escapeHtmlAttr, formatRunDuration, markFileLinks, formatBubbleTime,
    messageIdentityAttrs, renderRawBackendOutput, renderToolActivity, isErrorRow, threadReplyOf,
    platformBadgeHtml, platformLabel, summonPlatformOf, noteMentionName, mentionNamesHtml, mentionNamesText, HANDLER_MARK_ICONS, CLONE_SVG, webBadgeHtml,
    SEPARATOR_ROLE, renderedMessageRole, toggleToolCalls, renderMessagesIntoContainer, applyTurnOutline,
    buildTurnRowFromSpec, installTurnFold, installTurnCollapseControl, setTurnFoldExpanded, toggleTurnFold,
    carryOpenBlocks, formatTurnDuration
  } = Chat.renderingParts;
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
// and the For-you bubbles (turn-engine.js) host the same group. The
// tests find a round's groups on the page through the marker.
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
// For-you projection appends a fresh group to each of the round's reply bubbles.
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

// The text a red error row shows. The stored text stacks one prefix per writer (the row's "Error: " over the run's
// "Agent error: ") and dates an unwatched end (tasks/src/run_error.rs) in UTC. The page shows one prefix and the
// reader's local time; the stored text stays as written, and so does every other character.
function errorDisplayText(text) {
  return String(text || '')
    .replace(/^(?:(?:Agent error|Error): )+/, (run) => run.includes('Agent error') ? 'Agent error: ' : 'Error: ')
    .replace(/(it last wrote output at )(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?\+00:00)/,
        (_, lead, instant) => lead + formatBubbleTime(instant));
}

// A run's error text renders its first line. The remaining lines fold behind
// one "N more lines" button, and that button swaps the hidden block in. A
// dead process's hundred-line stderr stays one line until the reader opens it.
function errorLinesToggleHtml(text) {
  const full = errorDisplayText(text);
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

function renderMetadataRow(label, value, attrs = '') {
  return '<div class="grid grid-cols-[9rem_minmax(0,1fr)] gap-3">'
    + '<span class="text-slate-500">' + escapeHtml(label) + '</span>'
    + '<span class="min-w-0 break-words"' + attrs + '>' + escapeHtml(value) + '</span>'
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

// What relabelDelegateCards rebuilds a pool delegation's backend/model cell from.
function delegateModelAttrs(msg) {
  if (!msg.pool) return '';
  return ' data-model-pool="' + escapeHtmlAttr(msg.pool) + '" data-model-member="' + escapeHtmlAttr(msg.backend || '')
    + '" data-model-name="' + escapeHtmlAttr(displayMetadataValue(msg.model || msg.resolved_model, '')) + '"';
}

// Rewrites the model labels of the painted delegation cards from the current config tables.
function relabelDelegateCards() {
  document.querySelectorAll('[data-model-pool]').forEach((el) => {
    const {modelPool, modelMember, modelName} = el.dataset;
    const label = sessionModelLabel(modelPool, modelMember || null, null, 'full');
    el.textContent = modelName ? label + ' / ' + modelName : label;
  });
  document.querySelectorAll('.delegate-live-state').forEach((el) => {
    const {delegatePool, delegateMember} = el.dataset;
    const backend = sessionModelLabel(
      delegatePool || delegateMember, delegatePool ? delegateMember : null, null, 'compact');
    el.dataset.delegateBackend = backend;
    // The status poll owns the verdict ahead of the label; a card it has not painted yet stays empty.
    if (el.textContent) el.textContent = el.textContent.split(' · ')[0] + (backend ? ' · ' + backend : '');
  });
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
    + ' data-delegate-pool="' + escapeHtmlAttr(msg.pool || '') + '"'
    + ' data-delegate-member="' + escapeHtmlAttr(member) + '"'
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
      ['backend/model', delegateBackendModel(invocation, msg), delegateModelAttrs(msg)],
      ['keep worktree', invocation.keep_worktree ? 'true' : 'false'],
    ];
  } else {
    rows = [
      ['thread id', displayMetadataValue(msg.thread_id, '(unknown)')],
    ];
    const backendModel = delegateBackendModel(null, msg);
    if (backendModel !== '(none)') rows.push(['backend/model', backendModel, delegateModelAttrs(msg)]);
  }
  let html = '<div class="font-mono text-xs leading-5 bg-slate-950/35 border border-amber-700/20 rounded-lg px-3 py-2 space-y-1">'
    + rows.map(row => renderMetadataRow(...row)).join('');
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
function mdDiv(text, breaks) {
  const raw = escapeHtml(text || '').replace(/"/g, '&quot;');
  return '<div class="prose-msg" data-raw="' + raw + '">' + renderProseMarkdown(text || '', breaks) + '</div>';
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

// The roles that renderMessage's own branches draw.
const CORE_ROLES = new Set([
  'user', 'assistant', 'system', 'cold_read_check', 'thread_reply', 'web_status', 'web_ask_check',
  'model_fallback_notice', 'task_delegated', 'run_delivery', 'child_report', 'worker_summary', 'plan', 'clone_start',
  'scheduled_trigger', 'agent_message', 'web_reply', 'web_reply_notice', 'web_reply_check', SEPARATOR_ROLE,
]);

// A server newer than this page can send a role that neither a branch nor a registration draws. The page shows this
// line in place of such a message.
const UNKNOWN_ROLE_LINE = 'This page is older than the server. Reload it to see this message.';
const loggedUnknownRoles = new Set();

function isKnownRole(role) {
  return CORE_ROLES.has(role) || messageRoleRenderers.has(role);
}

// The text of a message that a turn row takes its title from.
function messageRowText(msg) {
  if (!isKnownRole(msg.role)) return UNKNOWN_ROLE_LINE;
  return summonPlatformOf(msg) === 'slack' ? Chat.slackPlainText(msg.content) : Chat.messageFieldText(msg);
}

function unknownRoleHtml(msg) {
  if (!loggedUnknownRoles.has(msg.role)) {
    loggedUnknownRoles.add(msg.role);
    console.error('Unknown message role: ' + msg.role);
  }
  return openMessageWrapper('flex justify-center', msg) + '<div class="' + SYSTEM_PILL_CLASS + '">'
    + UNKNOWN_ROLE_LINE + '</div></div>';
}

function renderMessage(msg, sessionId) {
  if (!isKnownRole(msg.role)) return unknownRoleHtml(msg);
  const roleRenderer = messageRoleRenderers.get(msg.role);
  if (roleRenderer) return roleRenderer(msg, sessionId);
  noteMentionName(msg);

  function timeDiv(colorClass) {
    if (!msg.timestamp) return '';
    const cls = colorClass || BUBBLE_TIME_CLASS;
    return '<div class="text-[10px] ' + cls + ' mt-1">' + formatBubbleTime(msg.timestamp) + '</div>';
  }

  // An agent reply bubble's time row: time on the left, the round's button
  // group on the right once the For-you projection hangs it there. The
  // bubble-time-row class is the projection's hook into the row.
  function replyTimeRow() {
    const time = msg.timestamp
      ? '<span>' + formatBubbleTime(msg.timestamp) + '</span>' : '';
    return '<div class="text-[10px] ' + BUBBLE_TIME_CLASS + ' mt-1 flex items-center justify-between bubble-time-row">'
      + time + '</div>';
  }

  if (msg.role === 'user') {
    return openMessageWrapper('flex justify-end', msg)
      + renderUserMessageBubble(
          msg.content, msg.input_mode, msg.timestamp, msg.uploaded_files, msg.request_id, msg.delivery_status,
          msg.drawn_late ? msg.picked_up_at : null) + '</div>';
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
      + '<span class="whitespace-pre-wrap break-words">' + escapeHtml(errorDisplayText(msg.content)) + '</span></div></div>';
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
      + mentionNamesHtml(mdDiv(threadReply.content, true), threadReply.platform) + replyTimeRow() + '</div></div>';
  }
  // A message from a platform thread that summoned this session: the thread's own text, under its platform badge. The
  // user's own stands on the right like a typed message; the server's sender_role says whose it is, and every GitHub
  // message stays on the left.
  const summonPlatform = summonPlatformOf(msg);
  if (summonPlatform && summonPlatform !== 'github' && msg[summonPlatform].sender_role === 'operator') {
    const header = '<div class="flex items-center gap-2 mb-1 text-xs text-slate-100">'
      + platformBadgeHtml(summonPlatform)
      + inboundWriterHtml(msg, summonPlatform, 'font-semibold min-w-0 break-words', '')
      + '<span>' + inboundUpdateLabel(msg, summonPlatform) + '</span></div>';
    return openMessageWrapper('flex justify-end', msg)
      + renderUserArrivalBubble(header, summonPlatform === 'slack' ? Chat.slackTextHtml(msg.content)
        : Chat.userTextBodyHtml(mentionNamesText(msg.content, summonPlatform)), msg.timestamp) + '</div>';
  }
  if (summonPlatform) {
    const open = openMessageWrapper('flex justify-start', msg);
    const head = platformBadgeHtml(summonPlatform)
      + inboundWriterHtml(msg, summonPlatform, 'font-semibold text-slate-200', 'text-slate-500');
    if (summonPlatform === 'github') {
      return open + '<div class="pr-card">' + Chat.prCardHtml(msg.content, head) + timeDiv() + '</div></div>';
    }
    return open + '<div class="max-w-[90%] overflow-hidden bg-slate-800 border border-slate-700 rounded-2xl rounded-bl-md px-4 py-2.5 text-sm text-slate-200">'
      + '<div class="flex items-center gap-2 mb-1 text-xs text-slate-400">'
      + head
      + '<span>' + inboundUpdateLabel(msg, summonPlatform) + '</span></div>'
      + '<div class="whitespace-pre-wrap break-words">'
      + (summonPlatform === 'slack' ? Chat.slackTextHtml(Chat.withoutClosedComments(String(msg.content)))
        : escapeHtml(Chat.withoutClosedComments(mentionNamesText(msg.content, summonPlatform))))
      + '</div>' + timeDiv() + '</div></div>';
  }
  // A web_status change and a cold read of a waiting item read as a system line. The For you view folds both instead.
  // So does a model fallback notice that names no models: it says that a message waits.
  if (msg.role === 'system' || msg.role === 'web_status' || msg.role === 'web_ask_check' || msg.role === 'cold_read_check'
      || msg.role === 'model_fallback_notice') {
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
      + mdDiv(msg.content) + replyTimeRow() + '</div></div>';
  }
  if (msg.role === 'web_reply_notice') {
    return openMessageWrapper('flex justify-center', msg) + '<div class="' + SYSTEM_PILL_CLASS + '">'
      + escapeHtml(msg.content) + '</div></div>';
  }
  // A `web_reply_check` line records the audit of one reply's text. The reply and its findings carry what the reader
  // needs, so the marker draws nothing.
  if (msg.role === 'web_reply_check') return '';
  if (msg.role === SEPARATOR_ROLE) {
    return '<div class="' + SEPARATOR_ROW_CLASS + '"'
      + messageIdentityAttrs(msg) + '>'
      + separatorRowInnerHtml(sessionId, msg) + '</div>';
  }
  throw new Error('No branch draws the core role: ' + msg.role);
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
  // A failed render's line holds the chat area alone. A message that arrives while it shows is not drawn; the retry's
  // paint and catch-up draw the session's messages once.
  if (document.getElementById('render-failure')) return;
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

// The message object an outgoing message shows before the server holds it. Its request id keys the delivery marker.
function outgoingMessage(role, content, inputMode, timestamp, uploadedFiles, requestId) {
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
  return msg;
}

function appendMessage(role, content, inputMode, timestamp, uploadedFiles, requestId) {
  const msg = outgoingMessage(role, content, inputMode, timestamp, uploadedFiles, requestId);
  if (!ingestLiveMessage(msg, SESSION_ID, role === 'user')) {
    _appendRenderedMessage(globalThis.renderMessage(msg, SESSION_ID), role === 'user');
  }
  return msg;
}

// The send path's delivery status. A mounted engine holds the message's node, cached across view switches, so the
// engine writes the status into that node (turn-engine-api.js setDeliveryStatus). A page without an engine renders
// into the document, and the marker is the one place the status shows.
function setMessageDeliveryStatus(msg, status) {
  msg.delivery_status = status;
  const engine = Chat.activeTurnEngineFor(document.getElementById('messages'));
  if (engine) {
    engine.setDeliveryStatus(msg.request_id, status);
    return;
  }
  const marker = document.getElementById('message-delivery-' + msg.request_id);
  if (!marker) return;
  marker.textContent = status;
}

const GLOBALS = {
  mdDiv,
  toggleToolCalls,
  renderMessage,
  messageRowText,
  renderMessagesIntoContainer,
  postProcessRenderedMessages,
  renderMessagesToDetachedContainer,
  appendMessageObject,
  appendMessage,
  outgoingMessage,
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
  relabelDelegateCards,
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
