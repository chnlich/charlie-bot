// ---------------------------------------------------------------------------
// Offline shell worker: the chat page's shell, the same-origin files it names,
// and stored copies of the first screen and the sidebar list.
// ---------------------------------------------------------------------------
// The server prepends `WORKER_CONFIG = {version, enabled}` (routes/pages.rs). With `enabled` false
// this file is the retired form: it empties the worker's caches and unregisters itself.
//
// Interception is limited to the GETs listed below. Everything else (POSTs, the socket, other
// /api/* requests) is not answered here and reaches the network unchanged. The page reports the start and the end
// of its user-waiting requests (offline-shell.js); the worker only holds its own installs against them.
//
// Storage has three parts. The shell is the page code of one release: it lives in the shell cache, named for
// the release, and activation drops every other release's shell cache. The copies of the first screen and the
// sidebar list, and an index of session ids with their last open time, live in the data cache, named for
// COPY_FORMAT, the copy shape the page reads. A release keeps the data cache, so the copies answer its first
// offline open; a release that changes the copy shape bumps COPY_FORMAT, and activation drops the data cache of
// any other format, so no copy the running page cannot read is ever answered. FILE_CACHE holds the shell's
// same-origin files under their own versioned paths; a file that did not change keeps its path, so a release does
// not fetch it again.

const COPY_PREFIX = 'last-state-';
// The copy shape the page reads. Bump it in the change that alters what a stored first screen or sidebar list holds.
const COPY_FORMAT = 1;
const SHELL_CACHE = COPY_PREFIX + 'shell-' + WORKER_CONFIG.version;
const DATA_CACHE = COPY_PREFIX + 'data-' + COPY_FORMAT;
const FILE_CACHE = COPY_PREFIX + 'files';
const SHELL_KEY = self.location.origin + '/shell';
const INDEX_KEY = self.location.origin + '/index';
// The worker's own state, outside the copy caches so activation keeps it. The stale-shell flag names this worker's
// release when a page running that release found a newer version (markShellStale).
const STATE_CACHE = 'offline-shell-state';
const STALE_SHELL_KEY = self.location.origin + '/stale-shell';
// A marked release's navigation gets this long for its network answer (fetchStaleNavigation), and the stored shell
// answers past it: a blackout drops packets without a fast error, so the attempt needs a deadline. A 100 kbit/s page
// load takes about 8 s, so the deadline sits a little under that. A navigation waiting for a warm also gives way after
// this long with no response headers or body bytes (answerWhenWarmed).
const STALE_NETWORK_CAP_MS = 5000;
const STORED_AT_HEADER = 'X-CharlieBot-Stored-At';
const NETWORK_ONLY_HEADER = 'X-CharlieBot-Network-Only';
// The address parameter a reload past the stored shell carries (release-reload.js reloadPastStoredShell). A navigation
// that carries it goes to the network, so the stored shell never answers the reload the close asked for.
const RELOAD_PAST_SHELL_PARAM = 'reloading';
// The wait before a copy is read again. A worker that just started can match before the cache's disk index has
// settled, so a copy's first match may miss although the copy is stored; one wait cap later the match answers. A
// first screen's network race re-reads at each cap, and a sidebar list re-reads once before it asks the network.
const WAIT_CAP_MS = 400;
// The page's user-waiting requests take the link before the shell and the on-demand files (installFetch). An install
// in flight is aborted when the page reports a request start, and runs again once the page has been quiet for
// PAGE_QUIET_MS after its last request's end. No cap ends that wait, so a request that stays in flight through a long
// blackout holds the install for as long as it lasts. An install started inside the blackout would otherwise compete
// with the page's own requests at the restore. A request whose client has gone ends at the gate's check
// (endRequestsOfGoneClients), since its client cannot send the end; a navigation's wait runs that check before
// it waits.
const ENABLE_PAGE_PRIORITY = true;
const PAGE_QUIET_MS = 1000;

const SHELL_STATIC_REF = /<(?:link|script)\b[^>]*?\b(?:href|src)="(\/static\/[^"]+)"/g;

self.addEventListener('install', (event) => {
  event.waitUntil(self.skipWaiting());
});

self.addEventListener('activate', (event) => {
  event.waitUntil(WORKER_CONFIG.enabled ? activateCurrent() : retire());
});

