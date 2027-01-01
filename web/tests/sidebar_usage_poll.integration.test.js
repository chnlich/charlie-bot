const assert = require('node:assert/strict');
const test = require('node:test');
const {loadPageTimersOnce} = require('./websocket_context_stub');

const { loadScripts } = require('./lib/static_sources');
const { createElement } = require('./lib/dom_vm');
const { escapeHtml } = require('./lib/sandbox_globals');
const { answerArchiveConfirmations, baseSessionContext, buildSidebarFilterElements, buildUsageElements,
  createChatSidebarContext, loadCronPackage, makeSessionMeta, makeSidebarRow,
  sessionColumns } = require('./session_context_stub');

// A network answer: no stored-copy header (view-requests.js isStoredResponse reads it).
const NO_STORED_COPY = {get: () => null};

// The usage payload the usage-header tests render: the fields every test shares
// with one value. Each call passes the fields it varies (context_tokens, model,
// context_compact_at) so a payload-shape change lands in this one place.
function usagePayload(overrides = {}) {
  return {
    context_full: 258400,
    context_compact_at: 180000,
    total_cost_usd: 1.25,
    ...overrides,
  };
}

function buildContext(overrides = {}) {
  const fetchCalls = [];
  const fetchRequests = [];
  const intervals = [];
  const timeouts = [];
  const clears = [];
  const alerts = [];
  const {context, elements, localStorageData} = baseSessionContext(overrides);

  // No stored key: mirrors page-load order config.js → websocket.js on the no-key path.
  context.wsUrlWithToken = (path) => path;
  context.fetch = async (url, opts = {}) => {
    fetchCalls.push(url);
    fetchRequests.push({url, opts});
    if (url.endsWith('/usage')) {
      return {
        ok: true, headers: NO_STORED_COPY,
        async json() {
          return {
            session: {id: 'session-a', thinking_since: '2026-03-31T20:42:52Z', round_ratings: {'legacy:11474': 'thumbs_up'}},
            usage: usagePayload({context_tokens: 49179}),
            active_backend: context.ACTIVE_BACKEND_ID,
          };
        },
      };
    }
    return {
      ok: true, headers: NO_STORED_COPY,
      async json() {
        return {id: 'session-b', backend: context.ACTIVE_BACKEND_ID};
      },
    };
  };
  context.setInterval = (fn, ms) => {
    intervals.push({fn, ms});
    return intervals.length;
  };
  context.setTimeout = (fn, ms) => {
    timeouts.push({fn, ms});
    return timeouts.length;
  };
  context.clearInterval = (id) => {
    clears.push(id);
  };
  context.clearTimeout = (id) => {
    clears.push(id);
  };
  context.document.getElementById = (id) => elements.get(id) || null;
  context.document.querySelectorAll = overrides.querySelectorAll || (() => []);
  context.document.querySelector = overrides.querySelector || (() => null);
  context.renderSessionView = () => {};
  context.renderUserMessageBubble = (content, inputMode, timestamp, uploadedFiles) =>
    `<div data-content="${content || ''}" data-voice="${inputMode === 'voice' ? '1' : '0'}" data-ts="${timestamp || ''}" data-files="${(uploadedFiles || []).length}"></div>`;
  context.alert = (message) => {
    alerts.push(message);
  };
  context.confirm = overrides.confirm || (() => true);

  createChatSidebarContext(context);
  loadCronPackage(context);
  return {context, fetchCalls, fetchRequests, intervals, timeouts, clears, alerts, elements, localStorageData};
}

function buildSessionActionElements() {
  return new Map([
    ['session-action-modal-overlay', createElement({className: 'hidden'})],
    ['session-action-modal-title', createElement()],
    ['session-action-modal-body', createElement()],
    ['session-action-backend', createElement({tagName: 'SELECT'})],
    ['session-action-modal-confirm', createElement()],
  ]);
}

function makeSession(id, name, overrides = {}) {
  // Viewed just now, so the quiet fold leaves these rows to the group limit.
  return makeSessionMeta(id, {name, last_viewed_at: new Date().toISOString(), ...overrides});
}

// The grouped-sidebar fixture: a session-list nav element wired into the
// context, plus the seven-member Work group every group-limit assertion
// reads. overrides (localStorageItems, querySelectorAll, ACTIVE_BACKEND_ID,
// ...) pass through to buildContext; the session-list pairing is not
// overridable — every render assertion below reads nav.innerHTML.
function buildNavContext(overrides = {}) {
  const nav = createElement();
  const built = buildContext({...overrides, elements: new Map([['session-list', nav]])});
  return {nav, ...built};
}

function makeWorkSessions() {
  return Array.from({length: 7}, (_, idx) =>
    makeSession(`work-${idx + 1}`, `Work ${idx + 1}`, {group: 'Work'}));
}

function sessionAnchorOpenTag(html, id) {
  const match = html.match(new RegExp(`<a\\b[^>]*id="session-${id}"[^>]*>`));
  if (!match) throw new Error(`Missing rendered session anchor for ${id}`);
  return match[0];
}

test('pollActiveSessionView refreshes usage from the lazy usage endpoint', async () => {
  const {context, fetchCalls} = buildContext();
  let renderedUsage = null;

  context.masterThinking = true;
  context.renderUsageFromData = (usage) => {
    renderedUsage = usage;
  };
  context.ensureActiveSessionViewPolling = () => {};

  await context.pollActiveSessionView();

  assert.deepEqual(fetchCalls, ['/api/sessions/session-a/usage']);
  assert.deepEqual(renderedUsage, usagePayload({context_tokens: 49179}));
  assert.equal(context.THINKING_SINCE, '2026-03-31T20:42:52Z');
});

test('pollActiveSessionView replaces the round ratings a stored first screen drew and repaints the buttons', async () => {
  const {context} = buildContext();
  let appliedRatings = null;
  let repaints = 0;

  context.masterThinking = true;
  context.renderUsageFromData = () => {};
  context.ensureActiveSessionViewPolling = () => {};
  context.setActiveRoundRatings = (roundRatings) => {
    appliedRatings = roundRatings;
  };
  context.Chat.repaintRoundButtons = () => {
    repaints += 1;
  };

  await context.pollActiveSessionView();

  assert.deepEqual(appliedRatings, {'legacy:11474': 'thumbs_up'});
  assert.equal(repaints, 1);
});

// ---------------------------------------------------------------------------
// renderUsageFromData: compaction line + colour-relative-to-line
// ---------------------------------------------------------------------------

test('renderUsageFromData draws the compact line at the right percentage', () => {
  const elements = buildUsageElements();
  const {context} = buildContext({elements});

  context.renderUsageFromData(usagePayload({context_tokens: 100000, model: 'codex-test'}));

  const line = elements.get('usage-compact-line');
  assert.doesNotMatch(line.className, /hidden/);
  assert.equal(line.style.left, ((180000 / 258400) * 100).toFixed(1) + '%');
  assert.equal(line.title, '180000');
});

