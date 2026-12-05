(function() {
  const Sidebar = globalThis.Sidebar;

// ---------------------------------------------------------------------------
// SPA-style session switching
// ---------------------------------------------------------------------------
let switchGeneration = 0;
// Pagination state for tail-loaded sessions
let sessionHasMore = false;
let sessionOlderBeforeCursor = Infinity;
let sessionLoadingMore = false;
let suppressScrollLoad = false;
let triggerZoneFillCount = 0;
let lazySessionDataTimer = null;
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

let switchableBackends = [];

function setSwitchableBackends(backendIds) {
  switchableBackends = Array.isArray(backendIds) ? backendIds : [];
}

// POST to switch this session's backend, then sync the header. On failure the
// server's `detail` is surfaced and the control reverts to the active value.
async function switchBackend(backendId) {
  if (!SESSION_ID || !backendId) return;
  const previousBadge = document.getElementById('backend-badge');
  try {
    const res = await fetch('/api/sessions/' + SESSION_ID + '/backend', {
      method: 'POST',
      headers: JSON_HEADERS,
      body: JSON.stringify({ backend: backendId }),
    });
    if (res.ok) {
      const data = await res.json();
      setActiveBackendId(data.backend);
      updateActiveBackendBadges();
    } else {
      let detail = '';
      try {
        const body = await res.json();
        detail = body.detail || '';
      } catch (_err) { detail = ''; }
      rollbackBackendSelect(previousBadge);
      if (detail) showToast(detail, true);
      console.error('switchBackend failed:', res.status, detail || res.statusText);
    }
  } catch (err) {
    rollbackBackendSelect(previousBadge);
    showToast('Backend switch failed: network error. Please try again.', true);
    console.error('switchBackend failed:', err);
  }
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

function updateActiveBackendBadges() {
  const activeBackendId = getActiveBackendId();
  const activeBackendLabel = backendDisplayLabel(activeBackendId);

  const backendBadge = document.getElementById('backend-badge');
  if (backendBadge) {
    backendBadge.title = activeBackendLabel;
    if (switchableBackends.length > 1 && SESSION_ID) {
      renderSwitchableBackendBadge(backendBadge, switchableBackends, activeBackendId);
    } else {
      backendBadge.textContent = activeBackendLabel;
    }
  }
}

function renderSwitchableBackendBadge(badge, backendIds, activeId) {
  const options = backendIds.map((id) => {
    const label = backendDisplayLabel(id);
    return '<option value="' + id + '"' + (id === activeId ? ' selected' : '') + '>' + label + '</option>';
  }).join('');
  badge.innerHTML = '<select data-backend-switch class="bg-slate-800 border border-slate-600 rounded text-slate-200 text-xs px-1.5 py-0.5">' + options + '</select>';
  const select = badge.querySelector('select[data-backend-switch]');
  if (select) {
    select.value = activeId;
    select.addEventListener('change', () => {
      if (select.value !== activeId) switchBackend(select.value);
    });
    select.addEventListener('click', (e) => e.stopPropagation());
  }
}

function scheduleIdleTask(fn) {
  if (typeof requestIdleCallback === 'function') {
    return requestIdleCallback(fn, {timeout: 1500});
  }
  return setTimeout(fn, 0);
}

function resetLazySessionData() {
  if (lazySessionDataTimer) {
    if (typeof cancelIdleCallback === 'function') cancelIdleCallback(lazySessionDataTimer);
    else clearTimeout(lazySessionDataTimer);
    lazySessionDataTimer = null;
  }
}

function disposeActiveTurnEngine() {
  const container = document.getElementById('messages');
  const engine = Chat.activeTurnEngineFor(container);
  if (engine) engine.dispose();
}

// Runs on every path that leaves the active session view: the per-session
// pollers and turn engine must be down before the next view reuses the
// composer state cleared here. A package that holds per-view composer state
// drops it on the charliebot:session-view-teardown page event.
function teardownActiveSessionView() {
  stopActiveSessionViewPolling();
  stopTranscriptPolling();
  resetLazySessionData();
  dropCatchUp();
  disposeActiveTurnEngine();
  document.dispatchEvent(new CustomEvent('charliebot:session-view-teardown'));
  uploadedFiles = [];
  renderFileChips();
}

function scheduleLazySessionDataLoad() {
  if (!SESSION_ID || lazySessionDataTimer) return;
  lazySessionDataTimer = scheduleIdleTask(() => {
    lazySessionDataTimer = null;
    pollActiveSessionView({force: true});
    // A package that loads per-session data once per session load or switch
    // listens for this event. detail.isCurrent() tells, when its response lands,
    // whether the same session and switch generation still own the view.
    const sessionId = SESSION_ID;
    const generation = switchGeneration;
    document.dispatchEvent(new CustomEvent('charliebot:session-data-load', {detail: {
      sessionId,
      isCurrent: () => generation === switchGeneration && sessionId === SESSION_ID,
    }}));
  });
}

// ---------------------------------------------------------------------------
// Worker transcript mode (the live record in the main chat column)
// ---------------------------------------------------------------------------
// A task-tree worker node's messages are its Runs' transcript. They render
// through the main chat column and stay live through the transcript poll (the
// server's memoized projection answers an unchanged read with one stat pass).
// The poll carries thinking_since (the header timer), the signallable run (the
// stop control), and the streaming draft, so a worker page needs no other live
// channel.
const TRANSCRIPT_POLL_MS = 2000;
let transcriptMode = null;       // {sessionId} while the view shows one
let transcriptRevision = '';
let transcriptMessageCount = 0;
let transcriptInflight = false;
let transcriptActiveRunId = null;

function setWorkerTranscriptMode(mode) {
  transcriptMode = mode;         // {sessionId} for a worker node
  transcriptRevision = '';
  transcriptMessageCount = 0;
  transcriptActiveRunId = null;
  if (mode) startTranscriptPolling();
}

// usage.js (loaded first) paints the streaming node through this registration:
// a worker transcript's draft paints tool rows instead of parsed text.
Chat.setStreamDraftModeSupplier(transcriptTarget);

function setInputAreaVisible(visible) {
  const area = document.getElementById('input-area');
  if (area) area.classList.toggle('hidden', !visible);
}

function startTranscriptPolling() {
  if (!pageTimerRegistered('transcript-poll')) {
    startPageTimer('transcript-poll', pollTranscript, TRANSCRIPT_POLL_MS);
  }
}

function stopTranscriptPolling() {
  stopPageTimer('transcript-poll');
  transcriptMode = null;
  transcriptRevision = '';
  transcriptMessageCount = 0;
  transcriptActiveRunId = null;
}

function transcriptTarget() {
  return transcriptMode;
}

async function pollTranscript(opts) {
  const target = transcriptTarget();
  if (!target || transcriptInflight) return;
  if (SESSION_ID !== target.sessionId) return;
  if (!(opts && opts.force) && document.hidden) return;
  transcriptInflight = true;
  try {
    const params = new URLSearchParams({
      after: String(transcriptMessageCount),
      revision: transcriptRevision,
    });
    const res = await fetch('/api/sessions/' + target.sessionId + '/transcript?' + params.toString(),
        {signal: viewRequestSignal()});
    if (!res.ok) throw new Error(res.status);
    const data = await res.json();
    if (SESSION_ID !== target.sessionId) return;
    applyTranscriptUpdate(data);
  } catch (err) {
    console.error('Transcript poll failed:', err);
  } finally {
    transcriptInflight = false;
  }
}

function applyTranscriptUpdate(data) {
  Chat.applyWorkerSummary(data.summary);
  const container = document.getElementById('messages');
  if (container) {
    if (data.reset) {
      // A reset re-renders the whole transcript (the committed prefix is no
      // longer current — a Run header's state moved, or the delivery close
      // landed). The full committed history is now on screen, so the chat
      // tail's scroll-up pagination stands down. The reader's place survives
      // the repaint: pinned readers stay at the bottom, one reading history
      // keeps their message at the same viewport offset.
      const engine = Chat.activeTurnEngineFor(container);
      // The follow decision is the engine's shouldFollow(): a fitting reply
      // opened at the bottom is not pinned. Its deferred follow must survive
      // the reset remount the same way the pin does.
      const wasPinned = engine ? engine.shouldFollow() : shouldAutoScroll(container);
      const reading = engine
        ? engine.captureReadingAnchor()
        : captureReadingPosition(container);
      sessionHasMore = false;
      sessionOlderBeforeCursor = Infinity;
      sessionLoadingMore = false;
      if (engine) {
        // No older page remains, so the sentinel leaves the page. A reset
        // invalidates the engine's whole projection; remount on the new
        // messages instead of repainting under a live engine.
        engine.holdWorkerSentinel(null);
        Chat.TurnEngine.mountIfAvailable(
            container, data.messages || [], SESSION_ID,
            {pinned: wasPinned, readingAnchor: wasPinned ? null : reading, view: engine.view});
      } else {
        renderMessagesIntoContainer(container, data.messages || [], SESSION_ID);
        if (wasPinned) {
          container.scrollTop = container.scrollHeight;
        } else {
          // A reader in history keeps their message's viewport offset; when
          // the reset removed that message the browser's own post-render
          // position is the closest surviving state.
          restoreReadingPosition(container, reading);
        }
      }
    } else if ((data.messages || []).length) {
      for (const msg of data.messages) appendMessageObject(msg);
    }
  }
  transcriptMessageCount = data.total != null ? data.total
    : transcriptMessageCount + (data.messages ? data.messages.length : 0);
  transcriptRevision = data.revision || transcriptRevision;
  transcriptActiveRunId = data.active_run_id || null;
  if (data.pending_draft && (data.pending_draft.content || data.pending_draft.thinking
      || (data.pending_draft.tools || []).length)) {
    if (typeof seedStreamDraft === 'function') seedStreamDraft(data.pending_draft);
    showStreaming(data.pending_draft);
  } else {
    hideStreaming();
  }
  if (typeof data.thinking_since !== 'undefined') {
    const since = data.thinking_since;
    if (since && !THINKING_SINCE) {
      THINKING_SINCE = since;
      startThinking({keepSendEnabled: true});
    } else if (!since && THINKING_SINCE) {
      THINKING_SINCE = null;
      stopThinking({preserveSessionIndicator: true});
    } else if (since) {
      THINKING_SINCE = since;
    }
  }
}

// The stop control on a worker node stops the active Run through its own
// cancel route; the chat stop button (cancelMaster) dispatches here.
async function cancelTranscriptTarget() {
  const target = transcriptTarget();
  if (!target) return false;
  if (!transcriptActiveRunId) return true;  // nothing signallable: the state will clear on its own
  const url = '/api/sessions/' + target.sessionId + '/runs/' + transcriptActiveRunId + '/cancel';
  try {
    const res = await fetch(url, {
      method: 'POST',
      headers: JSON_HEADERS,
      body: JSON.stringify({request_id: 'ui-stop-' + Date.now()}),
    });
    if (res.ok) return true;
    let detail = '';
    try { detail = (await res.json()).detail || ''; } catch (_err) { detail = ''; }
    showToast('Stop failed: ' + (detail || ('HTTP ' + res.status)), true);
    console.error('Stop run failed:', res.status, detail);
  } catch (err) {
    showToast('Stop failed: network error.', true);
    console.error('Stop run failed:', err);
  }
  return true;
}

// ---------------------------------------------------------------------------
// Active session view poll
// ---------------------------------------------------------------------------
let activeSessionViewPollInflight = false;
const ACTIVE_SESSION_VIEW_POLL_MS = 3000;

function stopActiveSessionViewPolling() {
  stopPageTimer('active-session-view');
}

function ensureActiveSessionViewPolling() {
  if (!SESSION_ID || (!masterThinking && !THINKING_SINCE)) {
    stopActiveSessionViewPolling();
    return;
  }
  if (pageTimerRegistered('active-session-view')) return;
  startPageTimer('active-session-view', pollActiveSessionView, ACTIVE_SESSION_VIEW_POLL_MS);
}

async function pollActiveSessionView(opts) {
  const force = opts && opts.force;
  const idle = !force && !masterThinking && !THINKING_SINCE;
  if (pageIsOffline() || activeSessionViewPollInflight || !SESSION_ID || idle) return;

  const pollSessionId = SESSION_ID;
  activeSessionViewPollInflight = true;
  try {
    const res = await fetch('/api/sessions/' + pollSessionId + '/usage', {signal: viewRequestSignal()});
    if (!res.ok) throw new Error(res.status);
    const data = await res.json();
    if (pollSessionId !== SESSION_ID) return;

    THINKING_SINCE = data.session.thinking_since || null;
    setActiveSessionBackend(data.session.backend);
    setActiveBackendId(data.active_backend, { keepDisplayPool: true });
    globalThis.ACTIVE_POOL_MEMBER = data.session.pool_member || null;
    globalThis.ACTIVE_NATIVE_MODEL = data.session.native_model || null;
    setSwitchableBackends(data.switchable_backends);
    updateActiveBackendBadges();
    globalThis.renderUsageFromData(data.usage);
    // The session record holds the round ratings the server has now. A stored first screen can show older ones; each
    // poll of the open session replaces them and repaints the round buttons already drawn.
    setActiveRoundRatings(data.session.round_ratings || {});
    Chat.repaintRoundButtons(document);

    if (!THINKING_SINCE && masterThinking) {
      globalThis.stopThinking();
    }
  } catch (err) {
    console.error('pollActiveSessionView failed:', err);
  } finally {
    activeSessionViewPollInflight = false;
    globalThis.ensureActiveSessionViewPolling();
  }
}

// ---------------------------------------------------------------------------
// Thinking indicator
// ---------------------------------------------------------------------------
// The thinking indicator owns only the header timer and the session-view poll:
// it never touches the send button. The button's disabled state has one writer
// — the in-flight lock (refreshSendLock in file-upload.js) — so a master run
// leaves typing available no matter how long it runs. The keepSendEnabled
// option stays in the call convention every start site passes; nothing reads
// it any more.
function startThinking(opts) {
  masterThinking = true;
  thinkingStart = thinkingStart || Date.now();
  document.getElementById('thinking').classList.remove('hidden');
  updateThinkingTime();
  startPageTimer('thinking-tick', updateThinkingTime, 1000);
  globalThis.ensureActiveSessionViewPolling();
}

// Resumes the indicator when a page load or SPA switch lands while the master
// is mid-thought. THINKING_SINCE is the server-stamped start that the session
// view and status polls refresh. The send button stays with the in-flight
// lock, so typing remains available while the run is still processing.
function resumeThinkingIfMidThought() {
  if (THINKING_SINCE) {
    thinkingStart = new Date(THINKING_SINCE).getTime();
    startThinking({keepSendEnabled: true});
  }
}

function stopThinking(opts) {
  masterThinking = false;
  document.getElementById('thinking').classList.add('hidden');
  stopPageTimer('thinking-tick');
  thinkingStart = null;
  // No button write here: master_done or assistant_error can land inside an
  // upload or input-work window, and re-enabling would punch through the in-flight
  // lock. Only refreshSendLock writes the button.
  stopActiveSessionViewPolling();
  if (!switching && !(opts && opts.preserveSessionIndicator)) Sidebar.updateSpinner();
}

function updateThinkingTime() {
  if (!thinkingStart) return;
  const secs = Math.floor((Date.now() - thinkingStart) / 1000);
  document.getElementById('thinking-time').textContent = secs + 's';
}

async function postChatCancel(sessionId) {
  try {
    const res = await fetch(`/api/chat/${sessionId}/cancel`, { method: 'POST' });
    if (res.ok) return;

    let detail = '';
    try {
      const body = await res.json();
      detail = body.detail || body.error || body.message || '';
    } catch (_err) {
      detail = '';
    }

    if (res.status === 404 && detail === 'No active master agent') {
      // Backend already broadcasts a visible assistant_error for this case.
      return;
    }

    const suffix = detail || (`HTTP ${res.status}`);
    showToast(`Cancel failed: ${suffix}`, true);
    console.error('Cancel master failed:', res.status, detail || res.statusText);
  } catch (err) {
    showToast('Cancel failed: network error. Please try again.', true);
    console.error('Cancel master failed:', err);
  }
}

async function cancelMaster() {
  // A worker node's stop button signals the active Run through its own
  // cancel route (session-view.js), not the chat cancel.
  if (typeof transcriptTarget === 'function' && transcriptTarget()) {
    return cancelTranscriptTarget();
  }
  const target = composerTargetSession();
  if (!target.id) return;
  // Stop acts on the session the page displays at press; a switch that has
  // not landed holds it, and a click that moves on drops it with a note.
  return bindComposerAction(target.id, 'interrupt',
      () => postChatCancel(target.id),
      () => showToast('Stop dropped: the view moved on before the session loaded', true));
}

function buildEmptySessionBootstrap(session) {
  const backend = session.backend || getDefaultBackendId();
  return {
    session,
    messages: [],
    pending_draft: null,
    event_count: session.archive_offset || 0,
    oldest_message_ordinal: 0,
    active_backend: backend,
    active_backend_type: BACKEND_TYPES ? (BACKEND_TYPES[backend] || '') : '',
    switchable_backends: [],
    has_more: false,
    older_for_you: [],
  };
}

// ---------------------------------------------------------------------------
// Switch phases + bootstrap cache. Five one-line phase records per switch
// (started/completed/superseded/failed/render_error), plus a short-lived cache
// so a superseded generation's fetched bootstrap serves an immediate re-click
// of the same session.
// ---------------------------------------------------------------------------
const BOOTSTRAP_CACHE_TTL_MS = 60000;
const BOOTSTRAP_CACHE_MAX_ENTRIES = 20;
const bootstrapCache = new Map();

// A cached entry is a screen: {data, stored}, so a re-click paints a copy with its mark as the first paint did.
function cacheBootstrap(sessionId, screen) {
  const now = Date.now();
  for (const [key, entry] of bootstrapCache) {
    if (now - entry.timestamp > BOOTSTRAP_CACHE_TTL_MS) bootstrapCache.delete(key);
  }
  while (bootstrapCache.size >= BOOTSTRAP_CACHE_MAX_ENTRIES) {
    bootstrapCache.delete(bootstrapCache.keys().next().value);
  }
  bootstrapCache.set(sessionId, {screen, timestamp: now});
}

function freshCachedBootstrap(sessionId) {
  const entry = bootstrapCache.get(sessionId);
  if (!entry || Date.now() - entry.timestamp > BOOTSTRAP_CACHE_TTL_MS) return null;
  return entry.screen;
}

// Each phase record goes out as a page event, so a diagnostics package may
// record it. A listener's failure stays inside dispatchEvent and never breaks a switch.
function reportSwitchEvent(phase, fromSessionId, sessionId, generation, extra = {}) {
  const record = {
    phase,
    from_session: fromSessionId,
    to_session: sessionId,
    generation,
    winner_generation: null,
    elapsed_ms: 0,
    error: null,
    client_ts: new Date().toISOString(),
    ...extra,
  };
  document.dispatchEvent(new CustomEvent('charliebot:session-switch-phase', {detail: record}));
}

function switchTargetName(sessionId) {
  const row = document.getElementById('session-' + sessionId);
  const nameEl = row ? row.querySelector('.session-name') : null;
  // The session's full name, not the row's rendered title: a grouped Threads
  // title drops its header's label (sessionRowTitle), and the opening notice
  // and the chat header the click moves name the session's own name. The name
  // span's title holds that full name (renderSessionRowShell).
  return (nameEl && nameEl.title) || sessionId;
}

// The open's one awaited request: the session's first screen. A network failure or a 5xx retries
// the same request on the send path's backoff (chat/input.js): 1 s doubling to a 30 s cap,
// unbounded attempts. A failure retries in place: a full page load would cost 415 KB on the
// measured link. A 4xx fails the open: the server refused the bootstrap.
function waitForBootstrapRetry(delayMs) {
  return new Promise((resolve) => setTimeout(resolve, delayMs));
}

// Resolves {data, stored}: the parsed first screen and whether a stored copy answered it. Resolves null when a
// newer click superseded this open. Throws on the failures no retry can fix. `headers` carries the
// network-only header of a request that must reach the server (last-state.js). A rejected request while the page
// is offline means no copy exists, so the placeholder names that and the usage cell shows the offline mark until the
// request lands.
async function fetchBootstrapWithRetry(sessionId, gen, headers) {
  let retryDelay = PAGE_REQUEST_RETRY_BASE_MS;
  for (;;) {
    let response;
    let data;
    try {
      response = await fetch('/api/sessions/' + sessionId + '/bootstrap', {headers, signal: viewRequestSignal()});
      if (response.ok) data = await response.json();
    } catch (err) {
      // A body cut short mid-transfer rejects with a TypeError, as a failed fetch does, and retries the same
      // way. A body that does not parse is not a transfer fault and throws.
      if (err instanceof SyntaxError) throw err;
      if (gen !== switchGeneration) return null;
      if (pageIsOffline()) {
        showNoLocalCopy();
        paintUsageOffline();
      }
      await waitForBootstrapRetry(retryDelay);
      if (gen !== switchGeneration) return null;
      retryDelay = Math.min(retryDelay * 2, PAGE_REQUEST_RETRY_MAX_MS);
      continue;
    }
    if (data !== undefined) return {data, stored: isStoredResponse(response)};
    if (response.status < 500) throw new Error(String(response.status));
    if (gen !== switchGeneration) return null;
    await waitForBootstrapRetry(retryDelay);
    if (gen !== switchGeneration) return null;
    retryDelay = Math.min(retryDelay * 2, PAGE_REQUEST_RETRY_MAX_MS);
  }
}

// The failed switch leaves its placeholder standing: the row names the failure and the way
// back, another click on the session's sidebar row. A subscribe that failed after the render
// landed finds no placeholder row and gets one over the rendered view.
function failSwitchPlaceholder(sessionId) {
  const container = document.getElementById('messages');
  if (!container) return;
  let row = document.getElementById('switch-placeholder');
  if (!row) {
    row = document.createElement('div');
    row.id = 'switch-placeholder';
    row.className = 'px-4 py-2 flex items-center gap-2 text-sm text-slate-400';
    container.appendChild(row);
  }
  row.textContent = 'Could not open ' + switchTargetName(sessionId) + ' — click the row to retry';
}

// The target session refused the live subscription: the switch's wait ends with the same failure
// notice a bootstrap failure leaves, and the view keeps dropping session frames until a retry or
// a reconnect binds a subscription again.
function sessionSubscribeFailed(request) {
  if (request.from_session) {
    reportSwitchEvent('failed', request.from_session, request.session_id, request.generation, {
      error: 'subscribe_refused',
    });
  }
  failSwitchPlaceholder(request.session_id);
}
registerSubscribeRefusedHandler(sessionSubscribeFailed);

// Click-time immediate feedback: the placeholder row (thinking pulse-dot
// style) replaces the stale session DOM before any network wait. The
// displayed-session module paints the header at the click, and
// renderSessionView repaints both with authoritative data later.
// The streaming element survives the wipe —
// hideStreaming/showStreaming resolve it by id after the render.
function showSwitchPlaceholder(sessionId) {
  const container = document.getElementById('messages');
  if (!container) return;
  const streamEl = document.getElementById('streaming-msg');
  container.innerHTML = '';
  if (streamEl) container.appendChild(streamEl);
  const row = document.createElement('div');
  row.id = 'switch-placeholder';
  row.className = 'px-4 py-2 flex items-center gap-2 text-sm text-slate-400';
  row.innerHTML = cbIcon('dot', 8, 'text-blue-400 animate-pulse-dot');
  const label = document.createElement('span');
  label.textContent = 'Opening ' + switchTargetName(sessionId) + '…';
  row.appendChild(label);
  container.appendChild(row);
}

async function switchSession(sessionId) {
  // Welcome screen — no SPA state to swap, fall back to full load
  if (!SESSION_ID) { location.href = '/?session=' + sessionId; return; }
  // Already on this session
  if (sessionId === SESSION_ID) {
    // The failure notice's "click the row to retry": a subscribe the target refused left the view
    // without a live subscription, and the re-click re-requests it from the cursor the view holds.
    // A switch in flight owns the wait, so this asks the transport rather than guessing.
    if (canRetrySessionSubscription()) requestSessionSubscription(sessionId, eventCursor, null);
    return;
  }
  await openSession(sessionId, SESSION_ID);
}

// A switch in flight holds the status poll: its first-screen request owns the link until the view catches up, and the
// catch-up's own hold (last-state.js) takes over from there.
registerStatusPollHold(() => switching);

// The open path: a switch passes the session it leaves; a boot without an embedded first screen passes null
// (app.js), so the first-screen request leaves at once and the page paints nothing before it. The open
// paints the first screen, then catches up (last-state.js) and posts the session's read only once current.
async function openSession(sessionId, fromSessionId) {
  switching = true;
  cancelOlderPageRetry();
  const gen = ++switchGeneration;
  const switchStartedAt = Date.now();
  const reportSuperseded = () => reportSwitchEvent('superseded', fromSessionId, sessionId, gen, {
    winner_generation: switchGeneration,
    elapsed_ms: Date.now() - switchStartedAt,
  });

  saveDraftNow();

  // Click-time feedback: the displayed session moves now — header name and tab
  // title — and the sidebar highlight follows below. Every click gets them,
  // even one later superseded; only the latest generation renders session
  // content. The move first resolves the composer actions the previous click
  // held, so a held message posts before this click swaps the composer.
  setDisplayedSession(sessionId, switchTargetName(sessionId));

  // The composer moves to the target's draft at once. Typing during the
  // switch window stores into the target's draft, and the landing leaves the
  // composer as the user left it.
  DRAFT_KEY = 'charliebot-draft-' + sessionId;
  const targetDraft = localStorage.getItem(DRAFT_KEY);
  const draftInput = document.getElementById('msg-input');
  if (draftInput) { draftInput.value = targetDraft || ''; autoResize(draftInput); }

  if (masterThinking) stopThinking();
  teardownActiveSessionView();
  document.getElementById('text-modal-overlay')?.setAttribute('style', 'display:none');

  // The wipe below must not page the session it leaves: the pagination state stands down until
  // the target's render re-arms it. The leaving session's in-flight requests and every
  // superseded bootstrap abort here.
  sessionHasMore = false;
  sessionLoadingMore = false;
  abortViewRequests();

  // The socket stays up across the switch: the frames of the session it leaves drop from here
  // until the target's subscription binds.
  holdSessionFrames(sessionId);

  // Reset streaming state; request ids stay pending until their echoes arrive.
  hideStreaming();

  // Click-time feedback: placeholder over the stale DOM, header name and
  // sidebar highlight move now. Every click gets them, even one later
  // superseded; only the latest generation renders session content.
  showSwitchPlaceholder(sessionId);
  updateSidebarHighlight(sessionId);
  reportSwitchEvent('started', fromSessionId, sessionId, gen);

  // A fresh cache hit skips the round-trip; staleness self-heals because
  // event_count below seeds the WebSocket replay cursor.
  let screen = freshCachedBootstrap(sessionId);
  if (!screen) {
    try {
      screen = await fetchBootstrapWithRetry(sessionId, gen, {});
    } catch (err) {
      // A newer click owns the view and its held actions. A superseded switch ends as superseded
      // even when the click's abort is what failed it: a body read cut short throws here.
      if (gen !== switchGeneration) {
        reportSuperseded();
        return;
      }
      console.error('switchSession bootstrap fetch failed:', err);
      reportSwitchEvent('failed', fromSessionId, sessionId, gen, {
        error: String(err?.message || err),
        elapsed_ms: Date.now() - switchStartedAt,
      });
      // A composer action held by this switch can never land: a held message
      // posts to the session it bound before the failure drops the switch.
      abandonHeldComposerActions(sessionId);
      switching = false;
      failSwitchPlaceholder(sessionId);
      // The view is back on the session it started from: its standing subscription serves it again.
      resumeViewSubscription();
      return;
    }
    // A bootstrap retry the newer click cut short resolves null.
    if (screen === null) {
      reportSuperseded();
      return;
    }
  }

  // Discard stale response from rapid clicks
  if (gen !== switchGeneration) {
    // Keep the fetched first screen so an immediate re-click skips the fetch.
    cacheBootstrap(sessionId, screen);
    reportSuperseded();
    return;  // newer switch owns the flag
  }

  // Update globals
  SESSION_ID = sessionId;
  document.dispatchEvent(new CustomEvent('charliebot:active-session-changed'));
  THINKING_SINCE = screen.data.session.thinking_since || null;
  eventCursor = screen.data.event_count;

  // Update URL. A boot's URL already names the session.
  if (fromSessionId) history.pushState({session: sessionId}, '', '/?session=' + sessionId);

  // Render content
  switchTiming = {fromSessionId, sessionId, generation: gen, startedAt: switchStartedAt, firstRowReported: false};
  try {
    globalThis.renderSessionView(screen.data, {stored: screen.stored});
  } catch (err) {
    reportSwitchEvent('render_error', fromSessionId, sessionId, gen, {
      error: String(err?.message || err),
      elapsed_ms: Date.now() - switchStartedAt,
    });
    throw err;
  }

  // The local unread clear and the row dot repaint at the landed render. The server's read POST waits for the catch-up
  // (last-state.js), so a superseded or failed open posts none. The read reports the dot the row showed here.
  const dotShown = ownUnread(sessionId);
  recordUnreadFact(sessionId, false);
  refreshSessionIndicator(sessionId);
  beginCatchUp({
    sessionId,
    storedPosition: screen.data.event_count,
    copyBytes: screen.stored ? jsonBytes(screen.data) : null,
    listPending: screen.stored,
    readDot: dotShown,
  });

  // The open socket takes the target's subscription from the bootstrap's event position: the
  // server answers `subscribed`, replays from the cursor and closes with `catchup_complete`.
  requestSessionSubscription(sessionId, screen.data.event_count, {
    from_session: fromSessionId,
    generation: gen,
  });
  switching = false;
  reportSwitchEvent('completed', fromSessionId, sessionId, gen, {
    elapsed_ms: Date.now() - switchStartedAt,
  });

  // The switch landed: composer actions pressed inside the window run now,
  // against the freshly rendered view.
  runHeldComposerActions(sessionId);

  resumeThinkingIfMidThought();

  pollSessionStatus();
  ensureActiveSessionViewPolling();

  // A package that loads its data once per session listens for this event.
  document.dispatchEvent(new CustomEvent('charliebot:session-switched'));
  scheduleLazySessionDataLoad();
}

// The owner sets a copy aside (last-state.js): its socket replay carries more bytes than the copy's first screen,
// or its position lies past the session's end. The page fetches the first screen from the network, paints it, and
// resumes the socket from its position. The sidebar list refresh the copy started keeps running, so the list state
// carries over, and the mark stays until that refresh lands.
document.addEventListener('charliebot:first-screen-refetch', (event) => refetchFirstScreen(event.detail.open));

async function refetchFirstScreen(open) {
  const gen = switchGeneration;
  let screen;
  try {
    screen = await fetchBootstrapWithRetry(open.sessionId, gen, networkOnlyHeaders());
  } catch (err) {
    // The copy stays on screen with its mark: a page that cannot reach the server shows what it stored.
    console.error('first-screen refetch failed:', err);
    refetchFailed(open);
    return;
  }
  if (screen === null || gen !== switchGeneration || catchUp !== open) return;
  if (screen.stored) throw new Error('a network-only first screen was answered from a copy');
  globalThis.renderSessionView(screen.data);
  eventCursor = screen.data.event_count;
  beginCatchUp({
    sessionId: open.sessionId,
    storedPosition: screen.data.event_count,
    copyBytes: null,
    listPending: open.listPending,
    readDot: open.readDot,
  });
  // The page's one socket moves to the network first screen's position: its replay starts there.
  requestSessionSubscription(open.sessionId, screen.data.event_count, null);
}

// The first For-you row a switch paints. The engine reports it once per mounted view through renderSessionView; the
// switch that mounted the view is the one that timed it. A page load has no switch and reports nothing.
let switchTiming = null;
function reportForYouFirstRow(sessionId) {
  const timing = switchTiming;
  if (!timing || timing.firstRowReported || timing.sessionId !== sessionId) return;
  timing.firstRowReported = true;
  reportSwitchEvent('first_for_you_row', timing.fromSessionId, timing.sessionId, timing.generation, {
    elapsed_ms: Date.now() - timing.startedAt,
  });
}

// The open paths' mount choice in one function: first load, session switch
// and new-session bootstrap all render through renderSessionView. An idle
// master session with a committed reply mounts anchored at that reply's top
// edge, so the reply's opening block is on the first screen. Every other
// open keeps the bottom-pinned default; null means default. THINKING_SINCE
// is the page global every open path sets from its payload before rendering.
function openMountOptions(session, data, messages) {
  if (session.profile === 'worker') return null;
  if (THINKING_SINCE) return null;
  if (data.pending_draft && (data.pending_draft.content || data.pending_draft.thinking)) return null;
  const lastAssistant = messages.filter((msg) => msg.role === 'assistant').pop();
  if (!lastAssistant) return null;
  return {pinned: false, readingAnchor: {kind: 'message', id: lastAssistant.id, offset: 0}};
}

// A worker leaf's closing line in its own chat projection: the close event
// projects to the system message "Task <outcome>: <summary>", and the leaf's
// delivery banner shows that summary.
function renderSessionView(data, {stored = false} = {}) {
  const session = data.session;
  const messages = data.messages || [];
  setActiveSessionBackend(session.backend);
  setActiveBackendId(data.active_backend, { keepDisplayPool: true });
  globalThis.ACTIVE_POOL_MEMBER = session.pool_member || null;
  globalThis.ACTIVE_NATIVE_MODEL = session.native_model || null;
  setSwitchableBackends(data.switchable_backends);
  setActiveRoundRatings(session.round_ratings || {});
  const backendType = data.active_backend_type || (BACKEND_TYPES ? BACKEND_TYPES[data.active_backend] : '') || '';
  updateBackendHeaderControls(backendType);

  // For-you rules and the summary card need this open's session before the
  // engine mounts: the worker's default view and its card depend on it. Only
  // a worker's bootstrap carries worker_summary.
  Chat.ForYou.setSession(session);
  setDisplayedSessionPlatform(session.channel_platform ?? null);
  Chat.mountWorkerSummary(data.worker_summary || null);
  const isWorker = session.profile === 'worker';

  // Store the raw-event cursor from the tail-loaded response.
  sessionHasMore = !!data.has_more;
  sessionOlderBeforeCursor = data.oldest_message_ordinal;
  sessionLoadingMore = false;
  suppressScrollLoad = false;

  // Update header — the displayed-session module owns the header name and the
  // tab title; a render refreshes the name only.
  refreshDisplayedSessionName(session.id, session.name);

  // Update backend badge
  updateActiveBackendBadges();

  // Update events viewer link
  const evLink = document.getElementById('events-link');
  if (evLink) evLink.href = '/sessions/' + session.id + '/events';

  // Update usage
  renderUsageFromData(data.usage || null);

  // Build message HTML — the turn window engine takes over when the DOM
  // supports it; every session switch tears the previous engine down with it.
  const container = document.getElementById('messages');
  if (!container) return;
  // The For you view opens at the bottom, where its newest message is: the
  // reply an idle open anchors on is one For you does not show. The engine
  // mounts the session's message view; the apply call then sets the Status
  // selection the session remembers on top of it.
  const view = Chat.ForYou.viewFor(session);
  const mountOptions = view === Chat.ForYou.FOR_YOU ? null : openMountOptions(session, data, messages);
  const turnEngine = globalThis.Chat && Chat.TurnEngine
    ? Chat.TurnEngine.mountIfAvailable(container, messages, session.id, Object.assign({
        view,
        forYouHead: data.older_for_you,
        onForYouFirstRow: () => reportForYouFirstRow(session.id),
        // A stored copy (switchSession) builds its first window before the paint, so the catch-up that follows
        // replaces no node of the paint (turn-engine.js materialize).
        useSyncFirstWindow: stored,
      }, mountOptions))
    : null;
  if (!turnEngine) renderMessagesIntoContainer(container, messages, session.id);
  Chat.ForYou.applySessionChatView(session, turnEngine ? view : Chat.ForYou.EVERYTHING, turnEngine);

  if (sessionHasMore) {
    // The mount's own projection may have started the first page already.
    const sentinel = ensureSentinel(container, sessionLoadingMore ? 'loading' : 'idle');
    // A worker page's engine keeps its sentinel off the For-you list.
    if (turnEngine && isWorker) turnEngine.holdWorkerSentinel(sentinel);
  }

  // A worker node renders its Run transcript through the main chat column
  // (this file's transcript poll keeps it live) and takes no message input.
  // Set the transcript mode before the streaming paint: the draft's paint
  // renders worker tool rows when the mode is on.
  setWorkerTranscriptMode(isWorker ? {sessionId: session.id} : null);
  setInputAreaVisible(!isWorker);

  // The loaded history now exists beside the composer: the moment the page's per-session state
  // reconciles (chat/input.js puts a session's pending sends back into the composer here). The usage strip paints
  // the snapshot the first screen carries at the same moment (features/usage/static/ext_usage.js).
  document.dispatchEvent(new CustomEvent('charliebot:session-rendered',
      {detail: {sessionId: session.id, messages, extUsage: data.ext_usage}}));

  // Initialize streaming preview from pending draft (in-progress assistant
  // response carried over from a tail-loaded session). The draft's tool rows
  // seed the accumulation in every mode: they are the base the socket's
  // suffix frames build on, and the catch-up of a page whose cursor is at the
  // log end sends nothing to complete them. A worker transcript streams tool
  // activity only, so a draft carrying buffered tools shows even without
  // text — the paint renders those rows. A manager's preview paints no rows,
  // so it stays hidden until the draft has text.
  if (data.pending_draft && (data.pending_draft.content || data.pending_draft.thinking
      || (data.pending_draft.tools || []).length)) {
    if (typeof seedStreamDraft === 'function') seedStreamDraft(data.pending_draft);
    if (data.pending_draft.content || data.pending_draft.thinking || isWorker) showStreaming(data.pending_draft);
  } else {
    hideStreaming();
  }

  // Scroll to bottom — the engine positions itself at mount (bottom pin, or
  // reading anchor); only the legacy render still needs this write.
  if (!turnEngine) container.scrollTop = container.scrollHeight;

  // The pending-triggers tray opens for this session (a worker session's
  // hidden input area does not hide it). The tray owns its endpoint fetch;
  // the status poll drives refetches.
  globalThis.renderPendingTriggersTray(session.id, data.pending_triggers);

  // The status panel opens for this session: a manager session's status, its history's
  // web_status messages, and the descendant rows from one GET.
  globalThis.openSessionStatusPanel(session, messages);

  // Restore whichever tab was active before the session switch
  switchTab(tabAfterSessionSwitch());

  // A tail page shorter than the viewport leaves the container unscrollable, so
  // no scroll event ever fires and the idle sentinel would wait forever: run the
  // fill check. The turn engine runs it after each of its projections too, which
  // covers a container that is hidden now and shown later.
  fillIfShort(container, false);
}

// ---------------------------------------------------------------------------
// Scroll-to-top pagination (loads older messages)
// ---------------------------------------------------------------------------
function ensureSentinel(container, state) {
  let sentinel = document.getElementById('load-more-sentinel');
  if (!sentinel) {
    sentinel = document.createElement('div');
    sentinel.id = 'load-more-sentinel';
    // The hint sits on the message list's slate-900, where slate-500 holds 3.75:1, under the 4.5:1 floor for
    // 12 px text. slate-400 holds about 7:1 and stays quieter than the messages above it.
    sentinel.className = 'flex justify-center py-3 text-xs text-slate-400';
    container.prepend(sentinel);
  }
  sentinel.setAttribute('data-state', state);
  // Only the retry icon names itself; the text states carry no extra accessible name or tooltip. The element outlives
  // the failed state, so a landed page clears the name the failed state gave it.
  if (state !== 'failed') {
    sentinel.removeAttribute('aria-label');
    sentinel.removeAttribute('title');
  }
  if (state === 'idle') {
    sentinel.innerHTML = 'Scroll up for older messages';
    sentinel.style.cursor = 'default';
    sentinel.onclick = null;
  } else if (state === 'loading') {
    sentinel.innerHTML = 'Loading older messages&hellip;';
    sentinel.style.cursor = 'default';
    sentinel.onclick = null;
  } else if (state === 'failed') {
    sentinel.innerHTML = cbIcon('retry', 14);
    sentinel.setAttribute('aria-label', 'Retry loading older messages');
    sentinel.title = 'Retry loading older messages';
    sentinel.style.cursor = 'pointer';
    sentinel.onclick = () => loadOlderIfNeeded(container);
  }
  return sentinel;
}

function initScrollPagination() {
  const container = document.getElementById('messages');
  if (!container) return;
  let debounceTimer = null;
  container.addEventListener('scroll', () => {
    if (suppressScrollLoad) {
      suppressScrollLoad = false;
      if (debounceTimer) clearTimeout(debounceTimer);
      return;
    }
    if (debounceTimer) clearTimeout(debounceTimer);
    debounceTimer = setTimeout(() => loadOlderIfNeeded(container), 150);
  });
}

// The fill rule. Load the next older page when all of these hold. Older history
// remains, no page is in flight, the list is visible (clientHeight > 0), and its
// content is no taller than its viewport plus 80px. Such a list cannot scroll,
// so no scroll event will ever ask for the page. The sizes tell it, not
// scrollTop: a freshly mounted engine has not written its bottom pin yet.
// The turn engine calls this after every projection, so the two flags are read
// before any layout size. Returns the load's promise, or null when the rule
// does not hold.
function fillIfShort(container, isContinuation) {
  if (!sessionHasMore || sessionLoadingMore) return null;
  const viewport = container.clientHeight;
  if (viewport === 0 || container.scrollHeight > viewport + 80) return null;
  return loadOlderIfNeeded(container, isContinuation);
}

Chat.registerProjectionCheck((container) => { fillIfShort(container, false); });

// The older-page retry. A failed older page keeps its cursor and its place: a network failure, a timeout or a 5xx
// retries the same request on the page-request backoff, and at once when the browser comes back online. A 4xx is the
// server's refusal, so only the reader's click retries it. Starting a load clears the pending timer, so one request is
// in flight at a time.
let olderPageRetryTimer = null;
let olderPageRetryDelayMs = PAGE_REQUEST_RETRY_BASE_MS;
let olderPageRetryOnline = null;
const OLDER_PAGE_IDLE_TIMEOUT_MS = 10000;

// Read the response stream with a no-progress timeout. A fresh 10-second window starts after headers and after every
// non-empty chunk, so a slow body that keeps delivering bytes is allowed to finish.
async function readOlderPageJson(response, abortCtrl) {
  const reader = response.body.getReader();
  const chunks = [];
  let idleTimeout = setTimeout(() => abortCtrl.abort(), OLDER_PAGE_IDLE_TIMEOUT_MS);
  try {
    while (true) {
      const {done, value} = await reader.read();
      if (done) break;
      chunks.push(value);
      if (value.byteLength > 0) {
        clearTimeout(idleTimeout);
        idleTimeout = setTimeout(() => abortCtrl.abort(), OLDER_PAGE_IDLE_TIMEOUT_MS);
      }
    }
  } finally {
    clearTimeout(idleTimeout);
  }

  const byteLength = chunks.reduce((total, chunk) => total + chunk.byteLength, 0);
  const body = new Uint8Array(byteLength);
  let offset = 0;
  for (const chunk of chunks) {
    body.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return JSON.parse(new TextDecoder().decode(body));
}

// Clears the pending timer and the online listener. The backoff keeps its progress.
function stopOlderPageRetry() {
  if (olderPageRetryTimer !== null) clearTimeout(olderPageRetryTimer);
  olderPageRetryTimer = null;
  if (olderPageRetryOnline !== null) window.removeEventListener('online', olderPageRetryOnline);
  olderPageRetryOnline = null;
}

// A switch cancels the retry and starts the backoff over.
function cancelOlderPageRetry() {
  stopOlderPageRetry();
  olderPageRetryDelayMs = PAGE_REQUEST_RETRY_BASE_MS;
}

function scheduleOlderPageRetry(container) {
  if (navigator.onLine === false) {
    olderPageRetryOnline = () => {
      stopOlderPageRetry();
      loadOlderIfNeeded(container);
    };
    window.addEventListener('online', olderPageRetryOnline);
    return;
  }
  const delayMs = olderPageRetryDelayMs;
  olderPageRetryDelayMs = Math.min(delayMs * 2, PAGE_REQUEST_RETRY_MAX_MS);
  // The timer runs the same viewport check as a scroll: a reader away from the top waits for the scroll to bring them.
  olderPageRetryTimer = setTimeout(() => {
    olderPageRetryTimer = null;
    loadOlderIfNeeded(container);
  }, delayMs);
}

// `isContinuation` marks a call that continues a chain. Any other call (a user
// gesture, a click on the failed sentinel, a fresh fill) starts a burst and
// resets the trigger-zone counter.
async function loadOlderIfNeeded(container, isContinuation) {
  if (!isContinuation) triggerZoneFillCount = 0;
  const engine = Chat.activeTurnEngineFor(container);
  if (engine && engine.view === 'foryou' && Chat.ForYou.isWorker()) return;
  if (!sessionHasMore || sessionLoadingMore) return;
  // Trigger when within 80px of the top
  if (container.scrollTop > 80) return;
  // An unusable cursor can never produce a page. Surface it: a silent return looks
  // the same as a sentinel that does nothing.
  if (!Number.isFinite(sessionOlderBeforeCursor)) {
    console.error('loadOlderMessages: unusable pagination cursor', sessionOlderBeforeCursor);
    ensureSentinel(container, 'failed');
    return;
  }

  // In-flight token: the landing paths below apply only while this session
  // and switch generation still own the view.
  const flight = {sessionId: SESSION_ID, generation: switchGeneration};
  stopOlderPageRetry();
  sessionLoadingMore = flight;
  ensureSentinel(container, 'loading');
  const url = '/api/sessions/' + SESSION_ID + '/events?before=' + sessionOlderBeforeCursor + '&limit=40';
  const abortCtrl = new AbortController();
  const timeout = setTimeout(() => abortCtrl.abort(), OLDER_PAGE_IDLE_TIMEOUT_MS);
  let pageLanded = false;
  let retryable = false;
  const stale = () => flight.generation !== switchGeneration || flight.sessionId !== SESSION_ID;
  try {
    // The page's own timeout and the switch's view abort both cancel the flight.
    let res;
    try {
      res = await fetch(url, {signal: AbortSignal.any([abortCtrl.signal, viewRequestSignal()])});
    } catch (err) {
      // A network failure or the page's timeout: the same cursor retries.
      retryable = true;
      throw err;
    }
    clearTimeout(timeout);
    if (!res.ok) {
      retryable = res.status >= 500;
      throw new Error(res.status);
    }
    let data;
    try {
      data = await readOlderPageJson(res, abortCtrl);
    } catch (err) {
      // The connection dropping while the body reads is a network failure: the same cursor retries. A body that is not
      // JSON is the server's fault, so it stays a failure.
      retryable = !(err instanceof SyntaxError);
      throw err;
    }
    if (!Number.isFinite(data.next_before)) throw new Error('events page missing next_before');

    // A session switch superseded this flight: drop the page before any state
    // or DOM write (including the auto-continue chain below).
    if (stale()) return;

    sessionHasMore = !!data.has_more;

    const prevBeforeCursor = sessionOlderBeforeCursor;
    sessionOlderBeforeCursor = data.next_before;

    // If server says has_more but we made no progress, stop to avoid infinite loop
    if (sessionHasMore && sessionOlderBeforeCursor === prevBeforeCursor) {
      sessionHasMore = false;
    }

    const sentinel = document.getElementById('load-more-sentinel');

    if (engine) {
      // Incremental per-page ingestion: store prepend + boundary-span
      // derivation + height-estimate scroll adjustment, all engine-side. Keep
      // the pagination sentinel in place so its fixed top height cancels out
      // of the engine's scroll-anchor delta.
      const shift = engine.prependMessages(data.messages);
      if (!sessionHasMore && sentinel) {
        const heightBeforeSentinelRemoval = container.scrollHeight;
        sentinel.remove();
        if (Chat.ForYou.isWorker()) engine.holdWorkerSentinel(null);
        const removedHeight = heightBeforeSentinelRemoval - container.scrollHeight;
        if (removedHeight) {
          engine.writeScrollTop(Math.max(0, container.scrollTop - removedHeight));
        }
      }
      // A page that merges entirely into the leading pending segment shifts
      // nothing. A viewport parked at scrollTop 0 then stays there, where no
      // scroll event can ever fire and pagination stalls. Lift by 1px so the
      // next wheel gesture always produces a scroll event.
      if (shift === 0 && sessionHasMore && container.scrollTop <= 0) {
        engine.writeScrollTop(1);
      }
    } else {
      // The legacy path builds at container top, so remove the sentinel while
      // inserting the detached message nodes.
      const prevHeight = container.scrollHeight;
      if (sentinel) sentinel.remove();

      // Build and prepend message elements that are not already present. Page
      // boundaries can re-emit a message whose aggregator id is already shown.
      const newMessages = data.messages.filter(msg => !isRenderedMessage(msg));
      const tempDiv = renderMessagesToDetachedContainer(newMessages, SESSION_ID);

      // Insert at top (sentinel was removed; recreate below if needed)
      while (tempDiv.lastChild) {
        container.prepend(tempDiv.lastChild);
      }

      applyTurnOutline(container);

      // Preserve scroll position — suppress the scroll event this dispatches
      suppressScrollLoad = true;
      container.scrollTop = container.scrollHeight - prevHeight;
      // Same 1px lift as the engine path: a page that only merged into the
      // leading segment restored scrollTop to <= 0, where no scroll event can
      // ever fire. Lift by 1px so the next wheel gesture keeps pagination alive.
      if (sessionHasMore && container.scrollTop <= 0) {
        container.scrollTop = 1;
      }
      setTimeout(() => { suppressScrollLoad = false; }, 0);
    }

    // Recreate sentinel if more pages remain
    if (sessionHasMore) {
      ensureSentinel(container, 'idle');
    } else if (!engine && sentinel) {
      sentinel.remove();
    }
    pageLanded = true;
    olderPageRetryDelayMs = PAGE_REQUEST_RETRY_BASE_MS;
  } catch (err) {
    clearTimeout(timeout);
    // Stale flight: the new session's view owns the sentinel — do not paint
    // this session's failure onto it.
    if (stale()) return;
    console.error('loadOlderMessages failed:', err);
    // Failure must NOT clear sessionHasMore — only a server has_more:false
    // or the no-progress guard may do that. Switch sentinel to failed state
    // so the user can retry the same cursor.
    if (sessionHasMore) {
      ensureSentinel(container, 'failed');
      if (retryable) scheduleOlderPageRetry(container);
    }
  } finally {
    if (sessionLoadingMore === flight) sessionLoadingMore = false;
  }

  // Auto-continue: only after a page actually lands. A failed page ends the
  // chain: the failed sentinel offers a retry by click, and the engine's next
  // projection of a short list asks the fill check again. Two cases:
  // - fill: the list is visible but too short to scroll, so no scroll event will
  //   ever fire; the fill check loads the next page. No count bounds this chain:
  //   each page moves the cursor strictly back, so it ends when the server
  //   reports has_more false or the cursor stops moving.
  // - trigger zone: the list scrolls but the viewport is still parked within
  //   80px of the top — e.g. pages that merged into the leading pending segment
  //   never moved the position; keep fetching until the position leaves the zone
  //   (at most 30 consecutive). A hidden list takes neither case.
  if (pageLanded && sessionHasMore) {
    const fill = fillIfShort(container, true);
    if (fill) {
      await fill;
    } else if (container.clientHeight > 0 && container.scrollTop <= 80) {
      if (triggerZoneFillCount < 30) {
        triggerZoneFillCount++;
        await loadOlderIfNeeded(container, true);
      }
    }
  }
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

// ---------------------------------------------------------------------------
// Session management
// ---------------------------------------------------------------------------
// Both creation entry points (the New Session button and a row's hover "+")
// send the task creation body. It carries a client request key, the parent id
// (null for a root), always the manager profile, and an empty goal. A replay
// under the same parent returns the same node. The server names the node from
// its session counter, as it names a session.
function newTaskRequestId() {
  if (globalThis.crypto && typeof crypto.randomUUID === 'function') return crypto.randomUUID();
  return 'ui-' + Date.now().toString(36) + '-' + Math.random().toString(36).slice(2, 10);
}

function taskCreateBody(taskParentId, backend, group) {
  return {
    request_id: newTaskRequestId(),
    task_parent_id: taskParentId,
    profile: 'manager',
    task: {goal: ''},
    backend,
    // JSON.stringify drops an undefined value: a create without a group sends
    // the exact body it always has.
    group,
  };
}

async function createSession() {
  await createTaskNode(null);
}

async function createChildSession(parentId) {
  await createTaskNode(parentId);
}

// One-click create from a named group's header: the new session is born into
// that group (the server writes group at creation time) and opens like New
// Session does.
async function createSessionInGroup(group) {
  await createTaskNode(null, group);
}

// The one create-session POST both entry points make. A scheduled task's born-
// bound node and a plain task node carry the same body and headers, so the
// request shape is stated once here. Returns the created session's payload.
async function createSessionNode(taskParentId, group) {
  const backendSel = document.getElementById('new-session-backend');
  const backend = backendSel ? backendSel.value : undefined;
  const res = await fetch('/api/sessions/', {
    method: 'POST',
    headers: JSON_HEADERS,
    body: JSON.stringify(taskCreateBody(taskParentId, backend, group)),
  });
  if (!res.ok) throw new Error(await refusalDetail(res, 'Create session failed'));
  return res.json();
}

async function createTaskNode(taskParentId, group) {
  try {
    const data = await createSessionNode(taskParentId, group);
    // The new session must be visible when the list repaints: open its group.
    if (group && typeof Sidebar.expandSessionGroup === 'function') Sidebar.expandSessionGroup(group);
    // The new child must be visible when the list repaints: open its parent.
    if (taskParentId && typeof Sidebar.expandTreeNode === 'function') Sidebar.expandTreeNode(taskParentId);
    if (!SESSION_ID) {
      location.href = '/?session=' + data.id;
      return;
    }

    switching = true;
    ++switchGeneration;
    saveDraftNow();
    // The new session becomes the displayed one at creation time. The
    // composer moves to its (empty) draft now, so the landing leaves the
    // composer as the user left it.
    setDisplayedSession(data.id, data.name);
    DRAFT_KEY = 'charliebot-draft-' + data.id;
    const draftInput = document.getElementById('msg-input');
    if (draftInput) { draftInput.value = ''; autoResize(draftInput); }
    if (masterThinking) stopThinking();
    teardownActiveSessionView();
    abortViewRequests();
    // The socket stays up: the new session's subscription rides it, like every switch's.
    holdSessionFrames(data.id);
    hideStreaming();

    const bootstrap = buildEmptySessionBootstrap(data);
    SESSION_ID = data.id;
    document.dispatchEvent(new CustomEvent('charliebot:active-session-changed'));
    THINKING_SINCE = data.thinking_since || null;
    eventCursor = bootstrap.event_count;
    history.pushState({session: data.id}, '', '/?session=' + data.id);
    globalThis.renderSessionView(bootstrap);
    requestSessionSubscription(data.id, bootstrap.event_count, null);
    switching = false;

    const input = document.getElementById('msg-input');
    if (input) input.focus();
    setSidebarFilterPill('all');
    updateSidebarHighlight(data.id);
    setTimeout(() => switchSidebarFilter('all'), 0);
    scheduleLazySessionDataLoad();
  } catch (err) {
    console.error('Create session failed:', err);
    showToast(err.message, true, {aboveComposer: true});
  }
}

function renderNoActiveSessionView() {
  switching = true;
  ++switchGeneration;

  if (masterThinking) stopThinking({preserveSessionIndicator: true});
  teardownActiveSessionView();
  hideStreaming();
  abortViewRequests();
  // The welcome view has no session to page, so a pending older-page retry would ask for a session that is gone.
  cancelOlderPageRetry();
  // With no session displayed the page receives no session's frames: the socket closes, so an
  // archived session's live output does not spend the link on a view with nothing to show. The
  // welcome view's sidebar rows come from the page load that opens the next session.

  SESSION_ID = null;
  closeSessionSocket();
  globalThis.renderPendingTriggersTray(null);
  globalThis.clearSessionStatusPanel();
  document.dispatchEvent(new CustomEvent('charliebot:active-session-changed'));
  // Back to the welcome page: the module restores the original tab title.
  setDisplayedSession(null, null);
  DRAFT_KEY = null;
  THINKING_SINCE = null;
  eventCursor = 0;
  if (new URLSearchParams(location.search).has('session')) history.pushState({session: null}, '', '/');

  const main = document.querySelector('main');
  if (!main) throw new Error('Main element missing');
  const welcomeTpl = document.getElementById('welcome-view');
  if (!welcomeTpl) throw new Error('welcome-view template missing');
  main.innerHTML = welcomeTpl.innerHTML;
  switching = false;
}

// The session rows and group headers that groups.js renders.
registerSidebarControl('switchSession', switchSession);
registerSidebarControl('createChildSession', createChildSession);
registerSidebarControl('createSessionInGroup', createSessionInGroup);

// The usage cell paints its offline label when the page goes offline and reads again once it is back.
window.addEventListener('offline', paintUsageOffline);
window.addEventListener('online', () => pollActiveSessionView({force: true}));

const API = {
  getDefaultBackendId,
  getActiveBackendId,
  setActiveBackendId,
  setSwitchableBackends,
  updateActiveBackendBadges,
  scheduleLazySessionDataLoad,
  switchSession,
  openSession,
  renderSessionView,
  openMountOptions,
  setWorkerTranscriptMode,
  setInputAreaVisible,
  transcriptTarget,
  cancelTranscriptTarget,
  initScrollPagination,
  renderUsageFromData,
  createSession,
  createChildSession,
  createSessionInGroup,
  renderNoActiveSessionView,
  stopActiveSessionViewPolling,
  ensureActiveSessionViewPolling,
  pollActiveSessionView,
  startThinking,
  resumeThinkingIfMidThought,
  stopThinking,
  updateThinkingTime,
  cancelMaster,
};
Sidebar.wire(API, {
  switchBackend,
  loadOlderIfNeeded,
  cancelOlderPageRetry,
  createSessionNode,
});

})();
