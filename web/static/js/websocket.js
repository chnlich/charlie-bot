// ---------------------------------------------------------------------------
// WebSocket streaming
// ---------------------------------------------------------------------------
// Wire format: the server feeds raw chat events through MessageAggregator and
// broadcasts `message` and `stream` deltas in addition to non-aggregated
// events. A `message_update` delta replaces a committed message by its id, and a `message_move` delta moves it to the
// end of the list. A `message_pickup` delta gives a user message the time a run took it.
// Rendering is fully driven by deltas; raw assistant/user/
// scheduled_trigger events are not sent. Other raw events (master_done,
// task_delegated, …) flow but only for state side-effects (stopThinking,
// spinner, etc), which the handlers of websocket-handlers.js apply.
//
// One socket per tab: a session switch keeps the open socket and rides a
// `subscribe` frame — session_id, cursor, subscription — instead of closing
// and reconnecting. Only a network close reconnects, with a handshake for the
// current session. The server answers `subscribed` before replaying from the
// cursor and closes the replay with a `catchup_complete` that carries the
// session, the subscription number and the event total.
let ws = null;
// Whether the current socket has opened. Only an open socket's close is a disconnect the
// client-socket telemetry announces: a reconnect attempt that never opened belongs to the
// disconnect already announced.
let wsOpen = false;
let reconnectDelay = 1000;
let reconnectTimer = null;
// The connect attempts since the last successful open: the client-socket telemetry's
// reconnect_count, so an episode reports how many attempts its reconnect took.
let reconnectAttempts = 0;
// Set when the socket closed for a reason the page did not start. The next open takes it, because the frames sent
// during the outage are not replayed.
let networkLossPending = false;
// Set when the page may have missed a sidebar frame: a socket that had opened closed for a network reason, or the
// page had no session socket. The socket replays no task_tree_changed frame, so the next open resyncs the session
// list (websocket-handlers.js). The no-session view's own close sets nothing: the open that follows it is a page
// load, whose rows carry the server's snapshot.
let sessionListResyncPending = false;
// The quick retry: a visible page retries a closed socket at a short fixed delay instead of waiting out
// a backoff it cannot observe the link through. A reset blackout surfaces a socket's close only when the
// link returns. An idle page has no poll to prove the link returned, so this retry starts the recovery.
// From there, the browser's connection setup decides when the handshake leaves. A hidden page keeps the
// exponential backoff — becoming visible reconnects it at once.
const RECONNECT_QUICK_RETRY_MS = 250;
// A server that is down refuses each attempt at once, so the quick retry is capped. After these
// attempts, the exponential backoff owns the reconnect until a socket opens again.
const RECONNECT_QUICK_RETRY_LIMIT = 5;
let quickRetryTimer = null;
let quickRetriesLeft = RECONNECT_QUICK_RETRY_LIMIT;
// A close with code 1000 is a server stop, and a release's restart is ready a few seconds later. A visible page then
// retries at this fixed interval until a socket opens. The window bounds it: after this long without a connection the
// page falls back to the quick retry and the backoff, so a stalled switch or a rollback does not hold every visible
// tab at four attempts a second. The window's end is 0 when no 1000 close is waiting on a connection.
const RECONNECT_RESTART_RETRY_MS = 250;
const RECONNECT_RESTART_WINDOW_MS = 60000;
let restartWindowEnd = 0;
// Set when an open socket is lost. The next open then holds the page's background polls for its replay
// (page-timers.js). A first open, and an open after the page closed its own socket, hold nothing.
let catchupHoldDue = false;
// A visible page replaces a connect attempt that has not opened within this many milliseconds with a fresh one. The
// kernel retransmits a lost SYN on a backoff that can run past the link's return by seconds; a fresh attempt sends its
// first SYN at once. The timer belongs to the attempt in progress, and the attempt's open, close or teardown clears it.
const CONNECT_DEADLINE_MS = 4000;
let connectDeadlineTimer = null;
// Request ids identify the local optimistic sends whose server echoes are due.
const pendingUserRequestIds = new Set();
// The socket's own connect counter: it names a socket stale the moment a newer connect attempt
// replaces it. The page's subscription counter below is a different numbering.
let wsGeneration = 0;
// The page's subscription counter: each subscribe request takes the next number, and the
// handshake's own replay is subscription 0 of its socket.
let pageSubscription = 0;
// The subscribe request awaiting the server's `subscribed` frame: {session_id, cursor,
// subscription, from_session, generation}. It rides the open socket, or the socket still in its
// handshake sends it once open.
let pendingSubscribe = null;
// The session a started switch is waiting to subscribe to, set at the switch's click and cleared
// when the view takes a subscription or the subscribe fails. Non-null while a switch sits between
// its click and its subscription.
let switchWaitSession = null;
// The session and subscription the socket is bound to: the handshake session with subscription 0,
// then the session and number of the last accepted `subscribed` frame.
let boundSession = null;
let boundSubscription = 0;
// The subscription whose frames the session view accepts. It is null while the view belongs to no
// subscription: between a switch's click and its `subscribed` frame, and after a subscribe error.
let viewSubscription = null;
// The replay the socket is currently receiving: its subscription number, the bytes collected for
// it so far, and whether its `catchup_complete` has landed. A `subscribed` frame opens the next
// replay's bucket.
let replaySubscription = 0;
let replayBytes = 0;
let replayDone = false;