async function activateCurrent() {
  // A stored-shell navigation is answered from this worker's copy. The browser's parallel preload request reaches
  // the chat route, which answers it with a 204 and no body; this worker never reads the preload response.
  await self.registration.navigationPreload.enable();
  // The state cache holds only the stale flag, which an older release's worker set: this activation drops it.
  await caches.delete(STATE_CACHE);
  const kept = [SHELL_CACHE, DATA_CACHE, FILE_CACHE];
  for (const name of await caches.keys()) {
    if (name.startsWith(COPY_PREFIX) && !kept.includes(name)) await caches.delete(name);
  }
  // The pages this load opened stay their own: a worker that claims a page mid-load reroutes the rest of
  // that load through itself. The next navigation in the worker's scope is controlled without a claim.
}

async function openCopyCache() {
  return caches.open(DATA_CACHE);
}

async function retire() {
  for (const name of await caches.keys()) {
    if (name.startsWith(COPY_PREFIX)) await caches.delete(name);
  }
  await self.clients.claim();
  await self.registration.unregister();
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

self.addEventListener('fetch', (event) => {
  if (!WORKER_CONFIG.enabled) return;
  const request = event.request;
  if (request.method !== 'GET') return;
  const url = new URL(request.url);
  if (url.origin !== self.location.origin) return;
  if (url.pathname === '/' && url.searchParams.has('session') && request.mode === 'navigate') {
    if (!url.searchParams.has(RELOAD_PAST_SHELL_PARAM)) event.respondWith(answerShell(request));
  } else if (url.pathname.startsWith('/static/')) {
    event.respondWith(answerFile(event, request));
  } else if (isFirstScreenPath(url.pathname) || isSidebarListRequest(url)) {
    event.respondWith(answerCopy(event, request));
  }
});

function isFirstScreenPath(pathname) {
  return /^\/api\/sessions\/[^/]+\/bootstrap$/.test(pathname);
}

// The sidebar's listing, excluding row refreshes (`ids`) and the move picker's `compact=move` column form. Row
// refreshes update existing rows, and the move picker always reads the live task tree from the network.
function isSidebarListRequest(url) {
  return url.pathname === '/api/sessions/' &&
    !url.searchParams.has('ids') &&
    url.searchParams.get('compact') !== 'move';
}

// A page of this release found another release. A newer worker may already control that old page; it must not mark its
// own current shell stale just because the old page is updating.
async function markShellStale(pageVersion) {
  if (pageVersion !== WORKER_CONFIG.version) return;
  const cache = await caches.open(STATE_CACHE);
  await cache.put(STALE_SHELL_KEY, new Response(WORKER_CONFIG.version));
}

async function shellIsStale() {
  const cache = await caches.open(STATE_CACHE);
  const flag = await cache.match(STALE_SHELL_KEY);
  return flag !== undefined && (await flag.text()) === WORKER_CONFIG.version;
}

// The network page of a navigation a stale flag sends online. A network failure, or no answer by the deadline, leaves
// the stored shell to answer, as the offline open needs.
async function fetchStaleNavigation(request) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), STALE_NETWORK_CAP_MS);
  try {
    return await fetch(request, {signal: controller.signal});
  } catch (error) {
    if (error.name === 'TypeError' || error.name === 'AbortError') return undefined;
    throw error;
  } finally {
    clearTimeout(timer);
  }
}

// Whether the response belongs at the request's versioned address. A versionless request is not tied to one
// release; a versioned one accepts only its own version, so a release switch cannot store new content under the old
// page's URL.
function responseMatchesRequestVersion(url, response) {
  const version = new URL(url).searchParams.get('v');
  return version === null || response.headers.get('X-Asset-Version') === version;
}

// The navigation's shell: the stored one, or the network's full page on the first load (no shell stored yet). A worker
// that just started can match before the cache's disk index has settled, while the same cache answers a moment later,
// so a miss re-reads twice before it falls back to the network. A miss while a warm is in flight waits for that warm
// instead (answerWhenWarmed), so the warm's own fetch is the download of the shell unless its no-progress window
// expires.
async function answerShell(request) {
  // A stale shell answers no online navigation while the network page can be had.
  if (await shellIsStale()) {
    const page = await fetchStaleNavigation(request);
    if (page !== undefined) return page;
  }
  const cache = await caches.open(SHELL_CACHE);
  for (let attempt = 0; attempt < 3; attempt++) {
    const shell = await cache.match(SHELL_KEY);
    if (shell) return shell;
    if (shellWarms.size > 0) return answerWhenWarmed(request, cache);
    if (attempt < 2) await waitCap(WAIT_CAP_MS);
  }
  return fetch(request);
}

