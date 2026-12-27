
(function() {
  const Chat = globalThis.Chat;

// Roles whose messages open a chat turn — the one list, read by the shared
// span rule below and by rendering.js's DOM matcher.
const STIMULUS_ROLES = ['user', 'scheduled_trigger', 'agent_message', 'worker_summary', 'child_report'];
// The role of a round's closing separator row. Every page reader of that row reads this value; the Rust owner
// event_types::SEPARATOR_ROLE spells the same string, and a web test keeps the two equal.
const SEPARATOR_ROLE = 'separator';
// The page-request retry backoff: a failed request (the switch's bootstrap, an older page, a send) waits 1 s, doubling
// to a 30 s cap, and retries the same request. Every page request path reads these two values.
const PAGE_REQUEST_RETRY_BASE_MS = 1000;
const PAGE_REQUEST_RETRY_MAX_MS = 30000;

// A model fallback notice that names both models records a switch (or a subagent's). The list draws none: the view
// row's line names the last switch (model-switch.js). A notice without the names says that a message waits.
function isModelSwitchNotice(msg) {
  return msg.role === 'model_fallback_notice' && Boolean(msg.configured_model)
    && Array.isArray(msg.served_models) && msg.served_models.length > 0;
}

// The pending-trigger bell's body, read from the icon table (icons.js): the sidebar row's bell
// (sidebar/status.js) still wraps this body in its own svg element. The tray draws the bell through
// cbIcon directly.
const PENDING_TRIGGER_BELL_SVG_PATH = globalThis.CB_ICON_TABLE.notification.shapes;

// The disclosure mark for a control's state: chevron-right while its body is hidden, chevron-down
// while it is open. The state picks the key, so no CSS turns the glyph.
function disclosureIcon(open, size, cls = '') {
  return cbIcon(open ? 'disclosure-open' : 'disclosure', size, cls);
}

// ---------------------------------------------------------------------------
// The turn-input rule, stated once.
//
// A chat round renders as one turn: every input the session received while
// that round ran shows in the turn that handled it, outside the folded steps.
// The inputs are a user message, a relayed agent_message, a scheduled trigger,
// a child report and a worker summary. Both turn-layout consumers —
// turn-engine.js over message entries and rendering.js over rendered
// elements — call this one pure function. Neither keeps a second copy of the
// rule.
//
// `items` is one separator-terminated span's messages in drawing order (the
// separator itself excluded; placeReceivedInputs gives that order). `roleOf(item)`
// reads the message's role, which is what lets the two consumers share the
// function. `isReceived(item)` tells an input that a round received. Inputs a
// round queued while an earlier round was still running arrive after that
// round's first assistant message. They are carried out of this span, and the
// caller moves them ahead of the next span in arrival order. There they become
// that span's own inputs, at its front before its first assistant. A received
// input is never carried: it stays in its round, and the steps split at it.
// They split at a waiting notice (a model fallback notice) too, so it never folds away.
// A round that records receipts takes its inputs by receipt, so an input that
// arrived before its first assistant message and has no receipt is carried too,
// except the span's first input, which opened the round. A span with no
// receipt keeps its inputs before the first assistant message as its own.
function splitTurnSpan(items, roleOf, isReceived) {
  let conclusion = null;
  for (let i = items.length - 1; i >= 0; i--) {
    if (roleOf(items[i]) === 'assistant') { conclusion = items[i]; break; }
  }
  const conclusionIdx = conclusion ? items.indexOf(conclusion) : items.length;
  let firstAssistantIdx = items.length;
  for (let i = 0; i < items.length; i++) {
    if (roleOf(items[i]) === 'assistant') { firstAssistantIdx = i; break; }
  }
  const isStimulus = (item) => STIMULUS_ROLES.includes(roleOf(item));
  const firstStimulusIdx = items.findIndex(isStimulus);
  const roundHasReceipts = items.some((item) => isStimulus(item) && isReceived(item));
  const ownInputs = [];
  const carried = [];
  items.forEach((item, i) => {
    if (!isStimulus(item) || isReceived(item)) return;
    if (i >= firstAssistantIdx) {
      carried.push(item);
    } else if (i === firstStimulusIdx || !roundHasReceipts) {
      ownInputs.push(item);
    } else {
      carried.push(item);
    }
  });
  // Head: the priority over the span's inputs, carried-in ones included —
  // the last user input, else the last input of any stimulus role, else
  // body[0]. The fold holds the span's work and never a carried stimulus: a
  // carried stimulus has left this span for the next one, in every branch.
  // With own inputs it runs from the first assistant message to the
  // conclusion. Notices between the last input and the first assistant
  // message (a model switch, say) stay outside the fold, next to the inputs.
  // Without own inputs it starts after body[0], again minus the carried
  // stimuli.
  let head = null;
  for (let i = ownInputs.length - 1; i >= 0; i--) {
    if (roleOf(ownInputs[i]) === 'user') { head = ownInputs[i]; break; }
  }
  if (!head && ownInputs.length) head = ownInputs[ownInputs.length - 1];
  if (!head) head = items[0] || null;
  if (!head) return {ownInputs, carried, head: null, conclusion: null, fold: [], folds: []};
  // The folds are the steps between head and conclusion, cut at each received input and waiting notice: the
  // steps before one and the steps after it are two folds with that message between them.
  const folds = [];
  if (conclusion) {
    const queued = new Set(carried);
    const foldStart = ownInputs.length ? firstAssistantIdx : 1;
    let group = [];
    for (let i = foldStart; i < conclusionIdx; i++) {
      if (isReceived(items[i]) || roleOf(items[i]) === 'model_fallback_notice') {
        if (group.length) folds.push(group);
        group = [];
      } else if (!queued.has(items[i])) {
        group.push(items[i]);
      }
    }
    if (group.length) folds.push(group);
  }
  return {ownInputs, carried, head, conclusion, fold: folds.flat(), folds};
}

// A user message that a round received carries `received_index`: the log index of the delivery row that named it.
// It is drawn at that receipt point, before the first item whose event_index is past the index. An item with no
// event_index is pending on this page, so it counts as past every receipt. The other items keep their order. With
// no received item the function returns `items` itself. The caller keeps the separator out of `items`.
function placeReceivedInputs(items, receivedOf, eventOf) {
  const receipts = [];
  const rest = [];
  items.forEach((item) => {
    const received = receivedOf(item);
    if (received === null) rest.push(item);
    else receipts.push({item, received});
  });
  if (!receipts.length) return items;
  receipts.sort((a, b) => a.received - b.received);
  const placed = [];
  let next = 0;
  rest.forEach((item) => {
    const eventIndex = eventOf(item);
    while (next < receipts.length && (eventIndex === null || receipts[next].received < eventIndex)) {
      placed.push(receipts[next++].item);
    }
    placed.push(item);
  });
  receipts.slice(next).forEach((receipt) => placed.push(receipt.item));
  return placed;
}

function receivedIndexOf(msg) {
  return msg.received_index == null ? null : msg.received_index;
}

function eventIndexOf(msg) {
  return msg.event_index == null ? null : msg.event_index;
}

// The placement over message-list entries, each holding its message as `entry.msg`.
function placeMessageEntries(entries) {
  return placeReceivedInputs(entries, (entry) => receivedIndexOf(entry.msg), (entry) => eventIndexOf(entry.msg));
}

// A received input whose receipt is logged past a separator belongs to a later turn: the separator ends the turn
// that the input was not received in. Both the live feed and the page load split the turns with this test.
function receivedAfterSeparator(msg, separator) {
  const received = receivedIndexOf(msg);
  const end = eventIndexOf(separator);
  return received !== null && end !== null && received > end;
}

// ---------------------------------------------------------------------------
// Auto-scroll helper — returns true only when user is near the bottom
// ---------------------------------------------------------------------------
function shouldAutoScroll(container, threshold = 150) {
  return container.scrollHeight - container.scrollTop - container.clientHeight < threshold;
}

// The reading position for the legacy (non-engine) views, in the same shape
// the turn engine uses: one message's identity plus its offset from the
// container's visible top. Captured before a full re-render, restored after.
// Live-rect deltas on both ends keep margins and fixture rows cancelled out.
function captureReadingPosition(container) {
  if (!container || typeof container.getBoundingClientRect !== 'function') return null;
  const cTop = container.getBoundingClientRect().top;
  let straddling = null;
  const nodes = container.querySelectorAll('[data-message-id]');
  for (const node of nodes) {
    if (node.getBoundingClientRect().top <= cTop + 1) straddling = node;
    else break;
  }
  if (!straddling) return null;
  return {
    kind: 'message',
    id: straddling.dataset.messageId,
    offset: straddling.getBoundingClientRect().top - cTop,
  };
}

function restoreReadingPosition(container, captured) {
  if (!container || !captured || captured.kind !== 'message') return false;
  const el = container.querySelector(
    '[data-message-id="' + CSS.escape(String(captured.id)) + '"]');
  if (!el) return false;
  const delta = el.getBoundingClientRect().top
    - container.getBoundingClientRect().top - captured.offset;
  if (delta) container.scrollTop += delta;
  return true;
}

function escapeHtml(str) {
  const d = document.createElement('div');
  d.textContent = str;
  return d.innerHTML;
}

// Missing values must render empty: the DOM textContent coercion would turn undefined
// into the literal string "undefined", and worker descriptions may be missing.
function escapeHtmlAttr(str) {
  return escapeHtml(str == null ? '' : String(str)).replace(/"/g, '&quot;').replace(/'/g, '&#39;');
}

function escapeJsSingleQuoted(str) {
  return String(str)
    .replace(/\\/g, '\\\\')
    .replace(/'/g, `\\'`)
    .replace(/\n/g, '\\n')
    .replace(/\r/g, '\\r');
}

// Show-more toggle for over-limit text: the click swaps the short span for
// the full one, so the id base must be page-unique (callers randomize it).
// Every caller's host renders its text at text-xs, and the button's pinned
// text-xs keeps it at the host's size.
function showMoreToggleHtml(id, restHtml) {
  return `<span id="${id}-short">… <button onclick="document.getElementById('${id}-short').style.display='none';document.getElementById('${id}-full').style.display='inline'" class="text-blue-400 hover:underline text-xs">Show more</button></span><span id="${id}-full" style="display:none">${restHtml}</span>`;
}

// Collapsed "Thinking…" button: the onclick flips the target element's display
// in place, so the paired element must carry this id and start hidden. The id
// is interpolated into a DOM query and must be page-unique. Chat mints one per
// message. The streaming draft is a singleton, so its fixed id cannot collide.
// Each caller passes its palette class. The button label and flip mechanism are
// the shared part.
function thinkingButtonHtml(id, buttonClass) {
  return `<button onclick="const el=document.getElementById('${id}');el.style.display=el.style.display==='none'?'block':'none'" class="${buttonClass}">Thinking…</button>`;
}

// Collapsed "Thinking…" block at the chat palette: the shared button plus the
// hidden thinking text.
function thinkingToggleHtml(id, thinking) {
  return `${thinkingButtonHtml(id, 'text-xs text-slate-500 hover:text-slate-400 italic mb-1')}<div id="${id}" style="display:none" class="text-xs text-slate-500 whitespace-pre-wrap mb-2">${escapeHtml(String(thinking))}</div>`;
}

// Tool-name chip on a turn's tool-call row: rendering.js stamps it in the
// chat transcript. The caller passes the resolved display name. The helper
// escapes it.
function toolNameChipHtml(name) {
  return '<span class="px-2 py-0.5 rounded-full text-xs font-medium bg-blue-900/60 text-blue-300 border border-blue-700/50">'
    + escapeHtml(name) + '</span>';
}

// One-line summary of a tool call's input: the argument that names what the tool
// acts on (command, file path, pattern), else the first input value. `limit` caps
// the visible text (0 = never truncated) and both consumers truncate on it. Tool
// names arrive in either case, depending on the backend, so both 'Bash' and 'bash'
// map to the command line.
function toolInputSummary(toolName, input) {
  input = input || {};
  const name = String(toolName || '');
  if (name === 'Bash' || name === 'bash') return {text: input.command || '', limit: 80};
  if (name === 'Read' || name === 'Edit' || name === 'Write') return {text: input.file_path || '', limit: 0};
  if (name === 'Glob') return {text: input.pattern || '', limit: 0};
  if (name === 'Grep') return {text: (input.pattern || '') + (input.path ? ' in ' + input.path : ''), limit: 0};
  const first = Object.values(input)[0];
  if (first == null || first === '') return {text: '', limit: 0};
  return {text: typeof first === 'object' ? JSON.stringify(first) : String(first), limit: 60};
}

function messageRenderId(msg) {
  if (!msg || msg.id == null || msg.id === '') return '';
  return String(msg.id);
}

function messageIdentityAttrs(msg) {
  const id = messageRenderId(msg);
  let attrs = id ? ' data-message-id="' + escapeHtmlAttr(id) + '"' : '';
  if (msg && msg.role) attrs += ' data-message-role="' + escapeHtmlAttr(msg.role) + '"';
  // The worker-only run_header tag lets the turn fold label that Run's row.
  // Ordinary manager messages keep their existing rendered attributes.
  if (msg && msg.kind === 'run_header') attrs += ' data-message-kind="run_header"';
  // The turn row labels a turn that a chat-platform summon opened by this platform.
  const platform = msg && summonPlatformOf(msg);
  if (platform) attrs += ' data-summon-platform="' + escapeHtmlAttr(platform) + '"';
  // The turn fold row reads its time field from here — a message without a
  // timestamp emits no attribute and the row's time field stays empty.
  if (msg && msg.timestamp) attrs += ' data-message-ts="' + escapeHtmlAttr(msg.timestamp) + '"';
  // The legacy turn layout places a rendered message by these two indexes (placeReceivedInputs). They come last, so
  // a row that already carried its event index keeps its attribute order.
  if (msg && msg.event_index != null) attrs += ' data-event-index="' + escapeHtmlAttr(msg.event_index) + '"';
  if (msg && msg.received_index != null) attrs += ' data-received-index="' + escapeHtmlAttr(msg.received_index) + '"';
  return attrs;
}

// An error row: a system message whose text starts with the error prefix. The
// prefix and its role come from FOR_YOU_RULE, which the store's for_you module
// defines beside the aggregator's error arms (`render_builtin`,
// `rust/crates/runtime/store/src/aggregator.rs`). The For you filter and
// rendering.js both read this one test.
function isErrorRow(msg) {
  return msg.role === FOR_YOU_RULE.error.role && String(msg.content || '').startsWith(FOR_YOU_RULE.error.prefix);
}

// ---------------------------------------------------------------------------
// Chat threads: the platforms a thread-bound session answers on, and the lines a thread posts.
//
// The server keys a platform by its name: `slack`, `discord`, `feishu` or `github`. A summon carries the block its
// listener stored under that key, and a reply renders as a `thread_reply` line that names the platform. A GitHub pull
// request's messages carry their block the same way and take no reply. Every reader of those
// lines goes through the helpers below, so the badge and the label have one owner.
// ---------------------------------------------------------------------------
const PLATFORM_LABELS = {slack: 'Slack', discord: 'Discord', feishu: 'Feishu', github: 'GitHub'};

function platformLabel(platform) {
  if (!Object.hasOwn(PLATFORM_LABELS, platform)) throw new Error('Unknown thread platform: ' + platform);
  return PLATFORM_LABELS[platform];
}

// The platform badge. The tone classes are literal strings, so the Tailwind scanner keeps each one.
const PLATFORM_BADGE_TONE = {
  slack: 'bg-purple-900/40 text-purple-100 border-purple-400/55',
  discord: 'bg-indigo-900/40 text-indigo-100 border-indigo-400/55',
  feishu: 'bg-teal-900/40 text-teal-100 border-teal-400/55',
  github: 'bg-slate-900 text-slate-100 border-slate-400',
};

function badgeHtml(label, tone, extraClass = '') {
  return `<span class="inline-flex items-center h-[18px] px-1.5 rounded-[5px] border text-[10.5px] font-bold `
    + `tracking-wide whitespace-nowrap flex-shrink-0 ${tone} ${extraClass}">${escapeHtml(label)}</span>`;
}

function platformBadgeHtml(platform, extraClass = '') {
  return badgeHtml(platformLabel(platform), PLATFORM_BADGE_TONE[platform], extraClass);
}

function webBadgeHtml() {
  return badgeHtml('Web', 'bg-slate-700 text-slate-100 border-slate-600');
}

// The thread entry of FOR_YOU_RULE (the store's for_you::page_rule) holds the reply role, the platforms, the legacy line
// prefix, the summon role and the nudge key. The server's is_thread_row reads the same values. The rule is read inside
// each reader, as isErrorRow reads its entry, so a harness that loads this file before the page's rule still loads it.

// A thread reply as the chat shows it, or null for any other message: {platform, content}. A legacy line is a system
// line that names its platform as `<legacy_prefix><Label>: `. A cached history still holds it, so the reader parses it
// at read time: the history is never rewritten.
function threadReplyOf(msg) {
  const thread = FOR_YOU_RULE.thread;
  if (msg.role === thread.reply_role) return {platform: msg.platform, content: String(msg.content ?? '')};
  if (msg.role !== FOR_YOU_RULE.error.role) return null;
  const text = String(msg.content || '');
  if (!text.startsWith(thread.legacy_prefix)) return null;
  for (const platform of thread.platforms) {
    const head = thread.legacy_prefix + platformLabel(platform) + ': ';
    if (text.startsWith(head)) return {platform, content: text.slice(head.length)};
  }
  return null;
}

// The platform of an inbound summon: a summon-role message that carries a platform block without the nudge key. A nudge
// wakes a session on a thread it already joined, so it is not a summon.
function summonPlatformOf(msg) {
  const thread = FOR_YOU_RULE.thread;
  if (msg.role !== thread.summon_role) return null;
  for (const platform of thread.platforms) {
    const block = msg[platform];
    if (block && typeof block === 'object' && !Array.isArray(block) && !Object.hasOwn(block, thread.nudge_key)) {
      return platform;
    }
  }
  return null;
}

// The label of an inbound platform message, read from its platform block. A message that mentions the bot is a mention,
// and so is a summon from a place no session listens to. A listened thread's reply is a thread update, and a listened
// channel's post is a channel update. An arrival stored before its kind was recorded names its place and no kind, so it
// reads as a channel update.
function inboundUpdateLabel(msg, platform) {
  if (platform === 'github') return 'PR update';
  const block = msg[platform];
  if (block.listener_arrival === 'thread') return 'Thread update';
  if (block.listener_arrival === 'channel') return 'Channel update';
  if (block.listener_arrival === 'mention' || !block.place) return '@mention';
  return 'Channel update';
}

// A GitHub message's text as HTML. The text is GitHub's, so it is escaped first. Then the labels the server writes at
// the start of a line show bold, a backtick span shows as code, and a github.com address is a link.
function githubTextHtml(content) {
  return escapeHtml(content)
    .replace(/^\*\*(Review finding|Review|Comment|Check failed|Merge conflict|Merged|Closed)\*\*/gm, '<b>$1</b>')
    .replace(/`([^`\n]+)`/g, '<code class="font-mono">$1</code>')
    .replace(/https:\/\/github\.com\/[A-Za-z0-9._~\/#?=%-]+/g,
      (url) => `<a class="text-blue-400" href="${url}" target="_blank" rel="noopener">${url}</a>`);
}

// The writer of an inbound platform message: the name its listener stored in from_session_name. A summon stored before
// writers' names were kept holds the platform's label there, so it shows the id its block holds instead.
function inboundWriterOf(msg, platform) {
  const stored = msg.from_session_name ?? '';
  if (stored !== platformLabel(platform)) return stored;
  const block = msg[platform];
  return block.sender_user_id ?? block.bot_id ?? '';
}

// The writer's name before the arrival label, escaped; a message with no writer shows no name.
function inboundWriterHtml(msg, platform) {
  const writer = inboundWriterOf(msg, platform);
  if (writer === '') return '';
  return '<span class="font-semibold text-slate-200">' + escapeHtml(writer)
    + '</span><span class="text-slate-500">&middot;</span>';
}

// The names behind the mention ids in posted replies and received messages, keyed `<platform>:<user id>`. An inbound
// platform message pairs its writer's name (from_session_name) with the id its block holds, and a page answer's
// mention_names adds the pairs from history the page has not loaded.
const mentionNames = new Map();

function noteMentionName(msg) {
  const platform = summonPlatformOf(msg);
  const id = platform && msg[platform].sender_user_id;
  if (!id) return;
  // The stored name falls back to the id, or to the platform's label on an old summon; neither is a name.
  const name = inboundWriterOf(msg, platform);
  if (name && name !== id) mentionNames.set(platform + ':' + id, name);
}

// The pairs a page answer carries for its replies' mentions (`mention_names`, keyed as mentionNames), read from the
// whole history. An answer whose replies need no name carries none.
function noteMentionNames(names) {
  for (const [key, name] of Object.entries(names ?? {})) mentionNames.set(key, name);
}

// What a mention of `id` reads as: @name, or @someone for an id that nothing loaded names.
function mentionLabel(id, platform) {
  return '@' + (mentionNames.get(platform + ':' + id) ?? 'someone');
}

// Escaped text with each mention (`<@id>`, Discord's also `<@!id>`) shown by its label.
function mentionNamesEscaped(text, platform) {
  return text.replace(/&lt;@!?(\w+)&gt;/g, (mention, id) => escapeHtml(mentionLabel(id, platform)));
}

// A reply's rendered HTML with its mentions named. Only text is rewritten: tags keep their attributes, so data-raw and
// the copy keep the source, and code blocks and code spans keep the mention as written.
function mentionNamesHtml(html, platform) {
  let codeDepth = 0;
  return html.split(/(<[^>]*>)/).map((part, index) => {
    if (index % 2) {
      const code = /^<(\/?)(?:pre|code)\b/.exec(part);
      if (code) codeDepth += code[1] ? -1 : 1;
      return part;
    }
    return codeDepth ? part : mentionNamesEscaped(part, platform);
  }).join('');
}

// A received message's plain text with its mentions named, unescaped. The text is the platform's markdown source, so a
// fenced block and a backtick span keep the mention as written.
function mentionNamesText(content, platform) {
  return String(content).split(/(```[\s\S]*?(?:```|$)|`[^`\n]+`)/)
    .map((part, index) => index % 2 ? part
      : part.replace(/<@!?(\w+)>/g, (mention, id) => mentionLabel(id, platform)))
    .join('');
}

// A message's text as a one-line field reads it: a received platform message names its mentions.
function messageFieldText(msg) {
  const content = String(msg.content || '');
  const platform = summonPlatformOf(msg);
  return platform ? mentionNamesText(content, platform) : content;
}

function isRenderedMessage(msg) {
  const id = messageRenderId(msg);
  if (!id) return false;
  return document.querySelector('[data-message-id="' + CSS.escape(id) + '"]') !== null;
}

// The mounted turn engine of each message container. turn-engine.js mounts
// and disposes the engines in this map, and every reader asks
// activeTurnEngineFor, so the chat files below turn-engine.js reach the
// engine too.
const turnEngines = new WeakMap();

function activeTurnEngineFor(container) {
  const engine = turnEngines.get(container);
  return engine && engine.alive ? engine : null;
}

// The painter of the Thinking line (chat/thinking-text.js). It registers here, so the files that load before it name
// no later file; a page without it paints no line.
let thinkingTextPainter = null;

function registerThinkingText(painter) {
  if (thinkingTextPainter) throw new Error('The Thinking line painter is already registered');
  thinkingTextPainter = painter;
}

// Called by every change of what the line reads: a message, a stream frame, a view switch, a turn's start.
function refreshThinkingText() {
  thinkingTextPainter?.();
}

// The one model label every surface writes, from the server's table: the page renders
// BACKEND_LABELS[sessionBackend][poolMember || ""] as the [full, compact] pair. A pool session reads
// "<pool> → <member>" and a memberless pooled row the pool label alone; one option reads its option label; an id the
// table does not hold reads itself. The full form of a pool member takes the model after " · "; the compact form
// drops the member's backend-family prefix and the model, so a row next to a timestamp or a status verdict keeps its
// width.
function isPoolBackend(backendId) {
  const pools = typeof BACKEND_POOLS === 'undefined' ? [] : BACKEND_POOLS;
  return pools.some((candidate) => candidate.id === backendId);
}

function sessionModelLabel(sessionBackend, poolMember, model, style) {
  const compact = style === 'compact';
  const labels = BACKEND_LABELS;
  // The server filters a recorded member outside its pool to null, so a member key the table lacks falls back to
  // the row's memberless entry: the pool label, or the option label for a session switched off a pool.
  const memberPair = labels[sessionBackend]?.[poolMember || ''];
  const pair = memberPair || labels[sessionBackend]?.[''];
  if (!pair) return sessionBackend || '';
  const label = pair[compact ? 1 : 0];
  // The model belongs to a pool member; a single option's label and a pool without a member keep their own form.
  return poolMember && memberPair && !compact && model ? label + ' · ' + model : label;
}

// The backend id the open session holds: a pool id for a pool session, whatever its turn runs on.
function setActiveSessionBackend(backendId) {
  globalThis.ACTIVE_SESSION_BACKEND = backendId || '';
}

function getActiveSessionBackend() {
  return globalThis.ACTIVE_SESSION_BACKEND || '';
}

const GLOBALS = {
  isPoolBackend,
  sessionModelLabel,
  setActiveSessionBackend,
  getActiveSessionBackend,
  splitTurnSpan,
  placeReceivedInputs,
  placeMessageEntries,
  receivedAfterSeparator,
  receivedIndexOf,
  shouldAutoScroll,
  captureReadingPosition,
  restoreReadingPosition,
  escapeHtml,
  escapeHtmlAttr,
  isRenderedMessage,
  showMoreToggleHtml,
  thinkingButtonHtml,
  thinkingToggleHtml,
  toolNameChipHtml,
  STIMULUS_ROLES,
  PAGE_REQUEST_RETRY_BASE_MS,
  PAGE_REQUEST_RETRY_MAX_MS,
};
const CHAT_ONLY = {
  PENDING_TRIGGER_BELL_SVG_PATH,
  SEPARATOR_ROLE,
  platformLabel,
  githubTextHtml,
  platformBadgeHtml,
  webBadgeHtml,
  threadReplyOf,
  summonPlatformOf,
  inboundUpdateLabel,
  inboundWriterHtml,
  noteMentionName,
  noteMentionNames,
  mentionNamesHtml,
  mentionNamesText,
  messageFieldText,
  disclosureIcon,
  escapeJsSingleQuoted,
  messageIdentityAttrs,
  toolInputSummary,
  isErrorRow,
  isModelSwitchNotice,
  turnEngines,
  activeTurnEngineFor,
  registerThinkingText,
  refreshThinkingText,
};
Chat.wire(GLOBALS, CHAT_ONLY);

})();
