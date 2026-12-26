// ---------------------------------------------------------------------------
// The session header's first paint
// ---------------------------------------------------------------------------
// One owner of what the header draws from a session's data: the backend badge and its switch, the usage cell, and,
// through chat/displayed-session.js, the name and the platform slot. The page loads this file and what it reads
// ahead of the header, and session-header-paint.js calls paintPageHeader right after the header's markup. So the header's first
// paint already holds its final rows, and no tab moves under a finger while the rest of the document loads. Every
// later render of a session paints through the same paintSessionHeader.
//
// Two things the header's place depends on live here too: the restored sidebar width, which sets how much room the
// header's rows have, and a tab tapped before the script that opens it has loaded.

// The filter strip's four pills end 294 px from the sidebar's left edge. With
// the strip's 12 px right padding, the sidebar needs 306 px for them. Below
// that width the Archive pill paints over the chat column, so a drag and a
// restored width both stop at 310 px. The New Session row shortens its button
// label to "New" when the row is at most 21rem wide; the button title keeps
// the full action name, and wider rows show "New Session".
const MIN_SIDEBAR_WIDTH = 310;
const MAX_SIDEBAR_WIDTH = 600;

function sidebarWidth(width) {
  return Math.min(Math.max(width, MIN_SIDEBAR_WIDTH), MAX_SIDEBAR_WIDTH);
}

// Puts back the sidebar width the reader dragged to (modals.js stores it).
function restoreSidebarWidth() {
  const saved = Number.parseInt(localStorage.getItem('sidebar-width'), 10);
  if (Number.isFinite(saved)) document.getElementById('sidebar').style.width = sidebarWidth(saved) + 'px';
}

function getDefaultBackendId() {
  return DEFAULT_BACKEND_ID;
}

function getActiveBackendId() {
  return globalThis.ACTIVE_BACKEND_ID || getDefaultBackendId();
}

// Sets the backend id the header and its menu read. A move to another id is a manual switch unless `keepDisplayPool`
// is set: the session's own backend moves with it, and the member and model of the previous pool no longer apply.
// The session view sets the session's backend and the member its turn runs on around its call with the flag set.
function setActiveBackendId(backendId, { keepDisplayPool = false } = {}) {
  const next = backendId || getDefaultBackendId();
  if (!keepDisplayPool && next !== globalThis.ACTIVE_BACKEND_ID) {
    setActiveSessionBackend(next);
    globalThis.ACTIVE_POOL_MEMBER = null;
    globalThis.ACTIVE_NATIVE_MODEL = null;
  }
  globalThis.ACTIVE_BACKEND_ID = next;
}

// What posts a pick of the header's backend switch (sidebar/session-view.js registers it).
let backendSwitcher = null;

function registerBackendSwitcher(post) {
  backendSwitcher = post;
}

// The backend ids the header's menu offers for the open session.
let switchableBackends = [];

function setSwitchableBackends(backendIds) {
  switchableBackends = Array.isArray(backendIds) ? backendIds : [];
}

function rollbackBackendSelect(badge) {
  // Restore the dropdown to the currently-active backend without firing change.
  // `badge` is the '#backend-badge' container; the live <select> is nested inside it.
  const select = badge && badge.querySelector && badge.querySelector('select[data-backend-switch]');
  if (select) select.value = getActiveBackendId();
}

function isKnownBackend(backendId) {
  return isPoolBackend(backendId) || Boolean(typeof BACKEND_OPTIONS !== 'undefined' && BACKEND_OPTIONS[backendId]);
}

// The header's label for the open session: its own backend, with the member its current turn runs on and the model
// its records carry. A session on an id the config holds as neither an option nor a pool carries the
// "(not in config)" mark.
function sessionHeaderLabel() {
  const sessionBackend = getActiveSessionBackend() || getActiveBackendId();
  const label = sessionModelLabel(
    sessionBackend, globalThis.ACTIVE_POOL_MEMBER, globalThis.ACTIVE_NATIVE_MODEL, 'full');
  return isKnownBackend(sessionBackend) ? label : `${label} (not in config)`;
}

// The label a backend id shows in the switch menu. The active entry shows the session's header label; any other
// entry shows its own label, and an id the config holds as neither an option nor a pool shows "<id> (not in config)".
function backendDisplayLabel(backendId) {
  if (backendId === getActiveBackendId()) return sessionHeaderLabel();
  if (!isKnownBackend(backendId)) return `${backendId} (not in config)`;
  return sessionModelLabel(backendId, null, null, 'full');
}

// Runs `repaint` for a select the user is not in; otherwise when the select loses focus, so an open picker, a pick in
// progress and the focus stay as they are.
function repaintWhenBlurred(select, repaint) {
  if (select !== document.activeElement) {
    repaint();
    return;
  }
  select.onblur = () => {
    select.onblur = null;
    repaint();
  };
}

