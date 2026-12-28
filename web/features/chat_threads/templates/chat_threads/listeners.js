// The session listener's transcript events, Settings-menu entries and server calls (chat_threads). A session listens to
// any number of Slack, Discord or Feishu places and GitHub pull requests: its row's Settings menu adds or edits them
// (Add listener… and Edit listener…), the dialog attaches a link (Save) or removes one place (Remove), and the
// listener's events draw in the transcript. The header pill, the sidebar line and the dialog are drawn by
// listener-ui.js. The server writes the events and the overlay: this file names no platform.

// The Settings menu's row facts: the places a row listens to, and the session's name and archived state, ride the
// Settings button as data attributes. The items read them back at click time, so the dialog needs no sidebar DOM.
function listenerRowAttrs(s) {
  const attrs = {listenerSessionName: s.name, listenerArchived: s.status === 'archived' ? 'true' : 'false'};
  if (s.listeners) attrs.listenerPlaces = JSON.stringify(s.listeners);
  return attrs;
}

// The Settings menu's listener item: Edit listener… for a row that listens to a place, and Add listener… for one that
// listens to none. The dialog always takes a pull request link.
function listenerMenuItems(attrs, sessionId) {
  const listeners = attrs.listenerPlaces ? JSON.parse(attrs.listenerPlaces) : [];
  const edit = listeners.length > 1 ? 'Edit listeners…' : 'Edit listener…';
  return [{
    label: listeners.length ? edit : 'Add listener…',
    onSelect: () => openListenerDialog({
      id: sessionId,
      name: attrs.listenerSessionName,
      listeners,
      archived: attrs.listenerArchived === 'true',
    }),
  }];
}

// The dialog's session, while it is open: its Save and Remove act on it.
function listenerDialogSessionId() {
  return listenerDialog.id;
}

// A dialog request that is refused, or that gets no answer, shows why in the dialog and returns false. The error is
// written after the pending state ends, because ending it redraws the dialog.
async function sendListenerRequest(url, options, failedLabel) {
  let res = null;
  let failure = null;
  setListenerRequestPending(true);
  try {
    res = await fetch(url, options);
  } catch (err) {
    console.error(failedLabel + ':', err);
    failure = `${failedLabel}: ${err.message}`;
  } finally {
    setListenerRequestPending(false);
  }
  if (res && !res.ok) failure = await refusalDetail(res, failedLabel);
  if (failure !== null) showListenerError(failure);
  return failure === null;
}

// Save: the link adds its place to the session, and moves the place when another session holds it. A refusal
// (the link names no place, the place cannot be read) stays in the dialog with the server's reason.
async function saveListenerDialog() {
  if (document.getElementById('listener-save-btn').disabled) return;
  const sessionId = listenerDialogSessionId();
  const link = document.getElementById('listener-link').value.trim();
  const saved = await sendListenerRequest(`/api/sessions/${sessionId}/listener`, {
    method: 'PUT',
    headers: JSON_HEADERS,
    body: JSON.stringify({link, move: true}),
  }, 'Save failed');
  if (saved) listenerChanged(sessionId);
}

async function removeListenerDialog(index) {
  const sessionId = listenerDialogSessionId();
  const {platform, place} = listenerDialog.listeners[index];
  const query = new URLSearchParams({platform, place});
  const removed = await sendListenerRequest(`/api/sessions/${sessionId}/listener?${query}`,
    {method: 'DELETE'}, 'Remove failed');
  if (removed) listenerChanged(sessionId);
}

// After a change the rows re-read: the Workspace memory holds the old overlay, and a search or the archived view
// refetches the same way a group change does. The header pill follows the change when the session is the displayed one.
function listenerChanged(sessionId) {
  closeListenerDialog();
  Sidebar.invalidateWorkspaceMemory();
  refetchSessionList();
  refreshDisplayedListener(sessionId).catch(reportListenerRefreshError);
}

// The transcript's listener events, which Everything draws and For you leaves out. A `listener` message names one move
// of the place from its fields: the kind, the label, the scope, the count of waiting messages, and the other session. A
// departure names the session the place went to, and that name links to it.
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
        + (msg.scope === 'channel' ? 'channel' : msg.scope === 'pull_request' ? 'pull request' : 'thread')
        + ' now goes to <a class="text-blue-400" href="/?session=' + encodeURIComponent(msg.other_session_id) + '">'
        + escapeHtml(msg.other_session_name) + '</a>' + when + ' · ' + waiting + ' moved with it';
      break;
    case 'removed':
      body = '<b class="text-slate-200 font-semibold">Listener removed</b> · ' + label
        + (msg.scope === 'channel' ? ' · whole channel' : '') + when + ' · '
        + (msg.count === 0 ? 'no message was waiting' : waiting + ' withdrawn');
      break;
    case 'not_found':
      body = '<b class="text-slate-200 font-semibold">Listener removed</b> · ' + label + when
        + ' · GitHub answers that it does not exist';
      break;
    // Events stored by a session that could hold one place only.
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