test('renderUsageFromData draws no compact line when context_compact_at is null', () => {
  const elements = buildUsageElements();
  const {context} = buildContext({elements});

  context.renderUsageFromData(usagePayload({context_tokens: 100000, context_compact_at: null, model: 'codex-test'}));

  const line = elements.get('usage-compact-line');
  assert.match(line.className, /hidden/);
  assert.equal(line.style.left, '0%');
  // The bar is still drawn (no line, but context_full present).
  const bar = elements.get('usage-bar');
  assert.doesNotMatch(bar.className, /hidden/);
});

test('renderUsageFromData bar turns red past the compaction line', () => {
  const elements = buildUsageElements();
  const {context} = buildContext({elements});

  context.renderUsageFromData(usagePayload({
    context_tokens: 200000,  // past the line at 180000
    model: 'codex-test',
  }));

  const bar = elements.get('usage-bar');
  assert.match(bar.className, /bg-red-500/);
  assert.doesNotMatch(bar.className, /bg-blue-500/);
  assert.doesNotMatch(bar.className, /bg-yellow-500/);
});

test('renderUsageFromData bar is yellow at 50%-100% of the compaction line', () => {
  const elements = buildUsageElements();
  const {context} = buildContext({elements});

  context.renderUsageFromData(usagePayload({
    context_tokens: 100000,  // 100000 / 180000 ~ 55% of the line
    model: 'codex-test',
  }));

  assert.match(elements.get('usage-bar').className, /bg-yellow-500/);
});

test('a result WebSocket event forces a poll without writing the header directly', async () => {
  const elements = new Map([
    ['usage-indicator', createElement({className: 'hidden'})],
    ['usage-bar', createElement({className: 'h-full rounded-full bg-blue-500', style: {width: '0%'}})],
    ['usage-text', createElement({textContent: 'before'})],
    ['usage-cost', createElement({textContent: 'before'})],
  ]);
  const {context} = buildContext({elements});
  loadPageTimersOnce(context);
  loadScripts(context, ['release-notice.js']);
  context.warmReleaseShell = () => Promise.resolve({stored: true});
  loadScripts(context, ['websocket.js', 'stream-draft.js', 'websocket-handlers.js']);

  let pollCall = null;
  context.pollActiveSessionView = (opts) => { pollCall = opts; };
  let renderCall = null;
  context.renderUsageFromData = (usage) => { renderCall = usage; };

  context.handleWSEvent({type: 'result', total_cost_usd: 5.0}, 'session-a', 0);

  // The WebSocket handler must not write the header; renderUsageFromData is the
  // only writer and it was not called by the result event.
  assert.equal(elements.get('usage-text').textContent, 'before');
  assert.equal(elements.get('usage-cost').textContent, 'before');
  assert.equal(elements.get('usage-bar').style.width, '0%');
  assert.equal(renderCall, null);
  // The forced poll is what updates the header.
  assert.ok(pollCall && pollCall.force === true, 'result event must force the poll');
});

test('ensureActiveSessionViewPolling only schedules while the active session is running', () => {
  const {context, intervals, clears} = buildContext();

  context.ensureActiveSessionViewPolling();
  assert.equal(intervals.length, 0);

  context.THINKING_SINCE = '2026-03-31T20:42:52Z';
  context.ensureActiveSessionViewPolling();
  assert.equal(intervals.length, 1);
  assert.equal(intervals[0].ms, 3000);

  context.ensureActiveSessionViewPolling();
  assert.equal(intervals.length, 1);

  context.THINKING_SINCE = null;
  context.stopActiveSessionViewPolling();
  assert.deepEqual(clears, [1]);
});

test('renderMessage preserves clone_start banners for SPA rebuilds', () => {
  const {context} = buildContext();
  context.escapeHtml = escapeHtml;

  const html = context.renderMessage({
    role: 'clone_start',
    content: 'Parent & Session',
    parent_session_id: 'parent/session?tab=chat',
  }, 'session-a');

  assert.match(html, /Cloned from/);
  assert.match(html, /href="\/\?session=parent%2Fsession%3Ftab%3Dchat"/);
  assert.match(html, /Parent &amp; Session/);
});

test('renderMessage passes uploaded_files through for user attachment bubbles', () => {
  const {context} = buildContext();

  const html = context.renderMessage({
    role: 'user',
    content: '',
    uploaded_files: [{filename: 'report.pdf', path: '/tmp/report.pdf'}],
  }, 'session-a');

  assert.match(html, /message-attachment/);
  assert.match(html, /report\.pdf/);
});

// ---------------------------------------------------------------------------
// Status polls are scoped to the sessions the sidebar has in the DOM
// ---------------------------------------------------------------------------

function sessionAnchors(ids) {
  return ids.map((id) => ({id: 'session-' + id, tagName: 'A'}));
}

// The status endpoint's answer: the token to send back, the rows it carries, and the ids that left the filter's set.
function statusAnswer(rows, token = 'test-1') {
  return {token, rows, gone: []};
}

test('sidebarSessionIds sends the rendered session anchors plus the active session, deduplicated', () => {
  const {context} = buildContext({
    querySelectorAll: (selector) =>
      selector === 'a[id^="session-"]' ? sessionAnchors(['session-b', 'session-a', 'session-c']) : [],
  });

  assert.deepEqual(Array.from(context.Sidebar.sidebarSessionIds()), ['session-a', 'session-b', 'session-c']);
});

test('sidebarSessionIds includes the active session even when the sidebar has not rendered it', () => {
  const {context} = buildContext();

  assert.deepEqual(Array.from(context.Sidebar.sidebarSessionIds()), ['session-a']);
});

test('pollSessionStatus names the Workspace rows by filter when every session it holds is painted', async () => {
  const requested = [];
  const {context} = buildContext({
    querySelectorAll: (selector) =>
      selector === 'a[id^="session-"]' ? sessionAnchors(['session-a', 'session-b']) : [],
  });
  context.fetch = async (url) => {
    requested.push(url);
    return {ok: true, headers: NO_STORED_COPY, json: async () => ({})};
  };

  await context.pollSessionStatus();

  assert.deepEqual(requested, ['/api/sessions/status?filter=all']);
});

test('pollSessionStatus sends no request while an open\'s catch-up is pending, and polls once it ends', async () => {
  const requested = [];
  let catchUpOpen = true;
  const {context} = buildContext({
    querySelectorAll: (selector) =>
      selector === 'a[id^="session-"]' ? sessionAnchors(['session-a', 'session-b']) : [],
  });
  context.registerStatusPollHold(() => catchUpOpen);
  context.fetch = async (url) => {
    requested.push(url);
    return {ok: true, headers: NO_STORED_COPY, json: async () => ({})};
  };

  assert.equal(await context.pollSessionStatus(), false);
  assert.deepEqual(requested, []);

  catchUpOpen = false;
  await context.pollSessionStatus();
  assert.deepEqual(requested, ['/api/sessions/status?filter=all']);
});

