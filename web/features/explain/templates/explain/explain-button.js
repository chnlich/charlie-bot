// ---------------------------------------------------------------------------
// Explain round button: its markup, its state, and its registration
// ---------------------------------------------------------------------------
// The explain page part includes this file inline, before app.js starts the first render, so each round group the
// page builds carries the button in the same pass. explain.js loads after the document and owns the click, the panel
// and the status load. The state map lives here, because a group built before explain.js loads reads its state from it.

// The lightbulb icon and the pending spinner: the four button states (none /
// pending / ready / error) differ in icon and color class only. The state
// applier swaps the button's inner SVG and never rebuilds the button itself.
const EXPLAIN_BULB_SVG = cbIcon('explain', 14);
const EXPLAIN_SPINNER_SVG = cbIcon('loading', 14, 'animate-spin');
const EXPLAIN_TITLE = 'Explain this round with a chosen model';

// Every button state with the color class and icon it paints. The server and the
// status map can name only these states, so a value outside the table breaches
// the contract and the lookup throws instead of painting a fallback.
const EXPLAIN_STATE_VISUALS = {
  none: {color: 'text-slate-500', icon: EXPLAIN_BULB_SVG},
  pending: {color: 'text-amber-400', icon: EXPLAIN_SPINNER_SVG},
  ready: {color: 'text-amber-400', icon: EXPLAIN_BULB_SVG},
  error: {color: 'text-red-400', icon: EXPLAIN_BULB_SVG},
};

function explainStateVisual(state) {
  if (!Object.hasOwn(EXPLAIN_STATE_VISUALS, state)) {
    throw new Error('unknown explain state: ' + state);
  }
  return EXPLAIN_STATE_VISUALS[state];
}

// The persisted truth of this session's explain entries, as the /explain/status
// summary shape ({upto: {state, backend, generated_at}}). Read at render time by
// renderExplainButton, exactly like the round ratings above — turns the engine
// materializes after the status load still land with their real state.
let activeExplainStatuses = {};

function setActiveExplainStatuses(statuses) {
  activeExplainStatuses = statuses || {};
}

function getExplainStatus(eventIndex) {
  return activeExplainStatuses[String(eventIndex)] || null;
}

function explainButtonState(eventIndex) {
  const status = getExplainStatus(eventIndex);
  return status ? status.state : 'none';
}

// A button whose state is unchanged is not written: a status load repaints every round, and a write to a round's
// button replaces that button's markup and so rewrites the round's node.
function applyExplainButtonVisual(btn, state) {
  if (btn.dataset.explainState === state) return;
  const visual = explainStateVisual(state);
  btn.dataset.explainState = state;
  btn.classList.remove('text-slate-500', 'text-amber-400', 'text-red-400');
  btn.classList.add(visual.color);
  btn.innerHTML = visual.icon;
}

// The button names its round in its own attributes; explain.js's delegated click handler reads them, so the markup
// carries no handler of its own. The round index is not `data-event-index`, which marks a message node for the
// first-screen recorder.
function renderExplainButton(sessionId, eventIndex) {
  const state = explainButtonState(eventIndex);
  const visual = explainStateVisual(state);
  return '<button type="button" data-explain-state="' + state + '"'
    + ' data-session-id="' + Chat.escapeHtmlAttr(sessionId) + '" data-explain-event="' + Number(eventIndex) + '"'
    + ' class="explain-toggle p-0.5 ' + visual.color + '"'
    + ' title="' + EXPLAIN_TITLE + '">'
    + visual.icon
    + '</button>';
}

// Paint every rendered round group's button from the active status map. Groups
// the turn engine materializes later read the map at render time. This covers
// the ones already in the DOM when a status load or WS frame lands.
function applyExplainStatusesToDom(root) {
  root.querySelectorAll('.explain-toggle[data-explain-state]').forEach((btn) => {
    const group = btn.closest('.round-buttons');
    const eventIndex = group && group.dataset.roundEventIndex;
    if (eventIndex != null) applyExplainButtonVisual(btn, explainButtonState(eventIndex));
  });
}

// The explain button sits in every round's button group, after the separator buttons the page registered before
// it and before the round's rating buttons. The page's first render reads this registration.
Chat.registerSeparatorButton(renderExplainButton, applyExplainStatusesToDom);
