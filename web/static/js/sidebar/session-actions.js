// ---------------------------------------------------------------------------
// The sidebar's session and group actions (sidebar/session-actions.js): a
// session's archive, unarchive and permanent delete, the group move, the
// group rename and delete, and the pending-trigger bell's open. The row
// buttons and the bell call them through sidebarControl, and the Settings
// menus (session-menus.js) call them as globals.
// ---------------------------------------------------------------------------
(function() {
  const Sidebar = globalThis.Sidebar;

// The one modal chrome for the sidebar's JS-built overlays: the group modal
// and the confirmation dialog below, and the move picker (session-move.js),
// which reads it as Sidebar.modalChrome. Each dialog keeps its own extras (the
// confirmation dialog adds text-center) and inner markup.
const MODAL_OVERLAY_CLASS = 'fixed inset-0 z-[9999] bg-black/60 flex items-center justify-center';
const MODAL_DIALOG_CLASS = 'bg-slate-800 rounded-xl shadow-xl border border-slate-700 p-5 w-72';

// The delete confirmation shows the icon module's delete mark: real deletion
// only. The archived row's Delete permanently and the group header's Delete
// group are menu items, not icons.

// ---------------------------------------------------------------------------
// Archive, unarchive and permanent delete
// ---------------------------------------------------------------------------
// Inline removal shared by archive / unarchive / delete. The list never
// refetches. Grouped views repaint in place from the last-rendered list minus
// the session, with preview backfill, counts and Show-all toggle resync. The
// archived tab and the search overlay fall back to removing just the row node.
// When it was the session being viewed, the view moves to the first remaining
// rendered session.
async function removeSessionRowInline(sessionId) {
  forgetSessionFacts(sessionId);
  const repainted = Sidebar.removeSessionFromRenderedList(sessionId);
  if (!repainted) {
    const row = document.getElementById('session-' + sessionId);
    if (row) row.remove();
  }

  if (SESSION_ID !== sessionId) {
    updateSidebarHighlight(SESSION_ID);
    return;
  }
  let nextId = null;
  document.querySelectorAll('a[id^="session-"]').forEach(el => {
    const sid = el.id.slice('session-'.length);
    if (!nextId && sid && sid !== sessionId) nextId = sid;
  });
  if (nextId) {
    await switchSession(nextId);
  } else {
    renderNoActiveSessionView();
  }
}

// The full name of a session's row. The archive confirmation names the session by it, whole, where a
// Threads row's title drops its header's label. A session with no row on screen has no name to show, so
// the miss throws.
function sessionRowFullName(sessionId) {
  const nameEl = document.getElementById('session-' + sessionId)?.querySelector('.session-name');
  if (!nameEl) throw new Error('No sidebar row shows session ' + sessionId);
  return nameEl.title;
}

// Every archive control calls this: the row's Archive button (groups.js) and the touch row
// menu's Archive item (session-menus.js). It opens the confirmation, and only the
// confirmation's Archive answer sends the POST. Enter answers the confirmation too.
function archiveSession(id) {
  Sidebar.openConfirmDialog({
    heading: 'Archive session?',
    detail: sessionRowFullName(id),
    confirmLabel: 'Archive',
    confirmClass: 'bg-blue-600 hover:bg-blue-500',
    confirmOnEnter: true,
    onConfirm: () => sendArchive(id),
  });
}

async function sendArchive(id) {
  try {
    const res = await fetch(`/api/sessions/${id}/archive`, {
      method: 'POST',
      headers: JSON_HEADERS,
      body: JSON.stringify({request_id: crypto.randomUUID()}),
    });
    if (!res.ok) throw new Error(await refusalDetail(res, 'Archive failed'));
    await removeSessionRowInline(id);
  } catch (err) {
    console.error('Archive failed:', err);
    showToast(err.message, true);
  }
}

// The server's refusal sentence for the user, for archive, unarchive, permanent delete, and group rename and delete. A
// 409 refusal carries its blockers beside the message (the archive's: the nodes holding an unfinished run). A blocker
// the message already names is not repeated. A refusal with no body keeps the status line under the action's label.
async function refusalDetail(res, failedLabel) {
  let detail = `${failedLabel}: ${res.status}`;
  try {
    const body = await res.json();
    const d = body && body.detail;
    if (typeof d === 'string') {
      detail = d;
    } else if (d && typeof d === 'object') {
      detail = d.message || detail;
      const unnamed = Array.isArray(d.blockers) ? d.blockers.filter((blocker) => !detail.includes(blocker)) : [];
      if (unnamed.length) detail += '\n' + unnamed.join('\n');
    }
  } catch (err) {
    // A bodyless refusal keeps the status line.
  }
  return detail;
}

async function deleteSessionPermanently(sessionId) {
  const res = await fetch(`/api/sessions/${sessionId}/permanent`, { method: 'DELETE' });
  if (!res.ok) throw new Error(await refusalDetail(res, 'Permanent delete failed'));
  if (currentFilter === 'archived') archivedForgetSession(sessionId);
  await removeSessionRowInline(sessionId);
}

async function unarchiveSession(id) {
  try {
    const res = await fetch(`/api/sessions/${id}/unarchive`, { method: 'POST' });
    if (!res.ok) throw new Error(await refusalDetail(res, 'Unarchive failed'));
    // A task node's restore answers with the restored ids: the target plus
    // its archived ancestor chain, so the archived list drops them all. A
    // legacy session's restore answers with the session metadata. Its row is
    // the only one that leaves.
    let restored = [id];
    const body = await res.json().catch(() => null);  // an unreadable body keeps the single-row drop
    if (body && Array.isArray(body.restored)) restored = body.restored;
    if (currentFilter === 'archived') {
      restored.forEach(rid => archivedForgetSession(rid));
      await removeSessionRowInline(id);
      return;
    }
    switchSidebarFilter(currentFilter);
  } catch (err) {
    console.error('Unarchive failed:', err);
    showToast(err.message, true);
  }
}

// The one confirmation dialog the sidebar's actions open: archive and permanent delete. The caller gives the heading,
// the detail (plain text), the confirm button and what its confirm runs. Cancel, Escape and a click on the backdrop
// close it and run nothing. Enter runs the confirm only where confirmOnEnter is set. The detail caps its own height
// and scrolls. A session's name can run past a thousand characters, and the dialog would otherwise stand taller than
// the window, taking its heading and both buttons off screen.
const CONFIRM_OVERLAY_ID = 'confirm-overlay';
let confirmDialogKeyHandler = null;

function closeConfirmDialog() {
  document.getElementById(CONFIRM_OVERLAY_ID)?.remove();
  if (confirmDialogKeyHandler) {
    document.removeEventListener('keydown', confirmDialogKeyHandler);
    confirmDialogKeyHandler = null;
  }
}

function openConfirmDialog({iconKey = '', iconClass = '', heading, detail, confirmLabel, confirmClass,
    confirmOnEnter = false, onConfirm}) {
  closeConfirmDialog();

  const overlay = document.createElement('div');
  overlay.id = CONFIRM_OVERLAY_ID;
  overlay.className = MODAL_OVERLAY_CLASS;
  const icon = iconKey ? cbIcon(iconKey, 32, `${iconClass} mx-auto mb-3`) : '';
  // The buttons carry the sheet's dialog-action-btn class, which gives a phone's box 44 px
  // (sidebar-interactions.css).
  const okClass = `dialog-action-btn px-3 py-1.5 text-xs rounded-lg ${confirmClass} text-white transition-colors`;
  overlay.innerHTML = `
    <div class="${MODAL_DIALOG_CLASS} text-center"
         onclick="event.stopPropagation()">
      ${icon}
      <p class="text-sm font-semibold text-slate-200 mb-1">${escapeHtml(heading)}</p>
      <p class="text-xs text-slate-400 mb-4 break-words max-h-[70vh] overflow-y-auto">${escapeHtml(detail)}</p>
      <div class="flex gap-2 justify-center">
        <button id="confirm-cancel-btn" class="dialog-action-btn px-3 py-1.5 text-xs rounded-lg bg-slate-700 hover:bg-slate-600 text-slate-300 transition-colors">Cancel</button>
        <button id="confirm-ok-btn" class="${okClass}">${escapeHtml(confirmLabel)}</button>
      </div>
    </div>`;

  const confirm = () => {
    closeConfirmDialog();
    onConfirm();
  };
  overlay.querySelector('#confirm-cancel-btn').addEventListener('click', closeConfirmDialog);
  overlay.querySelector('#confirm-ok-btn').addEventListener('click', confirm);
  overlay.addEventListener('click', (e) => {
    if (e.target === overlay) closeConfirmDialog();
  });
  confirmDialogKeyHandler = (e) => {
    if (e.key === 'Escape') closeConfirmDialog();
    // A held Enter repeats keydown. Only the first press answers the dialog.
    if (confirmOnEnter && e.key === 'Enter' && !e.repeat) {
      e.preventDefault();
      confirm();
    }
  };
  document.addEventListener('keydown', confirmDialogKeyHandler);

  document.body.appendChild(overlay);
}

function confirmDeletePermanently(sessionId) {
  Sidebar.openConfirmDialog({
    iconKey: 'delete',
    iconClass: 'text-red-400',
    heading: 'Delete permanently?',
    detail: 'This will permanently delete this session and all its data. This cannot be undone.',
    confirmLabel: 'Delete',
    confirmClass: 'bg-red-600 hover:bg-red-500',
    onConfirm: async () => {
      try {
        await deleteSessionPermanently(sessionId);
      } catch (err) {
        console.error('Permanent delete failed:', err);
        showToast(err.message, true);
      }
    },
  });
}

// ---------------------------------------------------------------------------
// Group move, rename and delete
// ---------------------------------------------------------------------------
const GROUP_MODAL_OVERLAY_ID = 'group-modal-overlay';
let groupModalKeyHandler = null;

function closeGroupModal() {
  document.getElementById(GROUP_MODAL_OVERLAY_ID)?.remove();
  if (groupModalKeyHandler) {
    document.removeEventListener('keydown', groupModalKeyHandler);
    groupModalKeyHandler = null;
  }
}

async function showGroupSelector(sessionId, currentGroup) {
  // Fetch existing groups
  let groups = [];
  try {
    const res = await fetch('/api/sessions/groups');
    if (!res.ok) throw new Error(`Fetch groups failed: ${res.status}`);
    groups = await res.json();
  } catch (err) {
    console.error('Fetch groups failed:', err);
    return;
  }

  // Remove any existing modal
  closeGroupModal();

  const overlay = document.createElement('div');
  overlay.id = GROUP_MODAL_OVERLAY_ID;
  overlay.className = MODAL_OVERLAY_CLASS;

  const groupButtons = groups.map(g => {
    const isActive = g === currentGroup;
    const activeClass = isActive ? 'bg-purple-600/30 text-purple-300 border-purple-500/50' : 'bg-slate-700 hover:bg-slate-600 text-slate-300 border-transparent';
    return `<button data-group="${escapeHtmlAttr(g)}" class="dialog-choice-row w-full text-left px-3 py-2 rounded-lg text-sm border transition-colors ${activeClass}">${escapeHtml(g)}</button>`;
  }).join('');

  // The Remove group row keeps the group rows' slate-300 label. Slate-400 reads 4.04:1 on the
  // row's slate-700 fill, under the 4.5:1 floor for its 14px text. Slate-300 reads 6.97:1.
  // The dialog's close button carries close_button.html's modal-close-btn class. That macro's rule gives a
  // phone's close control its 44 px box, and index.html calls the macro, so the rule is already on this page.
  // Without a visible control the dialog's only exits are the backdrop and the Escape key, and a phone has no
  // Escape key.
  overlay.innerHTML = `
    <style>
      /* The New group name field draws its boundary at the 3:1 control floor on its slate-700 fill.
         #94a3b8 reads 4.04:1 there (slate-500 reads 2.18:1) and 5.71:1 on the slate-800 dialog. The
         #c084fc focus tone reads 3.92:1 on the fill, where purple-500 reads 2.62:1. The rule travels
         with this dialog's own markup, so it needs no rebuilt Tailwind sheet. */
      #new-group-input { border-color: #94a3b8 }
      #new-group-input:focus { border-color: #c084fc }
      /* The field may shrink below its default size of 20 columns, about 200 px. At that width the row with the Add
         button is 259 px in the dialog's 246 px content box, and Add crosses the right padding. */
      #new-group-input { min-width: 0 }
    </style>
    <div class="${MODAL_DIALOG_CLASS}"
         onclick="event.stopPropagation()">
      <div class="flex items-center justify-between gap-2 mb-3">
        <p class="text-sm text-slate-300 font-semibold">Set Group</p>
        <button id="group-modal-close" type="button" title="Close"
                class="text-slate-500 hover:text-slate-300 p-1 modal-close-btn">
          ${cbIcon('close', 16, 'block')}
        </button>
      </div>
      <div class="flex flex-col gap-1.5 mb-3 max-h-48 overflow-y-auto">
        ${currentGroup ? `<button data-group="" class="dialog-choice-row w-full text-left px-3 py-2 rounded-lg text-sm bg-slate-700 hover:bg-red-600/20 hover:text-red-300 text-slate-300 transition-colors">Remove group</button>` : ''}
        ${groupButtons}
      </div>
      <div class="flex gap-2">
        <input id="new-group-input" type="text" placeholder="New group name..."
               class="dialog-text-field flex-1 bg-slate-700 border rounded-lg px-3 py-1.5 text-sm text-slate-200 focus:outline-none">
        <button id="new-group-btn" class="dialog-action-btn px-3 py-1.5 text-sm rounded-lg bg-purple-600 hover:bg-purple-500 text-white transition-colors">Add</button>
      </div>
    </div>`;

  // Handle existing group clicks
  overlay.querySelectorAll('[data-group]').forEach(btn => {
    btn.addEventListener('click', () => {
      const group = btn.dataset.group || null;
      closeGroupModal();
      setSessionGroup(sessionId, group);
    });
  });

  overlay.querySelector('#group-modal-close').addEventListener('click', closeGroupModal);

  // Handle new group
  const addNewGroup = () => {
    const input = document.getElementById('new-group-input');
    const name = input.value.trim();
    if (!name) return;
    closeGroupModal();
    setSessionGroup(sessionId, name);
  };
  overlay.querySelector('#new-group-btn').addEventListener('click', addNewGroup);
  overlay.querySelector('#new-group-input').addEventListener('keydown', (e) => {
    if (e.key === 'Enter') addNewGroup();
    if (e.key === 'Escape') closeGroupModal();
  });

  // Close on overlay click
  overlay.addEventListener('click', (e) => {
    if (e.target === overlay) closeGroupModal();
  });
  // Close on Escape. The handler is a field rather than a local so that every close path, the backdrop and
  // the dialog's own buttons included, unregisters it. A local would keep one listener per open until a
  // later Escape press retires the whole pile.
  groupModalKeyHandler = (e) => {
    if (e.key === 'Escape') closeGroupModal();
  };
  document.addEventListener('keydown', groupModalKeyHandler);

  document.body.appendChild(overlay);
  document.getElementById('new-group-input').focus();
}

async function setSessionGroup(sessionId, group) {
  try {
    const res = await fetch(`/api/sessions/${sessionId}/group`, {
      method: 'POST',
      headers: JSON_HEADERS,
      body: JSON.stringify({group}),
    });
    if (!res.ok) throw new Error(`Set group failed: ${res.status}`);
    if (currentFilter === 'archived') {
      // The archived view updates the row and filter-strip counts in place.
      // A refetch would rebuild the whole paginated list.
      applyArchivedGroupChange(sessionId, group);
      return;
    }
    switchSidebarFilter(currentFilter);
  } catch (err) {
    console.error('Set group failed:', err);
  }
}

// The group menu calls these without awaiting them, so a failure is caught here and shown in a toast above the
// composer: the default toast position covers the composer's input. An uncaught rejection would leave the page
// unchanged with no message.
async function renameGroup(oldName) {
  const newName = prompt(`Rename group "${oldName}" to:`, oldName);
  if (!newName || newName.trim() === '' || newName.trim() === oldName) return;
  try {
    const res = await fetch('/api/sessions/groups/rename', {
      method: 'POST',
      headers: JSON_HEADERS,
      body: JSON.stringify({old_name: oldName, new_name: newName.trim()}),
    });
    if (!res.ok) throw new Error(await refusalDetail(res, 'Rename group failed'));
    switchSidebarFilter(currentFilter);
  } catch (err) {
    console.error('Rename group failed:', err);
    showToast(err.message, true, {aboveComposer: true});
  }
}

async function deleteGroup(groupName) {
  if (!confirm(`Remove group "${groupName}"? Sessions will be ungrouped.`)) return;
  try {
    const res = await fetch('/api/sessions/groups/delete', {
      method: 'POST',
      headers: JSON_HEADERS,
      body: JSON.stringify({group: groupName}),
    });
    if (!res.ok) throw new Error(await refusalDetail(res, 'Delete group failed'));
    switchSidebarFilter(currentFilter);
  } catch (err) {
    console.error('Delete group failed:', err);
    showToast(err.message, true, {aboveComposer: true});
  }
}

// ---------------------------------------------------------------------------
// The pending-trigger bell
// ---------------------------------------------------------------------------
// The bell's click: open the session like a row click does, and expand its
// tray once it lands. On the already-open session the tray expands in place.
function openPendingTriggers(sid) {
  if (!expandPendingTriggersTray(sid)) switchSession(sid);
}

// The session rows' archive and unarchive buttons (groups.js) and the
// pending-trigger bell (status.js).
registerSidebarControl('archiveSession', archiveSession);
registerSidebarControl('unarchiveSession', unarchiveSession);
registerSidebarControl('openPendingTriggers', openPendingTriggers);

const GLOBALS = {
  archiveSession,
  unarchiveSession,
  confirmDeletePermanently,
  showGroupSelector,
  renameGroup,
  deleteGroup,
  openPendingTriggers,
};
const SIDEBAR_ONLY = {
  removeSessionRowInline,
  deleteSessionPermanently,
  openConfirmDialog,
  setSessionGroup,
  modalChrome: {overlay: MODAL_OVERLAY_CLASS, dialog: MODAL_DIALOG_CLASS},
};
Sidebar.wire(GLOBALS, SIDEBAR_ONLY);

})();
