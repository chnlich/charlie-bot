(function() {
  const Sidebar = globalThis.Sidebar;
  const {
    viewState, stopThinking, teardownActiveSessionView,
    resumeThinkingIfMidThought, ensureActiveSessionViewPolling, scheduleLazySessionDataLoad, ensureSentinel,
    setWorkerTranscriptMode, setInputAreaVisible, workerAcceptsInput, fillIfShort, renderErrorStack, showRenderFailure
  } = Sidebar.sessionViewParts;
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
      if (gen !== viewState.switchGeneration) return null;
      if (pageIsOffline()) {
        showNoLocalCopy();
        paintUsageOffline();
      }
      await waitForBootstrapRetry(retryDelay);
      if (gen !== viewState.switchGeneration) return null;
      retryDelay = Math.min(retryDelay * 2, PAGE_REQUEST_RETRY_MAX_MS);
      continue;
    }
    if (data !== undefined) return {data, stored: isStoredResponse(response)};
    if (response.status < 500) throw new Error(String(response.status));
    if (gen !== viewState.switchGeneration) return null;
    await waitForBootstrapRetry(retryDelay);
    if (gen !== viewState.switchGeneration) return null;
    retryDelay = Math.min(retryDelay * 2, PAGE_REQUEST_RETRY_MAX_MS);
  }
}

// The failed switch leaves its placeholder standing: the row names the failure and the way
// back, another click on the session's sidebar row. A session the server does not have has no
// way back, and the row says so: a cached offline shell opens an unknown URL through here, past
// the server-rendered page that reports it. A subscribe that failed after the render landed
// finds no placeholder row and gets one over the rendered view.
function failSwitchPlaceholder(sessionId, notFound = false) {
  const container = document.getElementById('messages');
  if (!container) return;
  let row = document.getElementById('switch-placeholder');
  if (!row) {
    row = document.createElement('div');
    row.id = 'switch-placeholder';
    row.className = 'px-4 py-2 flex items-center gap-2 text-sm text-slate-400';
    container.appendChild(row);
  }
  row.textContent = notFound ? 'Session not found.'
    : 'Could not open ' + switchTargetName(sessionId) + ' — click the row to retry';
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
  // Welcome screen — no SPA state to swap, fall back to full load. The loaded page's read waits for a user sign.
  if (!SESSION_ID) { location.href = '/?session=' + sessionId; return; }
  // Already on this session
  if (sessionId === SESSION_ID) {
    // The failure notice's "click the row to retry": a subscribe the target refused left the view
    // without a live subscription, and the re-click re-requests it from the cursor the view holds.
    // A switch in flight owns the wait, so this asks the transport rather than guessing.
    if (canRetrySessionSubscription()) requestSessionSubscription(sessionId, eventCursor, null);
    return;
  }
  await openSession(sessionId, SESSION_ID, true);
}

// A switch in flight holds the status poll: its first-screen request owns the link until the view catches up, and the
// catch-up's own hold (last-state.js) takes over from there.
registerStatusPollHold(() => switching);