// The session frames an open's catch-up holds: while a hold is open, each frame of the displayed session (a sidebar
// frame excepted) waits in this queue, and endFrameHold renders the queue in one run. The catch-up owner
// (sidebar/last-state.js) opens and closes each hold; null means no hold.
let heldFrames = null;

// Event type -> {handler, advancesCursor, sidebar}. A package registers the handlers of
// its own event types when its script loads, and websocket-handlers.js
// registers core's. A handler runs for an event of this session after the
// event cursor advances. A handler registered with {advancesCursor: false}
// runs before that point, and its event leaves the cursor where it is. A
// handler registered with {sidebar: true} serves a sidebar frame: one the
// server broadcasts on the shared sidebar channel, naming its own session. It
// runs whatever subscription the view holds, so the list stays live across a
// switch's frame drop.
const wsMessageHandlers = new Map();

function registerWsMessageHandler(type, handler, options) {
  const advancesCursor = options?.advancesCursor;
  if (typeof type !== 'string' || !type || typeof handler !== 'function' || typeof advancesCursor !== 'boolean') {
    throw new Error('Invalid WebSocket message handler registration');
  }
  if (wsMessageHandlers.has(type)) throw new Error('Duplicate WebSocket message handler: ' + type);
  wsMessageHandlers.set(type, {handler, advancesCursor, sidebar: options?.sidebar === true});
}

// Handlers that run on every (re)connect of this session's socket, after it
// opens, so a package re-syncs state derived from the event stream.
const wsConnectHandlers = [];

function registerWsConnectHandler(handler) {
  if (typeof handler !== 'function') throw new Error('Invalid WebSocket connect handler registration');
  if (wsConnectHandlers.includes(handler)) throw new Error('Duplicate WebSocket connect handler');
  wsConnectHandlers.push(handler);
}

// The handler a refused subscribe calls. The session view registers it when it loads, after this file, so this file
// names no view function.
let subscribeRefusedHandler = null;

function registerSubscribeRefusedHandler(handler) {
  if (typeof handler !== 'function') throw new Error('Invalid subscribe refusal handler registration');
  if (subscribeRefusedHandler) throw new Error('Duplicate subscribe refusal handler registration');
  subscribeRefusedHandler = handler;
}

function isStaleSocket(socket, generation) {
  return socket !== ws || generation !== wsGeneration;
}

// Teardown paths detach all four handlers before close, so a closing socket
// cannot fire events into the socket that replaced it. The onerror leg keeps
// its handlers attached: its onclose drives reconnect backoff.
function detachSocketHandlers(socket) {
  socket.onopen = null;
  socket.onmessage = null;
  socket.onclose = null;
  socket.onerror = null;
}

// Whether a click on the displayed session may re-request its subscription: only after a refused
// subscribe, when the view holds no subscription and no switch is waiting for one. A switch in
// flight owns the wait, and re-subscribing now would render this session's frames under its
// placeholder.
function canRetrySessionSubscription() {
  return viewSubscription === null && switchWaitSession === null;
}

// A switch drops the frames of the session it leaves from its click. The click wipes the message
// area and moves the displayed session, so a late stream or commit of the left session may not
// render into the target's view. The drop holds until the target's `subscribed` frame binds.
function holdSessionFrames(targetSessionId) {
  switchWaitSession = targetSessionId;
  viewSubscription = null;
}