// A navigation that misses the shell while a warm is in flight waits for the warms in flight, then answers from the
// stored shell. Its no-progress window starts with this wait and restarts on response headers or body bytes. When the
// window expires before the shell fetch starts behind the page-priority gate, it cancels that pending warm before
// taking the network page; after the fetch starts, the warm keeps running and may store its shell. The pass before the
// wait ends the requests of clients that have gone, so an install parked behind such a request opens the gate. A
// warm's 401 answers with a copy of that 401 response; a warm's error fails the navigation with that error.
async function answerWhenWarmed(request, cache) {
  const warms = [...shellWarms];
  const resultsPromise = settledUnlessProgress(warms);
  await endRequestsOfGoneClients();
  const results = await resultsPromise;
  if (results === undefined || results.some((result) => result.cancelled)) return fetch(request);
  const unauthorized = results.find((result) => result.unauthorized);
  if (unauthorized) return unauthorized.unauthorized.clone();
  const shell = await cache.match(SHELL_KEY);
  if (shell === undefined) throw new Error('the warm stored no shell for the navigation');
  return shell;
}

// A same-origin file of the shell: the stored file, or an ETag-backed network answer that the next open can reuse.
async function answerFile(event, request) {
  const cache = await caches.open(FILE_CACHE);
  const stored = await cache.match(request);
  if (stored && responseMatchesRequestVersion(request.url, stored)) return stored;
  const response = await fetch(request);
  if (response.ok && response.headers.get('ETag') && responseMatchesRequestVersion(request.url, response)) {
    event.waitUntil(cache.put(request, response.clone()));
  }
  return response;
}

// A first screen or a sidebar list. A stored copy answers at once and sends no network request: the copy's event
// count is where the page's catch-up starts, and the network's answer replaces the copy at the catch-up's end
// (queueCopyRefresh). A first screen whose first match misses races the network against the copy's re-read at each
// wait cap: the network answers if it gives a usable 200 first; otherwise the copy answers and the network fetch is
// aborted there. A sidebar list is not raced. Its copy is re-read once after the wait cap, and the network answers
// only when that read misses too: a list the copy would beat is a fetch aborted mid-body, and the bytes it already
// put on the link delay the requests that follow it. Without a stored copy the network answers, and a list the network
// cannot reach is answered by the newest stored list with the same filters (networkListOrNewestCopy).
async function answerCopy(event, request) {
  const cache = await openCopyCache();
  if (request.headers.get(NETWORK_ONLY_HEADER) === '1') {
    const response = await networkAnswer(event, request);
    if (response.ok || response.status === 401) refreshQueue.delete(request.url);
    return response;
  }
  if (!isFirstScreenPath(new URL(request.url).pathname)) {
    const copy = await cache.match(request.url) ?? await rereadAfterWaitCap(cache, request.url);
    if (copy) {
      queueCopyRefresh(request.url);
      return copy;
    }
    return networkListOrNewestCopy(event, request, cache);
  }
  const copy = await cache.match(request.url);
  if (copy) {
    queueCopyRefresh(request.url);
    return copy;
  }
  const controller = new AbortController();
  let networkSettled = false;
  const settled = observe(fetch(request, {signal: controller.signal}).finally(() => { networkSettled = true; }));
  for (;;) {
    const answered = await Promise.race([settled, waitCap(WAIT_CAP_MS)]);
    // A 304 names no body: the network's state matches what the browser's HTTP cache held, which is
    // what the stored copy carries. The page reads the copy.
    if (answered.response && answered.response.status < 500 && answered.response.status !== 304) {
      event.waitUntil(settled.then((result) => afterNetworkAnswer(request, result)));
      return answered.response;
    }
    const copy = await cache.match(request.url);
    if (copy) {
      controller.abort();
      queueCopyRefresh(request.url);
      return copy;
    }
    if (networkSettled) {
      return networkAnswer(event, request, await settled);
    }
  }
}

async function rereadAfterWaitCap(cache, url) {
  await waitCap(WAIT_CAP_MS);
  return cache.match(url);
}