// The switch markup the header last took. The usage poll calls updateActiveBackendBadges every 3 s while the session is
// busy; rewriting an unchanged switch would replace its <select> and drop the focus or the pick the user is making.
// The memo clears when the badge takes its plain label.
let renderedSwitchMarkup = null;
// The config the painted switch was drawn from. A switch the user is in keeps its options through a config change.
let renderedSwitchConfig = null;

// The switch menu's ids by the current config: the listed options then pools, and the session's own entry, which a
// hidden one keeps and an id the config does not hold leads. It mirrors the server's `switchable_backends`
// (detail/bootstrap_payload.rs), whose copy in a stored first screen may predate the config the page holds.
function switchMenuIds(activeId) {
  const listed = new Set(BACKEND_PICKER_ENTRIES.map((entry) => entry.id));
  const ids = [...Object.keys(BACKEND_OPTIONS), ...(BACKEND_POOLS || []).map((pool) => pool.id)]
    .filter((id) => id === activeId || listed.has(id));
  return isKnownBackend(activeId) ? ids : [activeId, ...ids];
}

function updateActiveBackendBadges() {
  const activeBackendId = getActiveBackendId();
  const activeBackendLabel = backendDisplayLabel(activeBackendId);
  globalThis.syncAskAside?.();

  const backendBadge = document.getElementById('backend-badge');
  if (backendBadge) {
    backendBadge.title = activeBackendLabel;
    const painted = backendBadge.querySelector('select[data-backend-switch]');
    if (painted && painted === document.activeElement && renderedSwitchConfig !== globalThis.SHELL_CONFIG) {
      repaintWhenBlurred(painted, updateActiveBackendBadges);
      return;
    }
    // An empty server list offers no switch.
    const menuIds = switchableBackends.length ? switchMenuIds(activeBackendId) : [];
    if (menuIds.length > 1 && SESSION_ID) {
      renderSwitchableBackendBadge(backendBadge, menuIds, activeBackendId);
    } else {
      renderedSwitchMarkup = null;
      backendBadge.textContent = activeBackendLabel;
    }
  }
}

function renderSwitchableBackendBadge(badge, backendIds, activeId) {
  const options = backendIds.map((id) => {
    const label = backendDisplayLabel(id);
    return '<option value="' + id + '"' + (id === activeId ? ' selected' : '') + '>' + label + '</option>';
  }).join('');
  const markup = '<select data-backend-switch class="bg-slate-800 border border-slate-600 rounded text-slate-200 '
    + 'text-xs px-1.5 py-0.5">' + options + '</select>';
  if (markup === renderedSwitchMarkup) return;
  renderedSwitchMarkup = markup;
  renderedSwitchConfig = globalThis.SHELL_CONFIG;
  badge.innerHTML = markup;
  const select = badge.querySelector('select[data-backend-switch]');
  if (select) {
    select.value = activeId;
    select.addEventListener('change', () => {
      if (select.value === activeId) return;
      // The switch is painted before the module that posts a pick has loaded: a pick in that window goes back.
      if (backendSwitcher) backendSwitcher(select.value);
      else select.value = activeId;
    });
    select.addEventListener('click', (e) => e.stopPropagation());
  }
}

function formatTokens(n) {
  return Math.round(n / 1000) + 'k';
}

function formatUsageCostValue(cost) {
  return cost == null ? 'N/A' : '$' + cost.toFixed(2);
}

// The cost cell's tooltip when the cost is a sum, and its label when a native session's reading fell.
const USAGE_COST_TITLE = 'API list-price equivalent for this session\'s own turns; excludes delegated workers';
const USAGE_COST_ERROR_LABEL = 'cost error';
// The usage cell while the page is offline: the reading is not loaded, so the cell says so.
function paintUsageOffline() {
  document.getElementById('usage-indicator').classList.remove('hidden');
  document.getElementById('usage-bar').parentElement.classList.add('hidden');
  document.getElementById('usage-cost').classList.add('hidden');
  const text = document.getElementById('usage-text');
  text.classList.remove('hidden');
  text.innerHTML = offlinePanelMark();
}