// Bind the view to a session and subscription, and open the replay bucket that subscription's
// catch-up fills.
function bindSubscription(sessionId, subscription) {
  boundSession = sessionId;
  boundSubscription = subscription;
  viewSubscription = subscription;
  replaySubscription = subscription;
  replayBytes = 0;
  replayDone = false;
}

// A failed switch's wait ends with the view back on the session it started from: the socket's
// standing subscription serves it again. When no open socket holds that subscription — one closed
// during the switch window — its pending reconnect handshakes for the displayed session. That
// handshake binds subscription 0 once the wait is released.
function resumeViewSubscription() {
  switchWaitSession = null;
  if (boundSession === SESSION_ID && ws && wsOpen) {
    viewSubscription = boundSubscription;
  }
}

// Request the target session's subscription from the bootstrap's event position. `report` carries
// the switch context the failure notice reports. A subscribe outside a switch (a new task node's
// path reports none) passes null and its failure leaves the notice without a switch record.
function requestSessionSubscription(sessionId, cursor, report) {
  pageSubscription++;
  pendingSubscribe = {
    session_id: sessionId,
    cursor: cursor,
    subscription: pageSubscription,
    from_session: report ? report.from_session : null,
    generation: report ? report.generation : 0,
  };
  // The view leaves the subscription it held: the frames still arriving belong to the replay this request
  // supersedes, which can be megabytes when a stored copy was far behind. They drop until the `subscribed`
  // frame binds the new subscription, and the superseded replay's `catchup_complete` reports nothing.
  viewSubscription = null;
  replayDone = true;
  if (ws && wsOpen) sendPendingSubscribe();
  else if (!ws) connectWS();
  // Otherwise the socket still in its handshake sends it once open. A page the offline shell served
  // opens its socket here: its boot ran with no session to name, so nothing connected one before the
  // open path queued this subscribe.
}

function sendPendingSubscribe() {
  const request = pendingSubscribe;
  ws.send(JSON.stringify({
    type: 'subscribe',
    session_id: request.session_id,
    cursor: request.cursor,
    subscription: request.subscription,
  }));
}

// Teardown paths cancel the reconnect timers so a pending one cannot fire connectWS into a
// state that no longer wants a socket.
function cancelReconnect() {
  if (reconnectTimer) { clearTimeout(reconnectTimer); reconnectTimer = null; }
  if (quickRetryTimer) { clearTimeout(quickRetryTimer); quickRetryTimer = null; }
}

function clearConnectDeadline() {
  if (connectDeadlineTimer) { clearTimeout(connectDeadlineTimer); connectDeadlineTimer = null; }
}

// Close the page's socket and keep it closed. The no-session view calls this: with no session
// displayed there is nothing to render, so an archived session's live output would spend the link
// for nothing. The close is the page's own — it announces nothing and schedules no reconnect — and
// the next session's open loads the page, whose first socket carries the server's snapshot.
function closeSessionSocket() {
  cancelReconnect();
  clearConnectDeadline();
  catchupHoldDue = false;
  endCatchupHold();
  wsGeneration++;
  const socket = ws;
  ws = null;
  wsOpen = false;
  pendingSubscribe = null;
  switchWaitSession = null;
  viewSubscription = null;
  boundSession = null;
  boundSubscription = 0;
  // Each session numbers its drafts from zero, so the accumulated draft belongs to the page only
  // until it leaves this session.
  if (typeof resetStreamDraft === 'function') resetStreamDraft();
  if (!socket) return;
  detachSocketHandlers(socket);
  try { socket.close(); } catch {}
}

// A successful request of any kind proves the link returned. A socket waiting
// out its reconnect backoff reconnects now instead, and its backoff resets.
// After a blackout, the page's first answered request restores the socket
// without waiting the delay out. A switch window holds its own timer only by
// chance. A poke during one reconnects for the session being left, and the
// switch's subscribe takes that socket over once its bootstrap completes.
function noteRequestSuccess() {
  if (!reconnectTimer) return;
  cancelReconnect();
  reconnectDelay = 1000;
  connectWS();
}

