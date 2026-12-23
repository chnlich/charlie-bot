// ---------------------------------------------------------------------------
// Last known state: stored copies, the not-current mark, catch-up and the read
// ---------------------------------------------------------------------------
// The copy contract (the headers, the network-only request and the offline fact) is in view-requests.js. A
// stored list reaches this owner as a `charliebot:stored-list` event (filters.js).
//
// Catch-up of an open: the socket replays from the first screen's event position (`event_count`) and
// ends the replay with `catchup_complete`, which carries `event_total`. The shown list is complete when that
// replay has ended and any first-screen refetch has answered. Then the session frames the open held render in one
// run, and the catch-up hint (`#catch-up-line`, in the tag row) leaves. The content is current when, for a copy,
// the sidebar list refresh has succeeded too. Only then does the not-current mark clear and the session's read post.
//
// While the shown list is incomplete, the open holds the session's frames (websocket.js `beginFrameHold`). A
// refetch that fails releases them, so the socket's frames render as they arrive from then on.
//
// State: `catchUp` holds the open in progress, or null. Its fields:
// - sessionId: the session the catch-up belongs to;
// - storedPosition: the event position the first screen carried (null for a standalone list copy);
// - copyBytes: the first screen's JSON size when the page paints a copy, null for network content. The
//   socket replay of a copy may not carry more bytes than this (the gap is larger than the first screen);
// - replayBytes: the replay bytes received so far, across the sockets of this open;
// - socketPending, listPending: what still has to land before the shown list (socketPending) and the content
//   (listPending) are current;
// - refetchRequested: the open has asked for its first-screen refetch, which it asks for once;
// - replayEnded, refetchFailed: the socket's replay has ended, and the refetch the open asked for was refused. The
//   marker waits for the replay's end, so a refused refetch never sets it ahead of a replayed event;
// - readDot: the dot the row showed when the open landed, which the session's read reports once current; null when
//   the open posts no read;
// - userStarted: the open is a click the user made inside the loaded page, so its read posts as soon as the
//   catch-up is current. Every other open (a page load, a welcome-page row click, an automatic reconnect, the
//   successor of a removed session) leaves the read to owed-read.js: an unread session's read waits for a user sign,
//   and a page load on an already-read session posts it once the page is visible.

const LIST_REFRESH_RETRY_BASE_MS = 1000;
const LIST_REFRESH_RETRY_MAX_MS = 30000;
// The catch-up hint shows only once a catch-up has run this long. Catch-ups at the six window sizes on both test
// sessions end within 102 ms of the first paint, so a catch-up that ends like them never shows the hint, and the
// not-current mark in its slot does not flicker. 300 ms is about three times that worst case.
const CATCH_UP_LINE_DELAY_MS = 300;

let catchUp = null;
let storedListPending = false;
// The first open of a cached shell failed: no catch-up of it will take over the stored list.
let shellOpenFailed = false;
let catchUpLineTimer = null;

// The source of the content the page's first open painted: 'stored' for a copy, 'network' otherwise. page_load
// reports it as content_source; null until the page opens a session.
let firstOpenSource = null;

function openContentSource() {
  return firstOpenSource;
}

// The copy's bytes as the page measures them: the JSON text of the parsed first screen.
function jsonBytes(value) {
  return new TextEncoder().encode(JSON.stringify(value)).length;
}

// The tag row's right end holds one mark. The catch-up hint takes it while the hint shows; otherwise the not-current
// mark shows while the messages are a copy (`data-freshness="not-current"`). Both writers below repaint the slot, so
// the two never show together.
function paintMarkSlot() {
  const mark = document.getElementById('freshness-mark');
  const hintShown = !document.getElementById('catch-up-line').classList.contains('hidden');
  const notCurrent = mark.getAttribute('data-freshness') === 'not-current';
  mark.classList.toggle('hidden', hintShown || !notCurrent);
}

// The mark is one element of the chat column: `data-freshness="not-current"` while the content is a copy.
function setNotCurrent(on) {
  const mark = document.getElementById('freshness-mark');
  if (on) mark.setAttribute('data-freshness', 'not-current');
  else mark.removeAttribute('data-freshness');
  paintMarkSlot();
}

// The completion marker: #messages carries data-catch-up="done" once its open's catch-up has ended and none while one
// runs. The kit's first-screen judge reads it as the completion signal when the hint never shows.
function setCatchUpMarker(done) {
  const container = document.getElementById('messages');
  if (done) container.setAttribute('data-catch-up', 'done');
  else container.removeAttribute('data-catch-up');
}

