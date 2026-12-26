// ---------------------------------------------------------------------------
// Offline shell: the page's side of the service worker (offline-shell-worker.js)
// ---------------------------------------------------------------------------
// The page registers the worker once its catch-up completes and asks it to store the shell then, asks it to store
// the session page's on-demand files once the page is idle, reloads past the stored shell on a visible 4409 close or
// an update click, reports the catch-up's end to the worker, reports the start and the end of its user-waiting requests
// so the worker holds its installs off them, and drops the stored copies on a 401. A browser without service workers
// keeps the page it always had.

const OFFLINE_SHELL_WORKER_PATH = '/offline-shell-worker.js';

function offlineShellSupported() {
  return 'serviceWorker' in navigator;
}

// Whether a worker controls this page: page_load reports it as `offline_shell`.
function offlineShellPresent() {
  return offlineShellSupported() && navigator.serviceWorker.controller !== null;
}

// The warm's outcome, one event per page load: the worker's reply once it has stored this release's
// shell and files ({stored: true}, {stored: false} for a 401, or {stored: false, error} for another failure),
// or {supported: false} when this browser has no service worker to ask. Each report carries `update`: the
// states of the update the warm waited for (whenUpdateTakesOver), or null. The poor-network bench waits for
// the report before it closes a warm browser, so a shell the warm was storing survives the close.
function reportWarm(detail) {
  document.dispatchEvent(new CustomEvent('charliebot:offline-shell-warm', {detail: {...detail, update: updateStates}}));
}

function registerOfflineShell() {
  if (!offlineShellSupported()) {
    reportWarm({supported: false});
    return;
  }
  // The page's open owns the link until its catch-up completes: the worker script this registration
  // fetches and the shell warm-up are the offline shell's own bytes, so both wait for the page-current
  // event (sidebar/last-state.js). A worker registered then controls the next navigation in its scope,
  // which keeps its first open's paint the page's own.
  document.addEventListener('charliebot:page-current', warmOfflineShell, {once: true});
  document.addEventListener('charliebot:page-current', requestOnDemandFiles, {once: true});
}

function warmOfflineShell() {
  currentWorkerRegistration().then((registration) => {
    if (registration === undefined) throw new Error('the offline shell has no registration');
    if (!registration.active) {
      reportWarm({supported: false});
      return;
    }
    postWarm(registration, true);
  }).catch((err) => reportWarm({error: String(err)}));
}

// The warm goes to the registration's active worker. An older release's worker answers from its own stored shell (its
// cache is named for its release), so a reply from another release means the update has not taken over yet: the page
// checks for the update, waits for the worker that takes over, and warms that one.
function postWarm(registration, mayCheckUpdate) {
  postToReleaseWorker(registration,
      {type: 'warm', copies: offlineShellSeedCopies(), files: onDemandFileUrls(), config: globalThis.SHELL_CONFIG},
      mayCheckUpdate, reportWarm);
}

// Warms the shell again after the page took newer config tables, so the next open carries them. The warm seeds no
// copies: the page's embedded data is from its load, and the stored copies may be newer. A page whose worker is not
// registered yet warms with the new fingerprint when it becomes current.
function rewarmOfflineShell() {
  if (!offlineShellSupported()) return;
  navigator.serviceWorker.getRegistration(location.href).then((registration) => {
    if (registration === undefined || !registration.active) return;
    postToReleaseWorker(registration,
        {type: 'warm', copies: [], files: onDemandFileUrls(), config: globalThis.SHELL_CONFIG}, false, (reply) => {
          if (reply.error) console.error('offline shell config warm failed:', reply.error);
        });
  }).catch((error) => console.error('offline shell config warm failed:', error));
}