test('a session id list too long for one request is split and the results are merged', async () => {
  const ids = [];
  for (let i = 0; i < 400; i++) ids.push('session-' + String(i).padStart(4, '0') + '-'.repeat(20));
  const requested = [];
  const {context} = buildContext({
    querySelectorAll: (selector) => (selector === 'a[id^="session-"]' ? sessionAnchors(ids) : []),
  });
  // The archive view names its rows by ids, so it is the one that splits them; a filter-scoped view names its filter.
  context.currentFilter = 'archived';
  const seen = [];
  context.fetch = async (url) => {
    requested.push(url);
    const batch = url.slice(url.indexOf('?ids=') + 5).split(',').map(decodeURIComponent);
    return {
      ok: true, headers: NO_STORED_COPY,
      json: async () =>
        statusAnswer(Object.fromEntries(batch.map((sid) => [sid, {has_unread: false, has_running_tasks: false}]))),
    };
  };
  context.setSessionIndicator = (sid) => { seen.push(sid); };

  await context.pollSessionStatus();

  assert.ok(requested.length > 1, 'the id list was split across requests');
  requested.forEach((url) => assert.ok(url.length <= 8192, 'no request URL exceeds the 8 KB budget'));
  // session-a is the active session and is always included on top of the rendered ids.
  assert.equal(seen.length, ids.length + 1);
  assert.equal(new Set(seen).size, seen.length, 'no id is requested twice');
});

test('pollSessionStatus updates pending trigger indicators from the status endpoint', async () => {
  const {context} = buildContext();
  const indicatorUpdates = [];
  const pendingUpdates = [];

  context.fetch = async (url) => {
    assert.equal(url, '/api/sessions/status?filter=all&ids=session-a');
    return {
      ok: true, headers: NO_STORED_COPY,
      async json() {
        return statusAnswer({
          'session-a': {
            has_unread: false,
            has_running_tasks: false,
            has_pending_trigger: true,
            pending_trigger_count: 2,
            next_trigger_at: '2026-04-02T06:00:00Z',
          },
          'session-b': {
            has_unread: true,
            has_running_tasks: true,
            has_pending_trigger: false,
            pending_trigger_count: 0,
            next_trigger_at: null,
          },
        });
      },
    };
  };
  context.setSessionIndicator = (sid, state) => {
    indicatorUpdates.push({sid, state});
  };
  context.setSessionPendingTriggerIndicator = (sid, status) => {
    pendingUpdates.push({sid, status});
  };

  const anyRunning = await context.pollSessionStatus();

  assert.equal(anyRunning, true);
  assert.deepEqual(indicatorUpdates, [
    {sid: 'session-a', state: 'idle'},
    {sid: 'session-b', state: 'worker_only'},
  ]);
  // The bell takes the applied trigger fact.
  assert.deepEqual(pendingUpdates.map(({sid, status}) => [sid, {...status}]), [
    ['session-a', {has_pending_trigger: true, pending_trigger_count: 2, next_trigger_at: '2026-04-02T06:00:00Z'}],
    ['session-b', {has_pending_trigger: false, pending_trigger_count: 0, next_trigger_at: ''}],
  ]);
});

test('restoreSidebarFromUrl renders initial all sessions through grouped renderer without fetching sessions', () => {
  const nav = createElement();
  const filterAll = createElement({className: 'filter-pill'});
  const filterStarred = createElement({className: 'filter-pill'});
  const filterArchived = createElement({className: 'filter-pill'});
  const {context, fetchRequests} = buildContext({
    elements: new Map([
      ['session-list', nav],
      ['filter-all', filterAll],
      ['filter-starred', filterStarred],
      ['filter-archived', filterArchived],
    ]),
    querySelectorAll: (selector) => selector === '.filter-pill'
      ? [filterAll, filterStarred, filterArchived] : [],
  });

  context.INITIAL_SESSIONS = sessionColumns([
    {
      id: 'session-a',
      name: 'Grouped session',
      group: 'Work',
      updated_at: '2026-04-02T04:00:00Z',
      // The page renders the open session's row read.
      has_unread: false,
      has_running_tasks: false,
      has_pending_trigger: true,
      pending_trigger_count: 1,
      next_trigger_at: '2026-04-02T06:00:00Z',
      starred: true,
      backend: 'claude-opus-4.6',
    },
    {
      id: 'session-b',
      name: 'Ungrouped session',
      group: null,
      updated_at: '2026-04-01T04:00:00Z',
      has_unread: false,
      has_running_tasks: false,
      has_pending_trigger: false,
      pending_trigger_count: 0,
      next_trigger_at: null,
      starred: false,
      backend: 'claude-opus-4.6',
    },
  ]);
  context.INITIAL_LOAD_ERRORS = [];
  context.location.search = '';

  context.restoreSidebarFromUrl();

  // The initial sessions render from the bootstrap payload with no sessions
  // fetch; the one request is the Workspace error badge's own cron pull.
  assert.deepEqual(fetchRequests.map((r) => r.url), ['/api/cron/tasks']);
  assert.match(nav.innerHTML, /class="session-group group"/);
  assert.match(nav.innerHTML, /Work/);
  assert.match(nav.innerHTML, /\(No group\)/);
  assert.match(nav.innerHTML, /id="pending-trigger-session-a"/);
  assert.match(nav.innerHTML, /id="star-session-a"/);
  assert.equal(filterAll.classList.contains('bg-blue-600/20'), true);
});

test('renderSessionList limits each grouped session section to five visible sessions', () => {
  const {nav, context} = buildNavContext();
  const workSessions = makeWorkSessions();
  const personalSessions = Array.from({length: 6}, (_, idx) =>
    makeSession(`personal-${idx + 1}`, `Personal ${idx + 1}`, {group: 'Personal'}));

  context.renderSessionList([...workSessions, ...personalSessions], 'all');

  assert.match(nav.innerHTML, /Work/);
  assert.match(nav.innerHTML, /Personal/);
  assert.equal((nav.innerHTML.match(/session-group-limit-toggle/g) || []).length, 2);
  assert.match(nav.innerHTML, />Show all<\/button>/);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-5').includes('session-group-limit-extra'), false);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-6').includes('session-group-limit-extra hidden'), true);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'personal-6').includes('session-group-limit-extra hidden'), true);
  // The named header's direct buttons: the create and the Settings gear (the
  // scheduled-task, rename and delete actions moved into the gear's menu).
  assert.match(nav.innerHTML, /sidebarControl\('createSessionInGroup', this\.dataset\.groupName\)/);
  assert.match(nav.innerHTML, /sidebarControl\('openGroupHeaderMenu', this\)/);
});

