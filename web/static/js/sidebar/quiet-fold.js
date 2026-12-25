// ---------------------------------------------------------------------------
// Quiet fold: a manager row the user has not touched for a day folds behind a
// "Show N quiet" line among its siblings, and returns live when a fact that
// matters to it changes. Nothing archives; the fold is display only, held in
// memory like the tree expansion. The listing carries the inputs: the stored
// last_viewed_at, the row's updated_at and created_at, and the facts status.js
// keeps (unread, waiting). Folding happens only when the list paints from a
// listing load or refresh; a memory repaint or a passing clock folds nothing.
// ---------------------------------------------------------------------------
(function() {
  const Sidebar = globalThis.Sidebar;

  // One day without a view, a message or a birth keeps a row out of the way.
  const QUIET_AFTER_MS = 24 * 60 * 60 * 1000;

  // What the fold reads from the files that load after this one, bound once by
  // groups-render.js: the row facts status.js keeps, the tree builder, the
  // grouped Workspace paint on screen (null while another view shows) and its
  // repaint.
  let host = null;

  function bindQuietFold(inputs) {
    host = inputs;
  }

  // The clock the fold reads, sampled when a whole-listing load or refresh is
  // about to paint (filters.js, groups-render.js). A single-row refresh takes no
  // sample. Every later
  // paint of that listing reads the same instant, so a row folds only on a
  // refresh and never because a clock passed while the list sat painted.
  let quietNowMs = Date.now();
  let refreshArmed = false;
  // The ids a refresh found quiet, minus the ones whose facts have since
  // brought them back. A row leaves this set the moment it stops qualifying
  // and stays out until the next refresh, so live events only ever unfold.
  let allowedQuiet = new Set();
  // The ids the last paint actually folded, for the live recheck's compare.
  let paintedQuiet = new Set();
  // The fold lines the reader opened, by sibling-list scope, in memory only.
  const quietExpandedScopes = new Set();
  let recheckQueued = false;

  // A page-load open owes its view to the first user sign, like the owed read
  // but without the unread condition: a page left open with nobody at it
  // records nothing on its own.
  let owedViewId = null;
  const VIEW_SIGN_EVENTS = ['pointermove', 'pointerdown', 'wheel', 'touchstart', 'keydown'];
  let viewSignArmed = false;

  function noteQuietListingRefresh() {
    quietNowMs = Date.now();
    refreshArmed = true;
  }

  // A row's timestamp field as epoch ms. Page rows carry the compacted times
  // as epoch minutes and the rest as ISO text; an absent field never happened.
  function rowTimeMs(value) {
    if (typeof value === 'number') return value * 60000;
    if (typeof value === 'string') {
      const ms = Date.parse(value);
      return Number.isNaN(ms) ? 0 : ms;
    }
    return 0;
  }

  // The fact renderScheduledFailedBadge (cron.js) shows: the bound schedule's
  // last run failed. The slot fields are the listing's own.
  function scheduleRunFailed(s) {
    const task = s.schedule_task;
    if (!task) return false;
    const slot = s.task_schedule_slots && s.task_schedule_slots[task];
    return !!slot && slot.last_run_status === 'failed';
  }

  function isWorkerRow(s) {
    return s.profile === 'worker';
  }

  // A manager row's own quiet conditions. openIds holds the open session and
  // its ancestors, which never fold.
  function quietOwnOk(s, openIds) {
    if (host.ownUnread(s.id) || host.ownWaiting(s.id)) return false;
    if (s.starred) return false;
    if (scheduleRunFailed(s)) return false;
    if (openIds.has(s.id)) return false;
    const latest = Math.max(
      rowTimeMs(s.last_viewed_at),
      rowTimeMs(s.updated_at),
      rowTimeMs(s.created_at),
    );
    return quietNowMs - latest >= QUIET_AFTER_MS;
  }

  // Whether one row's subtree satisfies the fold's constraints. A manager
  // needs its own quiet conditions and every descendant's; a worker needs no
  // unread and no Waiting on you, and its descendants the same. The answer is
  // the constraint an ancestor's fold reads — a worker never folds by itself.
  function makeQuietEval(childrenOf, openIds) {
    const memo = new Map();
    const evalRow = (s) => {
      const cached = memo.get(s.id);
      if (cached !== undefined) return cached;
      let ok = isWorkerRow(s)
        ? !host.ownUnread(s.id) && !host.ownWaiting(s.id)
        : quietOwnOk(s, openIds);
      if (ok) {
        for (const child of childrenOf.get(s.id) || []) {
          if (!evalRow(child)) {
            ok = false;
            break;
          }
        }
      }
      memo.set(s.id, ok);
      return ok;
    };
    return evalRow;
  }

  // The ids this paint's rows may fold: managers whose whole subtree is quiet.
  function quietCandidateIds(sessions, childrenOf, parentOf) {
    const openIds = new Set();
    for (let id = typeof SESSION_ID === 'string' ? SESSION_ID : null; id; id = parentOf.get(id)) {
      openIds.add(id);
    }
    const evalRow = makeQuietEval(childrenOf, openIds);
    const ids = new Set();
    for (const s of sessions) {
      if (!isWorkerRow(s) && evalRow(s)) ids.add(s.id);
    }
    return ids;
  }

  // The fold set one 'all' paint hides. A paint after a listing load or
  // refresh takes the whole candidate set; any other paint keeps the refresh's
  // set minus rows whose facts have since brought them back, so live events
  // only unfold and a fold waits for the next refresh.
  function quietFoldIds(sessions, childrenOf, parentOf) {
    const candidate = quietCandidateIds(sessions, childrenOf, parentOf);
    if (refreshArmed) {
      refreshArmed = false;
      allowedQuiet = candidate;
    } else {
      for (const id of allowedQuiet) {
        if (!candidate.has(id)) allowedQuiet.delete(id);
      }
    }
    const effective = new Set();
    for (const id of candidate) {
      if (allowedQuiet.has(id)) effective.add(id);
    }
    paintedQuiet = effective;
    return effective;
  }

  function sameIdSet(a, b) {
    if (a.size !== b.size) return false;
    for (const id of a) {
      if (!b.has(id)) return false;
    }
    return true;
  }

  // The live recheck: a fact that can bring a folded row back changed. It
  // repaints the last grouped paint's own arguments when the effective fold
  // set moved, so the return needs no reload and no listing fetch.
  function recheckQuietFolds() {
    const painted = host && host.paintedList();
    if (!painted) return;
    const {childrenOf, parentOf} = host.buildSessionTree(painted.sessions);
    const candidate = quietCandidateIds(painted.sessions, childrenOf, parentOf);
    const effective = new Set();
    for (const id of candidate) {
      if (allowedQuiet.has(id)) effective.add(id);
    }
    if (!sameIdSet(effective, paintedQuiet)) host.repaint();
  }

  function queueQuietRecheck() {
    if (recheckQueued) return;
    recheckQueued = true;
    Promise.resolve().then(() => {
      recheckQueued = false;
      recheckQuietFolds();
    });
  }

  // -------------------------------------------------------------------------
  // The fold line and its expansion, one scope per sibling list: 'g:<group>'
  // for a group's roots, 'n:<session>' for a parent's children.
  // -------------------------------------------------------------------------
  function isQuietFoldExpanded(scope) {
    return quietExpandedScopes.has(scope);
  }

  // The row options that hide a quiet row behind its scope's line until the
  // line opens, mirroring groupLimitItemOptions: the class and attributes land
  // on the row and on its subtree wrapper, so the fold hides both together.
  function quietFoldItemOptions(scope) {
    const expanded = quietExpandedScopes.has(scope);
    const safeScope = escapeHtmlAttr(scope);
    return {
      extraClass: `session-quiet-extra${expanded ? '' : ' hidden'}`,
      extraAttrs: `data-session-quiet-extra="${safeScope}"`,
    };
  }

  // The line itself, in the look of the group's Show all toggle.
  function renderQuietFoldToggle(scope, count, expanded) {
    const label = `${expanded ? 'Hide' : 'Show'} ${count} quiet`;
    return `<button type="button"
            class="session-quiet-toggle w-full text-left px-3 py-1.5 text-xs text-blue-400 hover:text-blue-300 hover:bg-slate-700/30 rounded-lg transition-colors"
            data-squiet-toggle="${escapeHtmlAttr(scope)}"
            data-squiet-count="${count}"
            aria-expanded="${expanded ? 'true' : 'false'}"
            onclick="event.stopPropagation(); toggleQuietFold(this.dataset.squietToggle)">${label}</button>`;
  }

  function toggleQuietFold(scope) {
    if (quietExpandedScopes.has(scope)) quietExpandedScopes.delete(scope);
    else quietExpandedScopes.add(scope);
    updateQuietFoldDom(scope, quietExpandedScopes.has(scope));
  }

  // The click flips the rows and the label in place, as the tree expansion does.
  function updateQuietFoldDom(scope, expanded) {
    document.querySelectorAll('[data-session-quiet-extra]').forEach(el => {
      if (el.dataset.sessionQuietExtra === scope) el.classList.toggle('hidden', !expanded);
    });
    document.querySelectorAll('.session-quiet-toggle').forEach(btn => {
      if (btn.dataset.squietToggle === scope) {
        btn.textContent = `${expanded ? 'Hide' : 'Show'} ${btn.dataset.squietCount} quiet`;
        btn.setAttribute('aria-expanded', expanded ? 'true' : 'false');
      }
    });
  }

  // -------------------------------------------------------------------------
  // The view reports: POST /view stamps last_viewed_at on the server, and the
  // painted row's copy takes the same stamp so the fold's next eval agrees.
  // -------------------------------------------------------------------------
  function paintedRow(sessionId) {
    const painted = host && host.paintedList();
    return painted && painted.sessions.find(s => s.id === sessionId);
  }

  function stampLocalView(sessionId) {
    const row = paintedRow(sessionId);
    if (row) row.last_viewed_at = new Date(Date.now()).toISOString();
  }

  function recordSessionView(sessionId) {
    if (!sessionId) return;
    stampLocalView(sessionId);
    fetch('/api/sessions/' + sessionId + '/view', {method: 'POST'})
      .then(res => {
        if (!res.ok) console.warn('Session view record refused:', res.status);
      })
      .catch(err => console.warn('Session view record failed:', err));
  }

  function disarmViewSign() {
    if (!viewSignArmed) return;
    viewSignArmed = false;
    VIEW_SIGN_EVENTS.forEach(name => window.removeEventListener(name, onViewSign));
  }

  // The first user sign after a page-load open is the act that makes the open
  // a view.
  function onViewSign() {
    if (!owedViewId) return;
    const sessionId = owedViewId;
    owedViewId = null;
    disarmViewSign();
    if (typeof SESSION_ID !== 'undefined' && SESSION_ID === sessionId) recordSessionView(sessionId);
  }

  function armViewSign() {
    if (viewSignArmed) return;
    viewSignArmed = true;
    VIEW_SIGN_EVENTS.forEach(name => window.addEventListener(name, onViewSign, {passive: true}));
  }

  function oweSessionView(sessionId) {
    if (!sessionId) return;
    owedViewId = sessionId;
    armViewSign();
  }

  // The session that landed its open: a user-started open is a view now, a
  // page-load open owes its view to the first sign. Either way the open
  // session's ancestors' fold set may have changed.
  function noteSessionOpened(sessionId, userStarted) {
    if (userStarted) recordSessionView(sessionId);
    else oweSessionView(sessionId);
    queueQuietRecheck();
  }

  // A star toggle keeps the stored row's flag current for the next quiet eval;
  // the button's own paint already flipped optimistically.
  function noteSessionStarred(sessionId, starred) {
    const row = paintedRow(sessionId);
    if (row) row.starred = !!starred;
    queueQuietRecheck();
  }

  // The session the page displays, so a change can name the one it leaves.
  let displayedId = typeof SESSION_ID === 'string' ? SESSION_ID : null;

  // Every path that moves the page off a session (switch, new session, welcome
  // view) announces it here. The leave records a view, so a session that stayed
  // open overnight does not fold the moment the user switches away.
  function noteQuietSessionChanged() {
    const left = displayedId;
    displayedId = typeof SESSION_ID === 'string' ? SESSION_ID : null;
    if (left && left !== displayedId) recordSessionView(left);
    if (owedViewId && owedViewId !== displayedId) {
      owedViewId = null;
      disarmViewSign();
    }
    queueQuietRecheck();
  }
  document.addEventListener('charliebot:active-session-changed', noteQuietSessionChanged);

  const GLOBALS = {
    bindQuietFold,
    noteQuietListingRefresh,
    queueQuietRecheck,
    quietFoldIds,
    isQuietFoldExpanded,
    quietFoldItemOptions,
    renderQuietFoldToggle,
    toggleQuietFold,
    recordSessionView,
    oweSessionView,
    noteSessionOpened,
    noteSessionStarred,
    // The user-sign handler, wired so a test or another module can deliver a
    // sign the same way the listeners do.
    noteQuietUserSign: onViewSign,
  };
  Sidebar.wire(GLOBALS);
})();