// A list the session has no copy for takes the network. When the network is down, the newest stored list with the
// same filters answers it: a list is stored under the session that opened it (`active`), so an offline page with no
// copy of its own session still paints the sidebar. The copy's stored-at header marks its rows as a copy.
async function networkListOrNewestCopy(event, request, cache) {
  try {
    return await networkAnswer(event, request);
  } catch (error) {
    const copy = await newestListCopy(cache, request.url);
    if (copy === null) throw error;
    return copy;
  }
}

async function newestListCopy(cache, url) {
  const filters = listFilters(url);
  let newest = null;
  for (const {url: storedUrl} of await cache.keys()) {
    if (new URL(storedUrl).pathname !== '/api/sessions/' || listFilters(storedUrl) !== filters) continue;
    const copy = await cache.match(storedUrl);
    if (!copy) continue;
    if (newest === null || copy.headers.get(STORED_AT_HEADER) > newest.headers.get(STORED_AT_HEADER)) newest = copy;
  }
  return newest;
}

// A sidebar list's URL without the session it names as `active`: the filters the list answers.
function listFilters(url) {
  const filtered = new URL(url);
  filtered.searchParams.delete('active');
  return filtered.href;
}

// The abortable fetch of the first screen's race keeps its controller in answerCopy, where the race can stop it.

// One network answer for a request the worker sends to the network: a bodyless 304 — the browser's HTTP
// cache held the entry and the revalidation matched, but a request the worker answers carries no cached
// body the page could read — is fetched once more past the cache and without the conditional header, a
// 200 is stored in the background, and a 401 drops every copy.
async function networkAnswer(event, request, settledAnswer = null) {
  let answer = settledAnswer ?? await observe(fetch(request));
  if (!answer.error && answer.response.status === 304) {
    const headers = new Headers(request.headers);
    headers.delete('If-None-Match');
    answer = await observe(fetch(request.url, {headers, cache: 'no-store'}));
  }
  if (answer.error) throw answer.error;
  event.waitUntil(afterNetworkAnswer(request, answer));
  return answer.response;
}

// The network's answer as the worker sees it: the response, a clone to store when it is a 200 (cloned here,
// before the page can read the body), or the error of a request that never answered.
function observe(network) {
  return network.then(
      (response) => ({response, stored: response.ok ? response.clone() : null}),
      (error) => ({error}));
}

function waitCap(ms) {
  return new Promise((resolve) => setTimeout(() => resolve({}), ms));
}

// A 200 is stored, a 401 drops every copy, and any other answer leaves the copies as they are.
async function afterNetworkAnswer(request, answer) {
  if (answer.error) return;
  if (answer.response.status === 401) {
    await dropCopies();
  } else if (answer.stored) {
    await storeCopy(request.url, answer.stored);
  }
}

// The copies the opens answered from, whose network refresh waits for the page's catch-up to complete.
// The page reports that with the catchup-complete message (offline-shell.js); the refresh then shares
// the link with nothing the page still needs.
const refreshQueue = new Set();

function queueCopyRefresh(url) {
  refreshQueue.add(url);
}

// Refreshes the queued copies from the network and drops every copy on a 401. An answer that carries no
// body (a 304) or fails leaves its copy as it is; an error also keeps the queue, so the copies the page
// read while offline are refreshed after the next catch-up. Returns the count of copies it re-stored.
async function refreshCopies() {
  let refreshed = 0;
  for (const url of refreshQueue) {
    const cache = await openCopyCache();
    if (await cache.match(url) === undefined) continue;
    const answer = await observe(fetch(url, {credentials: 'same-origin'}));
    if (answer.error) return refreshed;
    if (answer.response.status === 401) {
      refreshQueue.clear();
      await dropCopies();
      return refreshed;
    }
    if (answer.stored) {
      await storeCopy(url, answer.stored);
      refreshed++;
    }
  }
  refreshQueue.clear();
  return refreshed;
}

// Queues the page-named copies and refreshes them: the worker owns the copy keys, and the URL the page names
// is the one its own fetch stored.
async function refreshStoredCopies(urls) {
  for (const url of urls) refreshQueue.add(url);
  return refreshCopies();
}

// ---------------------------------------------------------------------------
// Stored copies
// ---------------------------------------------------------------------------

function sessionIdOf(url) {
  const match = /^\/api\/sessions\/([^/]+)\/bootstrap$/.exec(url.pathname);
  if (match) return decodeURIComponent(match[1]);
  return url.pathname === '/api/sessions/' ? url.searchParams.get('active') : null;
}

