// The session listener controls (chat_threads). A session listens to one Slack, Discord or Feishu place: its row's
// Settings menu adds or edits the listener (Add listener… and Edit listener…), a row that listens shows a Listening
// line under its time line, the dialog attaches a link (Save) or removes the listener (Remove), and the listener's
// events draw in the transcript. The server answers the row overlay (`listener`: label and scope) and each event's
// fields, so this file reads no event text. The server writes the events and the overlay: this file names no
// platform.

// The Listening line under a row that listens to a place.
function listeningLineHtml(s) {
  if (!s.listener) return '';
  const text = 'Listening · ' + s.listener.label + ' · ' + s.listener.scope;
  return '<span class="block text-xs text-green-300 break-words" title="' + escapeHtmlAttr(text) + '">'
    + escapeHtml(text) + '</span>';
}

// The Settings menu's listener items: the place a row listens to rides the Settings button as data attributes, so the
// item names Edit listener… and the dialog shows the place. A row that listens to none names Add listener….
function listenerMenuItems(attrs, sessionId) {
  const current = attrs.listenerLabel ? {label: attrs.listenerLabel, scope: attrs.listenerScope} : null;
  return [{
    label: current ? 'Edit listener…' : 'Add listener…',
    onSelect: () => openListenerDialog(sessionId, current),
  }];
}

// The dialog's session, and the place it listens to (null when none). Save and Remove act on the session.
let listenerDialogSessionId = null;

function listenerScopeText(scope) {
  return scope === 'channel' ? 'whole channel' : 'thread';
}

function openListenerDialog(sessionId, current) {
  listenerDialogSessionId = sessionId;
  const editing = current !== null;
  document.getElementById('listener-modal-title').textContent = editing ? 'Edit listener' : 'Add listener';
  document.getElementById('listener-modal-session').textContent =
    document.getElementById('session-' + sessionId).querySelector('.session-name').textContent;
  const currentLine = document.getElementById('listener-current');
  currentLine.classList.toggle('hidden', !editing);
  currentLine.textContent = editing ? 'Listening · ' + current.label + ' · ' + listenerScopeText(current.scope) : '';
  document.getElementById('listener-label-add').classList.toggle('hidden', editing);
  document.getElementById('listener-label-edit').classList.toggle('hidden', !editing);
  document.getElementById('listener-remove-btn').classList.toggle('hidden', !editing);
  document.getElementById('listener-link').value = '';
  showListenerError('');
  document.getElementById('listener-modal').classList.remove('hidden');
  document.getElementById('listener-link').focus();
}

function closeListenerDialog() {
  listenerDialogSessionId = null;
  document.getElementById('listener-modal').classList.add('hidden');
}

function showListenerError(text) {
  const box = document.getElementById('listener-error');
  box.textContent = text;
  box.classList.toggle('hidden', text === '');
}

// After a change the rows re-read: the Workspace memory holds the old overlay, and a search or the archived view
// refetches the same way a group change does.
function listenerChanged() {
  closeListenerDialog();
  Sidebar.invalidateWorkspaceMemory();
  refetchSessionList();
}

// Save: the link attaches its place to the session, and moves the place when another session holds it. A refusal
// (the link names no place, the place cannot be read) stays in the dialog with the server's reason.
async function saveListenerDialog() {
  const sessionId = listenerDialogSessionId;
  const link = document.getElementById('listener-link').value.trim();
  const res = await fetch(`/api/sessions/${sessionId}/listener`, {
    method: 'PUT',
    headers: JSON_HEADERS,
    body: JSON.stringify({link, move: true}),
  });
  if (!res.ok) {
    showListenerError(await refusalDetail(res, 'Save failed'));
    return;
  }
  listenerChanged();
}

async function removeListenerDialog() {
  const sessionId = listenerDialogSessionId;
  const res = await fetch(`/api/sessions/${sessionId}/listener`, {method: 'DELETE'});
  if (!res.ok) {
    showListenerError(await refusalDetail(res, 'Remove failed'));
    return;
  }
  listenerChanged();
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
      body = '<b class="text-white font-semibold">Listener moved</b> · this ' + (msg.scope === 'channel' ? 'channel' : 'thread')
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
registerSessionRowNote(listeningLineHtml);
registerSessionMenuItems({
  rowAttrs: (s) => (s.listener ? {listenerLabel: s.listener.label, listenerScope: s.listener.scope} : {}),
  items: listenerMenuItems,
  archivedItems: listenerMenuItems,
  last: true,
});
Chat.registerMessageRoleRenderer('listener', listenerEventHtml);