test('toggleSessionGroupLimit expansion is ephemeral and resets on the filter-pill enter path', async () => {
  const workExtra = createElement({
    className: 'session-group-limit-extra hidden',
    dataset: {sessionGroupLimitExtra: 'Work'},
  });
  const personalExtra = createElement({
    className: 'session-group-limit-extra hidden',
    dataset: {sessionGroupLimitExtra: 'Personal'},
  });
  const workToggle = createElement({
    className: 'session-group-limit-toggle',
    dataset: {sgroupLimitToggleKey: 'Work'},
    textContent: 'Show all',
  });
  const personalToggle = createElement({
    className: 'session-group-limit-toggle',
    dataset: {sgroupLimitToggleKey: 'Personal'},
    textContent: 'Show all',
  });
  const workSessions = makeWorkSessions();
  const personalSessions = Array.from({length: 6}, (_, idx) =>
    makeSession(`personal-${idx + 1}`, `Personal ${idx + 1}`, {group: 'Personal'}));
  const sessions = [...workSessions, ...personalSessions];
  const {nav, context} = buildNavContext({
    querySelectorAll: (selector) => {
      if (selector === '.session-group-limit-extra') return [workExtra, personalExtra];
      if (selector === '.session-group-limit-toggle') return [workToggle, personalToggle];
      return [];
    },
  });

  context.toggleSessionGroupLimit('Work');

  assert.equal(workExtra.classList.contains('hidden'), false);
  assert.equal(personalExtra.classList.contains('hidden'), true);
  assert.equal(workToggle.textContent, 'Show less');
  assert.equal(workToggle.getAttribute('aria-expanded'), 'true');
  assert.equal(personalToggle.textContent, 'Show all');

  // Re-render by entering a different filter through the pill entry point.
  // Expansion state lives in module memory only, so the enter path wipes it
  // and both groups fall back to the five-session preview.
  context.fetch = async (url) => {
    assert.equal(url, '/api/sessions/starred');
    return {ok: true, headers: NO_STORED_COPY, json: async () => sessions};
  };
  context.enterSidebarFilter('starred');
  await new Promise(setImmediate);

  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-5').includes('session-group-limit-extra'), false);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-6').includes('session-group-limit-extra hidden'), true);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-7').includes('session-group-limit-extra hidden'), true);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'personal-6').includes('session-group-limit-extra hidden'), true);
});

test('switchSidebarFilter owns no expansion reset and preserves expansion across filters', async () => {
  const {nav, context} = buildNavContext();
  const sessions = makeWorkSessions();
  context.fetch = async () => ({ok: true, headers: NO_STORED_COPY, json: async () => sessions});

  // The render entry point must never reset the expansion table, not even when
  // the filter value differs from the current one; only the pill-enter path may.
  context.toggleSessionGroupLimit('Work');
  context.switchSidebarFilter('starred');
  await new Promise(setImmediate);

  assert.equal(context.currentFilter, 'starred');
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-5').includes('session-group-limit-extra'), false);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-6').includes('session-group-limit-extra hidden'), false);
  assert.match(nav.innerHTML, />Show less<\/button>/);
});

test('enterSidebarFilter collapses expansions on a tab change and keeps them on the active pill', async () => {
  // Entering a different filter clears the expansion table.
  {
    const {nav, context} = buildNavContext();
    const sessions = makeWorkSessions();
    context.fetch = async () => ({ok: true, headers: NO_STORED_COPY, json: async () => sessions});

    context.toggleSessionGroupLimit('Work');
    context.enterSidebarFilter('starred');
    await new Promise(setImmediate);

    assert.equal(context.currentFilter, 'starred');
    assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-6').includes('session-group-limit-extra hidden'), true);
    assert.match(nav.innerHTML, />Show all<\/button>/);
    assert.doesNotMatch(nav.innerHTML, />Show less<\/button>/);
  }

  // Re-clicking the pill for the filter already shown keeps the expansion.
  {
    const {nav, context} = buildNavContext();
    const sessions = makeWorkSessions();
    context.fetch = async () => ({ok: true, headers: NO_STORED_COPY, json: async () => sessions});

    context.toggleSessionGroupLimit('Work');
    context.enterSidebarFilter('all');
    await new Promise(setImmediate);

    assert.equal(context.currentFilter, 'all');
    assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-6').includes('session-group-limit-extra hidden'), false);
    assert.match(nav.innerHTML, />Show less<\/button>/);
  }
});

test('in-place refresh paths preserve group expansion', async () => {
  const paths = [
    {
      name: 'websocket session_group_changed event',
      setup(context) {
        loadPageTimersOnce(context);
        loadScripts(context, ['release-notice.js']);
  context.warmReleaseShell = () => Promise.resolve({stored: true});
  loadScripts(context, ['websocket.js']);
        loadScripts(context, ['stream-draft.js', 'websocket-handlers.js']);
      },
      drive(context) {
        context.handleWSEvent({type: 'session_group_changed', session_id: 'session-a', group: 'Work'}, 'session-a', 0);
      },
    },
    {
      name: 'setSessionGroup',
      async drive(context) {
        await context.Sidebar.setSessionGroup('work-1', 'Personal');
      },
    },
    {
      name: 'unarchiveSession',
      async drive(context) {
        await context.unarchiveSession('work-1');
      },
    },
    {
      name: 'toggleSessionStar unstarring on the starred filter',
      setup(context) {
        context.currentFilter = 'starred';
      },
      async drive(context) {
        await context.toggleSessionStar('work-1', true);
      },
    },
    {
      name: 'renameGroup',
      setup(context) {
        context.prompt = () => 'Renamed';
      },
      async drive(context) {
        await context.renameGroup('Work');
      },
    },
    {
      name: 'deleteGroup',
      async drive(context) {
        await context.deleteGroup('Work');
      },
    },
    {
      name: 'handleSidebarSearch exit',
      drive(context) {
        context.handleSidebarSearch('');
      },
    },
  ];

  for (const path of paths) {
    const {nav, context} = buildNavContext();
    const sessions = makeWorkSessions();
    context.fetch = async (url, opts = {}) => {
      if (opts.method && opts.method !== 'GET') return {ok: true, headers: NO_STORED_COPY, async json() { return {}; }};
      return {ok: true, headers: NO_STORED_COPY, async json() { return sessions; }};
    };
    if (path.setup) path.setup(context);

    context.toggleSessionGroupLimit('Work');
    await path.drive(context);
    await new Promise(setImmediate);

    assert.equal(
      sessionAnchorOpenTag(nav.innerHTML, 'work-6').includes('session-group-limit-extra hidden'),
      false,
      `${path.name}: the refreshed group must stay expanded`
    );
    assert.match(nav.innerHTML, />Show less<\/button>/, `${path.name}: the toggle must read Show less`);
  }
});

test('page load renders every group collapsed with the five-row preview and a Show all toggle', () => {
  const {nav, context} = buildNavContext();
  // A fresh page load starts with an empty expansion table; nothing has been
  // expanded yet, so every group renders at its preview length.
  const sessions = makeWorkSessions();

  context.renderSessionList(sessions, 'all');

  assert.match(nav.innerHTML, />Show all<\/button>/);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-5').includes('session-group-limit-extra'), false);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-6').includes('session-group-limit-extra hidden'), true);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-7').includes('session-group-limit-extra hidden'), true);
});