async function storeCopy(url, response) {
  const body = await response.arrayBuffer();
  const sessionId = sessionIdOf(new URL(url));
  const cache = await openCopyCache();
  for (;;) {
    const headers = new Headers(response.headers);
    headers.set(STORED_AT_HEADER, new Date().toISOString());
    const entry = new Response(body, {status: response.status, statusText: response.statusText, headers});
    try {
      await cache.put(url, entry);
      break;
    } catch (error) {
      if (error.name !== 'QuotaExceededError') throw error;
      if (!await evictOldestSession(cache, sessionId)) throw error;
    }
  }
  if (sessionId !== null) await touchSession(cache, sessionId);
}

async function storePageCopies(copies) {
  for (const copy of copies) {
    const response = new Response(JSON.stringify(copy.body), {
      headers: {'Content-Type': 'application/json'},
    });
    await storeCopy(copy.url, response);
  }
}

async function readIndex(cache) {
  const stored = await cache.match(INDEX_KEY);
  return stored ? stored.json() : {sessions: {}};
}

async function writeIndex(cache, index) {
  await cache.put(INDEX_KEY, new Response(JSON.stringify(index), {headers: {'Content-Type': 'application/json'}}));
}

async function touchSession(cache, sessionId) {
  const index = await readIndex(cache);
  index.sessions[sessionId] = Date.now();
  await writeIndex(cache, index);
}

// Quota is short: the session opened longest ago loses its stored pages. The session being stored is not
// evicted. Returns false when no other session is stored.
async function evictOldestSession(cache, keepSessionId) {
  const index = await readIndex(cache);
  const candidates = Object.entries(index.sessions).filter(([id]) => id !== keepSessionId);
  if (candidates.length === 0) return false;
  candidates.sort((a, b) => a[1] - b[1]);
  const [oldestId] = candidates[0];
  for (const request of await cache.keys()) {
    if (sessionIdOf(new URL(request.url)) === oldestId) await cache.delete(request);
  }
  delete index.sessions[oldestId];
  await writeIndex(cache, index);
  return true;
}

// Every copy and the index go; the shell stays in its own cache and holds no session's data.
async function dropCopies() {
  const cache = await openCopyCache();
  for (const request of await cache.keys()) await cache.delete(request);
}

// ---------------------------------------------------------------------------
// The page's requests and the installs
// ---------------------------------------------------------------------------
// The worker does not see the page's requests the user waits on, so the page reports each start and each end
// (offline-shell.js). The installs in flight are the shell's and the on-demand files' network fetches.

// The reported requests in flight, each with the id of the client that started it, and the installs in flight (see
// installFetch).
const pageRequests = new Map();
let quietTimer = null;
let quietWaiters = [];
const installs = new Set();

function pageRequestStarted(id, clientId) {
  pageRequests.set(id, clientId);
  clearTimeout(quietTimer);
  quietTimer = null;
  for (const install of installs) install.controller.abort();
}

function pageRequestEnded(id) {
  if (!pageRequests.delete(id) || pageRequests.size > 0) return;
  quietTimer = setTimeout(() => {
    quietTimer = null;
    const waiters = quietWaiters;
    quietWaiters = [];
    for (const resolve of waiters) resolve();
  }, PAGE_QUIET_MS);
}

function pageIsQuiet() {
  return pageRequests.size === 0 && quietTimer === null;
}

// Ends each reported request whose client has gone. A gone client cannot send the request's end, so the request ends
// at this check and the quiet gap runs from it, as from any end. The requests of the clients still present stay.
async function endRequestsOfGoneClients() {
  for (const [id, clientId] of pageRequests) {
    const client = await self.clients.get(clientId);
    if (client === undefined) pageRequestEnded(id);
  }
}

// Resolves once no reported request is in flight and the page has been quiet for PAGE_QUIET_MS. The check of
// endRequestsOfGoneClients runs first, so a request whose client has gone does not hold the gate.
async function pageQuiet(signal) {
  await endRequestsOfGoneClients();
  if (signal && signal.aborted) throw signal.reason;
  if (pageIsQuiet()) return;
  return new Promise((resolve, reject) => {
    const waiter = () => {
      if (signal) signal.removeEventListener('abort', abort);
      resolve();
    };
    const abort = () => {
      const index = quietWaiters.indexOf(waiter);
      if (index !== -1) quietWaiters.splice(index, 1);
      reject(signal.reason);
    };
    quietWaiters.push(waiter);
    if (signal) {
      signal.addEventListener('abort', abort, {once: true});
      if (signal.aborted) abort();
    }
  });
}

