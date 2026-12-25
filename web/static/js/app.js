// ---------------------------------------------------------------------------
// Init
// ---------------------------------------------------------------------------
// Boot order: the session's messages paint before the sidebar rows. The embedded first screen paints at once, a
// worker's once its card module lands or the card loader's wait ends. A boot without one takes the open path (session-view.js openSession), which
// fetches the first screen before anything else paints and connects the socket itself. A boot is no user open: its read
// waits for a user sign after the unread content arrives (owed-read.js), never here.
const SESSION_NOT_FOUND = document.body.dataset.sessionNotFound === 'true';

// Sets the new-session picker to the backend that ACTIVE_BACKEND_ID names. The select takes a value only when it lists
// that id: writing an unlisted id leaves no chosen option, so the box draws empty and a create sends an empty backend.
// A session whose backend the config no longer lists keeps the picker on its first entry.
// Each open path calls this after its open has rendered, so the value read is the open session's backend. A page that
// boots without the embedded first screen (a repeat visit, served from the offline shell's stored copy) takes the open
// path.
function setNewSessionPickerToActiveBackend() {
  const newSessionBackend = document.getElementById('new-session-backend');
  if (!newSessionBackend) return;
  const activeOption = Array.from(newSessionBackend.options)
    .find((option) => option.value === globalThis.ACTIVE_BACKEND_ID);
  if (activeOption) newSessionBackend.value = activeOption.value;
}

// The server answers a page opened at `/` with its first session, with no redirect. This takes that session into the
// address bar, so a reload, back and a copied link open the same session as `/?session=<id>` does. It runs first, so
// the boot reads the final address.
function keepSessionInAddressBar() {
  if (SESSION_ID === null) return;
  const url = new URL(location.href);
  if (url.searchParams.get('session') === SESSION_ID) return;
  url.searchParams.set('session', SESSION_ID);
  history.replaceState(history.state, '', url.href);
}

document.addEventListener('DOMContentLoaded', async () => {
  keepSessionInAddressBar();
  initAuth();
  initSidebarResize();
  updateRelativeTimes();
  registerOfflineShell();

  if (SESSION_ID && !SESSION_BOOTSTRAP) {
    initPage();
    openSession(SESSION_ID, null, false).then(() => {
      setNewSessionPickerToActiveBackend();
      restoreSidebarFromUrl();
    });
    return;
  }

  // The shell names no session; its URL does. The open requests that session's first screen before the sidebar
  // list, which the shell fetches on its own (restoreSidebarFromUrl).
  const shellSessionId = SESSION_ID === null && !SESSION_NOT_FOUND
    ? new URLSearchParams(location.search).get('session')
    : null;
  if (shellSessionId) {
    initPage();
    openSession(shellSessionId, null, false).then(setNewSessionPickerToActiveBackend);
    restoreSidebarFromUrl();
    return;
  }

  setNewSessionPickerToActiveBackend();

  // Initial chat render uses the server-embedded minimal bootstrap so refresh
  // and SPA switches share the same renderer without a duplicate /view fetch.
  // A click can switch sessions during a worker's wait for its card module; the switch then owns the view.
  const {viewState} = Sidebar.sessionViewParts;
  const generation = viewState.switchGeneration;
  if (SESSION_BOOTSTRAP?.worker_summary) await Chat.loadWorkerSummary();
  if (SESSION_ID && generation === viewState.switchGeneration) {
    // The catch-up waits for a paint that lands: a paint that throws shows the failure line instead.
    renderSessionView(SESSION_BOOTSTRAP, {
      opened: true,
      onRendered: () => {
        const dotShown = ownUnread(SESSION_ID);
        // A boot is no user open: the displayed session's dot stays until a user sign reads it (owed-read.js).
        refreshSessionIndicator(SESSION_ID);
        Sidebar.noteSessionOpened?.(SESSION_ID, false);
        beginCatchUp({
          sessionId: SESSION_ID,
          storedPosition: SESSION_BOOTSTRAP.event_count,
          copyBytes: null,
          listPending: false,
          readDot: dotShown,
          userStarted: false,
        });
      },
    });
  }
  restoreSidebarFromUrl();
  initPage();
  connectWS();
  if (SESSION_NOT_FOUND) showToast('Session not found.', true);
});