test('stale session-group-list-expanded localStorage seed stays inert', () => {
  const {nav, context} = buildNavContext({
    localStorageItems: {
      'session-group-list-expanded': '{"Work": true}',
    },
  });
  const sessions = makeWorkSessions();

  context.renderSessionList(sessions, 'archived');

  assert.match(nav.innerHTML, /session-group-limit-toggle/);
  assert.match(nav.innerHTML, />Show all<\/button>/);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-5').includes('session-group-limit-extra'), false);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-6').includes('session-group-limit-extra hidden'), true);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-7').includes('session-group-limit-extra hidden'), true);
});

test('group limit toggles and filter switches never write the expansion keys to localStorage', async () => {
  const {nav, context, localStorageData} = buildNavContext({
    localStorageItems: {
      'session-group-list-expanded': '{"Work": true}',
    },
  });

  // Expand, collapse, then a public filter-switch round-trip; none of it may
  // touch the seeded storage values.
  context.toggleSessionGroupLimit('Work');
  context.toggleSessionGroupLimit('Work');
  context.fetch = async () => ({ok: true, headers: NO_STORED_COPY, json: async () => []});
  context.switchSidebarFilter('archived');
  await new Promise(setImmediate);
  context.switchSidebarFilter('all');
  await new Promise(setImmediate);

  assert.equal(localStorageData.get('session-group-list-expanded'), '{"Work": true}');
});

test('renderSessionList keeps active grouped session visible outside the first five', () => {
  const {nav, context} = buildNavContext();
  context.SESSION_ID = 'work-7';
  const sessions = makeWorkSessions();

  context.renderSessionList(sessions, 'all');

  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-6').includes('session-group-limit-extra hidden'), true);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-7').includes('session-group-limit-extra'), false);
  assert.equal(sessionAnchorOpenTag(nav.innerHTML, 'work-7').includes('bg-blue-600/20 text-blue-300'), true);
});

test('renderSessionList leaves search results flat and untrimmed', () => {
  const {nav, context} = buildNavContext();
  const sessions = Array.from({length: 7}, (_, idx) =>
    makeSession(`search-${idx + 1}`, `Search ${idx + 1}`, {group: 'Work'}));

  context.renderSessionList(sessions, 'search');

  assert.doesNotMatch(nav.innerHTML, /class="session-group group"/);
  assert.doesNotMatch(nav.innerHTML, /session-group-limit-toggle/);
  assert.doesNotMatch(nav.innerHTML, /session-group-limit-extra/);
  assert.match(nav.innerHTML, /id="session-search-7"/);
});

test('switchSession preserves worker icon until authoritative status returns', async () => {
  const workerIcon = createElement();
  const messages = createElement();
  const input = createElement();
  const {context} = buildContext({
    BACKEND_TYPES: {'claude-opus-4.6': 'claude-code'},
    elements: new Map([
      ['msg-input', input],
      ['header-session-name', createElement()],
      ['backend-badge', createElement()],
      ['messages', messages],
      ['worker-indicator-session-b', workerIcon],
      ['spinner-session-b', createElement({className: 'hidden'})],
      ['unread-session-b', createElement({className: 'hidden'})],
      ['freshness-mark', createElement({className: 'hidden'})],
      ['catch-up-line', createElement({id: 'catch-up-line', className: 'hidden'})],
    ]),
  });
  context.fetch = async (url) => {
    assert.equal(url, '/api/sessions/session-b/bootstrap');
    return {
      ok: true, headers: NO_STORED_COPY,
      async json() {
        return {
          session: makeSession('session-b', 'Session B'),
          messages: [],
          pending_draft: null,
          event_count: 0,
          active_backend: 'claude-opus-4.6',
          active_backend_type: 'claude-code',
          has_more: false,
        };
      },
    };
  };
  context.pollSessionStatus = () => new Promise(() => {});

  // The sidebar's last paint recorded the row's running state through the
  // shared seam. The switch's read path repaints the row from facts, so the
  // icon survives until the authoritative status returns.
  context.setSessionIndicator('session-b', 'worker_only');

  await context.switchSession('session-b');

  assert.equal(workerIcon.classList.contains('hidden'), false);
  assert.equal(context.location.href, '');
});

test('missing bootstrap worker data and empty worker tab do not imply idle', () => {
  const workerIcon = createElement();
  const {context} = buildContext({
    BACKEND_TYPES: {'claude-opus-4.6': 'claude-code'},
    elements: new Map([
      ['header-session-name', createElement()],
      ['backend-badge', createElement()],
      ['messages', createElement()],
      ['worker-indicator-session-a', workerIcon],
      ['spinner-session-a', createElement({className: 'hidden'})],
      ['unread-session-a', createElement({className: 'hidden'})],
    ]),
  });
  let statusPolls = 0;
  context.pollSessionStatus = () => {
    statusPolls += 1;
    return Promise.resolve(false);
  };

  context.renderSessionView({
    session: makeSession('session-a', 'Session A'),
    messages: [],
    pending_draft: null,
    event_count: 0,
    active_backend: 'claude-opus-4.6',
    active_backend_type: 'claude-code',
    has_more: false,
  });
  context.Sidebar.updateSpinner();

  assert.equal(workerIcon.classList.contains('hidden'), false);
  assert.equal(statusPolls, 1);
});

test('loadOlderIfNeeded post-processes prepended messages through the shared helper', async () => {
  const messages = createElement({scrollTop: 0});
  messages.clientHeight = 500;
  messages.scrollHeight = 1000;
  const {context} = buildContext({
    elements: new Map([
      ['messages', messages],
    ]),
  });
  const postProcessedHtml = [];
  context.postProcessRenderedMessages = (root) => {
    postProcessedHtml.push(root.innerHTML);
  };
  context.fetch = async (url) => {
    assert.equal(url, '/api/sessions/session-a/events?before=4&limit=40');
    return new Response(JSON.stringify({
      has_more: false,
      next_before: 2,
      messages: [{
        role: 'assistant',
        content: 'older $x$',
        event_index: 3,
        timestamp: '2026-04-02T04:00:00Z',
      }],
    }), {status: 200});
  };

  context.renderSessionView({
    session: {id: 'session-a', backend: 'claude-opus-4.6', round_ratings: {}},
    messages: [{role: 'assistant', content: 'newer', event_index: 5}],
    pending_draft: null,
    event_count: 6,
    oldest_message_ordinal: 4,
    active_backend: 'claude-opus-4.6',
    active_backend_type: '',
    has_more: true,
  });
  postProcessedHtml.length = 0;
  messages.scrollTop = 0;

  await context.Sidebar.loadOlderIfNeeded(messages);

  assert.equal(postProcessedHtml.length, 1);
  assert.match(postProcessedHtml[0], /older \$x\$/);
});