// The waits the page's priority imposed on install fetches since this worker started: each wait for a quiet page
// counts once, and heldMs sums their lengths. Every warm reply carries them, so the bench can show whether a
// takeover or a warm was held.
const fetchHolds = {count: 0, heldMs: 0};

// One network fetch of an install: the shell's or an on-demand file's. It starts once the page is quiet. A page request
// that starts while it is in flight aborts it, and it starts again once the page is quiet.
async function installFetch(url, init, {signal, onStart} = {}) {
  if (!ENABLE_PAGE_PRIORITY) {
    if (signal && signal.aborted) throw signal.reason;
    if (onStart) onStart();
    return fetch(url, init);
  }
  for (;;) {
    const held = !pageIsQuiet();
    const waitFrom = Date.now();
    await pageQuiet(signal);
    if (signal && signal.aborted) throw signal.reason;
    if (held) {
      fetchHolds.count += 1;
      fetchHolds.heldMs += Date.now() - waitFrom;
    }
    const install = {controller: new AbortController()};
    installs.add(install);
    try {
      if (signal && signal.aborted) throw signal.reason;
      if (onStart) onStart();
      return await fetch(url, {...init, signal: install.controller.signal});
    } catch (error) {
      if (!install.controller.signal.aborted) throw error;
    } finally {
      installs.delete(install);
    }
  }
}

// ---------------------------------------------------------------------------
// The shell, after the page has loaded
// ---------------------------------------------------------------------------

// The shell's same-origin references, as the server rendered them.
function shellStaticRefs(html) {
  const refs = [];
  for (const match of html.matchAll(SHELL_STATIC_REF)) refs.push(match[1]);
  return [...new Set(refs)];
}

// The shell fetch in flight. A warm that starts while it runs waits for it, so concurrent warms fetch the shell once.
// It is cleared when the warm that waits on it ends, after the shell is stored or the warm has failed.
let shellFetch = null;

// The warms in flight. Each settles once its shell is stored, its 401 is known, or its error is known; a navigation
// that misses the shell waits for them (answerWhenWarmed).
const shellWarms = new Set();

function trackWarm(warm) {
  shellWarms.add(warm);
  const settle = () => shellWarms.delete(warm);
  warm.then(settle, settle);
  return warm;
}

// Each navigation waiting on a warm owns its no-progress timer. Shell headers and non-empty body chunks restart all
// active timers, so the window begins when that navigation starts waiting, even when the warm is still behind the gate.
const shellProgressWaiters = new Set();

function noteShellProgress() {
  for (const reset of shellProgressWaiters) reset();
}

// The warms' results once all have settled, or undefined once this navigation has had no progress for the window.
function settledUnlessProgress(warms) {
  return new Promise((resolve, reject) => {
    let timer = null;
    let settled = false;
    const finish = (complete, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      shellProgressWaiters.delete(reset);
      complete(value);
    };
    const reset = () => {
      if (settled) return;
      clearTimeout(timer);
      timer = setTimeout(() => {
        const fetching = shellFetch;
        if (fetching && !fetching.started) fetching.controller.abort();
        finish(resolve, undefined);
      }, STALE_NETWORK_CAP_MS);
    };
    shellProgressWaiters.add(reset);
    reset();
    Promise.all(warms).then(
        (results) => finish(resolve, results),
        (error) => finish(reject, error));
  });
}

// The shell's body, read chunk by chunk: each chunk that arrives is progress for the shell fetch's watch.
async function readShellBody(response) {
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let html = '';
  for (;;) {
    const {done, value} = await reader.read();
    if (done) return html + decoder.decode();
    if (value.byteLength > 0) noteShellProgress();
    html += decoder.decode(value, {stream: true});
  }
}

