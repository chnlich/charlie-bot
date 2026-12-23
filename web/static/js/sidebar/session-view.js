(function() {
  const Sidebar = globalThis.Sidebar;
// ---------------------------------------------------------------------------
// SPA-style session switching
// ---------------------------------------------------------------------------
  const viewState = {
    switchGeneration: 0,
    // Pagination state for tail-loaded sessions
    sessionHasMore: false,
    sessionOlderBeforeCursor: Infinity,
    sessionLoadingMore: false,
    suppressScrollLoad: false,
    triggerZoneFillCount: 0,
    lazySessionDataTimer: null,
    switchableBackends: [],
    transcriptMode: null, // {sessionId} while the view shows one
    transcriptRevision: '',
    transcriptMessageCount: 0,
    transcriptInflight: false,
    transcriptActiveRunId: null,
    // ---------------------------------------------------------------------------
    // Active session view poll
    // ---------------------------------------------------------------------------
    activeSessionViewPollInflight: false,
    pollAgain: false,
    // The first For-you row a switch paints. The engine reports it once per mounted view through renderSessionView; the
    // switch that mounted the view is the one that timed it. A page load has no switch and reports nothing.
    switchTiming: null,
    // The older-page retry. A failed older page keeps its cursor and its place: a network failure, a timeout or a 5xx
    // retries the same request on the page-request backoff, and at once when the browser comes back online. A 4xx is the
    // server's refusal, so only the reader's click retries it. Starting a load clears the pending timer, so one request is
    // in flight at a time.
    olderPageRetryTimer: null,
    olderPageRetryDelayMs: PAGE_REQUEST_RETRY_BASE_MS,
    olderPageRetryOnline: null,
  };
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

function setSwitchableBackends(backendIds) {
  viewState.switchableBackends = Array.isArray(backendIds) ? backendIds : [];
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

// The switch markup the header last took. The usage poll calls updateActiveBackendBadges every 3 s while the session is
// busy; rewriting an unchanged switch would replace its <select> and drop the focus or the pick the user is making.
// The memo clears when the badge takes its plain label.
let renderedSwitchMarkup = null;

function updateActiveBackendBadges() {
  const activeBackendId = getActiveBackendId();
  const activeBackendLabel = backendDisplayLabel(activeBackendId);

  const backendBadge = document.getElementById('backend-badge');
  if (backendBadge) {
    backendBadge.title = activeBackendLabel;
    if (viewState.switchableBackends.length > 1 && SESSION_ID) {
      renderSwitchableBackendBadge(backendBadge, viewState.switchableBackends, activeBackendId);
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
  badge.innerHTML = markup;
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
  if (viewState.lazySessionDataTimer) {
    if (typeof cancelIdleCallback === 'function') cancelIdleCallback(viewState.lazySessionDataTimer);
    else clearTimeout(viewState.lazySessionDataTimer);
    viewState.lazySessionDataTimer = null;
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
  // The line of the session this leaves goes with its list.
  Chat.setModelSwitch(null);
  // The view this leaves stands its pagination down, and its pending requests abort here.
  Sidebar.sessionViewParts.standDownOlderPages();
  abortViewRequests();
  document.dispatchEvent(new CustomEvent('charliebot:session-view-teardown'));
  uploadedFiles = [];
  renderFileChips();
}

function scheduleLazySessionDataLoad() {
  if (!SESSION_ID || viewState.lazySessionDataTimer) return;
  viewState.lazySessionDataTimer = scheduleIdleTask(() => {
    viewState.lazySessionDataTimer = null;
    pollActiveSessionView({force: true});
    // A package that loads per-session data once per session load or switch
    // listens for this event. detail.isCurrent() tells, when its response lands,
    // whether the same session and switch generation still own the view.
    const sessionId = SESSION_ID;
    const generation = viewState.switchGeneration;
    document.dispatchEvent(new CustomEvent('charliebot:session-data-load', {detail: {
      sessionId,
      isCurrent: () => generation === viewState.switchGeneration && sessionId === SESSION_ID,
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

function setWorkerTranscriptMode(mode) {
  viewState.transcriptMode = mode;         // {sessionId} for a worker node
  viewState.transcriptRevision = '';
  viewState.transcriptMessageCount = 0;
  viewState.transcriptActiveRunId = null;
  if (mode) startTranscriptPolling();
}

// usage.js (loaded first) paints the streaming node through this registration:
// a worker transcript's draft paints tool rows instead of parsed text.
Chat.setStreamDraftModeSupplier(transcriptTarget);

function setInputAreaVisible(visible) {
  const area = document.getElementById('input-area');
  if (area) area.classList.toggle('hidden', !visible);
}

// A worker's composer follows its task state. An open worker takes a message whether it is running or idle, and an
// archived one takes it too, which reopens the chain. A completed or cancelled worker takes none.
function workerAcceptsInput(summary) {
  return summary.task_state === 'open' || summary.task_state === 'archived';
}

function startTranscriptPolling() {
  if (!pageTimerRegistered('transcript-poll')) {
    startPageTimer('transcript-poll', () => deferDuringCatchup('transcript-poll', pollTranscript),
        TRANSCRIPT_POLL_MS);
  }
}

function stopTranscriptPolling() {
  stopPageTimer('transcript-poll');
  viewState.transcriptMode = null;
  viewState.transcriptRevision = '';
  viewState.transcriptMessageCount = 0;
  viewState.transcriptActiveRunId = null;
}

function transcriptTarget() {
  return viewState.transcriptMode;
}

async function pollTranscript(opts) {
  const target = transcriptTarget();
  if (!target || viewState.transcriptInflight) return;
  if (SESSION_ID !== target.sessionId) return;
  if (!(opts && opts.force) && document.hidden) return;
  viewState.transcriptInflight = true;
  try {
    const params = new URLSearchParams({
      after: String(viewState.transcriptMessageCount),
      revision: viewState.transcriptRevision,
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
    viewState.transcriptInflight = false;
  }
}

function applyTranscriptUpdate(data) {
  Chat.applyWorkerSummary(data.summary);
  setInputAreaVisible(workerAcceptsInput(data.summary));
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
      viewState.sessionHasMore = false;
      viewState.sessionOlderBeforeCursor = Infinity;
      viewState.sessionLoadingMore = false;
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
      // The repaint replaced the view: the page's sends still in flight are drawn again (chat/input.js).
      document.dispatchEvent(new CustomEvent('charliebot:transcript-repainted',
          {detail: {sessionId: SESSION_ID, messages: data.messages || []}}));
    } else if ((data.messages || []).length) {
      for (const msg of data.messages) appendMessageObject(msg);
    }
  }
  viewState.transcriptMessageCount = data.total != null ? data.total
    : viewState.transcriptMessageCount + (data.messages ? data.messages.length : 0);
  viewState.transcriptRevision = data.revision || viewState.transcriptRevision;
  viewState.transcriptActiveRunId = data.active_run_id || null;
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
      pollAfterTurn();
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
  if (!viewState.transcriptActiveRunId) return true;  // nothing signallable: the state will clear on its own
  const url = '/api/sessions/' + target.sessionId + '/runs/' + viewState.transcriptActiveRunId + '/cancel';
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
  startPageTimer('active-session-view', () => deferDuringCatchup('active-session-view', pollActiveSessionView),
      ACTIVE_SESSION_VIEW_POLL_MS);
}

async function pollActiveSessionView(opts) {
  const force = opts && opts.force;
  const idle = !force && !masterThinking && !THINKING_SINCE;
  if (pageIsOffline() || viewState.activeSessionViewPollInflight || !SESSION_ID || idle) return;

  const pollSessionId = SESSION_ID;
  viewState.activeSessionViewPollInflight = true;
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
    Chat.setModelSwitch(data.model_switch);
    globalThis.renderUsageFromData(data.usage);
    // The session record holds the round ratings the server has now. A stored first screen can show older ones; each
    // poll of the open session replaces them and repaints the round buttons already drawn.
    setActiveRoundRatings(data.session.round_ratings || {});
    Chat.repaintRoundButtons(document);

    if (!THINKING_SINCE && masterThinking) {
      globalThis.stopThinking();
    }
  } catch (err) {
    // A session switch aborted the read of the session it left.
    if (err.name !== 'AbortError') console.error('pollActiveSessionView failed:', err);
  } finally {
    viewState.activeSessionViewPollInflight = false;
    globalThis.ensureActiveSessionViewPolling();
    if (viewState.pollAgain) {
      viewState.pollAgain = false;
      pollActiveSessionView({force: true});
    }
  }
}

// The poll runs only during a turn, so what changes near a turn's end (a model switch, or the return from one) is read
// once more after it. A poll in flight may have left before the end, so the read follows it.
function pollAfterTurn() {
  if (viewState.activeSessionViewPollInflight) {
    viewState.pollAgain = true;
    return;
  }
  pollActiveSessionView({force: true});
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
    model_switch: null,
    has_more: false,
    older_for_you: [],
  };
}

  Sidebar.sessionViewParts = {
    viewState, stopThinking, teardownActiveSessionView, resumeThinkingIfMidThought,
    ensureActiveSessionViewPolling, scheduleLazySessionDataLoad, setActiveBackendId, setSwitchableBackends,
    updateActiveBackendBadges, setWorkerTranscriptMode, setInputAreaVisible, workerAcceptsInput,
    buildEmptySessionBootstrap,
    pollActiveSessionView, pollAfterTurn, getDefaultBackendId, getActiveBackendId, transcriptTarget,
    cancelTranscriptTarget,
    stopActiveSessionViewPolling, startThinking, updateThinkingTime, cancelMaster, switchBackend
  };
})();