// A closed socket follows this retry, not the backoff. The exponential timer stays scheduled as the
// hidden page's path and as the backstop should the quick retry never run; whichever fires first
// cancels the other through connectWS.
function scheduleQuickRetry() {
  if (quickRetryTimer || document.visibilityState === 'hidden') return;
  if (Date.now() < restartWindowEnd) {
    quickRetryTimer = setTimeout(() => {
      quickRetryTimer = null;
      connectWS();
    }, RECONNECT_RESTART_RETRY_MS);
    return;
  }
  if (quickRetriesLeft <= 0) return;
  quickRetriesLeft--;
  quickRetryTimer = setTimeout(() => {
    quickRetryTimer = null;
    connectWS();
  }, RECONNECT_QUICK_RETRY_MS);
}

// Every fetch the page makes reports its success here, whatever endpoint issued
// it. The page always defines fetch; the capability check keeps the vm harness
// contexts that run this file without one loadable.
const pageFetch = globalThis.fetch;
if (typeof pageFetch === 'function') {
  globalThis.fetch = (...args) => pageFetch(...args).then((response) => {
    // The page's first answer after a socket closed is its return point when the page was hidden (client-events.js).
    if (response.ok) {
      document.dispatchEvent(new CustomEvent('charliebot:page-answer'));
      noteRequestSuccess();
    }
    return response;
  });
}

function connectWS() {
  if (!SESSION_ID) {
    // Without a session there is no socket, so no sidebar frame reaches the page. The list the welcome
    // view shows misses every row change until the first session opens. That open resyncs it.
    sessionListResyncPending = true;
    return;
  }
  cancelReconnect();
  // A socket that had opened can die without a close event (a phone backgrounding does this), and it
  // took the frames it received with it. The socket this call opens resyncs the list too.
  if (wsOpen) {
    sessionListResyncPending = true;
    catchupHoldDue = true;
  }
  reconnectAttempts++;
  const targetSession = SESSION_ID;
  const handshakeCursor = eventCursor;
  const generation = ++wsGeneration;
  const wsUrl = wsUrlWithToken(
      `/ws/sessions/${SESSION_ID}?cursor=${encodeURIComponent(handshakeCursor)}` +
      `&protocol=${encodeURIComponent(WEB_PROTOCOL)}`);
  const socket = new WebSocket(wsUrl);
  // A catch-up's replay crosses as one gzip binary batch; text stays the wire form of every other
  // frame. A batch inflates asynchronously, so messages that arrive while one is pending queue
  // here and deliver in wire order once it has.
  socket.binaryType = 'arraybuffer';
  ws = socket;
  wsOpen = false;
  const pendingDeliveries = [];
  let deliveryInflight = false;
  const drainDeliveries = async () => {
    while (pendingDeliveries.length > 0) {
      const {raw, isStale} = pendingDeliveries.shift();
      if (isStaleSocket(socket, generation)) {
        pendingDeliveries.length = 0;
        return;
      }
      // A queued frame whose session or subscription the page has since left drops alone; the
      // items behind it can belong to the view it took.
      if (isStale && isStale()) continue;
      try {
        await deliverSocketMessage(raw, isStale);
      } catch (error) {
        console.error('WS message dispatch failed:', error);
      }
    }
    deliveryInflight = false;
  };
  // The attempt this one replaces is cancelled with its deadline. A hidden page sets no deadline for this attempt.
  clearConnectDeadline();
  if (document.visibilityState !== 'hidden') {
    connectDeadlineTimer = setTimeout(() => {
      connectDeadlineTimer = null;
      detachSocketHandlers(socket);
      try { socket.close(); } catch {}
      connectWS();
    }, CONNECT_DEADLINE_MS);
  }
  replayBytes = 0;
  replayDone = false;
  replaySubscription = 0;

  socket.onopen = () => {
    if (isStaleSocket(socket, generation)) {
      detachSocketHandlers(socket);
      try { socket.close(); } catch {}
      return;
    }
    clearConnectDeadline();
    console.log('WS connected');
    wsOpen = true;
    // A reconnect's replay owns the link until its bytes have crossed. A pending subscribe is a session switch,
    // which holds nothing.
    if (catchupHoldDue && !pendingSubscribe) holdForCatchup();
    catchupHoldDue = false;
    reconnectDelay = 1000;
    quickRetriesLeft = RECONNECT_QUICK_RETRY_LIMIT;
    restartWindowEnd = 0;
    document.dispatchEvent(new CustomEvent('charliebot:client-socket-open', {detail: {attempts: reconnectAttempts}}));
    reconnectAttempts = 0;
    // A snapshot: the connect handlers read the same value whether this one or
    // websocket-handlers.js's runs first, and only that one clears the flag.
    const afterNetworkLoss = networkLossPending;
    wsConnectHandlers.forEach((handler) => handler({afterNetworkLoss}));
    if (pendingSubscribe &&
        (pendingSubscribe.session_id !== targetSession || pendingSubscribe.cursor !== handshakeCursor)) {
      // The reconnect handshook for the session the switch left, or for this session from a position
      // the pending subscribe has moved past: the subscribe takes this socket over.
      sendPendingSubscribe();
      return;
    }
    if (pendingSubscribe) {
      // The handshake replays the pending subscribe's own session from the subscribe's own cursor,
      // so the request is already covered.
      pendingSubscribe = null;
      switchWaitSession = null;
    }
    if (targetSession === SESSION_ID && switchWaitSession === null) {
      bindSubscription(targetSession, 0);
    }
  };

  socket.onmessage = (event) => {
    if (isStaleSocket(socket, generation)) return;
    const raw = event.data;
    // A text frame with nothing inflight dispatches synchronously, as it always has; only a frame
    // behind a pending batch waits for the drain.
    if (!deliveryInflight && typeof raw === 'string') {
      deliverSocketMessage(raw)
          .catch((error) => console.error('WS message dispatch failed:', error));
      return;
    }
    // The session and subscription the page was on when the message arrived: a batch that outlives them while it
    // inflates belongs to a view the page has left.
    const sessionId = SESSION_ID;
    const subscription = pageSubscription;
    const isStale = () => isStaleSocket(socket, generation) ||
        SESSION_ID !== sessionId || pageSubscription !== subscription;
    pendingDeliveries.push({raw, isStale});
    if (!deliveryInflight) {
      deliveryInflight = true;
      drainDeliveries();
    }
  };

  socket.onclose = (event) => {
    if (isStaleSocket(socket, generation)) return;
    clearConnectDeadline();
    endCatchupHold();
    if (wsOpen) {
      catchupHoldDue = true;
      document.dispatchEvent(new CustomEvent('charliebot:client-socket-close', {
        detail: {code: event ? event.code : null},
      }));
    }
    wsOpen = false;
    // 4409: the server's web protocol moved past this page's, so the tab runs JavaScript the server no longer
    // answers. One automatic recovery is allowed per tab; a still-refused page shows its update notice instead of
    // reconnecting with the old code.
    if (event && event.code === 4409) {
      console.log('WS closed: this page speaks an older web protocol');
      handleProtocolClose();
      return;
    }
    if (event && event.code === 1000 && Date.now() >= restartWindowEnd) {
      restartWindowEnd = Date.now() + RECONNECT_RESTART_WINDOW_MS;
    }
    console.log('WS closed, reconnecting in', reconnectDelay, 'ms');
    networkLossPending = true;
    sessionListResyncPending = true;
    reconnectTimer = setTimeout(connectWS, reconnectDelay);
    reconnectDelay = Math.min(reconnectDelay * 2, 30000);
    scheduleQuickRetry();
  };

  socket.onerror = () => { if (!isStaleSocket(socket, generation)) socket.close(); };
}