// The open path: a switch passes the session it leaves; a boot without an embedded first screen passes null
// (app.js), so the first-screen request leaves at once and the page paints nothing before it. The open
// paints the first screen, then catches up (last-state.js) and posts the session's read only once current.
// userStarted marks an open the user asked for by a click inside the loaded page (an in-page switch). A welcome-page
// row click is a page load, whose read waits for a user sign. Every other open owes its read to the user-sign gate
// (owed-read.js).
async function openSession(sessionId, fromSessionId, userStarted) {
  switching = true;
  const gen = ++viewState.switchGeneration;
  const switchStartedAt = Date.now();
  const reportSuperseded = () => reportSwitchEvent('superseded', fromSessionId, sessionId, gen, {
    winner_generation: viewState.switchGeneration,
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
  // The teardown stands the leaving session's pagination down and aborts its in-flight requests.
  teardownActiveSessionView();
  document.getElementById('text-modal-overlay')?.setAttribute('style', 'display:none');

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
      if (gen !== viewState.switchGeneration) {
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
      failSwitchPlaceholder(sessionId, err.message === '404');
      document.dispatchEvent(new CustomEvent('charliebot:session-open-failed', {detail: {sessionId}}));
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

  if (screen.data.worker_summary) await Chat.loadWorkerSummary();

  // Discard stale response from rapid clicks
  if (gen !== viewState.switchGeneration) {
    // Keep the fetched first screen so an immediate re-click skips the fetch.
    cacheBootstrap(sessionId, screen);
    reportSuperseded();
    return;  // newer switch owns the flag
  }

  // Update globals. The running draft belongs to the session the page leaves here. It clears before the render
  // seeds the target's, and a switch that failed above keeps it for the session it stays on.
  resetStreamDraft();
  SESSION_ID = sessionId;
  document.dispatchEvent(new CustomEvent('charliebot:active-session-changed'));
  THINKING_SINCE = screen.data.session.thinking_since || null;
  eventCursor = screen.data.event_count;

  // Update URL. A boot's URL already names the session.
  if (fromSessionId) history.pushState({session: sessionId}, '', '/?session=' + sessionId);

  // Render content. A render that throws shows the failure line; the landing waits for a render that lands.
  viewState.switchTiming = {fromSessionId, sessionId, generation: gen, startedAt: switchStartedAt, firstRowReported: false};
  globalThis.renderSessionView(screen.data, {
    stored: screen.stored,
    opened: true,
    onRenderError: (err) => {
      reportSwitchEvent('render_error', fromSessionId, sessionId, gen, {
        error: String(err?.message || err),
        stack: renderErrorStack(err),
        elapsed_ms: Date.now() - switchStartedAt,
      });
      switching = false;
      // A paint that throws leaves the session unshown: the Talk tab refuses its start on it, as on a failed bootstrap.
      document.dispatchEvent(new CustomEvent('charliebot:session-open-failed', {detail: {sessionId}}));
    },
    onRendered: () => landSwitch(sessionId, fromSessionId, gen, switchStartedAt, screen, userStarted),
  });
}

// The landing of a switch whose first screen has rendered. The line's retry runs it when the render lands.
function landSwitch(sessionId, fromSessionId, gen, switchStartedAt, screen, userStarted) {
  // A user's open clears the local unread fact and the row dot at the landed render. A boot's open keeps them until a
  // user sign reads it (owed-read.js). The server's read POST waits for the catch-up (last-state.js), so a superseded
  // or failed open posts none. The read reports the dot the row showed here.
  const dotShown = ownUnread(sessionId);
  if (userStarted) recordUnreadFact(sessionId, false);
  refreshSessionIndicator(sessionId);
  Sidebar.noteSessionOpened?.(sessionId, userStarted);
  beginCatchUp({
    sessionId,
    storedPosition: screen.data.event_count,
    copyBytes: screen.stored ? jsonBytes(screen.data) : null,
    listPending: screen.stored,
    readDot: dotShown,
    userStarted,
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
  const gen = viewState.switchGeneration;
  let screen;
  try {
    screen = await fetchBootstrapWithRetry(open.sessionId, gen, networkOnlyHeaders());
  } catch (err) {
    // The copy stays on screen with its mark: a page that cannot reach the server shows what it stored.
    console.error('first-screen refetch failed:', err);
    refetchFailed(open);
    return;
  }
  if (screen?.data.worker_summary) await Chat.loadWorkerSummary();
  if (screen === null || gen !== viewState.switchGeneration || catchUp !== open) return;
  if (screen.stored) throw new Error('a network-only first screen was answered from a copy');
  globalThis.renderSessionView(screen.data, {
    onRendered: () => {
      eventCursor = screen.data.event_count;
      beginCatchUp({
        sessionId: open.sessionId,
        storedPosition: screen.data.event_count,
        copyBytes: null,
        listPending: open.listPending,
        readDot: open.readDot,
        userStarted: open.userStarted,
      });
      // The page's one socket moves to the network first screen's position: its replay starts there.
      requestSessionSubscription(open.sessionId, screen.data.event_count, null);
    },
  });
}
function reportForYouFirstRow(sessionId) {
  const timing = viewState.switchTiming;
  if (!timing || timing.firstRowReported || timing.sessionId !== sessionId) return;
  timing.firstRowReported = true;
  reportSwitchEvent('first_for_you_row', timing.fromSessionId, timing.sessionId, timing.generation, {
    elapsed_ms: Date.now() - timing.startedAt,
  });
}

// A release navigation's stored reading place, taken once per session open and kept for the open's re-renders: the
// update switch records the reader's place before it navigates (release-reload.js), and the first open of that
// session restores it as the mount place. The record is consumed on the take, and the kept copy is bound to the
// open's switch generation, so a later open of the same session falls back to the open's own position.
let releaseScrollPlace = null;

function takenReleasePlace(sessionId) {
  if (releaseScrollPlace === null || releaseScrollPlace.sessionId !== sessionId
      || releaseScrollPlace.generation !== viewState.switchGeneration) {
    const taken = typeof takeReleaseScrollPlace === 'function' ? takeReleaseScrollPlace(sessionId) : null;
    releaseScrollPlace = {sessionId, generation: viewState.switchGeneration, taken};
  }
  return releaseScrollPlace.taken;
}

// The taken place, when this paint's history holds its message. A reader who had loaded older pages can be on a
// message the new page does not have; mounting at it would put the list at its top, so that open keeps its own
// position.
function releasePlaceFor(sessionId, data) {
  const taken = takenReleasePlace(sessionId);
  const anchor = taken?.options.readingAnchor;
  if (!anchor || anchor.kind !== 'message') return taken;
  const loaded = [...(data.messages || []), ...(data.older_for_you || [])];
  return loaded.some((msg) => String(msg.id) === String(anchor.id)) ? taken : null;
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

// Every open path renders through this guard. A paint that throws, for any reason, logs to the console, tears down the
// partial view, and shows the failure line whose retry paints the same data again. The retry is the only path back:
// nothing repaints on its own. `onRenderError(err)` runs before the line shows; `onRendered()` runs once a paint
// lands, outside the guard, so an error in the landing propagates to its caller.
function renderSessionView(data, opts = {}) {
  try {
    paintSessionView(data, opts);
  } catch (err) {
    console.error('renderSessionView failed:', err);
    teardownActiveSessionView();
    hideStreaming();
    if (opts.onRenderError) opts.onRenderError(err);
    showRenderFailure(() => renderSessionView(data, opts));
    return;
  }
  if (opts.onRendered) opts.onRendered();
}

// `opened` marks an open of the session (a switch or the page's own load), where a draft link in the URL names the
// card to go to. A re-render of the same open (the first-screen refetch) passes nothing and does not jump again.
// A worker leaf's closing line in its own chat projection: the close event
// projects to the system message "Task <outcome>: <summary>", and the leaf's
// delivery banner shows that summary.
function paintSessionView(data, {stored = false, opened = false} = {}) {
  const session = data.session;
  const messages = data.messages || [];
  Chat.noteMentionNames(data.mention_names);
  Chat.noteOperatorNames(data.operator_mention_names);
  // The header's values land before the engine mounts, so the header has its final height when the mount pins the list.
  paintSessionHeader(data);
  // A copy stored before the field existed carries none.
  Chat.setModelSwitch(data.model_switch || null);
  setActiveRoundRatings(session.round_ratings || {});
  const backendType = data.active_backend_type || (BACKEND_TYPES ? BACKEND_TYPES[data.active_backend] : '') || '';
  updateBackendHeaderControls(backendType);

  // For-you rules and the summary card need this open's session before the
  // engine mounts: the worker's default view and its card depend on it. Only
  // a worker's bootstrap carries worker_summary.
  Chat.ForYou.setSession(session);
  Chat.mountWorkerSummary(data.worker_summary || null);
  // The Thinking bar takes its height from the list, so a mid-turn session shows it before the mount pins the list.
  resumeThinkingIfMidThought();
  // The plan registry the answer carries: the link cards of the first row read it when the engine
  // mounts below, so it is set before that. An answer without the field (a registry over the wire
  // cap, a plans file that does not load, or a stored copy from before it) clears the seed. A page
  // without the artifact scripts has no seed to set.
  if (typeof globalThis.seedPlanRegistry === 'function') {
    globalThis.seedPlanRegistry(session.id, data.plan_registry);
  }
  const isWorker = session.profile === 'worker';

  // Store the raw-event cursor from the tail-loaded response.
  viewState.sessionHasMore = !!data.has_more;
  viewState.sessionOlderBeforeCursor = data.oldest_message_ordinal;
  viewState.sessionLoadingMore = false;
  viewState.suppressScrollLoad = false;

  // Build message HTML — the turn window engine takes over when the DOM
  // supports it; every session switch tears the previous engine down with it.
  const container = document.getElementById('messages');
  if (!container) return;
  // The For you view opens at the bottom, where its newest message is: the
  // reply an idle open anchors on is one For you does not show. The engine
  // mounts the session's message view; the apply call then sets the Status
  // selection the session remembers on top of it.
  // A release navigation's stored view and place win over the open's own: the reader keeps the message they were
  // reading across the update switch (release-reload.js takeReleaseScrollPlace). The view is applied at the open
  // alone, so a re-render keeps a view the reader has chosen since.
  const release = releasePlaceFor(session.id, data);
  const view = (opened && release?.view) || Chat.ForYou.viewFor(session);
  const mountOptions = release?.options
    || (view === Chat.ForYou.FOR_YOU ? null : openMountOptions(session, data, messages));
  // The "new since your last visit" marker's inputs, recorded before the mount
  // reads them: the position stored before this open (the bootstrap's session
  // object), the server's exact count of new rows after it, the index the open
  // left next (event_count: rows at or past it arrived after this open), and
  // whether older pages remain. This open's own read may advance the stored
  // position; the marker keeps drawing against these values.
  if (Chat.NewSince) {
    Chat.NewSince.noteOpen(
      session.id,
      session.last_seen_seq ?? null,
      data.new_since_seen_count ?? null,
      viewState.sessionHasMore,
      data.event_count,
      opened,
    );
  }
  // The mount scrolls to the marker and the next frame paints that place, so the pagination sentinel, which sits above
  // the rows, goes into the list with the mount.
  const mountSentinel = viewState.sessionHasMore ? ensureSentinel(container, 'idle') : null;
  const turnEngine = globalThis.Chat && Chat.TurnEngine
    ? Chat.TurnEngine.mountIfAvailable(container, messages, session.id, Object.assign({
        view,
        sentinel: mountSentinel,
        forYouHead: data.older_for_you,
        onForYouFirstRow: () => reportForYouFirstRow(session.id),
        // A stored copy (switchSession) builds its first window before the paint, so the catch-up that follows
        // replaces no node of the paint (turn-engine.js materialize).
        useSyncFirstWindow: stored,
        scrollToNewSince: true,
      }, mountOptions))
    : null;
  if (!turnEngine) renderMessagesIntoContainer(container, messages, session.id);
  Chat.ForYou.applySessionChatView(session, turnEngine ? view : Chat.ForYou.EVERYTHING, turnEngine);

  if (viewState.sessionHasMore) {
    // The mount's own projection may have started the first page already.
    const sentinel = ensureSentinel(container, viewState.sessionLoadingMore ? 'loading' : 'idle');
    // A worker page's engine keeps its sentinel off the For-you list.
    if (turnEngine && isWorker) turnEngine.holdWorkerSentinel(sentinel);
  }

  // A worker node renders its Run transcript through the main chat column
  // (this file's transcript poll keeps it live). Its composer shows while the
  // task is open or archived, and the poll moves it when the state changes.
  // Set the transcript mode before the streaming paint: the draft's paint
  // renders worker tool rows when the mode is on.
  setWorkerTranscriptMode(isWorker ? {sessionId: session.id} : null);
  setInputAreaVisible(!isWorker || workerAcceptsInput(data.worker_summary));

  // The loaded history now exists beside the composer: the moment the page's per-session state
  // reconciles (chat/input.js puts a session's pending sends back into the composer here).
  document.dispatchEvent(new CustomEvent('charliebot:session-rendered',
      {detail: {sessionId: session.id, messages, session, stored}}));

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

  // A draft link that opened this session goes to its card, once the tab that holds the chat is shown.
  if (opened) Sidebar.draftLink.revealOpened(session.id);

  // A tail page shorter than the viewport leaves the container unscrollable, so
  // no scroll event ever fires and the idle sentinel would wait forever: run the
  // fill check. The turn engine runs it after each of its projections too, which
  // covers a container that is hidden now and shown later.
  fillIfShort(container, false);
}

  Sidebar.wire({renderSessionView});

  Object.assign(Sidebar.sessionViewParts, {
    switchSession, openSession, renderSessionView, openMountOptions
  });
})();
