// The session listener's web controls (chat_threads): the header pill of the displayed session, the listener line
// under a sidebar row, and the Add or Edit listener dialog. Each draws a session's `listener` overlay, {platform,
// label, scope}, which the server answers on every session read. A session that listens to no place has no `listener`
// key.
//
// The header pill reads the session the page loaded: the session-header-seed event paints it before the engine mounts,
// the session-rendered event re-reads it, a listener event in the displayed session's stream re-reads it, and an
// archive in this tab updates it at once. No control keeps a stale place.
//
// The dialog's link preview says which platform and scope a link names. It is a preview only: Save sends the link, and
// the server's answer decides whether the link is accepted.

const LISTENER_ARCHIVED_TITLE = 'Archived: listener paused until reopened';

// The header's listener state: the displayed session's id, name, place and archived flag, from the session the page
// loaded. Null until a session has rendered.
let listenerHeader = null;

// A channel listener follows the whole channel; a thread listener follows one thread of it.
function listenerScopeText(scope) {
  return scope === 'channel' ? 'whole channel' : 'single thread';
}

// The scope words that come before a place's name on the pill and the sidebar line.
function listenerScopeWords(scope) {
  return scope === 'channel' ? 'all of' : '1 thread in';
}

// The hover sentence: what reaches the session.
function listenerScopeSentence(scope) {
  return scope === 'channel'
    ? 'The whole channel reaches the session.'
    : 'Only new messages of this one thread reach the session.';
}

// The place's name for the pill and the sidebar line: the label without its platform word, and for a thread listener
// without the thread or topic word and id its label adds. `Slack #alerts thread 1796.0` reads as `#alerts`,
// `Feishu Team topic om_1` as `Team`, and `Discord thread Standup` as `Standup`. The hover title keeps the full label.
function listenerShortLabel(listener) {
  const prefix = Chat.platformLabel(listener.platform) + ' ';
  const bare = listener.label.startsWith(prefix) ? listener.label.slice(prefix.length) : listener.label;
  if (listener.scope !== 'thread') return bare;
  return bare.replace(/^thread /, '').replace(/ (thread|topic) \S+$/, '');
}

// A label's hover title: the scope sentence, then the full label and its state.
function listenerTitle(listener, state) {
  return listenerScopeSentence(listener.scope) + ' ' + listener.label + ' · ' + state;
}

// The header pill: the radio icon, the platform badge, the scope words, and the place's name. An archived session's pill
// shows the muted pause icon in place of the radio icon, with no text for its state (T1335); its title says the listener
// is paused and carries the full label.
function listenerPillHtml(listener, archived) {
  const state = archived ? LISTENER_ARCHIVED_TITLE : 'Listening';
  const title = listenerTitle(listener, state) + ' (click to edit)';
  const icon = archived
    ? '<span class="lp-pause" title="' + escapeHtmlAttr(LISTENER_ARCHIVED_TITLE) + '">'
      + cbIcon('listener-paused', 11) + '</span>'
    : cbIcon('listener', 12);
  return '<button type="button" class="listener-pill' + (archived ? ' paused' : '') + '" title="'
    + escapeHtmlAttr(title) + '" onclick="openDisplayedListenerDialog()">' + icon
    + Chat.platformBadgeHtml(listener.platform)
    + '<span class="lp-scope">' + listenerScopeWords(listener.scope) + '</span>'
    + '<span class="lp-label">' + escapeHtml(listenerShortLabel(listener)) + '</span></button>';
}

// The header slot's answer: the displayed session's pill when it listens to a place, and '' otherwise, so an unbound
// session shows no listener control.
function listenerHeaderHtml() {
  if (listenerHeader === null || listenerHeader.id !== composerTargetSession().id) return '';
  if (listenerHeader.listener === null) return '';
  return listenerPillHtml(listenerHeader.listener, listenerHeader.archived);
}

registerHeaderSlot(listenerHeaderHtml);