test('loadOlderIfNeeded skips messages whose rendered id is already in the DOM', async () => {
  const messages = createElement({scrollTop: 0});
  messages.clientHeight = 500;
  messages.scrollHeight = 1000;
  const {context} = buildContext({
    elements: new Map([
      ['messages', messages],
    ]),
  });
  let renderedMessages = null;
  context.isRenderedMessage = (msg) => msg.id === 'assistant-event-1';
  context.renderMessagesToDetachedContainer = (msgs) => {
    renderedMessages = msgs;
    return createElement();
  };
  context.fetch = async (url) => {
    assert.equal(url, '/api/sessions/session-a/events?before=4&limit=40');
    return new Response(JSON.stringify({
      has_more: false,
      next_before: 2,
      messages: [
        {
          id: 'assistant-event-1',
          role: 'assistant',
          content: 'already visible',
          event_index: 3,
        },
        {
          id: 'user-event-0',
          role: 'user',
          content: 'older ask',
          event_index: 1,
        },
      ],
    }), {status: 200});
  };

  context.renderSessionView({
    session: {id: 'session-a', backend: 'claude-opus-4.6', round_ratings: {}},
    messages: [{id: 'assistant-event-1', role: 'assistant', content: 'already visible', event_index: 5}],
    pending_draft: null,
    event_count: 6,
    oldest_message_ordinal: 4,
    active_backend: 'claude-opus-4.6',
    active_backend_type: '',
    has_more: true,
  });
  messages.scrollTop = 0;

  await context.Sidebar.loadOlderIfNeeded(messages);

  assert.deepEqual(JSON.parse(JSON.stringify(renderedMessages)), [{
    id: 'user-event-0',
    role: 'user',
    content: 'older ask',
    event_index: 1,
  }]);
});

test('renderMessage stamps committed messages with stable message ids', () => {
  const {context} = buildContext();

  const html = context.renderMessage({
    id: 'assistant-event-1',
    role: 'assistant',
    content: 'hello',
    event_index: 5,
  }, 'session-a');

  assert.match(html, /data-message-id="assistant-event-1"/);
});

test('renderSessionItem shows separate delayed-trigger and scheduled indicators', () => {
  const {context} = buildContext();

  const html = context.renderSessionItem({
    id: 'session-a',
    name: 'Wake later',
    updated_at: '2026-04-02T04:00:00Z',
    has_running_tasks: false,
    has_unread: false,
    has_pending_trigger: true,
    pending_trigger_count: 1,
    next_trigger_at: '2026-04-02T06:00:00Z',
    schedule_task: 'nightly',
    schedule_cron: '0 2 * * *',
    schedule_timezone: 'UTC',
    schedule_enabled: true,
    schedule_next_run: '2026-04-03T02:00:00Z',
    starred: false,
  }, 'search');

  assert.match(html, /id="pending-trigger-session-a"/);
  assert.match(html, /1 pending delayed trigger/);
  assert.match(html, /Scheduled: 0 2 \* \* \* \u00b7 UTC/);
  // The bound row's schedule line rides every view, the flat search paint
  // included, next to the delayed-trigger indicator.
  assert.match(html, /0 2 \* \* \*/);
  assert.match(html, /Next: /);
  assert.match(html, /<span class="truncate flex-1 min-w-0 session-name" title="Wake later">Wake later<\/span>/);
});

test('renderSessionItem hides the bell for a login-only wait, which keeps the pause fact', () => {
  const {context} = buildContext();

  const html = context.renderSessionItem({
    id: 'session-a',
    name: 'Login wait',
    updated_at: '2026-04-02T04:00:00Z',
    has_running_tasks: false,
    has_unread: false,
    has_pending_trigger: true,
    pending_trigger_count: 0,
    next_trigger_at: '2026-04-02T06:00:00Z',
    starred: false,
  }, 'search');

  // The sidebar count skips login-only watches, so the bell stays hidden while has_pending_trigger still
  // carries the paused-worker fact.
  const bell = html.match(/<[^>]*id="pending-trigger-session-a"[^>]*>/)[0];
  assert.match(bell, /class="[^"]*\bhidden\b/);
  assert.match(bell, /data-count="0"/);
});

test('createSession switches open chat through SPA state without full reload', async () => {
  const input = createElement({value: 'old draft'});
  const backendSelect = createElement({tagName: 'SELECT', value: 'codex-o3'});
  const {context, fetchRequests} = buildContext({
    ACTIVE_BACKEND_ID: 'codex-o3',
    BACKEND_TYPES: {'codex-o3': 'codex'},
    elements: new Map([
      ['msg-input', input],
      ['new-session-backend', backendSelect],
    ]),
  });
  let rendered = null;
  let pushedUrl = null;
  let connected = false;

  // A paint that lands runs its continuation (renderSessionView's onRendered).
  context.renderSessionView = (data, opts = {}) => {
    rendered = data;
    if (opts.onRendered) opts.onRendered();
  };
  context.history.pushState = (_state, _title, url) => { pushedUrl = url; };
  // The switch seam: the created session rides the open socket's subscribe instead of a
  // reconnect.
  context.requestSessionSubscription = () => { connected = true; };

  await context.createSession();

  assert.equal(fetchRequests[0].url, '/api/sessions/');
  // The task creation body: a client request key, a root parent, the manager
  // profile, an empty goal and the dropdown's backend.
  const body = JSON.parse(fetchRequests[0].opts.body);
  assert.equal(typeof body.request_id, 'string');
  assert.ok(body.request_id.length > 0);
  delete body.request_id;
  assert.deepEqual(body, {task_parent_id: null, profile: 'manager', task: {goal: ''}, backend: 'codex-o3'});
  assert.equal(context.location.href, '');
  assert.equal(context.SESSION_ID, 'session-b');
  assert.equal(context.DRAFT_KEY, 'charliebot-draft-session-b');
  assert.equal(context.eventCursor, 0);
  assert.equal(pushedUrl, '/?session=session-b');
  assert.equal(connected, true);
  assert.equal(input.value, '');
  assert.deepEqual(JSON.parse(JSON.stringify(rendered)), {
    session: {id: 'session-b', backend: 'codex-o3'},
    messages: [],
    pending_draft: null,
    event_count: 0,
    oldest_message_ordinal: 0,
    active_backend: 'codex-o3',
    active_backend_type: 'codex',
    switchable_backends: [],
    model_switch: null,
    has_more: false,
    older_for_you: [],
  });
});

