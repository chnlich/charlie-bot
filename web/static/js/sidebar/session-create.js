(function() {
  const Sidebar = globalThis.Sidebar;
  const {
    viewState, stopThinking, teardownActiveSessionView, buildEmptySessionBootstrap, scheduleLazySessionDataLoad,
    cancelOlderPageRetry, switchSession, paintUsageOffline, pollActiveSessionView, getDefaultBackendId,
    getActiveBackendId, setActiveBackendId, setSwitchableBackends, updateActiveBackendBadges, openSession,
    renderSessionView, openMountOptions, setWorkerTranscriptMode, setInputAreaVisible, transcriptTarget,
    cancelTranscriptTarget, initScrollPagination, renderUsageFromData, stopActiveSessionViewPolling,
    ensureActiveSessionViewPolling, startThinking, resumeThinkingIfMidThought, updateThinkingTime, cancelMaster,
    switchBackend, loadOlderIfNeeded, pollAfterTurn
  } = Sidebar.sessionViewParts;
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
    ++viewState.switchGeneration;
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
    resetStreamDraft();
    SESSION_ID = data.id;
    document.dispatchEvent(new CustomEvent('charliebot:active-session-changed'));
    THINKING_SINCE = data.thinking_since || null;
    eventCursor = bootstrap.event_count;
    history.pushState({session: data.id}, '', '/?session=' + data.id);
    globalThis.renderSessionView(bootstrap, {
      onRendered: () => requestSessionSubscription(data.id, bootstrap.event_count, null),
    });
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
  ++viewState.switchGeneration;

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
  pollAfterTurn,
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