// Posts `message` to the registration's active worker and hands its reply to `onReply`, once the reply comes from this
// release. A reply from another release means the update has not taken over yet: the page checks for the update (when
// mayCheckUpdate allows it), waits for the worker that takes over, and posts to that one. An update that fails or does
// not take over arrives at onReply as an error.
function postToReleaseWorker(registration, message, mayCheckUpdate, onReply) {
  const channel = new MessageChannel();
  channel.port1.onmessage = (event) => {
    const reply = event.data ?? {};
    if (reply.version === STATIC_ASSET_VERSION) {
      onReply(reply);
    } else if (!mayCheckUpdate) {
      onReply({stored: false, error: `the worker is release ${reply.version}, not ${STATIC_ASSET_VERSION}`});
    } else {
      registration.update()
          .then(() => whenUpdateTakesOver(registration))
          .then((taken) => postToReleaseWorker(taken, message, false, onReply))
          .catch((err) => onReply({error: String(err)}));
    }
  };
  registration.active.postMessage(message, [channel.port2]);
}

// The registration the page's messages to the current release's worker go to, once any update it holds has taken
// over. The register call checks the server for a new worker script. Until an update takes over, the worker the
// registration still reports as active is the release the update replaces: it answers a warm from its own shell,
// and the new worker drops that shell when it activates. PAGE_UPDATE_CAP_MS bounds the wait: past it the warm fails
// with an error, so the warm never waits on an update that does not finish. The page's next load warms again.
//
// The cap's measured basis, on the 100 kbit/s link: from the page's first sight of the installed worker to its
// activation, the takeover took 4.1 to 8.8 s in eight of nine release reps of a takeover run on eba6eb936a, and 13.0 s
// in the ninth, which the former 10 s cap failed. The stored group on 3fe3942324 measured 4.1 to 12.8 s (median 7.5 s,
// p90 11.9 s) in ten reps. The gap is consistent with the activation waiting for the replaced worker's in-flight
// install fetch, which runs for about 7 s (the shell's transfer on this link) once the page is quiet. 20 s covers the
// worst measured takeover with margin.
const PAGE_UPDATE_CAP_MS = 20000;

// The states the page saw of the update it waits for, each with its time in ms since the page's time origin. Every
// warm report carries them (reportWarm), so a takeover that runs long shows the state it stalled in. Null until the
// page waits for an update.
let updateStates = null;

function recordUpdateState(worker) {
  if (!(worker.state in updateStates)) updateStates[worker.state] = Math.round(performance.now());
}

function currentWorkerRegistration() {
  return navigator.serviceWorker.register(OFFLINE_SHELL_WORKER_PATH, {scope: '/?session='})
    .then(() => navigator.serviceWorker.getRegistration())
    .then((registration) => {
      if (registration === undefined) return undefined;
      return registration.update().then(() => whenUpdateTakesOver(registration));
    });
}

// A compatible old page stays open after the server releases new assets. Warm the worker for that release so the
// user's next open receives its shell even if they do not click the update notice.
function warmReleaseShell(peerVersion) {
  if (!offlineShellSupported()) return Promise.reject(new Error('service workers are unavailable'));
  return currentWorkerRegistration().then((registration) => {
    if (registration === undefined) throw new Error('the release shell has no registration');
    if (!registration.active) throw new Error('the release shell has no active worker');
    return new Promise((resolve, reject) => {
      const channel = new MessageChannel();
      channel.port1.onmessage = (event) => {
        const reply = event.data;
        channel.port1.close();
        if (reply === undefined) {
          reject(new Error('the release shell worker sent no reply'));
        } else if (reply.error) {
          reject(new Error(`the release shell warm failed: ${reply.error}`));
        } else if (reply.version !== peerVersion) {
          reject(new Error(`the release shell worker is ${reply.version}, not ${peerVersion}`));
        } else if (!reply.stored) {
          reject(new Error('the release shell worker did not store the shell'));
        } else {
          resolve(reply);
        }
      };
      registration.active.postMessage({
        type: 'warm',
        copies: offlineShellSeedCopies(),
        files: onDemandFileUrls(),
      }, [channel.port2]);
    });
  });
}