function renderUsageFromData(usage) {
  if (pageIsOffline()) {
    paintUsageOffline();
    return;
  }
  const indicator = document.getElementById('usage-indicator');
  if (!usage) { if (indicator) indicator.classList.add('hidden'); return; }

  const contextTokens = usage.context_tokens;
  const contextFull = usage.context_full;
  const contextCompactAt = usage.context_compact_at;
  // The meter needs both numbers. A session whose backend reports only the window, or neither, keeps the text cell
  // and says "unknown" where the number is missing; the meter stays hidden rather than draw a guessed fill.
  const hasContext = contextTokens != null && contextFull != null;
  const costError = usage.total_cost_error || null;
  const showCost = usage.total_cost_usd != null || costError != null;

  // Every session shows its context cell, so a reader sees how full the context is or that the backend does not say.
  if (indicator) indicator.classList.remove('hidden');

  const bar = document.getElementById('usage-bar');
  const compactLine = document.getElementById('usage-compact-line');
  // The meter track is the bar's parent element, so hiding that parent hides
  // the track and its fill together.
  const meter = bar ? bar.parentElement : null;
  if (meter) meter.classList.toggle('hidden', !hasContext);
  if (bar) {
    if (hasContext) {
      const pct = contextFull > 0 ? (contextTokens / contextFull * 100) : 0;
      bar.style.width = Math.min(pct, 100).toFixed(1) + '%';
      let color;
      if (contextCompactAt != null) {
        // Colour relative to the compaction line: below 50% of it blue,
        // 50%–100% yellow, past it red.
        if (contextTokens > contextCompactAt) color = 'bg-red-500';
        else if (contextTokens >= contextCompactAt / 2) color = 'bg-yellow-500';
        else color = 'bg-blue-500';
      } else {
        // No line: fall back to the default thresholds (50% / 80% of full).
        color = pct > 80 ? 'bg-red-500' : pct > 50 ? 'bg-yellow-500' : 'bg-blue-500';
      }
      bar.className = PROGRESS_BAR_FILL_CLASS + ' ' + color;
    } else {
      // No per-request source: hide the bar rather than draw a 0% fill.
      bar.style.width = '0%';
      bar.className = PROGRESS_BAR_FILL_CLASS + ' hidden';
    }
  }
  if (compactLine) {
    if (hasContext && contextCompactAt != null && contextFull > 0) {
      const linePct = Math.min(contextCompactAt / contextFull * 100, 100);
      compactLine.style.left = linePct.toFixed(1) + '%';
      compactLine.title = String(contextCompactAt);
      compactLine.className = 'absolute top-0 h-full w-0.5 bg-white';
    } else {
      compactLine.style.left = '0%';
      compactLine.title = '';
      compactLine.className = 'absolute top-0 h-full w-0.5 bg-white hidden';
    }
  }
  const text = document.getElementById('usage-text');
  if (text) {
    text.classList.remove('hidden');
    text.textContent = (contextTokens != null ? formatTokens(contextTokens) : 'unknown') + ' / '
      + (contextFull != null ? formatTokens(contextFull) : 'unknown');
  }
  const cost = document.getElementById('usage-cost');
  if (cost) {
    cost.classList.toggle('hidden', !showCost);
    if (costError) {
      // The error text stays one hover away; the cell shows only the label.
      cost.textContent = USAGE_COST_ERROR_LABEL;
      cost.title = costError;
    } else {
      cost.textContent = formatUsageCostValue(usage.total_cost_usd);
      cost.title = USAGE_COST_TITLE;
    }
  }
}

// Paints every header value a session's bootstrap holds.
function paintSessionHeader(data) {
  const session = data.session;
  setActiveSessionBackend(session.backend);
  setActiveBackendId(data.active_backend, { keepDisplayPool: true });
  globalThis.ACTIVE_POOL_MEMBER = session.pool_member || null;
  globalThis.ACTIVE_NATIVE_MODEL = session.native_model || null;
  setSwitchableBackends(data.switchable_backends);
  setDisplayedSessionPlatform(session.channel_platform ?? null);
  refreshDisplayedSessionName(session.id, session.name);
  // A package paints its header slot from this session (the listener pill).
  document.dispatchEvent(new CustomEvent('charliebot:session-header-seed', {detail: {session}}));
  updateActiveBackendBadges();
  const evLink = document.getElementById('events-link');
  if (evLink) evLink.href = '/sessions/' + session.id + '/events';
  renderUsageFromData(data.usage || null);
}

// A tab's opener arrives with the script tail, so a tap before that does nothing by itself. The last tab tapped in
// that window is tapped again once the document has parsed. Talk keeps its own early tap (talkTabTap), since its
// tap must unlock the audio inside the gesture.
function keepEarlyTabTaps() {
  let kept = null;
  document.getElementById('tab-buttons').addEventListener('click', (event) => {
    if (document.readyState !== 'loading') return;
    kept = event.target.closest('button.tab-btn') ?? kept;
  });
  document.addEventListener('DOMContentLoaded', () => {
    // A task of its own, after every DOMContentLoaded handler has run. The handlers render the session the tab reads,
    // except a worker session's, which app.js may render later, after its wait for the card module.
    setTimeout(() => { if (kept && kept.id !== 'btn-talk') kept.click(); }, 0);
  });
}

// The first paint of a page that carries its session. A page without a bootstrap (the offline shell, a session that
// failed to load) paints when its open lands.
function paintPageHeader() {
  keepEarlyTabTaps();
  if (SESSION_ID && SESSION_BOOTSTRAP) paintSessionHeader(SESSION_BOOTSTRAP);
}
