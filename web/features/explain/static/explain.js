// ---------------------------------------------------------------------------
// Explain (btw-style): per-round async explanation with a chosen backend
// ---------------------------------------------------------------------------
(function() {
  const Chat = globalThis.Chat;
  const escapeHtmlAttr = Chat.escapeHtmlAttr;

// The round's one button group on the page: Everything hosts it on the round's
// separator line, For you in the last reply bubble's time row.
function roundGroupFor(eventIndex) {
  return document.querySelector('.round-buttons[data-round-event-index="' + eventIndex + '"]');
}

// The open panel of one round, or null. Everything's panel follows the
// separator line. For you's lives in the round's panel slot after the reply.
function explainPanelFor(eventIndex) {
  const group = roundGroupFor(eventIndex);
  if (!group) return null;
  const sep = group.closest('.separator-line');
  if (sep) {
    const next = sep.nextElementSibling;
    return next && next.classList.contains('explain-panel') ? next : null;
  }
  const replyNode = group.closest('[data-message-id]');
  const slot = replyNode && replyNode.nextElementSibling;
  return slot && slot.classList.contains('for-you-panel-slot')
    ? slot.querySelector('.explain-panel')
    : null;
}

function toggleExplainPanel(btn, sessionId, eventIndex) {
  const sep = btn.closest('.separator-line');
  if (sep) {
    const next = sep.nextElementSibling;
    if (next && next.classList.contains('explain-panel')) {
      next.remove();
      return;
    }
    openExplainPanelOn(sep, sessionId, eventIndex);
    return;
  }
  toggleForYouExplainPanel(btn, sessionId, eventIndex);
}

// For you: the panel opens in the round's panel slot after the reply bubble.
// The slot comes from the active engine's cache, so it — panel included —
// survives a view switch. Closing the panel drops the slot, so an empty slot
// never takes a row gap in the list.
function toggleForYouExplainPanel(btn, sessionId, eventIndex) {
  const group = btn.closest('.round-buttons');
  const replyNode = group && group.closest('[data-message-id]');
  if (!replyNode || group.dataset.roundId == null) return;
  const slot = Chat.forYouPanelSlot(replyNode, group.dataset.roundId);
  if (!slot) return;
  const panel = slot.querySelector('.explain-panel');
  if (panel) {
    panel.remove();
    Chat.dropForYouPanelSlot(group.dataset.roundId);
    return;
  }
  slot.appendChild(buildExplainPanel(sessionId, eventIndex, 'my-1'));
}

// The panel body. The Everything panel insets itself to the separator line's
// padding (mx-4). The For-you panel spans the list column, where the bubbles
// carry no inset.
function buildExplainPanel(sessionId, eventIndex, inset) {
  const panel = document.createElement('div');
  panel.className = 'explain-panel ' + (inset || 'mx-4 my-1')
    + ' px-3 py-2 bg-slate-800/70 border border-slate-700/60 rounded-lg';
  panel.dataset.sessionId = sessionId;
  panel.dataset.eventIndex = eventIndex;
  panel.innerHTML = '<div class="explain-body text-slate-500 text-xs">Loading explanation…</div>';
  loadExplainPanel(sessionId, eventIndex, panel);
  return panel;
}

function openExplainPanelOn(sep, sessionId, eventIndex) {
  sep.parentNode.insertBefore(buildExplainPanel(sessionId, eventIndex), sep.nextSibling);
}

// The one opener for the panel outside a button click: the modal confirm path.
// Opening rides toggleExplainPanelTracked, the tracked toggle the turn engine
// returned at registration, so the engine records the open state and restores
// the panel on re-materialization. An already-open panel just re-fetches in place.
function openExplainPanel(sessionId, eventIndex) {
  const group = roundGroupFor(eventIndex);
  const btn = group && group.querySelector('.explain-toggle');
  if (!btn) return;
  if (explainPanelFor(eventIndex)) loadExplainPanel(sessionId, eventIndex, explainPanelFor(eventIndex));
  else toggleExplainPanelTracked(btn, sessionId, eventIndex);
}

async function loadExplainPanel(sessionId, eventIndex, panel) {
  const body = panel.querySelector('.explain-body');
  let entry;
  try {
    const res = await fetch('/api/sessions/' + sessionId + '/explain?upto=' + eventIndex,
        {signal: viewRequestSignal()});
    if (!res.ok) throw new Error('HTTP ' + res.status);
    entry = await res.json();
  } catch (err) {
    console.error('Load explanation failed:', err);
    body.innerHTML = '<div class="text-red-400 text-xs">Failed to load explanation</div>';
    return;
  }
  renderExplainEntry(body, entry);
}

function explainHeader(entry, pending) {
  const label = BACKEND_OPTIONS[entry.backend] || entry.backend;
  if (pending) return 'Explaining with ' + escapeHtml(label) + '…';
  const when = entry.generated_at ? ' &middot; <span data-explain-ts="' + escapeHtmlAttr(entry.generated_at) + '"></span>' : '';
  return 'Explained by ' + escapeHtml(label) + when;
}

function renderExplainEntry(body, entry) {
  const state = entry.state;
  let html = '<div class="text-[11px] uppercase tracking-wide text-slate-500 mb-1">'
    + explainHeader(entry, state === 'pending') + '</div>';
  switch (state) {
    case 'pending':
      html += '<div class="text-slate-500 text-xs">Generating explanation…</div>';
      break;
    case 'ready':
      html += mdDiv(entry.answer);
      break;
    case 'error':
      html += '<div class="text-red-400 text-xs whitespace-pre-wrap">'
        + escapeHtml(entry.error || 'Explanation failed') + '</div>';
      break;
    default:
      throw new Error('unknown explain state: ' + state);
  }
  body.classList.remove('text-slate-500', 'text-xs');
  body.innerHTML = html;
  globalThis.postProcessRenderedMessages(body);
  body.querySelectorAll('[data-explain-ts]').forEach((el) => { el.textContent = formatBubbleTime(el.dataset.explainTs); });
}

// The explain_status WS frame: repaint the round group's button from the frame,
// and refresh the panel content only when that round's panel is open. The frame
// carries no body, so the panel renders from the single-entry GET.
function updateExplainStatus(sessionId, upto, state, backend) {
  const status = getExplainStatus(upto) || {};
  activeExplainStatuses[String(upto)] = {state, backend, generated_at: status.generated_at || null};
  const group = roundGroupFor(upto);
  const btn = group && group.querySelector('.explain-toggle');
  if (btn) applyExplainButtonVisual(btn, state);
  const panel = explainPanelFor(upto);
  if (panel) loadExplainPanel(sessionId, upto, panel);
}

// The modal confirm path: mark the button pending and open the panel skeleton.
function markExplainPending(sessionId, eventIndex, backend) {
  activeExplainStatuses[String(eventIndex)] = {state: 'pending', backend, generated_at: null};
  const group = roundGroupFor(eventIndex);
  const btn = group && group.querySelector('.explain-toggle');
  if (btn) applyExplainButtonVisual(btn, 'pending');
  openExplainPanel(sessionId, eventIndex);
}

function explainSession(sessionId, eventIndex) {
  openSessionActionModal({
    action: 'explain',
    sessionId,
    eventIndex,
    title: 'Explain This Round',
    bodyText: 'Choose the model that explains this round. The explanation is kept with the session; nothing is written to the chat history.',
    confirmLabel: 'Explain',
    failureLabel: 'Explain',
    // Explain stays on this session: POST registers the async generation, the
    // button goes pending, and the panel skeleton opens under the round's group.
    onConfirm: async (backend) => {
      const res = await fetch('/api/sessions/' + sessionId + '/explain', {
        method: 'POST',
        headers: JSON_HEADERS,
        body: JSON.stringify({event_index: eventIndex, backend}),
      });
      if (!res.ok) throw new Error(await res.text());
      await res.json();
      markExplainPending(sessionId, eventIndex, backend);
    },
  });
}

// One explain/status GET per session load/switch paints every round group's
// explain button from persisted truth. Groups the engine materializes later
// read the map at render time, so no per-round request is ever needed. Only
// the session and switch generation that own the view when the response lands
// may install the map (detail.isCurrent).
async function loadExplainStatuses({sessionId, isCurrent}) {
  try {
    const res = await fetch('/api/sessions/' + sessionId + '/explain/status', {signal: viewRequestSignal()});
    if (!res.ok) throw new Error('HTTP ' + res.status);
    const statuses = await res.json();
    if (!isCurrent()) return;
    setActiveExplainStatuses(statuses);
    applyExplainStatusesToDom(document);
  } catch (err) {
    // An abort means a session switch cancelled the read of the session it left.
    if (err.name !== 'AbortError') console.error('Load explain statuses failed:', err);
  }
}

// The explain button (explain-button.js) sits in every round's button group; its panel opens under the group's host:
// the Everything separator line, or the For-you reply bubble. The button's click opens the explain dialog for its round.
// The handler is delegated, so a button the page built before this module loaded works from its first click.
document.addEventListener('click', (event) => {
  const btn = event.target.closest('.explain-toggle');
  if (btn) explainSession(btn.dataset.sessionId, Number(btn.dataset.explainEvent));
});
const toggleExplainPanelTracked = Chat.registerSeparatorPanel({
  panelClass: 'explain-panel',
  toggleSelector: '.explain-toggle',
  toggle: toggleExplainPanel,
});
// Explain (btw-style) state change for one round: repaint the button from the
// frame. A frame carries no body, so an open panel re-fetches the single entry.
registerWsMessageHandler(
  'explain_status',
  (ev) => updateExplainStatus(SESSION_ID, ev.upto, ev.state, ev.backend),
  {advancesCursor: true},
);
let sessionDataLoaded = false;
document.addEventListener('charliebot:session-data-load', (event) => {
  sessionDataLoaded = true;
  loadExplainStatuses(event.detail);
});

const GLOBALS = {
  explainSession,
};
Chat.wire(GLOBALS, {});

// The page fetches this module after its document, so the session-data-load event may have fired before the
// listener above existed. Then this module reads the shown session's statuses itself. A document still parsing
// leaves the read to that event. The rounds carry their buttons already: explain-button.js registered them before
// the first render, so this module writes no node of a round.
if (document.readyState !== 'loading' && SESSION_ID) {
  loadExplainStatuses({sessionId: SESSION_ID, isCurrent: () => true});
}

})();