function whenUpdateTakesOver(registration) {
  const next = registration.installing ?? registration.waiting ?? null;
  if (next === null) return Promise.resolve(registration);
  updateStates = {};
  return new Promise((resolve, reject) => {
    const timer = setTimeout(
        () => reject(new Error(`the worker update did not take over within ${PAGE_UPDATE_CAP_MS} ms`)),
        PAGE_UPDATE_CAP_MS);
    const settle = () => {
      recordUpdateState(next);
      if (next.state === 'activated') {
        clearTimeout(timer);
        resolve(registration);
      } else if (next.state === 'redundant') {
        clearTimeout(timer);
        reject(new Error('the worker update was discarded before it took over'));
      }
    };
    next.addEventListener('statechange', settle);
    // The worker may have reached its state before the listener attached, and then no statechange reaches it:
    // the state is read once the listener is in place, so such a state resolves at once.
    settle();
  });
}

// ---------------------------------------------------------------------------
// On-demand files: the same-origin files a view or panel loads when it is first used
// ---------------------------------------------------------------------------
// The files the session page's loadPageScripts and loadPageStyles calls name (utils.js), and the sidebar interaction
// files (sidebar/namespace.js). Each is either kept or excluded with its reason. A kept file renders stored content
// offline, so the worker stores it once the page is current and idle: an offline open then shows that view without its
// first online use. An excluded file's only function talks to the server, so its control shows its offline state and
// needs no stored code. offline_shell_page.test.js fails when a loader names a same-origin file neither list names.
//
// Kept: status-panel.js draws the Status view with its offline mark and sends each done click; comment_post.js is
// loaded before it, builds each click's message, and keeps each post in the pending-send store until the server
// answers it (the chat page inlines that store, so a stored page carries it). worker-summary.js paints
// the For-you row's summary from the stored bootstrap; file-links.js marks file links in stored messages, and a failed
// probe is not a missing file; draft-cards.js paints the stored draft rows; artifact-cards.js renders artifact-page
// links in stored messages as cards. The highlight library colours the code blocks of stored messages:
// highlight-lazy.js requests it when a render first highlights code, so the worker stores it too. Each stylesheet
// follows its script.
const ON_DEMAND_FILES = Object.freeze([
  '/static/js/chat/status-panel.js',
  '/static/js/comment_post.js',
  '/static/js/chat/worker-summary.js',
  '/static/css/worker-summary.css',
  '/static/js/chat/file-links.js',
  '/static/features/artifacts/artifact-link-family.js',
  '/static/features/drafts/draft-card.js',
  '/static/features/drafts/draft-cards.js',
  '/static/features/artifacts/artifact-cards.js',
  '/static/features/artifacts/artifacts.css',
  '/static/vendor/highlight-11.9.0.min.js',
]);