// UTF-8 sizing for the replay byte counts, shared by every socket's deliveries. Built on first
// frame: a vm context that loads this file without the platform global stays loadable.
let socketFrameEncoder = null;

// One socket message, delivered in wire order: a text frame dispatches its JSON at once, and a
// binary frame is one catch-up's gzip batch, whose members dispatch as the frames they replace.
// `isStale` answers whether the socket or the view the batch arrived for is gone.
async function deliverSocketMessage(raw, isStale) {
  if (typeof raw === 'string') {
    let data;
    try { data = JSON.parse(raw); } catch { return; }
    dispatchSocketFrame(data, raw);
    return;
  }
  // A binary frame is a catch-up batch: its bytes have all crossed the link, so the polls may run
  // even before the batch has finished inflating.
  endCatchupHold();
  const members = await inflateCatchupBatch(raw);
  if (isStale()) return;
  if (members === null) {
    replaceSocketAfterBadBatch();
    return;
  }
  for (const frame of members) {
    // A member's own handler can move the page on, so the check precedes every dispatch.
    if (isStale()) return;
    // One member's handler failure drops that member alone, as a bad text frame always did.
    try {
      dispatchSocketFrame(frame, JSON.stringify(frame));
    } catch (error) {
      console.error('WS catch-up member dispatch failed:', error);
    }
  }
}

