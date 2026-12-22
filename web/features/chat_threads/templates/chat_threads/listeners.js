// The session listener's transcript events, Settings-menu entries and server calls (chat_threads). A session listens to
// one Slack, Discord or Feishu place: its row's Settings menu adds or edits the listener (Add listener… and Edit
// listener…), the dialog attaches a link (Save) or removes the listener (Remove), and the listener's events draw in the
// transcript. The header pill, the sidebar line and the dialog are drawn by listener-ui.js. The server writes the
// events and the overlay: this file names no platform.

// The Settings menu's row facts: the place a row listens to, and the session's name and archived state, ride the
// Settings button as data attributes. The items read them back at click time, so the dialog needs no sidebar DOM.
function listenerRowAttrs(s) {
  const attrs = {listenerSessionName: s.name, listenerArchived: s.status === 'archived' ? 'true' : 'false'};
  if (s.listener) {
    attrs.listenerPlatform = s.listener.platform;
    attrs.listenerLabel = s.listener.label;
    attrs.listenerScope = s.listener.scope;
  }
  return attrs;
}

// The Settings menu's listener item: Edit listener… names the place the row listens to, and Add listener… a row that
// listens to none. With no chat platform configured the dialog takes no link, so only Edit, which removes, is offered.
function listenerMenuItems(attrs, sessionId) {
  const current = attrs.listenerLabel
    ? {platform: attrs.listenerPlatform, label: attrs.listenerLabel, scope: attrs.listenerScope}
    : null;
  if (!current && !document.getElementById('listener-modal').dataset.platforms) return [];
  return [{
    label: current ? 'Edit listener…' : 'Add listener…',
    onSelect: () => openListenerDialog({
      id: sessionId,
      name: attrs.listenerSessionName,
      listener: current,
      archived: attrs.listenerArchived === 'true',
    }),
  }];
}

// The dialog's session, while it is open, and the place its Save and Remove act on.
function listenerDialogSessionId() {
  return listenerDialog.id;
}

// Save: the link attaches its place to the session, and moves the place when another session holds it. A refusal
// (the link names no place, the place cannot be read) stays in the dialog with the server's reason.
async function saveListenerDialog() {
  if (document.getElementById('listener-save-btn').disabled) return;
  const sessionId = listenerDialogSessionId();
  const link = document.getElementById('listener-link').value.trim();
  let res;
  setListenerRequestPending(true);
  try {
    res = await fetch(`/api/sessions/${sessionId}/listener`, {
      method: 'PUT',
      headers: JSON_HEADERS,
      body: JSON.stringify({link, move: true}),
    });
  } finally {
    setListenerRequestPending(false);
  }
  if (!res.ok) {
    showListenerError(await refusalDetail(res, 'Save failed'));
    return;
  }
  listenerChanged(sessionId);
}

async function removeListenerDialog() {
  const sessionId = listenerDialogSessionId();
  let res;
  setListenerRequestPending(true);
  try {
    res = await fetch(`/api/sessions/${sessionId}/listener`, {method: 'DELETE'});
  } finally {
    setListenerRequestPending(false);
  }
  if (!res.ok) {
    showListenerError(await refusalDetail(res, 'Remove failed'));
    return;
  }
  listenerChanged(sessionId);
}

// After a change the rows re-read: the Workspace memory holds the old overlay, and a search or the archived view
// refetches the same way a group change does. The header pill follows the change when the session is the displayed one.
function listenerChanged(sessionId) {
  closeListenerDialog();
  Sidebar.invalidateWorkspaceMemory();
  refetchSessionList();
  refreshDisplayedListener(sessionId).catch(reportListenerRefreshError);
}

// The transcript's listener events. A `listener` message names one move of the place from its fields: the kind, the
// label, the scope, the count of waiting messages, and the other session. A departure names the session the place went
// to, and that name links to it.
function listenerEventHtml(msg) {
  const moved = msg.kind === 'moved_away' || msg.kind === 'moved_here';
  const palette = moved
    ? 'border-amber-700 bg-amber-900/20 text-amber-200'
    : 'border-slate-700 bg-slate-800 text-slate-400';
  const waiting = msg.count === 1 ? '1 waiting message' : msg.count + ' waiting messages';
  const when = msg.timestamp ? ' · ' + escapeHtml(formatBubbleTime(msg.timestamp)) : '';
  const label = escapeHtml(msg.label);
  let body;
  switch (msg.kind) {
    case 'attached':
      body = '<b class="text-slate-200 font-semibold">Listening</b> · ' + label
        + (msg.scope === 'channel' ? ' · whole channel' : '') + when;
      break;
    case 'moved_here':
      body = '<b class="text-white font-semibold">Listener moved here</b> · ' + label + when
        + ' · ' + waiting + ' moved with it';
      break;
    case 'moved_away':
      body = '<b class="text-white font-semibold">Listener moved</b> · this '
        + (msg.scope === 'channel' ? 'channel' : 'thread')
        + ' now goes to <a class="text-blue-400" href="/?session=' + encodeURIComponent(msg.other_session_id) + '">'
        + escapeHtml(msg.other_session_name) + '</a>' + when + ' · ' + waiting + ' moved with it';
      break;
    case 'removed':
      body = '<b class="text-slate-200 font-semibold">Listener removed</b> · ' + label
        + (msg.scope === 'channel' ? ' · whole channel' : '') + when + ' · '
        + (msg.count === 0 ? 'no message was waiting' : waiting + ' withdrawn');
      break;
    case 'switched':
      body = '<b class="text-slate-200 font-semibold">Listener removed</b> · ' + label
        + ' · this session switched to another place' + when + ' · '
        + (msg.count === 0 ? 'no message was waiting' : waiting + ' withdrawn');
      break;
    default:
      throw new Error('Unknown listener event kind: ' + msg.kind);
  }
  return Chat.openMessageWrapper('w-full', msg)
    + '<div class="text-xs rounded-lg border px-3 py-1.5 break-words ' + palette + '">' + body + '</div></div>';
}

// Registrations run at page parse, before the session list paints: the row line and the Settings items are read on each
// paint, and the role renderer on each transcript paint. The listener items list last in a row's Settings menu.
registerSessionRowNote(sidebarListenerNote);
registerSessionMenuItems({
  rowAttrs: listenerRowAttrs,
  items: listenerMenuItems,
  archivedItems: listenerMenuItems,
  last: true,
});
Chat.registerMessageRoleRenderer('listener', listenerEventHtml);