// The catch-up hint sits at the tag row's right end while the shown list is incomplete. It is not in the message list,
// so showing or leaving it does not move the list's height or scroll place.
function setCatchUpLine(on) {
  document.getElementById('catch-up-line').classList.toggle('hidden', !on);
  paintMarkSlot();
}

// A rejected first-screen request while offline: the switch's placeholder names the missing copy.
function showNoLocalCopy() {
  const row = document.getElementById('switch-placeholder');
  if (row) row.textContent = NO_LOCAL_COPY_LABEL;
}

function listStillPending(sessionId) {
  return catchUp !== null && catchUp.sessionId === sessionId && catchUp.listPending;
}

// Whether an open's catch-up has not ended: its socket replay and its list refresh still ride the link.
function catchUpPending() {
  return catchUp !== null;
}
registerStatusPollHold(catchUpPending);

// The catch-up hint shows only when its catch-up is still running after CATCH_UP_LINE_DELAY_MS. The timer belongs to
// the open that starts it: the open's end, its drop or its refetch failure clears it.
function scheduleCatchUpLine(open) {
  clearCatchUpLineTimer();
  catchUpLineTimer = setTimeout(() => {
    catchUpLineTimer = null;
    if (catchUp === open && open.socketPending) setCatchUpLine(true);
  }, CATCH_UP_LINE_DELAY_MS);
}

function clearCatchUpLineTimer() {
  if (catchUpLineTimer !== null) clearTimeout(catchUpLineTimer);
  catchUpLineTimer = null;
}

// The mount pins the reader at the bottom before the first screen's sentinel and rows are in the list, so a reader the
// engine keeps pinned is pinned again here, after the whole first screen. Showing the catch-up hint does not scroll
// the list, so this pin is the open's only scroll at its start.
function pinOpenToBottom() {
  const engine = Chat.activeTurnEngineFor(document.getElementById('messages'));
  if (engine && engine.pinnedIntent) scrollToBottom();
}

// Starts the catch-up of an open. A copy's open also starts the sidebar list refresh. A restart passes
// the list state it inherits and starts no second refresh, since the first one still runs.
function beginCatchUp({sessionId, storedPosition, copyBytes, listPending, readDot, userStarted}) {
  if (firstOpenSource === null) firstOpenSource = copyBytes !== null ? 'stored' : 'network';
  const refreshList = storedListPending || (copyBytes !== null && listPending);
  listPending = listPending || storedListPending;
  storedListPending = false;
  catchUp = {
    sessionId,
    storedPosition,
    copyBytes,
    replayBytes: 0,
    socketPending: true,
    listPending,
    refetchRequested: false,
    replayEnded: false,
    refetchFailed: false,
    readDot,
    userStarted: !!userStarted,
  };
  setNotCurrent(copyBytes !== null || listPending);
  setCatchUpMarker(false);
  scheduleCatchUpLine(catchUp);
  pinOpenToBottom();
  beginFrameHold();
  if (refreshList) requestListRefresh(sessionId, 0);
}

// A sidebar list answer came from a copy: its rows carry the mark until a list refresh succeeds.
function noteStoredList() {
  if (catchUp === null) {
    const requestedSession = new URLSearchParams(location.search).get('session');
    if (SESSION_ID === null && requestedSession && !shellOpenFailed) {
      // The shell has not opened this session yet; keep its stored-list refresh with that open's catch-up.
      storedListPending = true;
      setNotCurrent(true);
      return;
    }
    catchUp = {
      sessionId: SESSION_ID,
      storedPosition: null,
      copyBytes: null,
      replayBytes: 0,
      socketPending: false,
      listPending: false,
      refetchRequested: false,
      replayEnded: false,
      refetchFailed: false,
      readDot: null,
      userStarted: false,
    };
  }
  setNotCurrent(true);
  if (!catchUp.listPending) {
    catchUp.listPending = true;
    requestListRefresh(catchUp.sessionId, 0);
  }
}

// One network list refresh. A failure retries on a backoff for as long as the catch-up waits on it.
function requestListRefresh(sessionId, attempt) {
  refreshCurrentList().then(
      () => onListRefreshed(sessionId),
      (err) => {
        console.error('sidebar list refresh failed:', err);
        if (!listStillPending(sessionId)) return;
        const delay = Math.min(LIST_REFRESH_RETRY_BASE_MS * 2 ** attempt, LIST_REFRESH_RETRY_MAX_MS);
        setTimeout(() => {
          if (listStillPending(sessionId)) requestListRefresh(sessionId, attempt + 1);
        }, delay);
      });
}

function onListRefreshed(sessionId) {
  if (!listStillPending(sessionId)) return;
  catchUp.listPending = false;
  finishCatchUp(catchUp);
}