// The JSON members of one catch-up batch: the gzip body's array of the replay's frames and its
// closing `catchup_complete`. Null for a batch that does not inflate or parse.
async function inflateCatchupBatch(buffer) {
  try {
    const stream = new Blob([buffer]).stream().pipeThrough(new DecompressionStream('gzip'));
    const frames = JSON.parse(await new Response(stream).text());
    if (!Array.isArray(frames)) throw new Error('the batch is not an array');
    return frames;
  } catch (error) {
    console.error('WS catch-up batch failed to inflate:', error);
    return null;
  }
}

// The server counts a lost batch as delivered, and a later frame would move the event cursor past the gap. The socket
// is replaced through the ordinary close path before any later frame dispatches, so the next handshake replays from
// the unmoved cursor. No quick retry: a batch that fails again must not reconnect in a tight loop.
function replaceSocketAfterBadBatch() {
  const socket = ws;
  const onclose = socket.onclose;
  detachSocketHandlers(socket);
  try { socket.close(); } catch {}
  quickRetriesLeft = 0;
  onclose({code: null});
  wsGeneration++;
}

// One decoded socket frame, `rawText` its JSON text as it crossed the wire (a batch member's own
// serialization): the control frames route by type, and every other frame counts toward the open
// replay's byte total until its `catchup_complete`.
function dispatchSocketFrame(data, rawText) {
  const type = data && data.type;
  if (type === 'subscribed') {
    handleSubscribed(data);
    return;
  }
  if (type === 'error' && pendingSubscribe && data.subscription === pendingSubscribe.subscription) {
    // The subscribe request failed: the server kept its previous subscription, and the view
    // keeps dropping session frames until a retry or a reconnect binds one again.
    const request = pendingSubscribe;
    pendingSubscribe = null;
    switchWaitSession = null;
    subscribeRefusedHandler(request);
    return;
  }
  if (type === 'catchup_complete') {
    handleCatchupComplete(data);
    return;
  }
  // A replay's frames are counted into the subscription's byte total until its `catchup_complete`.
  const frameBytes = (socketFrameEncoder ??= new TextEncoder()).encode(rawText).length;
  if (!replayDone) {
    replayBytes += frameBytes;
  }
  // The view accepts only frames of the subscription it took. A switch drops every frame of the
  // session it left from its click until its `subscribed` frame binds the target. A socket whose
  // binding session is not the displayed one has nothing this view reads. The sidebar's frames name
  // their own session and keep flowing. The list they paint therefore stays live across the switch,
  // the way it does across the socket a network close leaves behind.
  const registered = wsMessageHandlers.get(type);
  if ((viewSubscription === null || boundSession !== SESSION_ID) && !(registered && registered.sidebar)) return;
  if (!replayDone) {
    document.dispatchEvent(new CustomEvent('charliebot:client-socket-replay', {detail: {bytes: frameBytes}}));
  }
  if (heldFrames !== null && !(registered && registered.sidebar)) {
    // The cursor moves as the frame queues, as it moves when the frame renders, so a reconnect during the hold
    // replays only the frames the queue has not taken.
    if (!(registered && !registered.advancesCursor)) _bumpEventCursor(data);
    heldFrames.push(data);
    return;
  }
  handleWSEvent(data);
}

// The server bound the socket to the requested session: bind the view to it and open the replay
// bucket the replay that follows fills. A `subscribed` frame for any other number belongs to a
// superseded request, whose replay the view drops with the rest of its frames.
function handleSubscribed(data) {
  if (!pendingSubscribe || data.subscription !== pendingSubscribe.subscription ||
      data.session_id !== pendingSubscribe.session_id) {
    return;
  }
  pendingSubscribe = null;
  switchWaitSession = null;
  bindSubscription(data.session_id, data.subscription);
}

// A replay's completion carries the session, the subscription number and the session's event
// total. Each subscription reports its own replay once; a frame for an already-counted or unknown
// subscription belongs to a superseded replay and reports nothing.
function handleCatchupComplete(data) {
  if (replayDone || data.subscription !== replaySubscription) return;
  replayDone = true;
  // The release update path compares the stored shell's release with the version the server last reported.
  noteServerAssetVersion(data.asset_version);
  document.dispatchEvent(new CustomEvent('charliebot:client-socket-catchup', {
    detail: {
      subscription: data.subscription,
      session_id: data.session_id,
      bytes: replayBytes,
      eventTotal: data.event_total,
      uptimeMs: data.uptime_ms,
    },
  }));
  // The protocol was accepted, so a protocol recovery loop is over. A server on another release leaves this page
  // working: the page diagnoses the mismatch and offers the update, and release-update.js warms the release's
  // shell for the next open.
  sessionStorage.removeItem(PROTOCOL_RECOVERY_KEY);
  if (data.asset_version !== STATIC_ASSET_VERSION) handleReleaseMismatch(data.asset_version);
}