test('archiveSession removes the row inline and switches to the next rendered session without refetching', async () => {
  const nav = createElement();
  const input = createElement();
  const messages = createElement();
  messages.scrollHeight = 1000;
  messages.scrollTop = 0;
  messages.clientHeight = 100;
  const rowA = makeSidebarRow('session-a', 'Session A');
  const {context} = buildContext({
    elements: new Map([
      ['session-list', nav],
      ['msg-input', input],
      ['messages', messages],
      ['freshness-mark', createElement({className: 'hidden'})],
      ['catch-up-line', createElement({className: 'hidden'})],
      ['session-session-a', rowA],
      ...buildSidebarFilterElements(),
    ]),
    querySelectorAll: (selector) =>
      selector === 'a[id^="session-"]' ? sessionAnchors(['session-b']) : [],
  });
  const signListeners = new Map();
  context.document.addEventListener = (type, listener) => {
    if (!signListeners.has(type)) signListeners.set(type, []);
    signListeners.get(type).push(listener);
  };
  context.document.removeEventListener = (type, listener) => {
    signListeners.set(type, (signListeners.get(type) || []).filter((current) => current !== listener));
  };
  const fireSign = (type) => (signListeners.get(type) || []).forEach((listener) => listener({type}));
  const requests = [];
  let rendered = null;
  let pushedUrl = null;
  context.recordUnreadFact('session-b', true);
  context.fetch = async (url, opts = {}) => {
    requests.push({url, opts});
    if (url === '/api/sessions/session-a/archive') {
      assert.equal(opts.method, 'POST');
      return {ok: true, headers: NO_STORED_COPY, async json() { return {}; }};
    }
    if (url === '/api/sessions/session-b/bootstrap') {
      return {
        ok: true, headers: NO_STORED_COPY,
        async json() {
          return {
            session: makeSession('session-b', 'Backend Session B'),
            messages: [],
            pending_draft: null,
            event_count: 0,
            active_backend: 'claude-opus-4.6',
            active_backend_type: '',
            has_more: false,
          };
        },
      };
    }
    if (url === '/api/sessions/session-b/read?page_dot=true') {
      assert.equal(opts.method, 'POST');
      return {ok: true, headers: NO_STORED_COPY, async json() { return {}; }};
    }
    throw new Error('unexpected fetch ' + url);
  };
  // A paint that lands runs its continuation (renderSessionView's onRendered).
  context.renderSessionView = (data, opts = {}) => {
    rendered = data;
    if (opts.onRendered) opts.onRendered();
  };
  context.history.pushState = (_state, _title, url) => { pushedUrl = url; };
  context.pollSessionStatus = () => Promise.resolve(false);
  answerArchiveConfirmations(context);

  await context.archiveSession('session-a');
  await new Promise(setImmediate);

  assert.deepEqual(requests.map((req) => req.url), [
    '/api/sessions/session-a/archive',
    '/api/sessions/session-b/bootstrap',
  ]);
  assert.equal(rowA.removed, true);
  assert.equal(context.location.href, '');
  assert.equal(pushedUrl, '/?session=session-b');
  assert.equal(context.SESSION_ID, 'session-b');
  assert.equal(rendered.session.id, 'session-b');

  context.onSocketCatchupComplete(0);
  assert.equal(context.ownUnread('session-b'), true);
  assert.deepEqual(requests.map((req) => req.url), [
    '/api/sessions/session-a/archive',
    '/api/sessions/session-b/bootstrap',
  ], 'an automatic switch leaves the next session unread through catch-up');

  fireSign('wheel');
  fireSign('pointermove');
  assert.equal(context.ownUnread('session-b'), false);
  assert.deepEqual(requests.map((req) => req.url), [
    '/api/sessions/session-a/archive',
    '/api/sessions/session-b/bootstrap',
    '/api/sessions/session-b/read?page_dot=true',
  ], 'only the first sign after the automatic open posts its read');
});

test('deleteSessionPermanently renders the welcome state inline when no rendered session remains', async () => {
  const nav = createElement();
  const main = createElement({tagName: 'MAIN'});
  const rowA = createElement({tagName: 'A', id: 'session-session-a'});
  const {context} = buildContext({
    elements: new Map([
      ['session-list', nav],
      ['session-session-a', rowA],
      ...buildSidebarFilterElements(),
      ['welcome-view', createElement({tagName: 'TEMPLATE', innerHTML: '<h2>Welcome to CharlieBot</h2>'})],
    ]),
    querySelector: (selector) => {
      if (selector === 'main') return main;
      return null;
    },
  });
  const requests = [];
  let pushedUrl = null;
  context.fetch = async (url, opts = {}) => {
    requests.push({url, opts});
    if (url === '/api/sessions/session-a/permanent') {
      assert.equal(opts.method, 'DELETE');
      return {ok: true, headers: NO_STORED_COPY, async json() { return {}; }};
    }
    throw new Error('unexpected fetch ' + url);
  };
  context.history.pushState = (_state, _title, url) => { pushedUrl = url; };
  context.location.search = '?session=session-a';

  await context.Sidebar.deleteSessionPermanently('session-a');

  assert.deepEqual(requests.map((req) => req.url), [
    '/api/sessions/session-a/permanent',
  ]);
  assert.equal(rowA.removed, true);
  assert.equal(context.location.href, '');
  assert.equal(pushedUrl, '/');
  assert.equal(context.SESSION_ID, null);
  assert.match(main.innerHTML, /Welcome to CharlieBot/);
});

test('forkSession opens the reusable modal with the active backend selected by default', () => {
  const elements = buildSessionActionElements();
  const {context} = buildContext({
    ACTIVE_BACKEND_ID: 'codex-o3',
    BACKEND_OPTIONS: {
      'claude-opus-4.6': 'Opus',
      'codex-o3': 'Codex',
    },
    BACKEND_PICKER_ENTRIES: [
      {id: 'claude-opus-4.6', label: 'Opus'},
      {id: 'codex-o3', label: 'Codex'},
    ],
    elements,
  });

  context.forkSession('session-a', null);

  assert.equal(elements.get('session-action-modal-overlay').classList.contains('hidden'), false);
  assert.equal(elements.get('session-action-backend').value, 'codex-o3');
  assert.deepEqual(
    elements.get('session-action-backend').options.map((option) => option.value),
    ['claude-opus-4.6', 'codex-o3']
  );
  assert.equal(elements.get('session-action-modal-confirm').textContent, 'Clone');
});

// The session action modal is a picker: it lists only the page's visible entries, while a hidden
// entry's label keeps rendering from BACKEND_OPTIONS.
test('forkSession offers only the picker entries, not every labeled backend', () => {
  const elements = buildSessionActionElements();
  const {context} = buildContext({
    ACTIVE_BACKEND_ID: 'codex-o3',
    BACKEND_OPTIONS: {
      'claude-opus-4.6': 'Opus',
      'codex-o3': 'Codex',
      'codex-hidden': 'Codex · hidden pool member',
    },
    BACKEND_PICKER_ENTRIES: [
      {id: 'claude-opus-4.6', label: 'Opus'},
      {id: 'codex-o3', label: 'Codex'},
    ],
    elements,
  });

  context.forkSession('session-a', null);

  assert.deepEqual(
    elements.get('session-action-backend').options.map((option) => option.value),
    ['claude-opus-4.6', 'codex-o3']
  );
  assert.deepEqual(
    elements.get('session-action-backend').options.map((option) => option.textContent),
    ['Opus', 'Codex']
  );
});

