// Client timing telemetry covers every kind: a session switch, a message send, a socket disconnect
// episode and the socket's per-subscription catch-ups, a version mismatch, a page load, one tab-minute of background
// traffic, and a page lifecycle event (visibility change, freeze, resume, back/forward restore). Each kind goes to the
// server's client-event log as one fire-and-forget POST.
// Fire-and-forget by design: never awaited, failures logged, so the telemetry channel never delays a request the user
// waits on.
(function() {
  const CLIENT_EVENTS_URL = '/api/diag/client-events';

  // keepalive: a post made at page hide must reach the server after the page unloads.
  function postClientEvent(kind, fields) {
    fetch(CLIENT_EVENTS_URL, {
      method: 'POST',
      headers: JSON_HEADERS,
      body: JSON.stringify(Object.assign({kind, client_ts: new Date().toISOString()}, fields)),
      keepalive: true,
    }).catch((error) => console.warn('client-events: event POST failed:', kind, error));
  }

  // --- session switches ------------------------------------------------------
  // Core announces each switch phase as a page event; the record rides as-is
  // plus the bootstrap's Resource Timing. The started phase has no entry yet
  // (its response has not landed) and reports nulls, as does a cache-hit
  // switch whose bootstrap entry predates the phase lookup window.
  // The bootstrap entry must have started inside the switch's window, which opens at its
  // started phase: an earlier switch's fetch of the same session is not this switch's bootstrap.
  // Each switch record names its tab and the session the page is bound to when the phase lands.
  let switchWindowStart = 0;

  document.addEventListener('charliebot:session-switch-phase', (event) => {
    if (event.detail.phase === 'started') switchWindowStart = performance.now();
    postClientEvent('switch', Object.assign({}, event.detail, bootstrapResourceTiming(event.detail.to_session),
        {tab_id: pageTabId(), bound_session: SESSION_ID}));
  });

  function bootstrapResourceTiming(sessionId) {
    const suffix = '/api/sessions/' + sessionId + '/bootstrap';
    const entry = performance.getEntriesByType('resource')
      .filter((candidate) => candidate.name.endsWith(suffix) && candidate.startTime >= switchWindowStart)
      .pop();
    return {
      request_start: entry ? Math.round(entry.requestStart) : null,
      response_start: entry ? Math.round(entry.responseStart) : null,
      response_end: entry ? Math.round(entry.responseEnd) : null,
      transfer_size: entry ? Math.round(entry.transferSize) : null,
    };
  }

  // --- message sends ----------------------------------------------------------
  // The composer announces the click, every retry, the POST's outcome and the
  // socket echo of the same request id. One send posts when the echo lands on
  // a response that returned. A refused POST gets no echo, so its send posts
  // at once with the echo time null. A send whose POST succeeded but whose
  // echo never arrives posts nothing today, which reads the live echo p90 low:
  // its send posts at the cutoff, one TTL after the POST returned, with the
  // echo time null. A page that hides first posts its pending sends at the
  // hide — visibilitychange hidden is not a cutoff, because a hidden tab's
  // socket still delivers echoes.
  // A send record names its tab and the session the send bound at the click. Its POST start is the
  // start of the attempt whose response it reports: a retried send keeps its last attempt's start.
  const SEND_TIMING_TTL_MS = 120000;
  const sendTimings = new Map();

  document.addEventListener('charliebot:client-send-click', (event) => {
    const now = Date.now();
    for (const [requestId, timing] of sendTimings) {
      // A send whose POST returned is owned by its cutoff timer, however late it returned.
      if (!timing.cutoff && now - timing.click > SEND_TIMING_TTL_MS) sendTimings.delete(requestId);
    }
    sendTimings.set(event.detail.request_id, {click: now, retries: 0, bound_session: event.detail.bound_session});
  });

  document.addEventListener('charliebot:client-send-post', (event) => {
    const timing = sendTimings.get(event.detail.request_id);
    if (timing) timing.post = Date.now();
  });

  document.addEventListener('charliebot:client-send-retry', (event) => {
    const timing = sendTimings.get(event.detail.request_id);
    if (timing) timing.retries++;
  });

  document.addEventListener('charliebot:client-send-response', (event) => {
    const timing = sendTimings.get(event.detail.request_id);
    if (!timing) return;
    timing.response = Date.now();
    if (event.detail.ok) {
      timing.cutoff = setTimeout(() => {
        if (sendTimings.get(event.detail.request_id) === timing) finishSend(event.detail.request_id, timing);
      }, SEND_TIMING_TTL_MS);
      if (timing.echo) finishSend(event.detail.request_id, timing);
    } else {
      finishSend(event.detail.request_id, timing);
    }
  });

  document.addEventListener('charliebot:client-send-echo', (event) => {
    const timing = sendTimings.get(event.detail.request_id);
    if (!timing) return;
    timing.echo = Date.now();
    if (timing.response) finishSend(event.detail.request_id, timing);
  });

  function finishSend(requestId, timing) {
    if (timing.cutoff) clearTimeout(timing.cutoff);
    postClientEvent('send', {
      request_id: requestId,
      tab_id: pageTabId(),
      bound_session: timing.bound_session,
      // Null only for a send whose POST start the page never announced.
      click_to_post_start_ms: timing.post === undefined ? null : timing.post - timing.click,
      click_to_response_ms: timing.response - timing.click,
      click_to_echo_ms: timing.echo ? timing.echo - timing.click : null,
      retries: timing.retries,
    });
    sendTimings.delete(requestId);
  }

  window.addEventListener('pagehide', () => {
    for (const [requestId, timing] of sendTimings) {
      if (timing.response) finishSend(requestId, timing);
    }
  });

  // --- socket disconnect episodes ---------------------------------------------
  // websocket.js announces the close (always a network close now: a switch keeps
  // the socket and rides a subscribe frame instead of closing it), the successful
  // reopen (with the reconnect attempt count) and each replay's completion (with
  // the subscription number, the session it served and the replay's bytes).
  // Each replay completion posts its own record at once, so a page whose sockets
  // stay open reports every subscription's catch-up. The reconnect episode also
  // posts as one record at its replay's catchup_complete — the disconnect, the
  // reconnect wait and the replay it took; an episode still open at the next
  // close posts with what it gathered, so a page that never reaches
  // catchup_complete still reports its disconnect.
  // The page's visibility, as its return point reads it. A return is a hidden-to-visible change, so the last visible
  // moment is the last such change (or the page's start, when it started visible), in the device clock and in the
  // navigation's milliseconds for the page-load record.
  let lastVisibleMs = Date.now();
  let lastVisibleLoadMs = 0;
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) {
      if (socketEpisode) socketEpisode.visible_throughout = false;
      return;
    }
    lastVisibleMs = Date.now();
    lastVisibleLoadMs = performance.now();
  });

  let socketEpisode = null;

  document.addEventListener('charliebot:client-socket-close', (event) => {
    if (socketEpisode) postSocket(socketEpisode);
    socketEpisode = {
      close_at: new Date().toISOString(),
      close_code: event.detail.code == null ? null : event.detail.code,
      // The session the page was bound to when the connection dropped.
      bound_session: SESSION_ID,
      visible_throughout: !document.hidden,
      // The page's first answer after the close: a successful request, or the socket's own open.
      first_answer_ms: null,
      reconnect_at: null,
      reconnect_count: null,
      catchup_at: null,
      catchup_bytes: null,
      return_at: null,
    };
  });

  document.addEventListener('charliebot:client-socket-open', (event) => {
    if (!socketEpisode) return;
    socketEpisode.reconnect_at = new Date().toISOString();
    socketEpisode.reconnect_count = event.detail.attempts;
    if (socketEpisode.first_answer_ms === null) socketEpisode.first_answer_ms = Date.now();
  });

  document.addEventListener('charliebot:page-answer', () => {
    if (socketEpisode && socketEpisode.first_answer_ms === null) socketEpisode.first_answer_ms = Date.now();
  });

  // The page is current once its catch-up ends and any stored copy's mark has cleared (sidebar/last-state.js).
  document.addEventListener('charliebot:page-current', () => markCatchup());

  document.addEventListener('charliebot:client-socket-catchup', (event) => {
    const detail = event.detail;
    const receivedMs = Date.now();
    postClientEvent('socket', {
      tab_id: pageTabId(),
      bound_session: SESSION_ID,
      disconnect_at: null,
      close_code: null,
      reconnect_at: null,
      reconnect_count: null,
      return_at: null,
      subscription: detail.subscription,
      session_id: detail.session_id,
      catchup_at: new Date(receivedMs).toISOString(),
      catchup_bytes: detail.bytes,
    });
    if (!socketEpisode || socketEpisode.reconnect_at === null || detail.subscription !== 0) return;
    const returnMs = returnPointMs(socketEpisode, detail.uptimeMs, receivedMs);
    socketEpisode.catchup_at = new Date(receivedMs).toISOString();
    socketEpisode.catchup_bytes = detail.bytes;
    socketEpisode.return_at = returnMs === null ? null : new Date(returnMs).toISOString();
    postSocket(socketEpisode);
    socketEpisode = null;
  });

  // The device time the page came back, for the wait from return to caught up. A page still hidden when its replay
  // completes returns at no point: its wait is zero. A watched restart (a 1000 close the page saw from visible) returns
  // when the server became ready, which the catch-up's uptime places on this clock. Any other return is the later of the
  // page's last visible moment and its first answer after the close.
  function returnPointMs(episode, uptimeMs, receivedMs) {
    if (document.hidden) return null;
    if (episode.visible_throughout && episode.close_code === 1000) return receivedMs - uptimeMs;
    return Math.max(lastVisibleMs, episode.first_answer_ms);
  }

  function postSocket(episode) {
    postClientEvent('socket', {
      tab_id: pageTabId(),
      bound_session: episode.bound_session,
      disconnect_at: episode.close_at,
      close_code: episode.close_code,
      reconnect_at: episode.reconnect_at,
      reconnect_count: episode.reconnect_count,
      catchup_at: episode.catchup_at,
      catchup_bytes: episode.catchup_bytes,
      return_at: episode.return_at,
    });
  }

  // --- version mismatches --------------------------------------------------------
  // A version mismatch that no longer navigates still reaches the log. One exact mismatch reports once per page
  // load: a reconnect can name the same compatible release again, and the repetition is no new source fact.
  const mismatchReports = new Set();

  document.addEventListener('charliebot:version-mismatch', (event) => {
    const detail = event.detail;
    const report = {
      tab_id: pageTabId(),
      cause: detail.cause,
      page_version: detail.page_version,
      peer_version: detail.peer_version,
      script_path: detail.script_path,
    };
    const key = JSON.stringify(report);
    if (mismatchReports.has(key)) return;
    mismatchReports.add(key);
    postClientEvent('version_mismatch', report);
  });

  // --- page lifecycle -------------------------------------------------------------
  // Each visibility change, Page Lifecycle freeze and resume, and back/forward cache restore (a pageshow with
  // persisted set) posts one record naming the tab, the session the page is bound to and the page's build. A page
  // sends at most one record per lifecycle event in each LIFECYCLE_MIN_GAP_MS: a repeat inside the gap is dropped,
  // and the next event of that kind after the gap posts. Each event keeps its own gap, so a visible change is never
  // held back by a hidden one.
  const LIFECYCLE_MIN_GAP_MS = 10000;
  const lifecycleSentAt = new Map();

  function postLifecycle(event) {
    const now = Date.now();
    const last = lifecycleSentAt.get(event);
    if (last !== undefined && now - last < LIFECYCLE_MIN_GAP_MS) return;
    lifecycleSentAt.set(event, now);
    postClientEvent('page_lifecycle', {
      event,
      tab_id: pageTabId(),
      bound_session: SESSION_ID,
      page_version: PAGE_ASSET_VERSION,
    });
  }

  document.addEventListener('visibilitychange', () => postLifecycle(document.hidden ? 'hidden' : 'visible'));
  document.addEventListener('freeze', () => postLifecycle('freeze'));
  document.addEventListener('resume', () => postLifecycle('resume'));
  window.addEventListener('pageshow', (event) => {
    if (event.persisted) postLifecycle('bfcache_restore');
  });

  // --- page loads --------------------------------------------------------------
  // The page reports its own Navigation Timing once, after the load event and the
  // first catch-up. The report carries the document's responseEnd, the DOMContentLoaded
  // mark and the transfer size. It also carries the cause a navigating path stored
  // in the tab state, the open case, the newest message's time and the
  // catch-up's time (both ms from navigation start), and the page's render-blocking
  // files from another origin beside the same-origin timings of the same load.
  // The build the loaded page holds is loaded_version. page_version is the build the
  // navigating path left, so a reload can differ from it. since_navigation_ms is the
  // ms from navigation start when the report is made.
  // The longest the report waits past the load event for the first catch-up.
  const PAGE_LOAD_CATCHUP_WAIT_MS = 60000;
  // The most rows each of the report's two resource lists carries; the server's model allows this many.
  const PAGE_LOAD_ROWS_MAX = 16;

  let pageLoaded = false;
  let pageLoadReported = false;
  let catchupMs = null;
  // The page's return point in navigation milliseconds: the last time it became visible, or null when its catch-up
  // completed while it was hidden (its wait is zero).
  let returnMs = null;
  let newestMessageMs = null;
  // The page's markup-named blocking URLs, read now: the markup is parsed by the time this script runs.
  const blockingUrls = new Set(renderBlockingUrls());
  // The last Resource Timing entry of each blocking URL, kept as the entries arrive: the traffic flush clears
  // the browser's buffer every minute, and a load can finish after the first flush.
  const blockingEntries = new Map();
  watchNewestMessage();

  window.addEventListener('load', () => {
    pageLoaded = true;
    reportIfReady();
    setTimeout(reportPageLoad, PAGE_LOAD_CATCHUP_WAIT_MS);
  });

  // The report waits for the load event and the first catch-up of the page's socket, or for the wait past
  // the load to pass, whichever comes first. A catch-up that never comes reports as null.
  function reportIfReady() {
    if (pageLoaded && catchupMs !== null) reportPageLoad();
  }

  function markCatchup() {
    if (catchupMs === null) {
      catchupMs = performance.now();
      returnMs = document.hidden ? null : Math.round(lastVisibleLoadMs);
    }
    reportIfReady();
  }

  // The newest message of the page's session is the last message of the first screen the page renders, and its
  // element carries its id. The embedded bootstrap names it here; the offline shell's first screen arrives later, so
  // renderSessionView announces the messages it renders (charliebot:session-rendered). The time the element first
  // reaches the DOM is the newest message on screen.
  function watchNewestMessage() {
    const messages = SESSION_BOOTSTRAP === null ? [] : SESSION_BOOTSTRAP.messages;
    if (messages.length > 0) watchMessageElement(messages[messages.length - 1].id);
    document.addEventListener('charliebot:session-rendered', (event) => {
      const rendered = event.detail ? event.detail.messages : null;
      if (rendered && rendered.length > 0) watchMessageElement(rendered[rendered.length - 1].id);
    });
  }

  function watchMessageElement(id) {
    if (newestMessageMs !== null) return;
    const selector = '[data-message-id="' + CSS.escape(String(id)) + '"]';
    const record = () => {
      if (document.querySelector(selector) === null) return;
      if (newestMessageMs === null) newestMessageMs = performance.now();
      observer.disconnect();
    };
    const observer = new MutationObserver(record);
    observer.observe(document, {childList: true, subtree: true});
    record();
  }

  // The URLs the page's markup names as stylesheets and as scripts without async or defer. A script that a
  // page inserts at run time is async unless the page clears that, so it does not count.
  function renderBlockingUrls() {
    const urls = [];
    for (const element of document.querySelectorAll('link[rel~="stylesheet"], script[src]')) {
      if (element.tagName === 'SCRIPT' && (element.async || element.defer)) continue;
      urls.push(element.tagName === 'LINK' ? element.href : element.src);
    }
    return urls;
  }

  function roundOrNull(value) {
    return typeof value === 'number' ? Math.round(value) : null;
  }

  function renderBlockingRows() {
    return renderBlockingUrls()
      .filter((url) => new URL(url).origin !== location.origin)
      .slice(0, PAGE_LOAD_ROWS_MAX)
      .map((url) => {
        const entry = blockingEntries.get(url) || null;
        return {
          url,
          start_ms: entry ? roundOrNull(entry.startTime) : null,
          response_end_ms: entry ? roundOrNull(entry.responseEnd) : null,
          transfer_size: entry ? roundOrNull(entry.transferSize) : null,
          encoded_body_size: entry ? roundOrNull(entry.encodedBodySize) : null,
        };
      });
  }

  // The document first, then the same-origin render-blocking files. The readback takes the round trip from
  // each row's request-to-first-byte time and the throughput from the largest body.
  function sameOriginRows(navigation) {
    const rows = [{
      url: navigation.name,
      request_start_ms: roundOrNull(navigation.requestStart),
      response_start_ms: roundOrNull(navigation.responseStart),
      response_end_ms: roundOrNull(navigation.responseEnd),
      encoded_body_size: roundOrNull(navigation.encodedBodySize),
    }];
    for (const url of blockingUrls) {
      const entry = blockingEntries.get(url);
      if (new URL(url).origin !== location.origin || !entry) continue;
      rows.push({
        url,
        request_start_ms: roundOrNull(entry.requestStart),
        response_start_ms: roundOrNull(entry.responseStart),
        response_end_ms: roundOrNull(entry.responseEnd),
        encoded_body_size: roundOrNull(entry.encodedBodySize),
      });
    }
    return rows.slice(0, PAGE_LOAD_ROWS_MAX);
  }

  function reportPageLoad() {
    if (pageLoadReported) return;
    const navigation = performance.getEntriesByType('navigation')[0];
    if (!navigation) return;
    pageLoadReported = true;
    const loadCause = consumePageLoadCause();
    postClientEvent('page_load', {
      response_end_ms: Math.round(navigation.responseEnd),
      dom_content_loaded_ms: Math.round(navigation.domContentLoadedEventEnd),
      transfer_size: navigation.transferSize == null ? null : Math.round(navigation.transferSize),
      cause: loadCause.cause,
      navigation_type: ['navigate', 'reload', 'back_forward'].includes(navigation.type) ? navigation.type : null,
      was_discarded: typeof document.wasDiscarded === 'boolean' ? document.wasDiscarded : null,
      tab_id: pageTabId(),
      page_version: loadCause.page_version,
      loaded_version: PAGE_ASSET_VERSION,
      peer_version: loadCause.peer_version,
      script_path: loadCause.script_path,
      newest_message_ms: roundOrNull(newestMessageMs),
      current_ms: roundOrNull(catchupMs),
      return_ms: returnMs,
      since_navigation_ms: Math.round(performance.now()),
      open_case: OpenedSessions.openCase(),
      content_source: openContentSource(),
      offline_shell: offlineShellPresent(),
      render_blocking: renderBlockingRows(),
      same_origin: sameOriginRows(navigation),
    });
  }

  // --- background traffic -------------------------------------------------------
  // The page timer registry flushes one event per tab every minute. A hidden tab
  // does no periodic work, so its flush covers the minutes it stayed hidden. Each
  // event carries the Resource Timing entries since the last flush, grouped by
  // endpoint with the session ids folded out of the path. window_s carries the
  // seconds the event's window covered, so the readback divides received bytes by
  // tab-time whatever the tab's visibility did.
  const TRAFFIC_FLUSH_MS = 60000;
  const TRAFFIC_MAX_ENDPOINTS = 40;
  const UUID_PATH = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g;
  const trafficRows = new Map();
  let trafficWindowStart = Date.now();

  if (typeof PerformanceObserver === 'function') {
    new PerformanceObserver((list) => {
      for (const entry of list.getEntries()) {
        recordTrafficEntry(entry);
        if (blockingUrls.has(entry.name)) blockingEntries.set(entry.name, entry);
      }
    }).observe({type: 'resource', buffered: true});
  }

  function recordTrafficEntry(entry) {
    let endpoint;
    try {
      endpoint = new URL(entry.name, location.href).pathname.replace(UUID_PATH, '{id}');
    } catch (error) {
      console.warn('client-events: resource entry without a URL', error);
      return;
    }
    const row = trafficRows.get(endpoint) || {transfer_size: 0, count: 0};
    row.transfer_size += entry.transferSize || 0;
    row.count += 1;
    trafficRows.set(endpoint, row);
  }

  startPageTimer('diag-client-traffic', flushTraffic, TRAFFIC_FLUSH_MS);

  function flushTraffic() {
    const now = Date.now();
    const endpoints = Array.from(trafficRows, ([endpoint, row]) => Object.assign({endpoint}, row))
      .sort((a, b) => b.transfer_size - a.transfer_size)
      .slice(0, TRAFFIC_MAX_ENDPOINTS);
    postClientEvent('traffic', {
      window_s: Math.max(1, Math.round((now - trafficWindowStart) / 1000)),
      endpoints,
      visibility_state: document.visibilityState,
    });
    trafficRows.clear();
    trafficWindowStart = now;
    // The observer has counted every entry above, so the buffer can drop them. The browser's
    // resource timing buffer holds a fixed number of entries, 250 by default, and then drops new
    // ones. Those drops would blind the switch record's bootstrap lookup on a long-lived tab.
    performance.clearResourceTimings();
  }
})();