// Opens a hold on the displayed session's frames. A hold that is already open restarts its queue: the frames an
// earlier replay queued belong to a position the new first screen has passed.
function beginFrameHold() {
  heldFrames = [];
}

// Closes the hold and renders its queue in arrival order, in one synchronous run, so the page paints once.
function endFrameHold() {
  const frames = heldFrames || [];
  heldFrames = null;
  frames.forEach((frame) => handleWSEvent(frame));
}

// Closes the hold and discards its queue: the view the frames were held for is gone.
function dropFrameHold() {
  heldFrames = null;
}

// ---------------------------------------------------------------------------
// Release and protocol recovery
// ---------------------------------------------------------------------------
// The release the server last reported to this page: a catch-up frame's asset_version, or a version check's peer
// that release-update.js notes off the version-mismatch event. The release update path compares the stored shell's
// release with it, so no path opens a page older than the version last received.
let reportedAssetVersion = null;

function noteServerAssetVersion(version) {
  if (typeof version === 'string' && version !== '') reportedAssetVersion = version;
}

function lastServerAssetVersion() {
  return reportedAssetVersion;
}

// A protocol refusal is fatal to this page's socket, so one automatic recovery reload is allowed per tab. The marker
// crosses that one navigation and clears only when a catch-up completes against the new protocol. A second refusal
// leaves the page in place with its connection notice. A compatible release mismatch is not fatal: it shows the
// ordinary update notice, and release-update.js warms the new shell for the next open off the version-mismatch
// event.
let protocolRecoveryWaiting = false;

function handleProtocolClose() {
  const detail = {cause: 'protocol_reload', page_version: STATIC_ASSET_VERSION, peer_version: null, script_path: null};
  if (sessionStorage.getItem(PROTOCOL_RECOVERY_KEY)) {
    showReleaseNotice('protocol', detail);
    return;
  }
  if (document.hidden) {
    protocolRecoveryWaiting = true;
    return;
  }
  sessionStorage.setItem(PROTOCOL_RECOVERY_KEY, STATIC_ASSET_VERSION);
  recordPageLoadCause(detail);
  reloadPastStoredShell();
}

document.addEventListener('visibilitychange', () => {
  if (document.hidden || !protocolRecoveryWaiting) return;
  protocolRecoveryWaiting = false;
  handleProtocolClose();
});

function handleReleaseMismatch(peerVersion) {
  const detail = {
    cause: 'stale_asset',
    page_version: STATIC_ASSET_VERSION,
    peer_version: peerVersion,
    script_path: null,
  };
  document.dispatchEvent(new CustomEvent('charliebot:version-mismatch', {detail}));
  showReleaseNotice('update', detail);
}

function _bumpEventCursor(ev) {
  // Track the highest event_index we've observed so reconnection asks the
  // server for events strictly after it. The index lives on the top level
  // for raw events and inside `message` for aggregator deltas.
  let idx = null;
  if (typeof ev.event_index === 'number') idx = ev.event_index;
  else if (ev.message && typeof ev.message.event_index === 'number') idx = ev.message.event_index;
  if (idx !== null) {
    eventCursor = Math.max(eventCursor, idx + 1);
  }
}

function handleWSEvent(ev) {
  const t = ev.type;

  if (t === 'ping') return;

  // The server folds a streamed draft's commit into the frame after it in the same event. The commit is the assistant
  // message the page streamed, so the page rebuilds its role and streamed-content flag, and hands it to the message
  // handler before the frame's own handler runs.
  if (ev.commit) {
    handleWSEvent({
      type: 'message',
      message: Object.assign({}, ev.commit, {role: 'assistant', content_streamed: true}),
    });
  }

  const registered = wsMessageHandlers.get(t);
  if (registered && !registered.advancesCursor) {
    registered.handler(ev);
    return;
  }

  _bumpEventCursor(ev);

  if (registered) registered.handler(ev);
}
