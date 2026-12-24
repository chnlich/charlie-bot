// The Task & context dialog's sections for a session that listens to places or is bound to a chat thread. The listener
// section reads the live overlay the session carries, and the channel binding section shows the platform origin the
// session stores. Both are read-only: the listener is changed from the Settings menu, and the binding on the platform.
//
// Each platform names its stored origin field and the origin keys the section shows, in display order. A key the
// stored origin does not hold is not shown: a Feishu thread id is absent until the bot's first reply creates it.
const CHANNEL_BINDING_ORIGINS = [
  {
    platform: 'slack',
    origin: 'slack_origin',
    keys: [['team_id', 'Team'], ['channel_id', 'Channel'], ['thread_ts', 'Thread']],
  },
  {
    platform: 'discord',
    origin: 'discord_origin',
    keys: [['guild_id', 'Guild'], ['parent_channel_id', 'Channel'], ['thread_id', 'Thread']],
  },
  {
    platform: 'feishu',
    origin: 'feishu_origin',
    keys: [['tenant_key', 'Tenant'], ['chat_id', 'Chat'], ['root_id', 'Root message'], ['thread_id', 'Thread']],
  },
];

// One platform's section: its platform, the stored origin keys it holds, and the session's creation time.
function channelBindingSection(entry, origin, session) {
  const platform = Chat.platformLabel(entry.platform);
  const keyRows = entry.keys
    .filter(([key]) => origin[key] !== undefined && origin[key] !== null)
    .map(([key, label]) => Sidebar.taskContextField(
        label, `<span class="font-mono">${escapeHtml(String(origin[key]))}</span>`));
  const rows = [
    Sidebar.taskContextField('Platform', escapeHtml(platform)),
    ...keyRows,
    Sidebar.taskContextField('Created', escapeHtml(formatTimeLabel(session.created_at))),
  ].join('');
  return `<div class="space-y-3">
    <div class="text-xs font-semibold uppercase tracking-wide text-slate-400">Channel binding</div>
    <div class="space-y-3">${rows}</div>
    <div class="text-xs text-slate-400">Read-only: the binding is managed in ${escapeHtml(platform)}.</div>
  </div>`;
}

// The listener section of a session that listens to places: each place's platform, name and scope, and the paused note
// while the session is archived.
function listenerSection(listeners, archived) {
  const places = listeners.map((listener) => '<div class="space-y-3">' + [
    Sidebar.taskContextField('Platform', escapeHtml(Chat.platformLabel(listener.platform))),
    Sidebar.taskContextField('Place', escapeHtml(listener.label)),
    Sidebar.taskContextField('Scope', escapeHtml(listenerScopeText(listener.scope))),
  ].join('') + '</div>').join('');
  const paused = archived ? escapeHtml(LISTENER_ARCHIVED_TITLE) + '. ' : '';
  return `<div class="space-y-3">
    <div class="text-xs font-semibold uppercase tracking-wide text-slate-400">${listeners.length > 1 ? 'Listeners' : 'Listener'}</div>
    ${places}
    <div class="text-xs text-slate-400">${paused}Read-only: change it from the session's Settings menu.</div>
  </div>`;
}

// The dialog's section loader for one session: its listener section, then the binding sections of the platform origins
// it stores. A session with neither gets ''. A failed session read rejects, and the dialog shows the error.
async function loadChannelBindingSection(sessionId) {
  const res = await fetch('/api/sessions/' + sessionId);
  if (!res.ok) throw new Error(`session fetch failed: ${res.status}`);
  const session = await res.json();
  const listener = session.listeners ? listenerSection(session.listeners, session.archived === true) : '';
  const bindings = CHANNEL_BINDING_ORIGINS
    .filter((entry) => session[entry.origin])
    .map((entry) => channelBindingSection(entry, session[entry.origin], session))
    .join('');
  return listener + bindings;
}

// A bound session's Task & context dialog shows the Channel binding section.
registerTaskContextSection(loadChannelBindingSection);
