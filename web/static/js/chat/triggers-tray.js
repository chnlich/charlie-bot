// ---------------------------------------------------------------------------
// Pending triggers tray (chat column)
// ---------------------------------------------------------------------------
// The chat column's view of the session's pending delayed triggers: one
// collapsible tray above the message list, below the view toggle. It
// lists the schedule_trigger records that
// GET /api/sessions/{id}/pending-triggers returns (pending only, fire_at
// ascending). Each row's inline two-step cancel posts to
// POST /api/internal/triggers/{sid}/{tid}/cancel. A worker session shows it too,
// whether or not its input area is shown. A session with zero pending triggers
// shows nothing at all.
//
// The sidebar bell and this tray are the same signal — the same amber, the
// same bell glyph. So the status poll is the only refetch signal here. The
// tray remembers the session's last (pending_trigger_count, next_trigger_at)
// as applySessionStatus hands it over, and refetches when either changes. No
// timer of its own. An in-tray cancel refetches immediately.
(function() {
  const Chat = globalThis.Chat;
  // chatOnly member of shared.js: reachable through the namespace, not as a bare global.
  const escapeJsSingleQuoted = Chat.escapeJsSingleQuoted;

  const TRAY_ID = 'pending-triggers-tray';
  const CANCEL_REVERT_MS = 3000;

  // One active session's tray state. traySessionId is the session the fetched
  // records belong to. The poll handoff and the bell only act on a session
  // the tray has opened.
  let traySessionId = null;
  let trayTriggers = [];
  let trayExpanded = false;
  let trayExpandOnNextOpen = false;
  let trayKnownStatus = null;  // {count, nextMs} — the last (count, next) the tray rendered
  let trayFetchGen = 0;
  const trayCancelArms = new Map();  // trigger id -> revert timer id

  function trayElement() {
    return document.getElementById(TRAY_ID);
  }

  function bellSvg() {
    return cbIcon('notification', 16, 'text-amber-400 flex-shrink-0');
  }

  // The tray's disclosure mark: chevron-right while the tray is collapsed, chevron-down while expanded.
  function chevronSvg(open, extraClass) {
    return Chat.disclosureIcon(open, 16, 'text-slate-500 flex-shrink-0' + (open ? ' ml-auto' : '')
      + (extraClass ? ' ' + extraClass : ''));
  }

  // The --watch spellings: a local pid renders with its kind prefix so the
  // bare number cannot read as any other count. Remote, slurm and login
  // targets keep the session trigger --watch form the master registered them
  // with.
  function watchTargetLabel(t) {
    if (t.kind === 'slurm_job') return (t.host ? t.host + ':' : '') + 'slurm:' + t.job_id;
    if (t.kind === 'remote_pid') return t.host + ':' + t.pid;
    if (t.kind === 'login') return 'login:' + t.name;
    if (t.kind === 'github_tests') return t.repo + (t.commit ? '@' + t.commit : '#' + t.pull);
    return 'pid ' + t.pid;
  }

  function watchTargetsLabel(targets) {
    return (targets || []).map(watchTargetLabel).join(', ');
  }

  // "(in 3h 52m)" — the remaining time until fire_at, in the viewer's local
  // frame. updateRelativeTimes keeps every .tray-reltime span current through
  // the page's existing relative-time sweep, so the text here only has to be
  // right at render time.
  function relTimeSpan(iso) {
    return '<span class="tray-reltime" data-time="' + escapeHtmlAttr(iso) + '">'
      + escapeHtml(relativeFireIn(iso)) + '</span>';
  }

  function pendingTriggerCountLabel(n) {
    return n + ' pending trigger' + (n === 1 ? '' : 's');
  }

  // "fires at Oct 17, 2:43 PM (in ...)" for a pure delay. "fires when <targets>
  // exit(s) · at the latest Oct 17, 2:43 PM (in ...)" for a watched trigger. GitHub
  // targets finish testing rather than exit.
  function trayConditionHtml(tr) {
    const when = formatTimeLabel(tr.fire_at) + ' ' + relTimeSpan(tr.fire_at);
    const targets = tr.watch_targets || [];
    if (!targets.length) return 'fires at ' + when;
    const one = targets.length === 1;
    const verb = targets.every((t) => t.kind === 'github_tests')
      ? (one ? 'finishes testing' : 'finish testing') : (one ? 'exits' : 'exit');
    return 'fires when <span class="tray-mono text-amber-300">' + escapeHtml(watchTargetsLabel(targets))
      + '</span> ' + verb + ' · at the latest ' + when;
  }

  function trayCancelButtonHtml(tr, armed) {
    const call = 'trayCancelClick(event, \'' + escapeJsSingleQuoted(tr.session_id) + '\', \''
      + escapeJsSingleQuoted(tr.id) + '\')';
    if (armed) {
      return '<button class="px-2 py-0.5 rounded-md text-xs font-medium text-red-400 border border-red-500 flex-shrink-0"'
        + ' title="Click again to cancel" onclick="' + call + '">Cancel?</button>';
    }
    return '<button class="p-1 rounded hover:bg-slate-700 text-slate-500 hover:text-red-400 flex-shrink-0"'
      + ' title="Cancel trigger" onclick="' + call + '">'
      + cbIcon('close', 14) + '</button>';
  }

  function trayRowHtml(tr, last) {
    const cancelError = tr.cancelError
      ? '<p class="text-xs text-red-400 mt-1">' + escapeHtml(tr.cancelError) + '</p>' : '';
    return '<div class="flex items-start gap-3 px-3 py-2.5' + (last ? '' : ' border-b border-slate-700/60')
      + '" data-trigger-row="' + escapeHtmlAttr(tr.id) + '">'
      + '<div class="flex-1 min-w-0">'
      + '<p class="text-sm text-slate-200 break-words">' + escapeHtml(tr.message) + '</p>'
      + '<p class="text-xs text-slate-400 mt-0.5 break-words">' + trayConditionHtml(tr) + '</p>'
      + cancelError
      + '</div>'
      + trayCancelButtonHtml(tr, trayCancelArms.has(tr.id))
      + '</div>';
  }

  // The collapsed row container is a flex row (direction row) that wraps below
  // sm: and never wraps from sm: up. Below sm: the message takes the full flex
  // basis and the last order. So it always starts a second line of its own,
  // whatever other nodes join the first line (bell, label, time, +N, chevron).
  // The watch target, the relative time and both separators are sm:-only:
  // line 1 has no room for them, and line 2 belongs to the message. From sm:
  // up the watch target, the relative time and the message may shrink: a long
  // label truncates, and its full text stays in the title. The bell, the clock,
  // the +N count and the expand arrow keep their content, so a long label does
  // not push the arrow out of the card.
  function trayCollapsedHtml() {
    const next = trayTriggers[0];
    const targets = next.watch_targets || [];
    let html = '<div class="tray-border rounded-xl bg-slate-800 flex flex-wrap sm:flex-nowrap'
      + ' items-center gap-x-2 gap-y-1 px-3 py-2 text-sm cursor-pointer"'
      + ' role="button" title="Show all pending triggers" onclick="togglePendingTriggersTray(true)">'
      + bellSvg()
      + '<span class="text-amber-300 font-medium whitespace-nowrap">Next trigger</span>'
      + '<span class="text-slate-200 whitespace-nowrap">' + escapeHtml(nextFireTime(new Date(next.fire_at))) + '</span>'
      + '<span class="hidden sm:inline text-slate-500 min-w-0 truncate" title="'
      + escapeHtmlAttr(relativeFireIn(next.fire_at)) + '">' + relTimeSpan(next.fire_at) + '</span>';
    if (targets.length) {
      html += '<span class="shrink-0 text-slate-600 hidden sm:inline">·</span>'
        + '<span class="tray-mono text-amber-300 whitespace-nowrap min-w-0 truncate hidden sm:inline" title="'
        + escapeHtmlAttr(watchTargetsLabel(targets)) + '">' + escapeHtml(watchTargetsLabel(targets)) + '</span>';
    }
    html += '<span class="shrink-0 text-slate-600 hidden sm:inline">·</span>'
      + '<span class="truncate text-slate-400 min-w-[3rem] basis-full order-last sm:order-none sm:flex-1" title="'
      + escapeHtmlAttr(next.message) + '">' + escapeHtml(next.message) + '</span>';
    if (trayTriggers.length > 1) {
      // A phone row has no room for " more": the count alone shows below sm,
      // and the title keeps the full text.
      html += '<span class="text-xs text-slate-500 whitespace-nowrap" title="'
        + '+' + (trayTriggers.length - 1) + ' more">+' + (trayTriggers.length - 1)
        + '<span class="hidden sm:inline"> more</span></span>';
    }
    return html + chevronSvg(false, 'ml-auto sm:ml-0') + '</div>';
  }

  // The expanded header keeps its count and its chevron inside the card, which clips overflow: the fire time and the
  // relative time each wrap as one unit.
  // Below sm: the header has no room for the relative time beside them, so only the fire time shows, as in the
  // collapsed row.
  function trayExpandedHtml() {
    const next = trayTriggers[0];
    const rows = trayTriggers.map((tr, i) => trayRowHtml(tr, i === trayTriggers.length - 1)).join('');
    return '<div class="tray-border rounded-xl bg-slate-800 overflow-hidden">'
      + '<div class="flex items-center gap-2 px-3 py-2 text-sm border-b border-slate-700 cursor-pointer"'
      + ' role="button" title="Hide pending triggers" onclick="togglePendingTriggersTray(false)">'
      + bellSvg()
      + '<span class="text-amber-300 font-medium whitespace-nowrap">' + escapeHtml(pendingTriggerCountLabel(trayTriggers.length)) + '</span>'
      + '<span class="text-slate-500 min-w-0">· next '
      + '<span class="text-slate-200 whitespace-nowrap">' + escapeHtml(nextFireTime(new Date(next.fire_at))) + '</span>'
      + ' <span class="hidden sm:inline whitespace-nowrap">' + relTimeSpan(next.fire_at) + '</span></span>'
      + chevronSvg(true)
      + '</div>'
      + '<div class="max-h-48 overflow-y-auto">' + rows + '</div>'
      + '</div>';
  }

  // The loader reserves the slot's height for a first screen's trigger until the
  // first draw. A path that draws nothing ends the reservation here, and the slot
  // is hidden again when it holds no tray.
  // Every change of the tray's height goes through scroll.js keepRowsWhileTrayChanges, so the list's rows keep their
  // place while the tray shows, hides or resizes above the list; a reader at the top sees the first row whole instead.
  function endReservation() {
    const tray = trayElement();
    if (!tray) return;
    Chat.keepRowsWhileTrayChanges(() => {
      tray.classList.remove('tray-reserved');
      if (!tray.childElementCount) tray.classList.add('hidden');
    });
  }

  function renderTray() {
    const tray = trayElement();
    if (!tray) return;
    Chat.keepRowsWhileTrayChanges(() => paintTray(tray));
  }

  function paintTray(tray) {
    tray.classList.remove('tray-reserved');
    if (pageIsOffline()) {
      tray.classList.remove('hidden');
      tray.innerHTML = offlinePanelMark();
      return;
    }
    if (!trayTriggers.length) {
      tray.classList.add('hidden');
      tray.innerHTML = '';
      return;
    }
    tray.classList.remove('hidden');
    tray.innerHTML = trayExpanded ? trayExpandedHtml() : trayCollapsedHtml();
  }

  function disarmAllCancels() {
    trayCancelArms.forEach((timer) => clearTimeout(timer));
    trayCancelArms.clear();
  }

  // Whether a pending trigger counts toward the sidebar's pending-trigger
  // state: it does unless every watched target is a login row. A login watch's
  // ask derives from the watched rows, so the watch itself stays out of the
  // count the status poll hands over. A trigger with no watch targets — a
  // pure delay or a --cmd wrapper — always counts.
  function countsTowardSidebar(tr) {
    const targets = tr.watch_targets;
    return !Array.isArray(targets) || targets.length === 0
      || targets.some((target) => target.kind !== 'login');
  }

  // The (count, next) pair the fetched list itself proves: the open fetch
  // seeds the remembered pair. So the first status poll after a session open
  // refetches only when the state actually moved. The count is the sidebar's,
  // which skips a trigger whose watched targets are all login rows; the next
  // fire time stays the earliest of every pending trigger, so a login watch
  // coming or going still moves the pair and refetches the tray.
  function statusFromTriggers(triggers) {
    return {
      count: (triggers || []).filter(countsTowardSidebar).length,
      nextMs: triggers.length ? Date.parse(triggers[0].fire_at) : null,
    };
  }

  async function fetchAndRenderTray(sessionId) {
    if (pageIsOffline()) {
      endReservation();
      return;
    }
    const gen = ++trayFetchGen;
    try {
      const res = await fetch('/api/sessions/' + sessionId + '/pending-triggers',
          {signal: viewRequestSignal()});
      if (!res.ok) throw new Error('HTTP ' + res.status);
      const records = await res.json();
      if (gen !== trayFetchGen || sessionId !== SESSION_ID) return;
      trayTriggers = records;
      disarmAllCancels();
      trayKnownStatus = statusFromTriggers(records);
    } catch (err) {
      console.error('pending-triggers fetch failed:', err);
      endReservation();
      return;
    }
    renderTray();
  }

  // Session open (first page load and SPA switch ride renderSessionView). A
  // fresh session resets the tray to its collapsed default unless the bell's
  // open-and-expand intent is pending.
  // `records` is the session's pending-triggers list when the caller holds it: a first screen carries it, so the tray
  // paints that list and seeds the status handoff with no fetch. Without it, the tray fetches the list.
  function renderPendingTriggersTray(sessionId, records) {
    const tray = trayElement();
    if (!tray) return;
    if (!sessionId) {
      traySessionId = null;
      trayTriggers = [];
      trayExpanded = false;
      trayExpandOnNextOpen = false;
      trayKnownStatus = null;
      disarmAllCancels();
      renderTray();
      return;
    }
    if (traySessionId !== sessionId) {
      traySessionId = sessionId;
      trayTriggers = [];
      trayExpanded = trayExpandOnNextOpen;
      trayExpandOnNextOpen = false;
      trayKnownStatus = null;
      disarmAllCancels();
    }
    if (Array.isArray(records)) {
      // A fetch the open started before this list belongs to an older answer, so it lands on nothing.
      trayFetchGen++;
      trayTriggers = records;
      disarmAllCancels();
      trayKnownStatus = statusFromTriggers(records);
      renderTray();
      return;
    }
    fetchAndRenderTray(sessionId);
  }

  // The status poll's handoff (applySessionStatus): refetch only when the
  // session's (pending_trigger_count, next_trigger_at) pair moved against what
  // the tray last rendered.
  function setSessionPendingTriggerTrayStatus(sid, status) {
    if (sid !== SESSION_ID || traySessionId !== sid) return;
    const count = Number(status && status.pending_trigger_count) || 0;
    const nextMs = status && status.next_trigger_at ? Date.parse(status.next_trigger_at) : null;
    const known = trayKnownStatus;
    if (known && known.count === count && known.nextMs === nextMs) return;
    trayKnownStatus = {count, nextMs};
    fetchAndRenderTray(sid);
  }

  function togglePendingTriggersTray(expand) {
    trayExpanded = !!expand;
    renderTray();
  }

  // The sidebar bell: on the open session the tray expands in place, and the
  // answer is true. For another session the answer is false: the caller
  // switches there, and the tray opens expanded once the switch lands.
  function expandPendingTriggersTray(sid) {
    if (sid === SESSION_ID && traySessionId === sid) {
      trayExpanded = true;
      renderTray();
      return true;
    }
    trayExpandOnNextOpen = true;
    return false;
  }

  // The row's two-step cancel: the first click arms ("Cancel?") for
  // CANCEL_REVERT_MS, a second click inside the window calls the cancel
  // endpoint, a revert or a success refetch disarms. A non-2xx answer or a
  // network error keeps the row and shows what failed inside it.
  function trayCancelClick(event, sessionId, triggerId) {
    event.preventDefault();
    event.stopPropagation();
    const armed = trayCancelArms.get(triggerId);
    if (armed === undefined) {
      trayCancelArms.set(triggerId, setTimeout(() => {
        trayCancelArms.delete(triggerId);
        renderTray();
      }, CANCEL_REVERT_MS));
      renderTray();
      return;
    }
    clearTimeout(armed);
    trayCancelArms.delete(triggerId);
    cancelTrayTrigger(sessionId, triggerId);
  }

  async function cancelTrayTrigger(sessionId, triggerId) {
    const tr = trayTriggers.find((t) => t.id === triggerId);
    let failureText = null;
    try {
      const res = await fetch('/api/internal/triggers/' + encodeURIComponent(sessionId) + '/'
        + encodeURIComponent(triggerId) + '/cancel', {method: 'POST'});
      if (!res.ok) {
        let detail = null;
        if ((res.headers.get('content-type') || '').includes('application/json')) {
          const body = await res.json();
          detail = body && body.detail ? String(body.detail) : null;
        }
        failureText = 'Cancel failed: HTTP ' + res.status + (detail ? ' · ' + detail : '');
        throw new Error(failureText);
      }
    } catch (err) {
      console.error('trigger cancel failed:', err);
      if (tr) tr.cancelError = failureText || 'Cancel failed: network error · ' + err.message;
      renderTray();
      return;
    }
    if (sessionId !== SESSION_ID) return;
    fetchAndRenderTray(sessionId);
  }

  // The tray shows the offline label while the page is offline and loads once it is back.
  window.addEventListener('offline', renderTray);
  window.addEventListener('online', () => renderPendingTriggersTray(SESSION_ID));

  Chat.wire({
    renderPendingTriggersTray,
    setSessionPendingTriggerTrayStatus,
    togglePendingTriggersTray,
    expandPendingTriggersTray,
    trayCancelClick,
  }, {});

})();