// The listener line under a sidebar row, on one line: the platform's dot, the scope words, and the place's name, which is
// cut at the row's width. A Threads row draws none, since its group header and title already name the place. An
// archived row draws the pause icon and no text (T1335), and its title says the listener is paused.
function sidebarListenerNote(s, filter) {
  if (!s.listener || filter === 'threads') return '';
  const listener = s.listener;
  const scope = '<span class="ln-scope">' + listenerScopeWords(listener.scope) + '</span>';
  const name = '<span class="ln-text">' + escapeHtml(listenerShortLabel(listener)) + '</span>';
  if (s.status === 'archived') {
    return '<span class="listener-note paused" title="' + escapeHtmlAttr(listenerTitle(listener, LISTENER_ARCHIVED_TITLE))
      + '"><span class="ln-pause">' + cbIcon('listener-paused', 11) + '</span>' + scope + name + '</span>';
  }
  return '<span class="listener-note" title="' + escapeHtmlAttr(listenerTitle(listener, 'Listening')) + '">'
    + cbIcon('listener', 12) + cbIcon('dot', 6, 'ln-dot ' + listener.platform) + scope + name + '</span>';
}

// Takes the listener and the archived state of a session the page read, and repaints the header when it is the
// displayed one. A session read names its archive state in `archived`; its `status` is the work state, which an
// archived session keeps as active.
function setListenerHeader(session) {
  listenerHeader = {
    id: session.id,
    name: session.name,
    listener: session.listener ?? null,
    archived: session.archived === true,
  };
  repaintDisplayedSessionHeader();
}

// Re-reads a session's listener and paints the header pill when the session is the displayed one. A change made here,
// in another tab, or by a move elsewhere reaches the pill this way.
async function refreshDisplayedListener(sessionId) {
  if (sessionId !== composerTargetSession().id) return;
  const res = await fetch(`/api/sessions/${sessionId}`);
  if (!res.ok) throw new Error(await refusalDetail(res, 'Session read failed'));
  const session = await res.json();
  if (sessionId !== composerTargetSession().id) return;
  setListenerHeader(session);
}

function reportListenerRefreshError(error) {
  showToast(error.message, true);
}

// renderSessionView announces the session before the engine mounts, and the header paints its listener place from it
// there, so the header's height is final when the list is pinned.
document.addEventListener('charliebot:session-header-seed', (event) => {
  setListenerHeader(event.detail.session);
});

// The rendered session carries no archive state, so the header is read again from the session read, which names it.
document.addEventListener('charliebot:session-rendered', (event) => {
  refreshDisplayedListener(event.detail.session.id).catch(reportListenerRefreshError);
});

// A listener event in the displayed session's stream (a move, an attach or a removal, here or elsewhere) re-reads
// the place.
document.addEventListener('charliebot:message-received', (event) => {
  if (event.detail.role !== 'listener') return;
  refreshDisplayedListener(composerTargetSession().id).catch(reportListenerRefreshError);
});

// The archive in this tab: the displayed session's pill turns to the paused icon at once, without a re-read.
document.addEventListener('charliebot:session-archived', (event) => {
  if (listenerHeader === null || listenerHeader.id !== event.detail.sessionId) return;
  listenerHeader.archived = true;
  repaintDisplayedSessionHeader();
});

// The unarchive in this tab: the displayed session's pill returns to the live icon at once, without a re-read.
document.addEventListener('charliebot:session-unarchived', (event) => {
  if (listenerHeader === null || listenerHeader.id !== event.detail.sessionId) return;
  listenerHeader.archived = false;
  repaintDisplayedSessionHeader();
});

// The dialog's session, {id}, while it is open; null while it is closed. Save and Remove act on this session.
let listenerDialog = null;
// Whether a Save or Remove request is in flight. The dialog's actions wait for its answer.
let listenerRequestPending = false;