// Excluded: each same-origin file the loaders name that the worker does not store, with the reason.
const ON_DEMAND_EXCLUDED = Object.freeze({
  '/static/js/side-pane.js': 'side pane: frames a page the server serves; the copy holds none',
  '/static/css/side-pane.css': 'side pane: the stylesheet of the pane',
  '/static/features/terminal/terminal_b64.js': 'terminal: a shell session on the server, no stored content',
  '/static/features/terminal/terminal_clipboard.js': 'terminal: a shell session on the server, no stored content',
  '/static/features/terminal/terminal_mount.js': 'terminal: a shell session on the server, no stored content',
  '/static/features/terminal/terminal_panel.js': 'terminal: a shell session on the server, no stored content',
  '/static/js/file-upload.js': 'file upload: sends the file to the server',
  '/static/css/file-upload.css': 'file upload: the stylesheet of the upload control',
  '/static/features/voice/voice-backend-menu.js': 'voice backend menu: part of voice input, which sends audio to the server',
  '/static/features/voice/voice-input.js': 'voice input: records and sends audio to the server',
  '/static/features/voice/voice-transport.js': 'voice input: uploads the recording and relays audio to the server',
  '/static/features/voice/voice-overlay.js': 'voice input: the overlay and hints of the voice control',
  '/static/features/voice/voice-overlay.css': 'voice input: the stylesheet of the voice control',
  '/static/features/cron/cron.js': 'cron tasks: lists and edits the server tasks',
  '/static/features/usage/ext_usage.js': 'usage: fetches the usage figures from the server',
  '/static/features/usage/usage.css': 'usage: the stylesheet of the usage panel',
  '/static/js/sidebar/archived.js': 'archived list: fetches the archived sessions from the server',
  '/static/js/sidebar/session-actions.js': 'session actions: rename, archive, delete and unarchive on the server',
  '/static/js/sidebar/session-menus.js': 'session menus: the menus of the session actions',
  '/static/js/sidebar/row-menu.js': 'row menu widget: the menus of the session actions',
  '/static/js/sidebar/modals.js': 'sidebar modals: the action dialogs and the group editor post to the server',
  '/static/js/sidebar/session-move.js': 'move picker: fetches the groups and moves the session on the server',
  '/static/css/sidebar-interactions.css': 'sidebar actions: the stylesheet of the session actions',
  '/static/js/reply_shortcuts.js': 'shortcut table: feeds the Status buttons, which the offline view does not draw',
  '/static/js/chat/status-shortcuts.js': 'Status buttons: each sends a click to the server; offline shows none',
  '/static/js/chat/triggers-tray.js': 'pending triggers: fetched from and cancelled on the server',
  '/static/css/triggers-tray.css': 'pending triggers: the stylesheet of the triggers tray',
  '/static/features/side_question/side-question.js': 'side question: asks the server for each answer',
  '/static/features/side_question/side-question.css': 'side question: the stylesheet of the pane',
  '/static/features/artifacts/plan-panel.js': 'plans panel: fetches the plans from the server; the copy holds none',
  '/static/features/talk/talk-text.js': 'talk tab: the voice session and its microphone run on the server',
  '/static/features/talk/talk-approval.js': 'talk tab: the voice session and its microphone run on the server',
  '/static/features/talk/talk-message.js': 'talk tab: the voice session and its microphone run on the server',
  '/static/features/talk/talk-replies.js': 'talk tab: the voice session and its microphone run on the server',
  '/static/features/talk/talk-api.js': 'talk tab: the voice session and its microphone run on the server',
  '/static/features/talk/talk-send.js': 'talk tab: the voice session and its microphone run on the server',
  '/static/features/talk/talk-live.js': 'talk tab: the voice session and its microphone run on the server',
  '/static/features/talk/talk-audio.js': 'talk tab: the voice session and its microphone run on the server',
  '/static/features/talk/talk-readback.js': 'talk tab: the voice session and its microphone run on the server',
  '/static/features/talk/talk-sessions.js': 'talk tab: the voice session and its microphone run on the server',
  '/static/features/talk/talk-controller.js': 'talk tab: the voice session and its microphone run on the server',
  '/static/features/talk/talk-page.js': 'talk tab: the voice session and its microphone run on the server',
  '/static/features/talk/talk.css': 'talk tab: the stylesheet of the voice panel',
  '/static/features/talk/talk-address.js': 'talk tab: the talk itself runs on the live service',
  '/static/features/talk/talk-trial.css': 'talk tab: the trial talk runs on the server and its live relay',
  '/static/features/talk/talk-trial-capture.js': 'talk tab: the trial talk runs on the server and its live relay',
  '/static/features/talk/talk-trial-pause.js': 'talk tab: the trial talk runs on the server and its live relay',
  '/static/features/talk/talk-trial-ears.js': 'talk tab: the trial talk runs on the server and its live relay',
  '/static/features/talk/talk-trial-frames.js': 'talk tab: the trial talk runs on the server and its live relay',
  '/static/features/talk/talk-trial-telling.js': 'talk tab: the trial talk runs on the server and its live relay',
  '/static/features/talk/talk-trial-drop.js': 'talk tab: the trial talk runs on the server and its live relay',
  '/static/features/talk/talk-trial-outbox.js': 'talk tab: the trial talk runs on the server and its live relay',
  '/static/features/talk/talk-trial-replies.js': 'talk tab: the trial talk runs on the server and its live relay',
  '/static/features/talk/talk-trial-client.js': 'talk tab: the trial talk runs on the server and its live relay',
  '/static/features/talk/talk-trial-follow.js': 'talk tab: the trial talk runs on the server and its live relay',
  '/static/features/talk/talk-trial-side.js': 'talk tab: the trial talk runs on the server and its live relay',
  '/static/features/talk/talk-trial-page.js': 'talk tab: the trial talk runs on the server and its live relay',
});