// The copy is set aside: session-view.js fetches the first screen (it owns the first-screen render). The open asks
// once; every later trigger of the same open finds the request already sent.
function requestFirstScreenRefetch(open) {
  if (open.refetchRequested) return;
  open.refetchRequested = true;
  document.dispatchEvent(new CustomEvent('charliebot:first-screen-refetch', {detail: {open}}));
}

// The shown list is complete: the replay has ended and no refetch is pending. The held frames render in one run,
// and the catch-up hint leaves the tag row in the same step. The reader's place is read before the frames insert, so
// a reader at the bottom is moved to the bottom once, after the insert. The marker is set after the held frames
// render, so it never names a list that still lacks a replayed event.
function shownListComplete(open) {
  open.socketPending = false;
  const wasAtBottom = shouldAutoScroll(document.getElementById('messages'));
  clearCatchUpLineTimer();
  setCatchUpLine(false);
  endFrameHold();
  setCatchUpMarker(true);
  if (wasAtBottom) scrollToBottom();
  finishCatchUp(open);
}

// The socket's replay has ended. event_total is the session's event count at that point.
function onSocketCatchupComplete(eventTotal) {
  const open = catchUp;
  if (open === null || !open.socketPending || open.sessionId !== SESSION_ID) return;
  open.replayEnded = true;
  // The refetch the open sent answers for the shown list, so this replay's end does not decide it, unless the
  // refetch was refused: then the copy stays shown and this replay's end decides it.
  if (open.refetchRequested && !open.refetchFailed) return;
  if (!open.refetchRequested && open.copyBytes !== null && open.storedPosition > eventTotal) {
    requestFirstScreenRefetch(open);
    return;
  }
  shownListComplete(open);
}

// One replayed frame of the socket, before its catch-up ends. A copy whose gap needs more bytes than its
// first screen is set aside for the first screen.
function onSocketReplayBytes(bytes) {
  const open = catchUp;
  if (open === null || !open.socketPending || open.copyBytes === null || open.sessionId !== SESSION_ID) return;
  open.replayBytes += bytes;
  if (open.replayBytes > open.copyBytes) requestFirstScreenRefetch(open);
}

// The first-screen refetch failed with an answer the page does not retry (session-view.js). The copy stays on
// screen with its mark. No answer is pending that the hint could wait for, so the hint leaves and the held frames
// render. The socket's replay still runs: its frames render as they arrive, and the open ends when that replay has
// ended, so the marker is never set ahead of a replayed event.
function refetchFailed(open) {
  if (catchUp !== open) return;
  open.refetchFailed = true;
  clearCatchUpLineTimer();
  setCatchUpLine(false);
  endFrameHold();
  if (open.replayEnded) shownListComplete(open);
}

// The view is torn down for a switch, a new session or the welcome view (session-view.js). The shown list of the
// open it leaves cannot complete on the view that replaces it, so its hint leaves and its held frames go unrendered.
// Its mark and list refresh run on as before, and the next open starts its own catch-up. A view with no open whose
// shown list is pending has no hint and no hold to drop.
function dropCatchUp() {
  if (catchUp === null || !catchUp.socketPending) return;
  clearCatchUpLineTimer();
  setCatchUpLine(false);
  dropFrameHold();
}

function finishCatchUp(open) {
  if (open.socketPending || open.listPending) return;
  catchUp = null;
  setNotCurrent(false);
  document.dispatchEvent(new CustomEvent('charliebot:page-current', {detail: {sessionId: open.sessionId}}));
  // The read reports the dot the row showed when the open landed, which the server checks against its own flag. A
  // catch-up the user did not start leaves the read to owed-read.js.
  if (open.readDot !== null) {
    if (open.userStarted) markSessionRead(open.sessionId, open.readDot);
    else {
      postLoadOpening(open.sessionId, open.readDot);
      oweDisplayedRead(open.sessionId, open.readDot);
    }
  }
}

// The socket's events reach the owner here: websocket.js dispatches them for the current socket only. A stored
// sidebar list (filters.js) raises the mark the same way.
document.addEventListener('charliebot:client-socket-replay', (event) => onSocketReplayBytes(event.detail.bytes));
document.addEventListener('charliebot:client-socket-catchup',
    (event) => onSocketCatchupComplete(event.detail.eventTotal));
document.addEventListener('charliebot:stored-list', () => noteStoredList());
// A failed open of the shell's session leaves no catch-up to refresh a stored sidebar list, so the list catches up on
// its own, whether its answer arrived before the failure or lands after it.
document.addEventListener('charliebot:session-open-failed', () => {
  if (SESSION_ID !== null) return;
  shellOpenFailed = true;
  if (!storedListPending) return;
  storedListPending = false;
  noteStoredList();
});
