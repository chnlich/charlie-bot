// ---------------------------------------------------------------------------
// Plan panel — full-content-area view for plan lineage review.
//
// Marker `cbpanel` is the single URL-fragment marker that activates the
// artifact comment tray inside this view's iframe. artifact-comments.js
// checks the same literal (`'cbpanel'`) in its framed guard. Keep both in
// sync when renaming. The standalone "Open in tab" path omits the marker so
// the comment tray activates via the top-level-page branch instead.
// ---------------------------------------------------------------------------
const PLAN_PANEL_MARKER = 'cbpanel';

const planPanel = (() => {
  let _registry = {plans: []};
  let _loaded = false;
  let _loadedSessionId = null;
  let _errors = [];
  let _loadError = '';   // why the current session's last registry read failed; a commit clears it
  let _selectedPlanId = null;
  let _selectedVersion = null;
  // Compare with previous toggle. Reset to the selected version's default (on when a
  // predecessor exists) at every selection change. A user click overrides it
  // until the next change of plan or version.
  let _diffEnabled = false;
  let _loadedViewerKey = null;
  let _stale = true;
  let _fetchGeneration = 0;
  let _loadPromise = null;
  let _loadPromiseSessionId = null;
  // The session whose panel markup render() last painted, null once a later commit outdates the markup.
  // A load can commit while the Plans tab is hidden; the next show then paints from that commit.
  let _renderedSessionId = null;

  // -- Pure helpers (exported for testing) --------------------------------

  function _isApproved(plan) {
    return plan && plan.takeoff != null && plan.closed == null;
  }

  function _isClosed(plan) {
    return plan && plan.closed != null;
  }

  function _latestVersion(plan) {
    if (!plan || !plan.versions || !plan.versions.length) return null;
    return plan.versions[plan.versions.length - 1];
  }

  function _currentSessionId() {
    if (typeof SESSION_ID === 'undefined' || SESSION_ID == null) return null;
    return SESSION_ID;
  }

  function selectDefaultLineage(plans) {
    if (!plans || !plans.length) return null;
    var open = plans.filter(function(p) {
      return !_isClosed(p) && !_isApproved(p);
    });
    var target = open.length ? open[open.length - 1] : plans[plans.length - 1];
    var latest = _latestVersion(target);
    if (!latest) return null;
    return {planId: target.id, version: latest.v};
  }

  function isStaleVersion(plan, version) {
    if (!plan || !plan.versions) return false;
    var latest = _latestVersion(plan);
    if (!latest) return false;
    return version < latest.v;
  }

  // The lineage version immediately before `version` (greatest v below it), or
  // null — this is what the Compare with previous toggle and its ?diff= query key off.
  function predecessorVersion(plan, version) {
    if (!plan || !plan.versions) return null;
    var pred = null;
    for (var i = 0; i < plan.versions.length; i++) {
      var v = plan.versions[i];
      if (v.v < version && (pred === null || v.v > pred.v)) pred = v;
    }
    return pred;
  }

  function hasPredecessor(plan, version) {
    return predecessorVersion(plan, version) !== null;
  }

  function detectNewPlanOrVersion(prev, next) {
    var prevPlans = (prev && prev.plans) || [];
    var nextPlans = (next && next.plans) || [];
    var prevById = {};
    for (var i = 0; i < prevPlans.length; i++) {
      prevById[prevPlans[i].id] = prevPlans[i];
    }
    for (var j = 0; j < nextPlans.length; j++) {
      var np = nextPlans[j];
      var pp = prevById[np.id];
      if (!pp) {
        var lv = _latestVersion(np);
        if (lv) return {planId: np.id, version: lv.v};
        continue;
      }
      var prevVersions = {};
      for (var k = 0; k < pp.versions.length; k++) {
        prevVersions[pp.versions[k].v] = true;
      }
      for (var m = 0; m < np.versions.length; m++) {
        if (!prevVersions[np.versions[m].v]) {
          return {planId: np.id, version: np.versions[m].v};
        }
      }
    }
    return null;
  }

  function formatPlanStateLabel(plan) {
    if (!plan) return '';
    if (plan.takeoff != null && plan.state === 'approved') {
      return 'approved \u00B7 v' + plan.takeoff.v;
    }
    return plan.state || '';
  }

  // urlKind must name the caller: it is all a missing SESSIONS_ROOT error has
  // to say which of the panel's surfaces hit the misconfiguration.
  function _filesUrl(file, sessionId, sessionsRoot, urlKind) {
    var root = sessionsRoot;
    if (typeof window !== 'undefined' && window.SESSIONS_ROOT && !root) {
      root = window.SESSIONS_ROOT;
    }
    if (!root) {
      throw new Error('SESSIONS_ROOT not available for ' + urlKind);
    }
    return '/absolute_filepath' + root + '/' + sessionId + '/' + file;
  }

  // diffFile, when set, rides as the ?diff= query *before* the #cbsession=…
  // fragment, so the fragment stays last in every address this panel builds.
  // The file is a session-relative POSIX path, so its slashes stay literal.
  function encodeDiffFile(diffFile) {
    return encodeURIComponent(diffFile).replace(/%2F/g, '/');
  }

  // The address shape every plan-page URL this panel builds shares: the
  // /absolute_filepath URL, then the ?diff= query ahead of the fragment (see
  // encodeDiffFile), then the #cbsession= fragment. The withPanelMarker flag
  // appends `&cbpanel=1` inside the fragment. The framed guard in
  // artifact-comments.js reads that marker. The urlKind parameter names the
  // caller in the SESSIONS_ROOT error.
  function _planPageUrl(file, sessionId, sessionsRoot, diffFile, urlKind, withPanelMarker) {
    var url = _filesUrl(file, sessionId, sessionsRoot, urlKind);
    if (diffFile) url += '?diff=' + encodeDiffFile(diffFile);
    url = stampViewingSessionFragment(url, sessionId);
    if (withPanelMarker) url += '&' + PLAN_PANEL_MARKER + '=1';
    return url;
  }

  function buildIframeUrl(file, sessionId, sessionsRoot, diffFile) {
    return _planPageUrl(file, sessionId, sessionsRoot, diffFile, 'plan panel iframe URL', true);
  }

  // The file pair behind both FromVersion builders: the version's file plus,
  // when the diff toggle is on, its predecessor's. Null when the version is
  // not in the plan.
  function _versionFiles(plan, version, diffOn) {
    var ver = _findVersion(plan, version);
    if (!ver) return null;
    var pred = diffOn ? predecessorVersion(plan, version) : null;
    return {file: ver.file, diffFile: pred ? pred.file : null};
  }

  function buildIframeUrlFromVersion(plan, version, sessionId, sessionsRoot, diffOn) {
    var files = _versionFiles(plan, version, diffOn);
    return files ? buildIframeUrl(files.file, sessionId, sessionsRoot, files.diffFile) : null;
  }

  // Standalone URL for the "Open in tab" action — no cbpanel marker. The page
  // is not in an iframe, so the comment tray activates via the top-level-page
  // branch of artifact-comments.js and the framed guard is skipped.
  function buildStandaloneUrl(file, sessionId, sessionsRoot, diffFile) {
    return _planPageUrl(file, sessionId, sessionsRoot, diffFile, 'plan standalone URL', false);
  }

  function buildStandaloneUrlFromVersion(plan, version, sessionId, sessionsRoot, diffOn) {
    var files = _versionFiles(plan, version, diffOn);
    return files ? buildStandaloneUrl(files.file, sessionId, sessionsRoot, files.diffFile) : null;
  }

  // -- DOM helpers --------------------------------------------------------

  function _getEl(id) {
    return document.getElementById(id);
  }

  function _findPlan(id) {
    var plans = _registry.plans || [];
    for (var i = 0; i < plans.length; i++) {
      if (String(plans[i].id) === String(id)) return plans[i];
    }
    return null;
  }

  function _findVersion(plan, version) {
    if (!plan || !plan.versions) return null;
    for (var i = 0; i < plan.versions.length; i++) {
      if (plan.versions[i].v === version) return plan.versions[i];
    }
    return null;
  }

  // -- Rendering ----------------------------------------------------------

  function _renderSelector() {
    var sel = _getEl('plan-selector');
    if (!sel) return;
    var plans = _registry.plans || [];
    if (!plans.length) {
      sel.innerHTML = '<option value="">No plans</option>';
      return;
    }
    sel.innerHTML = plans.map(function(p) {
      var label = '#' + p.id + ' ' + escapeHtmlAttr(p.title || '(untitled)') +
        ' [' + escapeHtmlAttr(formatPlanStateLabel(p)) + ']';
      return '<option value="' + escapeHtmlAttr(p.id) + '"' +
        (String(p.id) === String(_selectedPlanId) ? ' selected' : '') +
        '>' + label + '</option>';
    }).join('');
  }

  function _renderVersionSwitcher() {
    var sel = _getEl('plan-version-selector');
    if (!sel) return;
    var plan = _findPlan(_selectedPlanId);
    if (!plan || !plan.versions || !plan.versions.length) {
      sel.innerHTML = '';
      sel.style.display = 'none';
      return;
    }
    sel.style.display = '';
    sel.innerHTML = plan.versions.map(function(v) {
      return '<option value="' + escapeHtmlAttr(v.v) + '"' +
        (v.v === _selectedVersion ? ' selected' : '') +
        '>v' + escapeHtmlAttr(v.v) + '</option>';
    }).join('');
  }

  function _renderStaleNotice() {
    var notice = _getEl('plan-stale-notice');
    if (!notice) return;
    var plan = _findPlan(_selectedPlanId);
    if (!plan || _selectedVersion == null) {
      notice.classList.add('hidden');
      return;
    }
    notice.classList.toggle('hidden', !isStaleVersion(plan, _selectedVersion));
  }

  // Shown only when the selected version has a predecessor in the lineage, so
  // version 1 never offers the comparison.
  function _renderDiffToggle() {
    var wrap = _getEl('plan-diff-toggle-wrap');
    if (!wrap) return;
    var plan = _findPlan(_selectedPlanId);
    var show = plan != null && _selectedVersion != null && hasPredecessor(plan, _selectedVersion);
    wrap.classList.toggle('hidden', !show);
    var box = _getEl('plan-diff-toggle');
    if (box) box.checked = _diffEnabled;
  }

  function _viewerKey(planId, version, sessionId, diffOn) {
    if (planId == null || version == null) return null;
    return String(sessionId) + ':' + String(planId) + ':' + String(version) + ':' + (diffOn ? 'diff' : 'clean');
  }

  function _renderViewer() {
    var iframe = _getEl('plan-viewer');
    if (!iframe) return;
    var plan = _findPlan(_selectedPlanId);
    if (!plan || _selectedVersion == null) {
      iframe.src = '';
      _loadedViewerKey = null;
      return;
    }
    // The session component is always read live so a session switch reloads
    // the iframe even when (planId, version) is unchanged across sessions.
    // The diff toggle state is part of the key for the same reason: flipping
    // it must reload the iframe between the annotated and the clean page.
    var sid = _currentSessionId();
    var key = _viewerKey(_selectedPlanId, _selectedVersion, sid, _diffEnabled);
    if (key === _loadedViewerKey) return;
    // The plan page asks the server for its stored answers, so a hidden tab leaves it unloaded; onTabShown loads it.
    var panel = _getEl('tab-plans');
    if (!panel || panel.classList.contains('hidden')) return;
    try {
      iframe.src = buildIframeUrlFromVersion(plan, _selectedVersion, sid, undefined, _diffEnabled);
      // An address assigned offline may never have loaded: leave it unrecorded, so the next paint assigns it again.
      _loadedViewerKey = pageIsOffline() ? null : key;
    } catch (e) {
      console.error('plan-panel: failed to build iframe URL', e);
      iframe.src = '';
      _loadedViewerKey = null;
    }
  }

  function _highlightTabBadge(on) {
    var btn = _getEl('btn-chat-plans');
    if (!btn) return;
    var dot = btn.querySelector('.plan-tab-dot');
    if (on) {
      if (!dot) {
        const holder = document.createElement('span');
        holder.innerHTML = cbIcon('dot', 8, 'plan-tab-dot ml-1 inline-block text-blue-400');
        dot = holder.firstElementChild;
        btn.appendChild(dot);
      }
      dot.style.display = '';
    } else {
      if (dot) dot.style.display = 'none';
    }
  }

  // The offline label takes the empty state's and the viewer's place while the page is offline; the registry is read
  // once it is back (the online listener below).
  function _paintOfflinePlanPanel() {
    var toolbar = _getEl('plan-toolbar');
    if (toolbar) toolbar.classList.toggle('hidden', true);
    _getEl('plan-empty-state').style.display = 'none';
    _getEl('plan-viewer').style.display = 'none';
    var label = _getEl('plan-offline-label');
    label.innerHTML = offlinePanelMark();
    label.style.display = '';
  }

  function render() {
    var panel = _getEl('tab-plans');
    if (!panel) return;
    if (pageIsOffline()) {
      _paintOfflinePlanPanel();
      return;
    }
    _renderedSessionId = _currentSessionId();
    var empty = _getEl('plan-empty-state');
    var viewer = _getEl('plan-viewer');
    var plans = _registry.plans || [];
    // Every toolbar control but Refresh acts on a plan: the two selectors would
    // draw as empty boxes and Open in tab would open nothing. A plan-less
    // session keeps the empty state alone, and the empty state carries Refresh.
    var toolbar = _getEl('plan-toolbar');
    // With no rows because the read failed, the panel must not call the session one without plans.
    _getEl('plan-empty-text').textContent = _loadError
      ? 'Could not load plans: ' + _loadError + '. Click Refresh to try again.'
      : 'No plans registered for this session.';
    if (!plans.length) {
      if (toolbar) toolbar.classList.toggle('hidden', true);
      if (empty) empty.style.display = '';
      if (viewer) { viewer.src = ''; viewer.style.display = 'none'; }
      _loadedViewerKey = null;
      var sel = _getEl('plan-selector');
      if (sel) sel.innerHTML = '';
      var vsel = _getEl('plan-version-selector');
      if (vsel) vsel.innerHTML = '';
      var notice = _getEl('plan-stale-notice');
      if (notice) notice.classList.add('hidden');
      var diffWrap = _getEl('plan-diff-toggle-wrap');
      if (diffWrap) diffWrap.classList.add('hidden');
      return;
    }
    if (toolbar) toolbar.classList.toggle('hidden', false);
    if (empty) empty.style.display = 'none';
    if (viewer) viewer.style.display = '';
    _renderSelector();
    _renderVersionSwitcher();
    _renderStaleNotice();
    _renderDiffToggle();
    _renderViewer();
  }

  // -- Data: single commit point ------------------------------------------

  // The only writer of _registry / _loaded / _loadedSessionId. Discards the
  // write when the session has changed (sid !== current), or when a newer
  // fetch generation has superseded this one. The generation is a monotonic
  // guard against a stale completion from a slow/older fetch landing after a
  // newer one.
  function _commitRegistry(sid, data, generation) {
    if (sid !== _currentSessionId()) return false;
    if (generation !== _fetchGeneration) return false;
    _registry = data || {plans: []};
    _errors = Array.isArray(data && data.errors) ? data.errors : [];
    if (_errors.length) {
      console.warn('plan-panel: registry returned ' + _errors.length + ' error(s)', _errors);
    }
    _loadError = '';
    _loaded = true;
    _loadedSessionId = sid;
    // The committed registry is current: only a later network loss or failed read may stale it again.
    _stale = false;
    _renderedSessionId = null;
    return true;
  }

  // For a commit whose reader draws nothing itself: a shown panel is painted now, a hidden one on its next show.
  function _paintIfShown() {
    var panel = _getEl('tab-plans');
    if (!panel || panel.classList.contains('hidden')) return;
    _ensureSelection();
    render();
  }

  // Second writer of the cached registry, complementing _commitRegistry: this
  // one only *clears*, and it never writes _loadedSessionId. Leaving the
  // session mismatch in place is what makes the next onTabShown retry.
  function _resetForSessionChange() {
    _registry = {plans: []};
    _errors = [];
    _loadError = '';
    _loaded = false;
    _selectedPlanId = null;
    _selectedVersion = null;
    _diffEnabled = false;
    _loadedViewerKey = null;
    _highlightTabBadge(false);   // fallback for any path that skips the hook
    render();                    // empty state, synchronously
  }

  async function _fetchRegistry(sid) {
    var resp = await fetch('/api/sessions/' + encodeURIComponent(sid) + '/plans',
        {signal: viewRequestSignal()});
    if (!resp.ok) {
      throw new Error('HTTP ' + resp.status);
    }
    return resp.json();
  }

  // Refetch and commit under a fresh generation. False means either the fetch
  // failed or the commit was superseded (see the _commitRegistry guard), and
  // the caller must bail without touching the selection or the DOM.
  async function _refetchRegistry(sid, failLabel) {
    if (pageIsOffline()) return false;
    var generation = ++_fetchGeneration;
    try {
      var data = await _fetchRegistry(sid);
      return _commitRegistry(sid, data, generation);
    } catch (e) {
      console.error(failLabel, e);
      _reportRefetchFailure(sid, generation, e);
      return false;
    }
  }

  // A failed refetch keeps the rows the panel has, paints them and says so in a toast. With no rows, the empty state
  // says it. An aborted read (the view it was for is being left) and a superseded one report nothing.
  function _reportRefetchFailure(sid, generation, error) {
    if (sid !== _currentSessionId() || generation !== _fetchGeneration) return;
    // A read that overtook the session's first load leaves the panel on the previous session:
    // commit no rows for this one.
    if (_loadedSessionId !== sid) _commitRegistry(sid, {plans: []}, generation);
    _stale = true;   // the next tab open reads again
    if (error.name === 'AbortError') return;
    if ((_registry.plans || []).length) {
      showToast('Could not load plans: ' + error.message, true, {aboveComposer: true});
      _ensureSelection();
    } else {
      _loadError = error.message;
    }
    render();
  }

  function ensureLoaded() {
    var sid = _currentSessionId();
    // Reuse an in-flight/completed load only when it is for the current
    // session. Session switching is an in-place SPA swap (SESSION_ID changes
    // without a page reload), so a promise/snapshot from the previous session
    // must not be reused. Otherwise the chat embed path would decide
    // registered-vs-not against the previous session's registry and mis-render
    // another session's plan cards (file names like plan_01.html collide).
    if (_loadPromise && _loadPromiseSessionId === sid) return _loadPromise;
    _loadPromiseSessionId = sid;
    if (!sid) {
      _loadPromise = Promise.resolve();
      _commitRegistry(null, {plans: []}, ++_fetchGeneration);
      return _loadPromise;
    }
    var generation = ++_fetchGeneration;
    _loadPromise = (async () => {
      // This load can supersede a tab show's read, which then paints nothing, so a commit here paints.
      var committed = false;
      try {
        var data = await _fetchRegistry(sid);
        committed = _commitRegistry(sid, data, generation);
      } catch (e) {
        console.error('plan-panel ensureLoaded failed:', e);
        // The empty commit keeps the previous session's rows off the panel;
        // the stale mark gives the next tab open a retry.
        committed = _commitRegistry(sid, {plans: []}, generation);
        if (committed) {
          _stale = true;
          if (e.name !== 'AbortError') _loadError = e.message;
        }
      }
      if (committed) _paintIfShown();
    })();
    return _loadPromise;
  }

  function ready() {
    return ensureLoaded();
  }

  function getRegistrySnapshot() {
    return _registry;
  }

  // The registry the panel committed for the current session, or null until that commit. A card reads the bootstrap
  // answer's registry until this one exists, so a switch never shows the previous session's registry.
  function committedRegistry() {
    return _loaded && _loadedSessionId === _currentSessionId() ? _registry : null;
  }

  function _ensureSelection() {
    var plans = _registry.plans || [];
    var found = _findPlan(_selectedPlanId);
    if (found) {
      var lv = _latestVersion(found);
      if (lv && (_selectedVersion == null || _selectedVersion > lv.v)) {
        _selectedVersion = lv.v;
        _diffEnabled = hasPredecessor(found, lv.v);
      } else if (_diffEnabled == null) {
        // openPlan can assign a version before the registry fetch resolves.
        // Finish that selection with the version's actual lineage default.
        _diffEnabled = hasPredecessor(found, _selectedVersion);
      }
      return;
    }
    var sel = selectDefaultLineage(plans);
    if (sel) {
      _selectedPlanId = sel.planId;
      _selectedVersion = sel.version;
      _diffEnabled = hasPredecessor(_findPlan(sel.planId), sel.version);
    } else {
      _selectedPlanId = null;
      _selectedVersion = null;
      _diffEnabled = false;
    }
  }

  // The Refresh button's check of the viewer. _loadedViewerKey records the address assigned, not a load that
  // arrived, so a frame that lacks the page (the load was cut off, or answered with an error) is loaded again. A page
  // that did arrive stays: a reload would drop the reader's scroll position and unsent comments.
  function _retryViewerLoad() {
    var iframe = _getEl('plan-viewer');
    if (_loadedViewerKey === null || !iframe || !iframe.parentNode) return;
    var doc = iframe.contentDocument;   // null on the browser's own error page
    if (doc) {
      var wanted = new URL(iframe.src, document.baseURI);
      if (doc.location.pathname === wanted.pathname && doc.location.search === wanted.search) {
        var navigation = doc.defaultView.performance.getEntriesByType('navigation')[0];
        if (!navigation || navigation.responseStatus < 400) return;
      }
    }
    // Re-inserting a frame loads its src afresh. Assigning the same address would only move to its fragment.
    iframe.parentNode.insertBefore(iframe, iframe.nextSibling);
  }

  async function refresh() {
    var sid = _currentSessionId();
    if (!sid) return;
    _retryViewerLoad();
    if (!await _refetchRegistry(sid, 'plan-panel refresh failed:')) return;
    _ensureSelection();
    render();
  }

  async function onPlanUpdated(planId) {
    var sid = _currentSessionId();
    if (!sid) return;
    var prev = _registry;
    if (!await _refetchRegistry(sid, 'plan-panel onPlanUpdated fetch failed:')) return;
    _refreshPlanCardBadges();
    var isNew = detectNewPlanOrVersion(prev, _registry);
    if (isNew) {
      _selectedPlanId = isNew.planId;
      var plan = _findPlan(isNew.planId);
      var lv = _latestVersion(plan);
      _selectedVersion = lv ? lv.v : isNew.version;
      _diffEnabled = hasPredecessor(plan, _selectedVersion);
      _highlightTabBadge(true);
      // No forced tab switch — keep the badge highlight + selection jump only.
    } else {
      _ensureSelection();
    }
    render();
  }

  function _refreshPlanCardBadges() {
    if (typeof Chat === 'undefined' || !Chat || typeof Chat.updatePlanCardBadges !== 'function') return;
    try {
      Chat.updatePlanCardBadges(_registry);
    } catch (e) {
      console.warn('plan-panel: updatePlanCardBadges failed', e);
    }
  }

  async function onActiveSessionChanged() {
    // Sole owner of clearing the cached selection / loaded viewer key and
    // blanking the iframe on a session change. The WS connect handler only
    // marks the registry stale after a network loss and leaves session state
    // alone.
    _selectedPlanId = null;
    _selectedVersion = null;
    _loadedViewerKey = null;
    var iframe = _getEl('plan-viewer');
    if (iframe) iframe.src = '';
    _highlightTabBadge(false);
    var sid = _currentSessionId();
    if (!sid) return;
    // The switch's one registry fetch: the chat render's ready() joins this
    // load instead of starting a second request for the same session.
    await ensureLoaded();
    if (_loadedSessionId !== sid) return;
    _ensureSelection();
    render();
  }

  function invalidate() {
    _stale = true;
  }

  // Back online, the label leaves and the panel reads its registry the way a shown tab does.
  window.addEventListener('online', () => {
    _getEl('plan-offline-label').style.display = 'none';
    onTabShown();
  });

  async function onTabShown() {
    // Fallback for the paths the hook cannot fix: its load failed, or
    // SESSION_ID went null. Reset first so the panel never shows the previous
    // session. A switch's own registry load may still be in flight for this
    // session: the tab opens from that one request instead of a second one.
    var sid = _currentSessionId();
    var switched = (_loadedSessionId !== sid);
    if (switched) _resetForSessionChange();
    // Markup painted while the tab was hidden has no plan page yet. Load it before any registry read, so the shown
    // tab does not wait for that read.
    if (_renderedSessionId === sid) _renderViewer();
    if (!_stale && !switched) {
      if (_renderedSessionId === sid) return;
      // The registry is current but the markup is still the template's default. Paint it from the
      // committed registry rather than refetching. render() reloads the viewer only when its key
      // changes.
      _ensureSelection();
      render();
      return;
    }
    if (switched && _loadPromise && _loadPromiseSessionId === sid) {
      await _loadPromise;
      if (_loadedSessionId !== sid) return;
    } else if (sid) {
      _stale = false;
      if (!await _refetchRegistry(sid, 'plan-panel onTabShown fetch failed:')) return;
    }
    _ensureSelection();
    render();
  }

  // -- Selection ----------------------------------------------------------

  // The three panels every selection mutation repaints afterward.
  function _renderSelectionPanels() {
    _renderStaleNotice();
    _renderDiffToggle();
    _renderViewer();
  }

  function selectPlan(planId) {
    _selectedPlanId = planId != null ? Number(planId) : null;
    var plan = _findPlan(_selectedPlanId);
    var lv = _latestVersion(plan);
    _selectedVersion = lv ? lv.v : null;
    _diffEnabled = hasPredecessor(plan, _selectedVersion);
    _renderVersionSwitcher();
    _renderSelectionPanels();
  }

  function selectVersion(version) {
    _selectedVersion = version != null ? Number(version) : null;
    _diffEnabled = hasPredecessor(_findPlan(_selectedPlanId), _selectedVersion);
    _renderSelectionPanels();
  }

  function openPlan(planId, v) {
    // switchTab synchronously runs onTabShown, which may reset the selection on
    // a session mismatch — so switch first, then assign what the user clicked.
    if (typeof switchTab === 'function') switchTab('chat-plans');
    _selectedPlanId = planId != null ? Number(planId) : null;
    if (v != null) _selectedVersion = Number(v);
    var plan = _findPlan(_selectedPlanId);
    _diffEnabled = plan ? hasPredecessor(plan, _selectedVersion) : null;
    _renderSelector();
    _renderVersionSwitcher();
    _renderSelectionPanels();
  }

  // Toggle click handler (the checkbox's onchange). Flipping changes the
  // viewer key, so the iframe reloads between the annotated and the clean page.
  function setDiffEnabled(on) {
    _diffEnabled = !!on;
    _renderDiffToggle();
    _renderViewer();
  }

  // -- Iframe load hook ----------------------------------------------------

  function initViewerLoadHook() {
    var iframe = _getEl('plan-viewer');
    if (!iframe) return;
    iframe.addEventListener('load', function() {
      _highlightTabBadge(false);
    });
  }

  // -- Open in tab --------------------------------------------------------

  function openCurrentInTab() {
    var plan = _findPlan(_selectedPlanId);
    if (!plan || _selectedVersion == null) return;
    try {
      var url = buildStandaloneUrlFromVersion(plan, _selectedVersion, SESSION_ID, undefined, _diffEnabled);
      if (!url) return;
      if (typeof window !== 'undefined' && typeof window.open === 'function') {
        window.open(url, '_blank', 'noopener,noreferrer');
      }
    } catch (e) {
      console.error('plan-panel: openCurrentInTab failed', e);
    }
  }

  // -- Init ---------------------------------------------------------------

  function init() {
    initViewerLoadHook();
    ensureLoaded();
  }

  if (typeof document !== 'undefined') {
    if (document.readyState === 'loading') {
      document.addEventListener('DOMContentLoaded', init);
    } else {
      init();
    }
  }

  return {
    refresh,
    render,
    onPlanUpdated,
    onActiveSessionChanged,
    invalidate,
    onTabShown,
    selectPlan,
    selectVersion,
    openPlan,
    setDiffEnabled,
    openCurrentInTab,
    ensureLoaded,
    ready,
    getRegistrySnapshot,
    committedRegistry,
    init,
    selectDefaultLineage,
    isStaleVersion,
    hasPredecessor,
    predecessorVersion,
    detectNewPlanOrVersion,
    formatPlanStateLabel,
    buildIframeUrl,
    buildIframeUrlFromVersion,
    buildStandaloneUrl,
    buildStandaloneUrlFromVersion,
    currentSessionId: _currentSessionId,
  };
})();

// The plans tab is a full-area view that hides chat. A session switch returns to chat.
registerTab({
  id: 'chat-plans',
  showsChat: false,
  fullScreenOnMobile: false,
  keepOnSessionSwitch: false,
  onShow() {
    document.getElementById('tab-plans').classList.remove('hidden');
    planPanel.onTabShown();
  },
  onHide() { document.getElementById('tab-plans').classList.add('hidden'); },
});

// The page's plan-events part subscribes to plan_updated and calls planPanel.onPlanUpdated, so an update raises the
// tab's dot before this script loads. The panel drops its selection when the active session changes. On a socket
// connect, only a network loss stales the registry. A page-driven reconnect (a switch) closed its own socket after
// the switch's registry fetch started, so that fetch's data is current. Marking stale here would refetch it within
// the same switch.
registerWsConnectHandler((connect) => {
  if (connect.afterNetworkLoss) planPanel.invalidate();
});
document.addEventListener('charliebot:active-session-changed', () => planPanel.onActiveSessionChanged());