// The versioned URLs the page requests for the kept files (utils.js pageAssetUrl), so the worker's stored keys are the
// page's URLs.
function onDemandFileUrls() {
  return ON_DEMAND_FILES.map((path) => pageAssetUrl(path));
}

// The worker stores the kept files when the page is current and the browser is idle. The reply is one event per
// request, {stored, revalidated} or {error}; the poor-network bench waits for it before a warm browser closes.
function requestOnDemandFiles() {
  requestIdleCallback(() => {
    navigator.serviceWorker.ready.then((registration) => {
      const channel = new MessageChannel();
      channel.port1.onmessage = (event) => reportOnDemandFiles(event.data ?? {});
      registration.active.postMessage({type: 'store-files', files: onDemandFileUrls()}, [channel.port2]);
    }, (err) => reportOnDemandFiles({error: String(err)}));
  }, {timeout: 5000});
}

function reportOnDemandFiles(detail) {
  if (detail.error) console.error('offline shell on-demand files failed:', detail.error);
  document.dispatchEvent(new CustomEvent('charliebot:offline-shell-files-stored', {detail}));
}

// The sidebar's listing URL for an active session. sidebar/filters.js registers it at load, after this file loads,
// so this file names only its own entries.
let offlineShellListingUrl;

function registerOfflineShellListingUrl(listingUrlOf) {
  offlineShellListingUrl = listingUrlOf;
}

// Server-rendered data did not pass through the worker's fetch handler, so seed the same URLs from the page that
// painted them. The shell's first-screen payload and initial sidebar rows are the offline copies for its next open.
// The warm can run after the page switched sessions, so both URLs name the session of the embedded first screen, not
// SESSION_ID: a copy stored under another session's URL paints the wrong messages when that session opens.
function offlineShellSeedCopies() {
  const copies = [];
  if (SESSION_BOOTSTRAP) {
    copies.push({
      url: new URL('/api/sessions/' + SESSION_BOOTSTRAP.session.id + '/bootstrap', location.href).href,
      body: SESSION_BOOTSTRAP,
    });
  }
  if (INITIAL_SESSIONS !== null && INITIAL_LOAD_ERRORS.length === 0) {
    const activeSessionId = SESSION_BOOTSTRAP
      ? SESSION_BOOTSTRAP.session.id
      : SESSION_ID || new URL(location.href).searchParams.get('session');
    copies.push({
      url: new URL(offlineShellListingUrl(activeSessionId), location.href).href,
      body: INITIAL_SESSIONS,
    });
  }
  return copies;
}

// The page reports its catch-up complete (sidebar/last-state.js): no request of the open is on the link
// any more, so the worker refreshes the copies this open read from (offline-shell-worker.js).
function reportCatchupComplete() {
  withOfflineShellWorker((worker) => worker.postMessage({type: 'catchup-complete'}));
}

document.addEventListener('charliebot:page-current', () => reportCatchupComplete());

// A reply the socket delivered leaves the session's stored copy behind: the copy holds the bootstrap the open
// read, and the reply reached the page after it. The page asks the worker to re-fetch that session's stored copy
// from the network while the link is up, so an offline reopen shows the newest reply the page received. A reply's
// frames land as a burst of commits (a streamed draft's commit, the round's separator), so the ask waits for a
// quiet gap and one fetch covers the burst. The page dispatches charliebot:offline-shell-copies-refreshed with
// the count of copies the worker re-stored once the refresh is done, so a waiter holds until the storage settled.
const STORED_COPY_REFRESH_DEBOUNCE_MS = 2000;
let storedCopyRefreshSessions = null;
let storedCopyRefreshTimer = null;

