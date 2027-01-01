(function() {
  const Sidebar = globalThis.Sidebar;

let renameSessionId = null;
let renameNameEl = null;
let sessionActionModalState = null;

// While the field is open it replaces the row's name line. The row's name text is hidden, because the field stops
// short of a button the row keeps, and the name's text between the two would otherwise show. The page body takes the
// `renaming` class, which removes a pointer device's row hover buttons (sidebar-interactions.css), so the field has
// the whole name line. The body holds the class because the list re-renders rows while the field is open.
function hideRenameName(nameEl) {
  renameNameEl = nameEl;
  document.body.classList.add('renaming');
  nameEl.style.visibility = 'hidden';
}

function showRenameName() {
  document.body.classList.remove('renaming');
  if (renameNameEl) renameNameEl.style.visibility = '';
  renameNameEl = null;
}

function startRename(e, id) {
  e.preventDefault();
  e.stopPropagation();
  const link = document.getElementById('session-' + id);
  const header = document.getElementById('header-session-name');
  // The control the reader used owns the field: a chat-header click opens it on the header's name
  // line, and a row click or its menu opens it on the row's. A row that draws no box, as in the
  // closed phone drawer, leaves the header.
  const fromHeader = !!(header && e.currentTarget && e.currentTarget.contains(header));
  const linkRect = link ? link.getBoundingClientRect() : null;
  const linkUsable = !fromHeader && !!(linkRect && linkRect.width);
  const anchor = linkUsable ? link : header;
  const nameEl = linkUsable ? link.querySelector('.session-name') : null;
  const valueEl = nameEl || header;
  if (!anchor || !valueEl) return;
  renameSessionId = id;
  showRenameName();
  const rect = anchor.getBoundingClientRect();
  const valueRect = valueEl.getBoundingClientRect();
  const input = document.getElementById('rename-input');
  // The field takes the name line's height, so the row's second line — the time and the backend — stays visible
  // below it.
  input.style.top = valueRect.top + 'px';
  input.style.height = valueRect.height + 'px';
  // A field on a row takes its own padding and focus ring (sidebar-interactions.css); the header's field keeps both.
  input.classList.toggle('on-row', linkUsable);
  if (linkUsable) {
    // The field's text starts at the name's left edge, so the field's own left padding is taken off its box.
    // The field ends 4 px short of the row's leftmost button that has a box (the starred star, or the touch layout's
    // Settings gear), so it covers neither. The `renaming` class goes on first, so the hover buttons it removes have
    // no box here.
    if (nameEl) hideRenameName(nameEl);
    const padLeft = parseFloat(getComputedStyle(input).paddingLeft);
    const buttonBoxes = [...link.querySelectorAll(':scope > button')]
      .map((button) => button.getBoundingClientRect())
      .filter((box) => box.width > 0);
    const buttonsLeft = buttonBoxes.length > 0
      ? Math.min(...buttonBoxes.map((box) => box.left))
      : rect.right;
    const boxLeft = valueRect.left - padLeft;
    input.style.left = boxLeft + 'px';
    input.style.width = buttonsLeft - 4 - boxLeft + 'px';
  } else {
    input.style.left = rect.left + 'px';
    input.style.width = rect.width + 'px';
  }
  input.style.paddingTop = '0px';
  input.style.paddingBottom = '0px';
  // The field prefills the session's full name, not the row's rendered title:
  // a grouped Threads title drops its header's label (sessionRowTitle), and
  // Enter on an untouched field must keep the name. The row's name span carries
  // the full name as its title (renderSessionRowShell, kept current by
  // updateSidebarSessionName); the header's text is the name itself.
  input.value = input.defaultValue = nameEl ? nameEl.title : valueEl.textContent;
  input.classList.remove('hidden');
  input.focus();
  input.select();
  // select() leaves the caret at the name's end, which scrolls a long name past its beginning. Scrolling back to
  // the start opens the field on the name's opening.
  input.scrollLeft = 0;
}

function handleRenameKey(e) {
  if (e.key === 'Enter') { e.preventDefault(); commitRename(); }
  if (e.key === 'Escape') { cancelRename(); }
}

async function commitRename() {
  const input = document.getElementById('rename-input');
  if (input.classList.contains('hidden')) return;
  const newName = input.value.trim();
  input.classList.add('hidden');
  showRenameName();
  if (!newName || !renameSessionId) return;

  try {
    await actionFetch(`/api/sessions/${renameSessionId}`, {
      method: 'PATCH',
      headers: JSON_HEADERS,
      body: JSON.stringify({ name: newName }),
    }, 'Rename failed');
    // Update DOM — the sidebar row, and through the displayed-session module
    // the header and tab title when this is the displayed session. A rename
    // never changes which session is displayed. A refused rename leaves the
    // names as they were: the screen shows only what the server kept.
    updateSidebarSessionName(renameSessionId, newName);
    refreshDisplayedSessionName(renameSessionId, newName);
  } catch (err) {
    console.error('Rename failed:', err);
    showToast(err.message, true, {aboveComposer: true});
  }
  renameSessionId = null;
}

function cancelRename() {
  document.getElementById('rename-input').classList.add('hidden');
  showRenameName();
  renameSessionId = null;
}

// ---------------------------------------------------------------------------
// Session clone (fork) and Elon-e
// ---------------------------------------------------------------------------
function populateSessionActionBackendSelect(selectedBackendId) {
  const select = document.getElementById('session-action-backend');
  if (!select) return;

  select.innerHTML = '';
  for (const entry of BACKEND_PICKER_ENTRIES || []) {
    const option = document.createElement('option');
    option.value = entry.id;
    option.textContent = entry.label;
    option.selected = entry.id === selectedBackendId;
    select.appendChild(option);
  }

  if (!select.value) {
    select.value = selectedBackendId || getDefaultBackendId();
  }
}

// The actions whose request has no answer yet. A dialog for one of them shows its busy label and sends nothing, also
// when it was closed and opened again.
const pendingSessionActions = new Set();

function sessionActionKey({action, sessionId, eventIndex}) {
  return JSON.stringify([action, sessionId, eventIndex]);
}

function paintSessionActionConfirm() {
  const confirmEl = document.getElementById('session-action-modal-confirm');
  if (!confirmEl || !sessionActionModalState) return;
  const busy = pendingSessionActions.has(sessionActionKey(sessionActionModalState));
  confirmEl.disabled = busy;
  confirmEl.textContent = busy ? sessionActionModalState.busyLabel : sessionActionModalState.confirmLabel;
}

// The backend-choice modal of a session action. With onConfirm null, the confirm
// POSTs /api/sessions/<id>/<action> and opens the session it creates. A package
// passes onConfirm(backend) for an action that stays on this session.
function openSessionActionModal({
  action,
  sessionId,
  eventIndex,
  title,
  bodyText,
  confirmLabel,
  busyLabel,
  failureLabel,
  onConfirm,
}) {
  const overlay = document.getElementById('session-action-modal-overlay');
  const titleEl = document.getElementById('session-action-modal-title');
  const bodyEl = document.getElementById('session-action-modal-body');

  sessionActionModalState = {action, sessionId, eventIndex, confirmLabel, busyLabel, failureLabel, onConfirm};
  populateSessionActionBackendSelect(getActiveBackendId());

  if (titleEl) titleEl.textContent = title;
  if (bodyEl) bodyEl.textContent = bodyText;
  paintSessionActionConfirm();
  if (overlay) {
    overlay.classList.remove('hidden');
    overlay.classList.add('flex');
  }
}

function closeSessionActionModal() {
  const overlay = document.getElementById('session-action-modal-overlay');
  if (overlay) {
    overlay.classList.add('hidden');
    overlay.classList.remove('flex');
  }
  sessionActionModalState = null;
}

async function submitSessionActionModal() {
  if (!sessionActionModalState) return;

  const {action, sessionId, eventIndex, failureLabel, onConfirm} = sessionActionModalState;
  const key = sessionActionKey(sessionActionModalState);
  if (pendingSessionActions.has(key)) return;
  const backendSelect = document.getElementById('session-action-backend');
  const backend = backendSelect ? backendSelect.value : getActiveBackendId();

  pendingSessionActions.add(key);
  paintSessionActionConfirm();
  try {
    if (onConfirm) {
      // A package's action stays on this session: its handler runs the request
      // and its follow-up, and the modal closes after it.
      await onConfirm(backend);
      closeSessionActionModal();
      return;
    }
    const res = await fetch('/api/sessions/' + sessionId + '/' + action, {
      method: 'POST',
      headers: JSON_HEADERS,
      body: JSON.stringify({event_index: eventIndex, backend}),
    });
    if (!res.ok) throw new Error(await res.text());
    const data = await res.json();
    closeSessionActionModal();
    location.href = '/?session=' + data.id;
  } catch (err) {
    console.error(failureLabel + ' failed:', err);
    alert(failureLabel + ' failed: ' + err.message);
  } finally {
    pendingSessionActions.delete(key);
    paintSessionActionConfirm();
  }
}

function forkSession(sessionId, eventIndex) {
  const isPartialClone = eventIndex != null;
  openSessionActionModal({
    action: 'fork',
    sessionId,
    eventIndex,
    title: isPartialClone ? 'Clone to Here' : 'Clone Session',
    bodyText: isPartialClone
      ? 'Create a new session from this response boundary and choose the backend for the clone.'
      : 'Create a full clone of this session and choose the backend for the clone.',
    confirmLabel: 'Clone',
    busyLabel: 'Cloning…',
    failureLabel: 'Clone',
    onConfirm: null,
  });
}

function eloneSession(sessionId, eventIndex) {
  openSessionActionModal({
    action: 'elone',
    sessionId,
    eventIndex,
    title: 'Elon-e Session',
    bodyText: 'Start a fresh takeover session from this point. Warning: the current session will be archived.',
    confirmLabel: 'Elon-e',
    busyLabel: 'Starting…',
    failureLabel: 'Elon-e',
    onConfirm: null,
  });
}

// ---------------------------------------------------------------------------
// Task & context dialog (plan 4.2): a read-only view of a logical session's
// Goal, the status Goal the session set. Below it sits the context its
// next Run would assemble: GET /api/sessions/{id}/effective-prompt returns one
// item per managed block with its sources, delivery and measured length. The
// dialog shell shares the session-action modal's chrome in index.html. The
// body is fetched on every open, so it shows the current configuration and
// stores nothing. A package adds a section between the task record and the
// context through registerTaskContextSection.
// ---------------------------------------------------------------------------
// The dialog's muted tone: its empty values, source labels and each block's delivery line sit on
// the modal's slate-800, where slate-500 renders 3.07:1. That is under the 4.5:1 floor for text
// this size. Slate-400 renders 5.71:1 and stays quieter than the field values.
const TASK_CONTEXT_MUTED = 'text-slate-400';
const TASK_CONTEXT_NONE = `<span class="${TASK_CONTEXT_MUTED}">(none)</span>`;

let taskContextModalSession = null;

// The sections packages registered through Sidebar's registerTaskContextSection (namespace.js), in registration order.
function taskContextSectionsHtml(sessionId) {
  return Promise.all(Sidebar.taskContextSectionLoaders.map((load) => load(sessionId))).then((parts) => parts.join(''));
}

// One labelled field of the dialog: the label in muted type over its value.
function taskContextField(label, valueHtml) {
  return `<div><div class="text-xs text-slate-400 mb-1">${escapeHtml(label)}</div>`
    + `<div class="break-words">${valueHtml}</div></div>`;
}

// Prose text (a goal, a scheduled task's prompt) renders as prose through the chat bubble's pipeline:
// escape + renderProseMarkdown + data-raw round-trip. Delegation goals open
// with a "## Goal" heading, and a field that shows it raw paints a literal
// '## '. The renderer escapes raw HTML itself, so the field stays
// injection-safe.
function taskContextProseHtml(text) {
  const raw = escapeHtml(text).replace(/"/g, '&quot;');
  return `<div class="prose-msg break-words" data-raw="${raw}">${renderProseMarkdown(text)}</div>`;
}

// The upper half: the session's Goal, with a visible empty state. A manager that stores no Goal reads the muted
// not-written label in the reader's language; every other empty Goal keeps the plain empty state.
function taskContextTaskHtml(session) {
  const goal = String((session.web_status || {}).goal || '').trim();
  const goalHtml = goal ? taskContextProseHtml(goal)
    : session.profile === 'manager'
      ? `<span class="${TASK_CONTEXT_MUTED}">${escapeHtml(goalNotWrittenLabel())}</span>`
      : TASK_CONTEXT_NONE;
  return `<div class="space-y-3">
    <div class="text-xs font-semibold uppercase tracking-wide text-slate-400">Task</div>
    ${taskContextField('Goal', goalHtml)}
  </div>`;
}

// The owning session starts its own line, so its identifier begins at the
// item's left edge with the whole line width for itself.
function promptSourceLabel(source) {
  const owner = source.source_session_id
    ? ` <span class="block ${TASK_CONTEXT_MUTED}">from ${escapeHtml(source.source_session_id)}</span>` : '';
  return `<span class="${TASK_CONTEXT_MUTED}">${escapeHtml(source.scope || '')}</span> ${escapeHtml(source.source_ref || '')}${owner}`;
}

function formatCharCount(n) {
  return Number(n || 0).toLocaleString('en-US');
}

// The lower half: one item per assembled block (its sources, delivery and
// measured length) under the run kind and the total the backend receives. An
// item takes the dialog's full width, so a source keeps its whole tokens; its
// delivery and length sit on the next line, where they cannot squeeze a file
// name or a UUID into a mid-token break.
function taskContextPromptHtml(preview) {
  const blocks = Array.isArray(preview.blocks) ? preview.blocks : [];
  const items = blocks.map((block) => {
    const sources = (block.sources || []).map(promptSourceLabel).join('<br>') || TASK_CONTEXT_NONE;
    const chars = typeof block.text === 'string' ? block.text.length : 0;
    const delivery = block.delivery ? `${escapeHtml(block.delivery)} delivery · ` : '';
    return `<li class="border-t border-slate-700/60 pt-1">
      <div class="break-words">${sources}</div>
      <div class="text-slate-400">${delivery}${formatCharCount(chars)} chars</div>
    </li>`;
  }).join('');
  const total = typeof preview.char_count === 'number'
    ? preview.char_count
    : blocks.reduce((n, b) => n + (typeof b.text === 'string' ? b.text.length : 0), 0);
  const overlayNote = preview.overlay && preview.overlay.error
    ? `<div class="text-xs text-amber-400">Launch overlay unavailable: ${escapeHtml(preview.overlay.error)}</div>` : '';
  return `<div class="space-y-2">
    <div class="flex flex-wrap items-baseline justify-between gap-3">
      <div class="text-xs font-semibold uppercase tracking-wide text-slate-400">Next run context</div>
      <div class="text-xs text-slate-400">${escapeHtml(preview.kind || '')} · ${formatCharCount(total)} chars</div>
    </div>
    <ul class="space-y-2 text-xs">${items}</ul>
    ${overlayNote}
  </div>`;
}

function taskContextNoteHtml(text) {
  return `<div class="text-xs text-slate-400">${escapeHtml(text)}</div>`;
}

// A reply that arrives after the dialog closed or moved to another session
// is dropped: the open dialog shows the session it was opened for.
function setTaskContextModalBody(sessionId, html) {
  if (taskContextModalSession !== sessionId) return;
  const bodyEl = document.getElementById('task-context-modal-body');
  if (bodyEl) bodyEl.innerHTML = html;
}

async function fetchJsonOrDetail(url) {
  const res = await fetch(url);
  if (res.ok) return {ok: true, data: await res.json()};
  let detail = res.statusText || ('HTTP ' + res.status);
  try {
    const body = await res.json();
    if (body && body.detail) detail = String(body.detail);
  } catch (_) { /* a non-JSON error body keeps the status text */ }
  return {ok: false, status: res.status, detail};
}

// Whether the page's config carries the id a session's backend names. index.html hands the
// page every configured backends.options and backends.pools id for its backend pickers, the
// set the effective-prompt route resolves. An empty backend means the server picks its
// default, and a page without that config (the test harness) leaves the answer to the server.
function sessionBackendKnown(backend) {
  if (typeof BACKEND_OPTIONS === 'undefined' || typeof BACKEND_POOLS === 'undefined') return true;
  if (typeof backend !== 'string' || backend === '') return true;
  if (Object.prototype.hasOwnProperty.call(BACKEND_OPTIONS, backend)) return true;
  return BACKEND_POOLS.some((pool) => pool && pool.id === backend);
}

// Assembles the dialog body for one session: the task record from the
// session detail, the sections packages register, then the effective-prompt
// preview. A session without a profile is not a task node yet, so its context
// section says so in place of a preview request the server would refuse.
async function loadTaskContextModal(sessionId) {
  const [detail, sectionsHtml] = await Promise.all([
    fetchJsonOrDetail('/api/sessions/' + sessionId),
    taskContextSectionsHtml(sessionId),
  ]);
  if (!detail.ok) {
    setTaskContextModalBody(sessionId, taskContextNoteHtml('Session unavailable: ' + detail.detail));
    return;
  }
  const session = detail.data;
  const titleEl = document.getElementById('task-context-modal-title');
  if (titleEl && taskContextModalSession === sessionId) {
    titleEl.textContent = 'Task & context · ' + (session.name || sessionId);
    titleEl.title = titleEl.textContent;
  }
  const headHtml = taskContextTaskHtml(session) + sectionsHtml;
  if (!session.profile) {
    setTaskContextModalBody(sessionId, headHtml + taskContextNoteHtml(
        'Not a task node yet: this session becomes one on its first child session or delegation; '
        + 'its next run context is assembled from then on.'));
    return;
  }
  setTaskContextModalBody(sessionId, headHtml + taskContextNoteHtml('Loading next run context…'));
  const preview = await fetchJsonOrDetail('/api/sessions/' + sessionId + '/effective-prompt');
  let contextHtml;
  if (preview.ok) {
    contextHtml = taskContextPromptHtml(preview.data);
  } else if (preview.status === 400 && !sessionBackendKnown(session.backend)) {
    // The route refuses an id its config does not hold with a 400 and the config validator's
    // message, which names backends.options, backends.pools and every configured id. The reader
    // of this dialog needs the fact, not the validator's vocabulary. Any other refusal keeps
    // the server's detail, so an unrelated failure is not reported as a missing backend.
    contextHtml = taskContextNoteHtml('Next run context unavailable: the session\'s backend \''
      + session.backend + '\' is not configured on this server.');
  } else {
    contextHtml = taskContextNoteHtml('Next run context unavailable: ' + preview.detail);
  }
  setTaskContextModalBody(sessionId, headHtml + contextHtml);
}

function openTaskContextModal(sessionId) {
  taskContextModalSession = sessionId;
  const overlay = document.getElementById('task-context-modal-overlay');
  const titleEl = document.getElementById('task-context-modal-title');
  const bodyEl = document.getElementById('task-context-modal-body');
  if (titleEl) {
    titleEl.textContent = 'Task & context';
    titleEl.removeAttribute('title');
  }
  if (bodyEl) bodyEl.innerHTML = taskContextNoteHtml('Loading…');
  if (overlay) {
    overlay.classList.remove('hidden');
    overlay.classList.add('flex');
  }
  return loadTaskContextModal(sessionId).catch((err) => {
    console.error('Task & context failed:', err);
    setTaskContextModalBody(sessionId, taskContextNoteHtml('Task & context failed: ' + err.message));
  });
}

function closeTaskContextModal() {
  const overlay = document.getElementById('task-context-modal-overlay');
  if (overlay) {
    overlay.classList.add('hidden');
    overlay.classList.remove('flex');
  }
  taskContextModalSession = null;
}

// The session row's double-click (groups.js).
registerSidebarControl('startRename', startRename);

const GLOBALS = {
  startRename,
  handleRenameKey,
  commitRename,
  openSessionActionModal,
  closeSessionActionModal,
  submitSessionActionModal,
  forkSession,
  eloneSession,
  openTaskContextModal,
  closeTaskContextModal,
};
// The field and prose helpers stay off the onclick globals: the cron package's Scheduled task section reaches them as
// Sidebar members.
Sidebar.wire(GLOBALS, {taskContextField, taskContextProseHtml});

})();
