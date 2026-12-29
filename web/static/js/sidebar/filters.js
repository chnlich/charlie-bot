(function() {
  const Sidebar = globalThis.Sidebar;

// ---------------------------------------------------------------------------
// Sidebar filter registry
// ---------------------------------------------------------------------------
const sidebarFilters = [];
const sidebarFiltersByName = {};

// The pill strip lists the filters in registration order. A filter with
// `before` takes its place in front of the named filter. A package registers
// its filter when its script loads.
function registerSidebarFilter(filter) {
  if (!filter || !filter.name || !filter.label || !filter.url) throw new Error('Invalid sidebar filter registration');
  if (sidebarFiltersByName[filter.name]) throw new Error('Duplicate sidebar filter: ' + filter.name);
  const normalized = {
    name: filter.name,
    label: filter.label,
    url: filter.url,
    restoreFromUrl: filter.restoreFromUrl !== false,
  };
  const at = filter.before ? sidebarFilters.indexOf(sidebarFiltersByName[filter.before]) : sidebarFilters.length;
  if (at < 0) throw new Error('Unknown sidebar filter: ' + filter.before);
  sidebarFilters.splice(at, 0, normalized);
  sidebarFiltersByName[normalized.name] = normalized;
}

registerSidebarFilter({name: 'all', label: 'Workspace', url: '/api/sessions/?compact=1&screen=1', restoreFromUrl: false});
registerSidebarFilter({name: 'starred', label: 'Later', url: '/api/sessions/starred'});
registerSidebarFilter({name: 'archived', label: 'Archive', url: '/api/sessions/archived'});

function getSidebarFilter(filter) {
  return sidebarFiltersByName[filter] || null;
}

function workspaceListingUrl(activeSessionId) {
  const url = getSidebarFilter('all').url;
  if (!activeSessionId) return url;
  const separator = url.includes('?') ? '&' : '?';
  return url + separator + 'active=' + encodeURIComponent(activeSessionId);
}

// The offline shell stores the first screen's listing under the URL this builds (offline-shell.js).
registerOfflineShellListingUrl(workspaceListingUrl);

function getRestorableSidebarFilters() {
  return sidebarFilters.filter(filter => filter.restoreFromUrl).map(filter => filter.name);
}

function renderSidebarFilterPills() {
  const container = document.getElementById('sidebar-filter-pills');
  if (!container) return;
  const buttons = sidebarFilters.map(filter => {
    const active = filter.name === currentFilter;
    const cls = Sidebar.filterPillClass(active);
    return `<button onclick="enterSidebarFilter('${filter.name}')" id="filter-${filter.name}" class="${cls}">${filter.label}</button>`;
  }).join('');
  container.innerHTML = buttons;
}

// ---------------------------------------------------------------------------
// Sidebar filter & star
// ---------------------------------------------------------------------------
function setSidebarFilterPill(filter) {
  currentFilter = filter;
  renderSidebarFilterPills();
  document.querySelectorAll('.filter-pill').forEach(btn => {
    btn.classList.remove('bg-blue-600/20', 'text-blue-300');
    btn.classList.add('text-slate-400');
  });
  const active = document.getElementById('filter-' + filter);
  if (active) {
    active.classList.add('bg-blue-600/20', 'text-blue-300');
    active.classList.remove('text-slate-400');
  }
}

// The badges at the top of the Workspace list: a package registers a loader
// when its script loads. load(signal) resolves to the badge HTML, or '' for no
// badge, and resolves even when its own fetch fails, so the list still paints.
// It rejects with an AbortError when the signal aborts: a search start cut the
// Workspace's requests short, and the badges load again with the clear.
const workspaceBadgeLoaders = [];

function registerWorkspaceBadge(load) {
  if (typeof load !== 'function') throw new Error('Invalid Workspace badge registration');
  if (workspaceBadgeLoaders.includes(load)) throw new Error('Duplicate Workspace badge');
  workspaceBadgeLoaders.push(load);
}

// Every loader runs on each Workspace fetch; the badges paint in registration
// order.
function loadWorkspaceBadges(signal) {
  return Promise.all(workspaceBadgeLoaders.map(load => load(signal))).then(badges => badges.join(''));
}

// The Workspace list's requests (the listing, its badges and the row refresh) share one abort signal. A search start
// aborts the ones in flight, and a request that starts after that takes the fresh controller.
let listController = new AbortController();

function listRequestSignal() {
  return listController.signal;
}

function abortListRequests() {
  listController.abort();
  listController = new AbortController();
}

// The Workspace memory a clear restores (the last Workspace paint) is fresh while no invalidation came after the full
// listing it was painted from. A group change, a reconnect, or a row restore that moved rows in or out of the
// Workspace invalidates it.
let workspaceInvalidations = 0;
let workspaceMemoryVersion = 0;

function invalidateWorkspaceMemory() {
  workspaceInvalidations += 1;
}

// A listing paints only while the search generation it was sent under is current and the search box is empty. A
// search that started after the request owns the list.
function listingMayPaint(generation) {
  return generation === searchGeneration && !searchBoxHasText();
}

// A failed listing shows in the list's place when the list holds another view's rows or none. A list that already holds
// this view's rows keeps them, so a failed refresh or a late failure of an earlier request changes nothing.
function listingFailed(err, filter, generation) {
  // A request the search start aborted ends here without a message.
  if (err.name === 'AbortError') return;
  console.error('Filter fetch failed:', err);
  if (filter !== currentFilter || !listingMayPaint(generation) || Sidebar.listedView() === filter) return;
  Sidebar.forgetListPaint();
  renderSidebarLoadErrors([Sidebar.listingFailureText(getSidebarFilter(filter).label, err)]);
}

function switchSidebarFilter(filter) {
  // The rows the page polls move with the view, so the next status poll asks for the whole set.
  resetSessionStatusPoll();
  setSidebarFilterPill(filter);
  if (filter === 'archived') {
    // The archived view owns its fetch: keyset pagination with a group filter
    // strip (archived.js) instead of the one-shot array the other views use.
    loadArchivedView();
    return;
  }
  // Fetch sessions for this filter
  const generation = searchGeneration;
  const signal = listRequestSignal();
  if (filter === 'all') {
    // The Workspace badges and the session list load in parallel, so badges
    // and list paint together in the one render call.
    const memoryVersion = workspaceInvalidations;
    return Promise.all([fetchFilterListing(filter, {networkOnly: false, signal}), loadWorkspaceBadges(signal)])
      .then(([listing, workspaceBadges]) => {
        if (currentFilter !== filter || !listingMayPaint(generation) || outgrownListing(listing, filter)) return;
        workspaceMemoryVersion = memoryVersion;
        workspaceBadgesStale = false;
        paintListing(listing, filter, {workspaceBadges});
      })
      .catch(err => listingFailed(err, filter, generation));
  }
  fetchFilterListing(filter, {networkOnly: false, signal})
    .then(listing => {
      if (!listingMayPaint(generation)) return;
      paintListing(listing, filter);
    })
    .catch(err => listingFailed(err, filter, generation));
}

// One view's listing from its list route: `rows` and `stored`, which says a stored copy answered it. Rows the page
// recorded an unread fact for after this request began keep that fact: the reply gate (status.js replyIsCurrent)
// refuses the older answer. `networkOnly` asks the worker for the network answer (last-state.js). While a group is
// expanded the Workspace reads the full listing, so no first-screen list drops the rows "Show all" brought in.
function fetchFilterListing(filter, {networkOnly, signal}) {
  const registeredFilter = getSidebarFilter(filter);
  if (!registeredFilter) throw new Error('Unknown sidebar filter: ' + filter);
  const requestSeq = factSeqAtRequest();
  const full = filter === 'all' && Sidebar.anyGroupExpanded();
  // The open session's own row stays painted after the switch, whatever its rank in the list. The shell's stored
  // listing is keyed by this same URL, so the page's session comes from the URL when the page has not opened it yet.
  const activeSessionId = typeof SESSION_ID !== 'undefined' && SESSION_ID
    ? SESSION_ID
    : new URL(location.href).searchParams.get('session');
  let url = registeredFilter.url;
  if (filter === 'all') url = full ? FULL_LISTING_URL : workspaceListingUrl(activeSessionId);
  const request = full && !networkOnly
    ? fetchNetworkFirst(url, signal)
    : fetch(url, {headers: networkOnly ? networkOnlyHeaders() : {}, signal});
  return request.then(res => {
    if (!res.ok) throw new Error(`Filter fetch failed: ${res.status}`);
    const stored = isStoredResponse(res);
    return res.json().then(payload => ({
      rows: listingRows(payload, requestSeq, stored).map(row => keepCurrentUnread(row, requestSeq)),
      listing: listingScreen(payload),
      stored,
      full,
    }));
  });
}

const FULL_LISTING_URL = '/api/sessions/?compact=1';

// The server's answer, or the worker's stored copy when the server gives none: a request that fails, or a gateway
// error in front of a server that is down.
function fetchNetworkFirst(url, signal) {
  const stored = () => fetch(url, {signal});
  return fetch(url, {headers: networkOnlyHeaders(), signal}).then(
      res => (res.status >= 500 ? stored() : res),
      err => {
        if (err.name !== 'TypeError') throw err;
        return stored();
      });
}

// A first-screen listing that was requested before a group was expanded would drop the rows the expansion brought in.
function outgrownListing(result, filter) {
  return filter === 'all' && !result.full && Sidebar.anyGroupExpanded();
}

function keepCurrentUnread(row, requestSeq) {
  if (replyIsCurrent('unread', row.id, requestSeq)) return row;
  return Object.assign({}, row, {has_unread: Sidebar.ownUnread(row.id)});
}

function paintListing({rows, listing, stored}, filter, options = {}) {
  if (stored) document.dispatchEvent(new CustomEvent('charliebot:stored-list'));
  Sidebar.noteQuietListingRefresh?.();
  renderSessionList(rows, filter, listing ? {...options, listing} : options);
}

// The sidebar list refresh that proves a copy current (last-state.js): the current view's list from the network,
// painted while that view is still on screen. It rejects unless a network answer arrived. The archived view pages its
// own rows and its list route is no copy source, so it has nothing to refresh here.
function refreshCurrentList() {
  const filter = currentFilter;
  if (filter === 'archived') return Promise.resolve();
  const generation = searchGeneration;
  const signal = listRequestSignal();
  const memoryVersion = workspaceInvalidations;
  const listing = fetchFilterListing(filter, {networkOnly: true, signal});
  const pending = filter === 'all'
    ? Promise.all([listing, loadWorkspaceBadges(signal)])
    : listing.then(result => [result]);
  return pending.then(([result, workspaceBadges]) => {
    if (result.stored) throw new Error('the list refresh was answered from a copy');
    // A view the reader left, or a search that started during the refresh, leaves the list to its own owner; the
    // refresh retries and proves the copy current once the list is on screen again.
    if (currentFilter !== filter || !listingMayPaint(generation) || outgrownListing(result, filter)) {
      throw new Error('the list changed during its refresh');
    }
    if (filter === 'all') {
      workspaceMemoryVersion = memoryVersion;
      workspaceBadgesStale = false;
    }
    paintListing(result, filter, workspaceBadges ? {workspaceBadges} : {});
  });
}

// A listing's rows: the Workspace fetch answers with the page's column form, which expandSessionColumns restores,
// and a filter that answers with a row array needs no expansion. The rows' facts land through the reply gate
// at the fetch's requestSeq, before the list paints from the facts.
function listingRows(payload, requestSeq, stored) {
  const rows = Array.isArray(payload) ? payload : Sidebar.expandSessionColumns(payload);
  applyListingFacts(rows, requestSeq, {stored});
  return rows;
}

// ---------------------------------------------------------------------------
// Sidebar row refresh
// ---------------------------------------------------------------------------
// A task-tree change names the session whose row changed. Every list the server can scope by filter fetches that row
// alone and merges it into the list it painted: the Workspace, the starred view and each registered view. A waiting
// row that enters or leaves the Workspace re-reads the whole list. Ids that arrive while a fetch is in flight go into
// the next fetch, and a hidden tab fetches once it is visible.
const ROW_REFRESH_BATCH = 50;
const pendingRowIds = new Set();
let rowRefreshInFlight = false;
// Set by a restore after a clear: the row refresh it starts re-reads the whole Workspace when a row entered or left it.
let restoreRowCheck = false;

function queueRowRefresh(sessionId) {
  pendingRowIds.add(sessionId);
  deferWhileHidden('row-refresh', drainRowRefresh);
}

// The row refresh URL of one view: the view's own list route with the changed rows named by `ids`. The view whose
// list is painted answers those rows in the compact column form the full list uses.
function rowRefreshUrl(filter, ids) {
  const registered = getSidebarFilter(filter);
  if (!registered) throw new Error('Unknown sidebar filter: ' + filter);
  const separator = registered.url.includes('?') ? '&' : '?';
  return registered.url + separator + 'ids=' + ids.map(encodeURIComponent).join(',');
}

function drainRowRefresh() {
  if (rowRefreshInFlight) return;
  if (!sidebarRowsRefreshable()) {
    // An open search keeps the ids for the restore after its clear. Any other view drops them.
    if (!searchBoxHasText()) pendingRowIds.clear();
    return;
  }
  if (pendingRowIds.size === 0) {
    restoreRowCheck = false;
    return;
  }
  const filter = currentFilter;
  const batch = Array.from(pendingRowIds).slice(0, ROW_REFRESH_BATCH);
  batch.forEach(id => pendingRowIds.delete(id));
  rowRefreshInFlight = true;
  const requestSeq = factSeqAtRequest();
  fetch(rowRefreshUrl(filter, batch), {signal: listRequestSignal()})
    .then(res => {
      if (!res.ok) throw new Error(`Row refresh failed: ${res.status}`);
      return res.json();
    })
    .then(payload => {
      // A view the reader left while the fetch was in flight takes no rows: its own load paints it.
      if (currentFilter !== filter) return;
      // A search that started while the fetch was in flight keeps the ids for the restore after its clear.
      if (!sidebarRowsRefreshable()) {
        batch.forEach(id => pendingRowIds.add(id));
        return;
      }
      const rows = listingRows(payload.sessions, requestSeq);
      // The move picker, once loaded, keeps a list of its own.
      Sidebar.forgetMoveRows?.(payload.gone);
      if (filter === 'all' && rowsChangeMembership(rows, payload.gone, {waitingOnly: !restoreRowCheck})) {
        // A waiting row brings or takes its ancestors, and the group counts follow the membership. Only the full
        // listing carries both.
        invalidateWorkspaceMemory();
        pendingRowIds.clear();
        return switchSidebarFilter(filter);
      }
      mergeRowsIntoRenderedList(rows, payload.gone);
    })
    .catch(err => {
      // A search start aborted the fetch: its ids wait for the restore after the clear.
      if (err.name === 'AbortError') {
        batch.forEach(id => pendingRowIds.add(id));
        return;
      }
      console.error('Row refresh failed:', err);
    })
    .finally(() => {
      rowRefreshInFlight = false;
      // Ids that arrived during the fetch form the next one. A tab that went hidden meanwhile holds it until it is
      // visible, like any other work that hides.
      deferWhileHidden('row-refresh', drainRowRefresh);
    });
}

// The Workspace's badges (the broken cron tasks) load and repaint in place. The Workspace view owns them, so any other
// view takes no request. A search takes none either: the badges are stale until the clear loads them again.
let workspaceBadgesStale = false;

function refreshWorkspaceBadges() {
  if (currentFilter !== 'all') return;
  if (searchBoxHasText()) {
    workspaceBadgesStale = true;
    return;
  }
  loadWorkspaceBadges(listRequestSignal())
    .then(workspaceBadges => {
      workspaceBadgesStale = false;
      paintWorkspaceBadges(workspaceBadges);
    })
    .catch(err => {
      if (err.name === 'AbortError') {
        workspaceBadgesStale = true;
        return;
      }
      console.error('Workspace badges failed:', err);
    });
}

// Pill-click entry point: only entering a different filter collapses group
// expansions; re-clicking the active pill and every in-place refresh keep them.
function enterSidebarFilter(filter) {
  if (filter !== currentFilter) resetGroupLimitState();
  switchSidebarFilter(filter);
}

function renderSidebarLoadErrors(errors) {
  const nav = document.getElementById('session-list');
  if (nav) nav.innerHTML = errors.map(Sidebar.sidebarLoadErrorHtml).join('');
}

// The rows of the sidebar the page carries, as `$screen` declares them: the first screen's rows, each group's whole
// row count, and whether the page left rows out. The page leaves a group's rows out once it paints more roots than
// the preview limit, so the reader's "Show all" fetches them from the listing route.
function pageScreen() {
  return listingScreen(INITIAL_SESSIONS);
}

function listingScreen(payload) {
  const screen = payload && payload.$screen;
  return screen && screen.partial ? screen : null;
}

function restoreSidebarFromUrl() {
  renderSidebarFilterPills();
  if (INITIAL_SESSIONS === null) {
    // The shell carries no rows: the list is the listing route's, from a stored copy or the network.
    const urlShellFilter = new URLSearchParams(location.search).get('filter');
    switchSidebarFilter(getRestorableSidebarFilters().includes(urlShellFilter) ? urlShellFilter : 'all');
    return;
  }
  // The server rendered the page's rows before this page applied any fact.
  const initialSessions = listingRows(INITIAL_SESSIONS, 0);
  const params = new URLSearchParams(location.search);
  const urlFilter = params.get('filter');
  const urlQuery = params.get('q');
  if (urlQuery) {
    const searchInput = document.getElementById('sidebar-search');
    if (searchInput) { searchInput.value = searchInput.defaultValue = urlQuery; handleSidebarSearch(urlQuery); }
  } else if (getRestorableSidebarFilters().includes(urlFilter)) {
    switchSidebarFilter(urlFilter);
  } else {
    setSidebarFilterPill('all');
    if (INITIAL_LOAD_ERRORS.length) {
      renderSidebarLoadErrors(INITIAL_LOAD_ERRORS);
    } else {
      Sidebar.noteQuietListingRefresh?.();
      renderSessionList(initialSessions, 'all', {listing: pageScreen()});
      // The Workspace badges load on their own so the first paint never waits
      // for them; the repaint discards itself when the view has moved on. A
      // hidden tab loads them once it is visible.
      deferWhileHidden('workspace-badges', refreshWorkspaceBadges);
    }
  }
}

// ---------------------------------------------------------------------------
// Session search
// ---------------------------------------------------------------------------
let searchDebounceTimer = null;
// The debounce window of a search keystroke, in ms. A keystroke inside the window of the one before it waits for the
// window to close.
const SEARCH_DEBOUNCE_MS = 300;
// When the last search keystroke came, in Date.now() ms. A broadcast refresh does not move it.
let lastSearchKeyAt = -Infinity;
// The query generation the list is waiting for. Each input text takes the next
// one. A response carries the generation it was sent under, so a slow earlier
// query cannot repaint the rows of a newer one. A broadcast refresh does not
// take one: its answer is for the same text.
let searchGeneration = 0;
// The text the next search request answers: the newest query typed.
let searchQueryText = '';
// The query whose rows the list holds, '' while it holds another view or a
// note. A same-text call is a refresh. The WebSocket handlers refetch the open
// query when a session or task tree changes, and that refresh keeps the rows
// the reader is on.
let shownSearchQuery = '';
// Whether the list holds a search note instead of rows.
let searchPending = false;
// Whether the list holds the query's title matches while its message-text
// matches still load. The loading line stands under the rows until the full
// answer paints.
let searchBodyPending = false;
// The rows the list last painted for a search. A failed message-text search
// repaints them under its failure line.
let shownSearchRows = [];
// The answer body and loading state the list last painted for a search. An
// answer that repeats them repaints nothing.
let shownSearchBody = null;
// The generation of the search request on the wire for the current query, or
// null. A broadcast refresh of that query waits for the request instead of
// sending another.
let searchInFlightGeneration = null;
// Whether a broadcast refresh arrived while the current query's request was in
// flight. The request's end sends one more request for the newest text.
let searchRefreshPending = false;
// Aborts the search requests on the wire when a newer query starts. A superseded full answer then releases its
// connection, so the newer query's title request is not queued behind it.
let searchAbort = new AbortController();

// The search field's clear control (index.html, wired below): the reader's way back to the pills and
// the current filter's rows. The empty field hides the control itself, so this only empties the box
// and hands the query to the one search path.
function clearSidebarSearch() {
  const input = document.getElementById('sidebar-search');
  input.value = '';
  input.focus();
  handleSidebarSearch('');
}

// The clear's list. On the Workspace with a fresh memory, the rows paint from memory at once, and a row refresh then
// fetches the ids the search recorded. Any other view, or a stale memory, takes the full listing, which covers those
// ids too.
function leaveSearch() {
  if (currentFilter === 'all' && workspaceMemoryVersion === workspaceInvalidations && restoreWorkspaceFromMemory()) {
    restoreRowCheck = true;
    if (workspaceBadgesStale) refreshWorkspaceBadges();
    deferWhileHidden('row-refresh', drainRowRefresh);
    return;
  }
  pendingRowIds.clear();
  switchSidebarFilter(currentFilter);
}

// `fromBroadcast` marks a refresh a broadcast asked for. While a request is in
// flight, that refresh only marks the rows stale and keeps the generation: the
// request's end sends the one request that follows, so a burst of broadcasts
// costs at most one more request.
function handleSidebarSearch(query, fromBroadcast = false) {
  const text = query.trim();
  // A search start aborts the Workspace's requests in flight, before the debounce and the search request.
  if (text) abortListRequests();
  if (fromBroadcast && searchInFlightGeneration === searchGeneration) {
    searchRefreshPending = true;
    return;
  }
  clearTimeout(searchDebounceTimer);
  const tabRow = document.getElementById('sidebar-tab-row');
  ++searchGeneration;
  searchAbort.abort();
  searchAbort = new AbortController();
  // A new query supersedes a refresh that was due for the old one.
  searchRefreshPending = false;
  searchQueryText = text;
  if (text) {
    // The whole row hides while searching: hiding only its pills would keep the row's margins.
    if (tabRow) tabRow.style.display = 'none';
    const newText = text !== shownSearchQuery;
    if (newText) {
      shownSearchQuery = '';
      shownSearchBody = null;
      shownSearchRows = [];
      searchBodyPending = false;
      searchPending = true;
    }
    // The first keystroke after an idle window sends its request now. A keystroke inside the window waits for the
    // window to close, so a burst of typing sends its first key at once and its newest text once the typing pauses.
    // A broadcast refresh always waits.
    const now = Date.now();
    const leading = !fromBroadcast && now - lastSearchKeyAt >= SEARCH_DEBOUNCE_MS;
    if (!fromBroadcast) lastSearchKeyAt = now;
    if (leading) requestSearchRows();
    else searchDebounceTimer = setTimeout(requestSearchRows, SEARCH_DEBOUNCE_MS);
    if (newText) {
      // The rows answer other text, so they leave the list here. A content search over a production session home takes
      // long enough to see, and rows that contradict the box read as a search doing nothing. The request is already on
      // the wire by now: the list's teardown runs after it starts, and no response paints before this call returns.
      renderSearchNote('Searching…');
    }
  } else {
    shownSearchQuery = '';
    shownSearchBody = null;
    shownSearchRows = [];
    searchBodyPending = false;
    searchPending = false;
    // Restore filter pills and current filter
    if (tabRow) tabRow.style.display = '';
    leaveSearch();
  }
}

// The debounced search: sends the request for the newest text, or marks one due while that query's request is in
// flight.
function requestSearchRows() {
  if (searchInFlightGeneration === searchGeneration) {
    searchRefreshPending = true;
    return;
  }
  sendSearchRequest();
}

// The loading line under a query's title matches, and the line that replaces it when the message-text search fails.
const SEARCH_BODY_LOADING = 'Searching message text…';
const SEARCH_BODY_FAILED = 'Message search failed; try again.';

// The response header that names the title state a title phase answered, and the parameter that names it in the full
// answer that follows, so the full answer's title rows keep the marks the title phase painted.
const TITLE_STATE_HEADER = 'x-search-title-state';

// One search answer for `text`: the title matches alone when `phase` is 'titles', otherwise the full answer. A full
// answer that follows a title phase passes that phase's `titleState`. The request carries `signal`, so a newer
// query's abort ends it. The answer resolves to its payload and the title state its response names.
// A title phase bypasses the HTTP cache: its state rides in a header, and a 304 revalidation of a stored response keeps
// the stored header, so a repeat query would name a state that may have aged out of the server's table.
function fetchSearchAnswer(text, phase, signal, titleState = null) {
  globalThis.sidebarSearchCounters.fetch += 1;
  const phaseParam = phase ? '&phase=' + phase : '';
  const stateParam = titleState ? '&title_state=' + encodeURIComponent(titleState) : '';
  const cache = phase === 'titles' ? 'no-store' : 'default';
  return fetch('/api/sessions/search?q=' + encodeURIComponent(text) + phaseParam + stateParam, {signal, cache})
    .then(async (res) => {
      if (!res.ok) {
        const err = new Error('search answer failed with status ' + res.status);
        err.status = res.status;
        throw err;
      }
      const state = phase === 'titles' ? res.headers.get(TITLE_STATE_HEADER) : null;
      return {payload: await res.json(), titleState: state};
    });
}

// The full answer that follows a title phase, with the fact sequence its request was sent at. The server refuses a
// title state it no longer holds with 422. The full search then runs once more without the token: its rows still
// paint, and its title rows read the stored state.
async function fetchFullAnswer(text, signal, titleState) {
  const seq = factSeqAtRequest();
  try {
    const {payload} = await fetchSearchAnswer(text, null, signal, titleState);
    return {payload, seq};
  } catch (err) {
    if (!titleState || err.status !== 422) throw err;
    console.warn('The title state the full search named is no longer held; the search runs again without it.', err);
    const retrySeq = factSeqAtRequest();
    const {payload} = await fetchSearchAnswer(text, null, signal);
    return {payload, seq: retrySeq};
  }
}

// Paints a search answer's rows, with the loading line under them while the message-text matches load. An answer
// that repeats the painted body and loading state repaints nothing.
function paintSearchAnswer(payload, rows, bodyPending) {
  shownSearchRows = rows;
  const shown = (bodyPending ? 'loading ' : 'done ') + JSON.stringify(payload);
  if (shown === shownSearchBody) return;
  shownSearchBody = shown;
  renderSessionList(rows, 'search', bodyPending ? {searchNote: SEARCH_BODY_LOADING} : {});
}

// Sends the search for the newest text under the current generation. A new query asks for its title matches first,
// paints them, and then asks for the full answer. A refresh of the query on screen asks for the full answer alone.
// The request's end, success or rejection, releases the in-flight state and sends the request a broadcast left due.
// An answer for a superseded generation paints nothing.
async function sendSearchRequest() {
  const text = searchQueryText;
  const generation = searchGeneration;
  const signal = searchAbort.signal;
  searchInFlightGeneration = generation;
  let titleState = null;
  try {
    if (searchPending) {
      const titleSeq = factSeqAtRequest();
      const titles = await fetchSearchAnswer(text, 'titles', signal);
      if (generation !== searchGeneration) {
        globalThis.sidebarSearchCounters.discard += 1;
        return;
      }
      if (titles.titleState === null) throw new Error('the title phase named no title state');
      titleState = titles.titleState;
      shownSearchQuery = text;
      searchPending = false;
      searchBodyPending = true;
      paintSearchAnswer(titles.payload, listingRows(titles.payload, titleSeq), true);
    }
    // The full answer keeps the title rows at the title phase's state. A broadcast that came during the title request
    // stays due: the request's end sends it without a title state, so it reads the state that broadcast reports.
    const answer = await fetchFullAnswer(text, signal, titleState);
    if (generation !== searchGeneration) {
      globalThis.sidebarSearchCounters.discard += 1;
      return;
    }
    shownSearchQuery = text;
    searchBodyPending = false;
    paintSearchAnswer(answer.payload, listingRows(answer.payload, answer.seq), false);
  } catch (err) {
    if (generation !== searchGeneration) {
      globalThis.sidebarSearchCounters.discard += 1;
      return;
    }
    console.error('Search failed:', err);
    // A failed refresh keeps the rows already on screen. A search with no rows yet replaces its note with the failure.
    // A message-text search that fails keeps the title rows and puts its failure under them.
    if (searchPending) {
      shownSearchBody = null;
      renderSearchNote('Search failed; try again.');
    } else if (searchBodyPending) {
      searchBodyPending = false;
      shownSearchBody = null;
      renderSessionList(shownSearchRows, 'search', {searchNote: SEARCH_BODY_FAILED});
    }
  } finally {
    if (searchInFlightGeneration === generation) searchInFlightGeneration = null;
    if (searchRefreshPending) {
      searchRefreshPending = false;
      requestSearchRows();
    }
  }
}

// Paints the session row's star button in one state: the icon, the lit class and the onclick that the next click
// toggles away from. groups.js's renderStarButton paints the same state from the same icon keys and class literals.
function paintStarButton(id, starred) {
  const btn = document.getElementById('star-' + id);
  if (!btn) return;
  btn.querySelector('svg').outerHTML = cbIcon(starred ? 'starred' : 'star', 14);
  btn.classList.toggle('text-yellow-400', starred);
  btn.classList.toggle('!opacity-100', starred);
  btn.classList.toggle('hover:text-yellow-400', !starred);
  btn.setAttribute('onclick', Sidebar.starButtonOnclick(id, starred));
}

async function toggleSessionStar(id, currentlyStarred) {
  const endpoint = currentlyStarred ? 'unstar' : 'star';
  // Optimistic UI update: the button shows the new state before the server answers.
  paintStarButton(id, !currentlyStarred);
  // The archived tree's next repaint re-renders from its merged row list, so
  // the flip rides the stored row too, not just the on-screen button.
  if (currentFilter === 'archived') archivedStarToggled(id, !currentlyStarred);
  try {
    const res = await fetch(`/api/sessions/${id}/${endpoint}`, { method: 'POST' });
    if (!res.ok) throw new Error(await refusalDetail(res, 'Star failed'));
    // The quiet fold reads the stored row's star, so a landed toggle feeds it.
    Sidebar.noteSessionStarred?.(id, !currentlyStarred);
    // If viewing starred filter and we just unstarred, remove from list
    if (currentFilter === 'starred' && currentlyStarred) {
      switchSidebarFilter(currentFilter);
    }
  } catch (err) {
    console.error('Star toggle failed:', err);
    // The star repaints to the state before the click. A refusal means the server kept that state. On a
    // network error the stored state is unknown, so the refusal reads in the page toast.
    paintStarButton(id, currentlyStarred);
    if (currentFilter === 'archived') archivedStarToggled(id, currentlyStarred);
    showToast(err.message, true, {aboveComposer: true});
  }
}

// The Workspace's "Show all" (groups-render.js): the full listing, painted only while `wanted()` still holds.
registerSidebarControl('showFullListing', (wanted, paintOptions) =>
  fetchFilterListing('all', {networkOnly: false}).then(listing => {
    if (wanted()) paintListing(listing, 'all', paintOptions());
  }));

// The session rows' star button (groups.js).
registerSidebarControl('toggleSessionStar', toggleSessionStar);

const GLOBALS = {
  registerSidebarFilter,
  registerWorkspaceBadge,
  setSidebarFilterPill,
  switchSidebarFilter,
  enterSidebarFilter,
  restoreSidebarFromUrl,
  handleSidebarSearch,
  clearSidebarSearch,
  toggleSessionStar,
  queueRowRefresh,
  refreshWorkspaceBadges,
  invalidateWorkspaceMemory,
  refreshCurrentList,
  workspaceListingUrl,
};
Sidebar.wire(GLOBALS);

})();