test('closeSessionActionModal hides the modal without sending a request', () => {
  const elements = buildSessionActionElements();
  const {context, fetchCalls} = buildContext({
    ACTIVE_BACKEND_ID: 'codex-o3',
    BACKEND_OPTIONS: {'codex-o3': 'Codex'},
    elements,
  });

  context.forkSession('session-a', null);
  context.closeSessionActionModal();

  assert.equal(elements.get('session-action-modal-overlay').classList.contains('hidden'), true);
  assert.deepEqual(fetchCalls, []);
});

test('submitSessionActionModal sends backend and null event_index for header clone', async () => {
  const elements = buildSessionActionElements();
  const {context, fetchRequests} = buildContext({
    ACTIVE_BACKEND_ID: 'codex-o3',
    BACKEND_OPTIONS: {
      'claude-opus-4.6': 'Opus',
      'codex-o3': 'Codex',
    },
    BACKEND_PICKER_ENTRIES: [
      {id: 'claude-opus-4.6', label: 'Opus'},
      {id: 'codex-o3', label: 'Codex'},
    ],
    elements,
  });

  context.forkSession('session-a', null);
  await context.submitSessionActionModal();

  assert.equal(fetchRequests[0].url, '/api/sessions/session-a/fork');
  assert.deepEqual(JSON.parse(fetchRequests[0].opts.body), {
    event_index: null,
    backend: 'codex-o3',
  });
});

test('submitSessionActionModal sends backend and event_index for message-level clone and Elon-e', async () => {
  const elements = buildSessionActionElements();
  const {context, fetchRequests} = buildContext({
    ACTIVE_BACKEND_ID: 'claude-opus-4.6',
    BACKEND_OPTIONS: {
      'claude-opus-4.6': 'Opus',
      'codex-o3': 'Codex',
    },
    BACKEND_PICKER_ENTRIES: [
      {id: 'claude-opus-4.6', label: 'Opus'},
      {id: 'codex-o3', label: 'Codex'},
    ],
    elements,
  });

  context.forkSession('session-a', 12);
  elements.get('session-action-backend').value = 'codex-o3';
  await context.submitSessionActionModal();

  context.eloneSession('session-a', 18);
  await context.submitSessionActionModal();

  assert.equal(fetchRequests[0].url, '/api/sessions/session-a/fork');
  assert.deepEqual(JSON.parse(fetchRequests[0].opts.body), {
    event_index: 12,
    backend: 'codex-o3',
  });
  assert.equal(fetchRequests[1].url, '/api/sessions/session-a/elone');
  assert.deepEqual(JSON.parse(fetchRequests[1].opts.body), {
    event_index: 18,
    backend: 'claude-opus-4.6',
  });
});

test('the session action dialog sends one request until that request is answered', async () => {
  const elements = buildSessionActionElements();
  const {context, fetchRequests} = buildContext({
    ACTIVE_BACKEND_ID: 'codex-o3',
    BACKEND_OPTIONS: {'codex-o3': 'Codex'},
    elements,
  });
  const confirm = elements.get('session-action-modal-confirm');

  context.forkSession('session-a', 12);
  const first = context.submitSessionActionModal();
  assert.equal(confirm.disabled, true);
  context.closeSessionActionModal();
  context.forkSession('session-a', 12);
  assert.equal(confirm.disabled, true);
  const second = context.submitSessionActionModal();
  await Promise.all([first, second]);

  assert.equal(fetchRequests.length, 1);
});

test('switchBackend updates the active backend badge in place on success', async () => {
  const {context, elements} = buildContext({
    ACTIVE_BACKEND_ID: 'claude-opus-4.6',
    BACKEND_OPTIONS: {'claude-opus-4.6': 'Opus 4.6', 'codex-o3': 'Codex O3'},
    BACKEND_LABELS: {
      'claude-opus-4.6': {'': ['Opus 4.6', 'Opus 4.6']},
      'codex-o3': {'': ['Codex O3', 'Codex O3']},
    },
    elements: new Map([
      ['backend-badge', createElement()],
    ]),
  });
  const posts = [];
  context.fetch = async (url, opts = {}) => {
    posts.push({url, method: opts.method});
    return {ok: true, headers: NO_STORED_COPY, async json() { return {id: 'session-a', backend: 'codex-o3'}; }};
  };

  await context.Sidebar.switchBackend('codex-o3');

  assert.deepEqual(posts, [
    {url: '/api/sessions/session-a/backend', method: 'POST'},
  ]);
  assert.equal(context.getActiveBackendId(), 'codex-o3');
  assert.equal(elements.get('backend-badge').textContent, 'Codex O3');
});

test('a refused star write restores the row star and shows the refusal in the page toast', async () => {
  const {context, elements, fetchRequests} = buildNavContext();
  const star = createElement({className: 'star-btn'});
  star.querySelector = (selector) => (selector === 'svg' ? {outerHTML: ''} : null);
  elements.set('star-work-1', star);
  const toasts = [];
  context.showToast = (message, isError, options) => toasts.push({message, isError, options});
  context.fetch = async (url, opts = {}) => {
    fetchRequests.push({url, method: opts.method});
    return {ok: false, status: 500, headers: NO_STORED_COPY,
      async json() { return {detail: 'The store refused the star'}; }};
  };

  await context.toggleSessionStar('work-1', false);

  assert.deepEqual(fetchRequests, [{url: '/api/sessions/work-1/star', method: 'POST'}]);
  assert.equal(star.classList.contains('text-yellow-400'), false);
  assert.equal(star.getAttribute('onclick').includes("'work-1', false"), true);
  // The toast's options come from the page's realm, so the fields are compared, not the object.
  assert.deepEqual(toasts.map((toast) => ({
    message: toast.message, isError: toast.isError, aboveComposer: toast.options.aboveComposer,
  })), [{message: 'The store refused the star', isError: true, aboveComposer: true}]);
});

test('the poll hands model_switch to the line, a turn\'s end reads once more, and a session change clears it', async () => {
  const {context, fetchCalls} = buildContext();
  const shown = [];
  context.Chat.setModelSwitch = (msg) => shown.push(msg);
  context.ensureActiveSessionViewPolling = () => {};
  context.renderUsageFromData = () => {};
  const notice = {role: 'model_fallback_notice', id: 'switch'};
  const answers = [undefined, notice];
  const fetchUsage = context.fetch;
  context.fetch = async (url, opts) => {
    const response = await fetchUsage(url, opts);
    const data = await response.json();
    const modelSwitch = answers.shift() || null;
    return {...response, json: async () => ({...data, model_switch: modelSwitch})};
  };

  context.masterThinking = true;
  const inflight = context.pollActiveSessionView();
  // The turn ends while the poll is in flight: its answer may predate the end.
  context.pollAfterTurn();
  await inflight;
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(fetchCalls.length, 2);
  assert.deepEqual(JSON.parse(JSON.stringify(shown)), [null, notice]);

  context.Sidebar.sessionViewParts.teardownActiveSessionView();
  assert.equal(shown.at(-1), null);
});