// The shell's network answer, read once for every warm that waits on the fetch: its status, and for an ok answer its
// text and ETag. A failed answer keeps its response, which a 401 hands to the navigation that waits for the warm.
async function fetchShellAnswer(fetching) {
  const response = await installFetch('/?session=', {cache: 'no-store', credentials: 'same-origin'}, {
    signal: fetching.controller.signal,
    onStart: () => { fetching.started = true; },
  });
  noteShellProgress();
  if (!response.ok) return {status: response.status, ok: false, response};
  return {status: response.status, ok: true, html: await readShellBody(response), etag: response.headers.get('ETag')};
}

// Fetches the shell and the files it names, stores them, and drops the stored files it no longer names. The page's
// on-demand files (storeOnDemandFiles) are named too, so a warm keeps them.
// The shell cache is named for this release, so a stored shell is this release's: a warm that finds it fetches nothing.
async function warmShell(onDemand = []) {
  const cache = await caches.open(SHELL_CACHE);
  const stored = await cache.match(SHELL_KEY);
  if (stored) return {stored: true};
  if (shellFetch === null) {
    const fetching = {controller: new AbortController(), started: false};
    fetching.promise = fetchShellAnswer(fetching);
    shellFetch = fetching;
  }
  const fetching = shellFetch;
  try {
    return await storeWarmedShell(cache, await fetching.promise, onDemand);
  } catch (error) {
    if (!fetching.started && fetching.controller.signal.aborted) return {stored: false, cancelled: true};
    throw error;
  } finally {
    if (shellFetch === fetching) shellFetch = null;
  }
}

// The warm's own work once the shell's answer is in: its files, the prune of the file cache, and the shell's store.
async function storeWarmedShell(cache, answer, onDemand) {
  if (answer.status === 401) return shellUnauthorized(answer.response);
  if (!answer.ok) throw new Error('shell fetch failed: ' + answer.status);
  const html = answer.html;
  const refs = shellStaticRefs(html);
  const files = await caches.open(FILE_CACHE);
  const fetchedFiles = [];
  for (const ref of refs) {
    if (await files.match(ref)) continue;
    // The page loaded these files a moment ago, so the browser's HTTP cache holds their bodies. only-if-cached reads
    // the cache and never asks the network, so the warm costs the link nothing and opens no connection during a
    // switch. A file the cache does not hold fails the request with a TypeError, and is not stored.
    let file;
    try {
      file = await fetch(ref, {credentials: 'same-origin', cache: 'only-if-cached', mode: 'same-origin'});
    } catch (error) {
      if (error.name === 'TypeError') continue;
      throw error;
    }
    if (file.status === 401) return shellUnauthorized(file);
    if (!file.ok) throw new Error('shell file fetch failed: ' + ref + ' ' + file.status);
    if (file.headers.get('ETag')) fetchedFiles.push([ref, file]);
  }
  for (const [ref, file] of fetchedFiles) await files.put(ref, file);
  // An on-demand file is kept under any version until storeOnDemandFiles replaces it: its earlier copy is the base of
  // the ETag revalidation.
  const onDemandPaths = onDemand.map((url) => new URL(url, self.location.origin).pathname);
  for (const request of await files.keys()) {
    const url = new URL(request.url);
    if (!refs.includes(url.pathname + url.search) && !onDemandPaths.includes(url.pathname)) await files.delete(request);
  }
  await cache.put(SHELL_KEY, new Response(html, {
    headers: {'Content-Type': 'text/html; charset=utf-8', ETag: answer.etag},
  }));
  return {stored: true};
}

// A 401 drops the stored copies. The warm stores no shell; its response is the 401 that a navigation waiting for the
// warm answers with, and the warm's reply carries only the flags.
async function shellUnauthorized(response) {
  await dropCopies();
  return {stored: false, unauthorized: response};
}