// The link's platform and scope as its form names them, for the preview only. The server reads the link when Save sends
// it. An empty link is idle; a link of no known form is an error.
function parseListenerLinkClient(raw) {
  const link = (raw || '').trim();
  if (link === '') return {kind: 'idle'};
  const slack = link.match(/^https?:\/\/[a-z0-9-]+\.slack\.com\/archives\/[A-Za-z0-9]+(\/p\d{16})?(\?.*)?$/i);
  if (slack) {
    const thread = slack[1] !== undefined || /[?&]thread_ts=/.test(link);
    return {kind: 'ok', platform: 'slack', scope: thread ? 'thread' : 'channel'};
  }
  // A Discord link names its channel whether or not it names a message, so the place is the whole channel.
  if (/^https?:\/\/([a-z0-9-]+\.)?discord\.com\/channels\/\d+\/\d+(\/\d+)?([?#].*)?$/i.test(link)) {
    return {kind: 'ok', platform: 'discord', scope: 'channel'};
  }
  // A Feishu link names its chat by an `oc_` id; an `om_` message id names the topic the link reads.
  if (/^https?:\/\/([a-z0-9-]+\.)*(feishu\.cn|larksuite\.com)(:\d+)?\//i.test(link) && /oc_[A-Za-z0-9_]+/.test(link)) {
    return {kind: 'ok', platform: 'feishu', scope: /om_[A-Za-z0-9_]+/.test(link) ? 'thread' : 'channel'};
  }
  return {kind: 'err'};
}

// Shows what the typed link names, and enables Save only for a link of a known form with no request in flight.
function updateListenerPreview() {
  const parsed = parseListenerLinkClient(document.getElementById('listener-link').value);
  const preview = document.getElementById('listener-preview');
  if (parsed.kind === 'ok') {
    preview.className = 'listener-preview';
    preview.innerHTML = Chat.platformBadgeHtml(parsed.platform)
      + '<span>Detected: <b>' + escapeHtml(Chat.platformLabel(parsed.platform)) + ' · '
      + listenerScopeText(parsed.scope) + '</b></span>';
  } else if (parsed.kind === 'err') {
    preview.className = 'listener-preview err';
    // The configured platforms' names, which the dialog carries in its data-platforms attribute.
    preview.textContent = 'Not a ' + document.getElementById('listener-modal').dataset.platforms
      + ' channel or message link.';
  } else {
    preview.className = 'listener-preview';
    preview.textContent = '';
  }
  document.getElementById('listener-save-btn').disabled = parsed.kind !== 'ok' || listenerRequestPending;
  document.getElementById('listener-remove-btn').disabled = listenerRequestPending;
}

function setListenerRequestPending(pending) {
  listenerRequestPending = pending;
  updateListenerPreview();
}

function showListenerError(text) {
  const box = document.getElementById('listener-error');
  box.textContent = text;
  box.classList.toggle('hidden', text === '');
}

// The current listener card: the platform, the scope, the place's label, and a note while the session is archived.
function fillListenerCard(listener, archived) {
  const card = document.getElementById('listener-current');
  card.classList.toggle('hidden', listener === null);
  if (listener === null) return;
  document.getElementById('listener-card-platform').innerHTML = Chat.platformBadgeHtml(listener.platform);
  document.getElementById('listener-card-scope').textContent = listenerScopeText(listener.scope);
  document.getElementById('listener-card-label').textContent = listener.label;
  const note = document.getElementById('listener-card-archived');
  note.classList.toggle('hidden', !archived);
  note.textContent = LISTENER_ARCHIVED_TITLE + '. Reopen the session to resume.';
}

// Opens the dialog for one session, {id, name, listener, archived}: Add when it listens to no place, Edit when it does.
function openListenerDialog(session) {
  listenerDialog = {id: session.id};
  const editing = session.listener !== null;
  document.getElementById('listener-modal-title').textContent = editing ? 'Edit listener' : 'Add listener';
  document.getElementById('listener-modal-session').textContent = session.name;
  fillListenerCard(session.listener, session.archived);
  document.getElementById('listener-label-add').classList.toggle('hidden', editing);
  document.getElementById('listener-label-edit').classList.toggle('hidden', !editing);
  document.getElementById('listener-link').value = '';
  showListenerError('');
  updateListenerPreview();
  document.getElementById('listener-modal').classList.remove('hidden');
  document.getElementById('listener-link').focus();
}

// The dialog for the session the page displays, opened from its header pill.
function openDisplayedListenerDialog() {
  openListenerDialog(listenerHeader);
}

function closeListenerDialog() {
  listenerDialog = null;
  document.getElementById('listener-modal').classList.add('hidden');
}

// A click on the backdrop closes the dialog; a click inside its box does not reach the backdrop's own target.
function closeListenerDialogOnBackdrop(event) {
  if (event.target === event.currentTarget) closeListenerDialog();
}

document.addEventListener('keydown', (event) => {
  if (event.key === 'Escape' && listenerDialog !== null) closeListenerDialog();
});