function initPage() {
  // A session whose bootstrap failed has no data for the renderer above. The page still carries the header's
  // values in its constants, so the controls the render leaves unwritten are set from them here.
  if (SESSION_ID && !SESSION_BOOTSTRAP) {
    paintDisplayedSession();
    const evLink = document.getElementById('events-link');
    if (evLink) evLink.href = '/sessions/' + SESSION_ID + '/events';
    updateActiveBackendBadges();
    updateBackendHeaderControls(BACKEND_TYPES[getActiveBackendId()] || '');
    setInputAreaVisible(SESSION_PROFILE !== 'worker');
  }

  // Belt-and-suspenders: helper already formats these; catch anything Jinja still emits.
  postProcessRenderedMessages(document);

  // Scroll to bottom of messages (in case JS render hasn't fired yet). A turn
  // engine owns the position instead — its mount pinned the bottom or
  // restored the reading anchor, and this write would undo the anchor.
  const msgs = document.getElementById('messages');
  const mountedEngine = Chat.activeTurnEngineFor(msgs);
  if (msgs && !mountedEngine) msgs.scrollTop = msgs.scrollHeight;

  // Restore draft message from localStorage
  if (DRAFT_KEY) {
    const draft = localStorage.getItem(DRAFT_KEY);
    if (draft) {
      const inp = document.getElementById('msg-input');
      inp.value = draft;
      autoResize(inp);
    }
  }

  // Init scroll-to-top pagination for tail-loaded sessions
  initScrollPagination();

  // Poll sidebar status to correct WS drift (adaptive: 3s when tasks running, 10s idle)
  function scheduleStatusPoll() {
    const poll = () => {
      pollSessionStatus().then(anyRunning => {
        const desired = anyRunning ? 3000 : 10000;
        if (desired !== statusPollMs) {
          statusPollMs = desired;
          scheduleStatusPoll();
        }
      });
    };
    startPageTimer('sidebar-status', () => deferDuringCatchup('sidebar-status', poll), statusPollMs);
  }
  scheduleStatusPoll();
  scheduleLazySessionDataLoad();

  // Coming back from a hidden tab: one immediate snapshot of everything the
  // paused timers would have refreshed, before their cadences restart.
  onPageResume(() => {
    refreshSessionStatusNow();
    pollActiveSessionView();
    updateThinkingTime();
  });

  // Reconnect immediately on tab becoming visible (mobile Chrome background kills WS)
  document.addEventListener('visibilitychange', () => {
    if (switching) return;
    if (document.visibilityState === 'visible') {
      const inp = document.getElementById('msg-input');
      if (inp) autoResize(inp);
      if (!ws || ws.readyState !== WebSocket.OPEN) {
        cancelReconnect();
        reconnectDelay = 1000;
        connectWS();
      }
    }
  });

  ensureActiveSessionViewPolling();

  // SPA back/forward navigation
  window.addEventListener('popstate', () => {
    if (switching) return;
    const params = new URLSearchParams(location.search);
    const sid = params.get('session');
    if (sid && sid !== SESSION_ID) {
      switchSession(sid);
    } else if (!sid) {
      renderNoActiveSessionView();
    }
  });
}

// ---------------------------------------------------------------------------
// Global input key handler (Enter-to-send)
// ---------------------------------------------------------------------------
function handleInputKey(e) {
  if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
    e.preventDefault();
    sendMessage();
  }
}

document.addEventListener('click', function(e) {
  const menu = document.getElementById('overflow-menu');
  const toggle = document.querySelector('.overflow-toggle');
  if (menu && toggle && !menu.contains(e.target) && !toggle.contains(e.target)) {
    menu.classList.remove('show');
  }
});

// ---------------------------------------------------------------------------
// Sidebar chrome (mobile drawer: hamburger toggle + close on navigation)
// ---------------------------------------------------------------------------
function closeMobileSidebar() {
  const sidebar = document.getElementById('sidebar');
  const overlay = document.getElementById('sidebar-overlay');
  sidebar.classList.remove('open');
  overlay.classList.remove('active');
}

function toggleMobileSidebar() {
  const sidebar = document.getElementById('sidebar');
  if (sidebar.classList.contains('open')) {
    closeMobileSidebar();
  } else {
    sidebar.classList.add('open');
    document.getElementById('sidebar-overlay').classList.add('active');
  }
}

// A phone's sidebar is a drawer over the chat, so a tap that opens a session
// or a tool page dismisses it. The session rows are rebuilt from a fetch after
// load, so the listener matches each link as it appears instead of binding the
// rows once at page load.
document.addEventListener('click', function(e) {
  if (platform.isMobile && e.target.closest('#sidebar a[href]')) closeMobileSidebar();
});

// A create button opens a session without a link click, and a tap on the open
// session has already closed the drawer above. Both create and switch announce
// the new active session; the drawer leaves on that signal too.
document.addEventListener('charliebot:active-session-changed', function() {
  if (platform.isMobile) closeMobileSidebar();
});