// Stores the page's on-demand files: the same-origin files a view or panel loads when it is first used. Each is stored
// under the URL the page requests, which carries the release's version. A file the cache holds under that URL is kept
// as it is, and a copy of the same path under an earlier version goes: the page caches its files as it loads them, so
// it may have stored the current URL before this store runs. Otherwise the copy stored for the same path under an
// earlier version is revalidated with its ETag: a 304 keeps that body under the new URL with no body bytes, and a 200
// stores the new body. The ETag names the file's bytes (static_files.rs), so a file a release leaves unchanged costs a
// request and no body. The earlier copy goes once its replacement is decided, and a response without an ETag is not
// stored. The page asks once it is current and idle, so the link has carried the first screen first.
async function storeOnDemandFiles(urls) {
  const files = await caches.open(FILE_CACHE);
  let stored = 0;
  let revalidated = 0;
  for (const fileUrl of urls) {
    const url = new URL(fileUrl, self.location.origin).href;
    const current = await files.match(url);
    if (current && responseMatchesRequestVersion(url, current)) {
      await deleteEarlierCopiesOfPath(files, url);
      continue;
    }
    const earlier = await storedCopyOfPath(files, new URL(url, self.location.origin).pathname);
    const headers = earlier ? {'If-None-Match': earlier.response.headers.get('ETag')} : {};
    const response = await installFetch(url, {credentials: 'same-origin', cache: 'no-store', headers});
    if (responseMatchesRequestVersion(url, response)) {
      if (response.status === 304 && earlier) {
        await files.put(url, revalidatedCopy(earlier.response, response));
        revalidated += 1;
      } else if (response.ok && response.headers.get('ETag')) {
        await files.put(url, response);
        stored += 1;
      } else if (!response.ok && response.status !== 304) {
        throw new Error('on-demand file fetch failed: ' + url + ' ' + response.status);
      }
      if (earlier) await files.delete(earlier.url);
    }
  }
  return {stored, revalidated};
}

// The copy a 304 keeps under the new URL: the stored body with the 304's headers. The 304 is the release's answer for
// the file, so its X-Asset-Version names the release that serves the copy; the stored headers keep the content type.
function revalidatedCopy(stored, notModified) {
  const headers = new Headers(stored.headers);
  for (const [name, value] of notModified.headers) headers.set(name, value);
  return new Response(stored.body, {status: stored.status, headers});
}

// The copy the cache holds for a path under any version: its URL and response, or null.
async function storedCopyOfPath(files, path) {
  for (const request of await files.keys()) {
    if (new URL(request.url).pathname === path) return {url: request.url, response: await files.match(request)};
  }
  return null;
}

// Deletes the stored copies of a path under any URL but the current release's. The entry the caller matched stays,
// and a copy of another path is never touched.
async function deleteEarlierCopiesOfPath(files, url) {
  const current = new URL(url, self.location.origin);
  for (const request of await files.keys()) {
    const stored = new URL(request.url);
    if (stored.pathname === current.pathname && stored.href !== current.href) await files.delete(request);
  }
}

self.addEventListener('message', (event) => {
  const data = event.data || {};
  if (!WORKER_CONFIG.enabled) return;
  if (data.type === 'warm') {
    const warming = trackWarm(warmShell(data.files)).then(async (result) => {
      if (result.stored) await storePageCopies(data.copies);
      return result;
    });
    // The version names the release whose shell this worker holds, so the page can tell a worker of another release.
    // A response cannot be posted, so the reply drops the 401 response that the navigation keeps.
    const reply = ({unauthorized, ...result}) => replyTo(event,
        {...result, version: WORKER_CONFIG.version, fetchHolds: {...fetchHolds}});
    event.waitUntil(warming.then(reply, (error) => reply({stored: false, error: String(error)})));
  } else if (data.type === 'stale-shell') {
    event.waitUntil(markShellStale(data.pageVersion).then(
        () => replyTo(event, {}),
        (error) => replyTo(event, {error: String(error)})));
  } else if (data.type === 'store-files') {
    event.waitUntil(storeOnDemandFiles(data.files).then(
        (result) => replyTo(event, result),
        (error) => replyTo(event, {error: String(error)})));
  } else if (data.type === 'catchup-complete') {
    event.waitUntil(refreshCopies());
  } else if (data.type === 'refresh-copies') {
    // The page asks after a reply the socket delivered: the session's stored copy is behind the page now, and
    // the link that carried the reply can carry the refresh (offline-shell.js).
    event.waitUntil(refreshStoredCopies(data.urls).then(
        (refreshed) => replyTo(event, {refreshed}),
        (error) => replyTo(event, {error: String(error)})));
  } else if (data.type === 'page-request-start') {
    // The start carries no client id: the client that posted it is event.source.
    pageRequestStarted(data.id, event.source.id);
  } else if (data.type === 'page-request-end') {
    pageRequestEnded(data.id);
  } else if (data.type === 'drop-copies') {
    event.waitUntil(dropCopies());
  } else {
    throw new Error('unknown worker message: ' + data.type);
  }
});

function replyTo(event, message) {
  if (event.ports && event.ports[0]) event.ports[0].postMessage(message);
}