function refreshStoredSessionCopies(sessionId) {
  if (storedCopyRefreshSessions === null) storedCopyRefreshSessions = new Set();
  storedCopyRefreshSessions.add(sessionId);
  clearTimeout(storedCopyRefreshTimer);
  storedCopyRefreshTimer = setTimeout(() => {
    const sessions = storedCopyRefreshSessions;
    storedCopyRefreshSessions = null;
    const urls = [...sessions].map((id) => new URL('/api/sessions/' + id + '/bootstrap', location.href).href);
    withOfflineShellWorker((worker) => new Promise((resolve) => {
      const channel = new MessageChannel();
      channel.port1.onmessage = (event) => resolve(event.data ?? {});
      worker.postMessage({type: 'refresh-copies', urls}, [channel.port2]);
    })).then((result) => {
      document.dispatchEvent(new CustomEvent('charliebot:offline-shell-copies-refreshed', {detail: result ?? {}}));
    }, (err) => console.error('stored copy refresh failed:', err));
  }, STORED_COPY_REFRESH_DEBOUNCE_MS);
}

// Runs `action` with the worker that holds this page, when one is registered and active.
function withOfflineShellWorker(action) {
  if (!offlineShellSupported()) return Promise.resolve();
  return navigator.serviceWorker.getRegistration().then((registration) => {
    if (!registration || !registration.active) return undefined;
    return action(registration.active);
  });
}

// The stored copies go on a 401: the key rotated or was revoked, so no copy may answer any longer. config.js
// announces every 401 on the window.
function dropOfflineShellCopies() {
  withOfflineShellWorker((worker) => worker.postMessage({type: 'drop-copies'}));
}

window.addEventListener('charliebot:unauthorized', () => dropOfflineShellCopies());

// ---------------------------------------------------------------------------
// The user-waiting requests: the worker holds its installs while one is in flight
// ---------------------------------------------------------------------------
// The requests the user waits on are a first screen, a session's older events, the sidebar's full list, and a send.
// The request goes out unchanged; its start and its end are reported to the worker, which aborts or defers the shell
// and on-demand fetches it has in flight (offline-shell-worker.js, pageRequestStarted). The end is the response's
// arrival: the worker's quiet gap covers the body that follows it.
function isUserWaitingRequest(input, init) {
  const url = new URL(typeof input === 'string' ? input : input.url, location.href);
  if (url.origin !== location.origin) return false;
  const method = (init?.method ?? input.method ?? 'GET').toUpperCase();
  if (method === 'POST') return /^\/api\/chat\/[^/]+\/message$/.test(url.pathname);
  if (method !== 'GET') return false;
  return /^\/api\/sessions\/[^/]+\/(bootstrap|events)$/.test(url.pathname) ||
    (url.pathname === '/api/sessions/' && !url.searchParams.has('ids'));
}

// The worker that holds this page takes the report once its registration is active. Reports wait in order, so a
// report made before the first registration reaches the worker with the reports after it.
function reportUserRequest(type, id) {
  navigator.serviceWorker.ready.then((registration) => registration.active.postMessage({type, id}));
}

// The reported requests that have not ended. An unload ends them, so no worker install waits on a page that is gone.
const userRequestsOpen = new Set();
let userRequestCount = 0;

function reportUserWaitingRequests() {
  const pageFetch = window.fetch;
  window.fetch = function(input, init) {
    if (!isUserWaitingRequest(input, init)) return pageFetch.call(window, input, init);
    const id = `${performance.timeOrigin}:${++userRequestCount}`;
    userRequestsOpen.add(id);
    reportUserRequest('page-request-start', id);
    return pageFetch.call(window, input, init).finally(() => endUserRequest(id));
  };
  window.addEventListener('pagehide', () => {
    for (const id of userRequestsOpen) reportUserRequest('page-request-end', id);
    userRequestsOpen.clear();
  });
}

function endUserRequest(id) {
  if (!userRequestsOpen.delete(id)) return;
  reportUserRequest('page-request-end', id);
}

if (offlineShellSupported()) reportUserWaitingRequests();
