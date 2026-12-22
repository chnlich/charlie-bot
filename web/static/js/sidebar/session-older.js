(function() {
  const Sidebar = globalThis.Sidebar;
  const {
    viewState
  } = Sidebar.sessionViewParts;
// ---------------------------------------------------------------------------
// Scroll-to-top pagination (loads older messages)
// ---------------------------------------------------------------------------
function ensureSentinel(container, state) {
  let sentinel = document.getElementById('load-more-sentinel');
  if (!sentinel) {
    sentinel = document.createElement('div');
    sentinel.id = 'load-more-sentinel';
    // The hint sits on the message list's slate-900, where slate-500 holds 3.75:1, under the 4.5:1 floor for
    // 12 px text. slate-400 holds about 7:1 and stays quieter than the messages above it.
    sentinel.className = 'flex justify-center py-3 text-xs text-slate-400';
    container.prepend(sentinel);
  }
  sentinel.setAttribute('data-state', state);
  // Only the retry icon names itself; the text states carry no extra accessible name or tooltip. The element outlives
  // the failed state, so a landed page clears the name the failed state gave it.
  if (state !== 'failed') {
    sentinel.removeAttribute('aria-label');
    sentinel.removeAttribute('title');
  }
  if (state === 'idle') {
    sentinel.innerHTML = 'Scroll up for older messages';
    sentinel.style.cursor = 'default';
    sentinel.onclick = null;
  } else if (state === 'loading') {
    sentinel.innerHTML = 'Loading older messages&hellip;';
    sentinel.style.cursor = 'default';
    sentinel.onclick = null;
  } else if (state === 'failed') {
    sentinel.innerHTML = cbIcon('retry', 14);
    sentinel.setAttribute('aria-label', 'Retry loading older messages');
    sentinel.title = 'Retry loading older messages';
    sentinel.style.cursor = 'pointer';
    sentinel.onclick = () => loadOlderIfNeeded(container);
  }
  return sentinel;
}

function initScrollPagination() {
  const container = document.getElementById('messages');
  if (!container) return;
  let debounceTimer = null;
  container.addEventListener('scroll', () => {
    if (viewState.suppressScrollLoad) {
      viewState.suppressScrollLoad = false;
      if (debounceTimer) clearTimeout(debounceTimer);
      return;
    }
    if (debounceTimer) clearTimeout(debounceTimer);
    debounceTimer = setTimeout(() => loadOlderIfNeeded(container), 150);
  });
}

// The fill rule. Load the next older page when all of these hold. Older history
// remains, no page is in flight, the list is visible (clientHeight > 0), and its
// content is no taller than its viewport plus 80px. Such a list cannot scroll,
// so no scroll event will ever ask for the page. The sizes tell it, not
// scrollTop: a freshly mounted engine has not written its bottom pin yet.
// The turn engine calls this after every projection, so the two flags are read
// before any layout size. Returns the load's promise, or null when the rule
// does not hold.
function fillIfShort(container, isContinuation) {
  if (!viewState.sessionHasMore || viewState.sessionLoadingMore) return null;
  const viewport = container.clientHeight;
  if (viewport === 0 || container.scrollHeight > viewport + 80) return null;
  return loadOlderIfNeeded(container, isContinuation);
}

Chat.registerProjectionCheck((container) => { fillIfShort(container, false); });
const OLDER_PAGE_IDLE_TIMEOUT_MS = 10000;
// An ordinary page asks for 40 events. A seek's page may ask for the whole gap
// it still must cover, capped at the events route's page size
// (session-api detail.rs EVENTS_PAGE_MAX_LIMIT): the "new since" seek sizes
// each request to the rows still missing, so a deep open lands in a request or
// two instead of a hundred 40-event pages. The cap matches the server's; a
// larger ask clamps there too.
const OLDER_PAGE_LIMIT = 40;
const OLDER_SEEK_PAGE_MAX = 16384;

// Read the response stream with a no-progress timeout. A fresh 10-second window starts after headers and after every
// non-empty chunk, so a slow body that keeps delivering bytes is allowed to finish.
async function readOlderPageJson(response, abortCtrl) {
  const reader = response.body.getReader();
  const chunks = [];
  let idleTimeout = setTimeout(() => abortCtrl.abort(), OLDER_PAGE_IDLE_TIMEOUT_MS);
  try {
    while (true) {
      const {done, value} = await reader.read();
      if (done) break;
      chunks.push(value);
      if (value.byteLength > 0) {
        clearTimeout(idleTimeout);
        idleTimeout = setTimeout(() => abortCtrl.abort(), OLDER_PAGE_IDLE_TIMEOUT_MS);
      }
    }
  } finally {
    clearTimeout(idleTimeout);
  }

  const byteLength = chunks.reduce((total, chunk) => total + chunk.byteLength, 0);
  const body = new Uint8Array(byteLength);
  let offset = 0;
  for (const chunk of chunks) {
    body.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return JSON.parse(new TextDecoder().decode(body));
}

// Clears the pending timer and the online listener. The backoff keeps its progress.
function stopOlderPageRetry() {
  if (viewState.olderPageRetryTimer !== null) clearTimeout(viewState.olderPageRetryTimer);
  viewState.olderPageRetryTimer = null;
  if (viewState.olderPageRetryOnline !== null) window.removeEventListener('online', viewState.olderPageRetryOnline);
  viewState.olderPageRetryOnline = null;
}

// A switch cancels the retry and starts the backoff over.
function cancelOlderPageRetry() {
  stopOlderPageRetry();
  viewState.olderPageRetryDelayMs = PAGE_REQUEST_RETRY_BASE_MS;
}

// The view that leaves stands its pagination down: no older page starts for it, and a page
// in flight drops when it lands.
function standDownOlderPages() {
  cancelOlderPageRetry();
  viewState.sessionHasMore = false;
  viewState.sessionLoadingMore = false;
}

function scheduleOlderPageRetry(container) {
  if (navigator.onLine === false) {
    viewState.olderPageRetryOnline = () => {
      stopOlderPageRetry();
      loadOlderIfNeeded(container);
    };
    window.addEventListener('online', viewState.olderPageRetryOnline);
    return;
  }
  const delayMs = viewState.olderPageRetryDelayMs;
  viewState.olderPageRetryDelayMs = Math.min(delayMs * 2, PAGE_REQUEST_RETRY_MAX_MS);
  // The timer runs the same viewport check as a scroll: a reader away from the top waits for the scroll to bring them.
  viewState.olderPageRetryTimer = setTimeout(() => {
    viewState.olderPageRetryTimer = null;
    loadOlderIfNeeded(container);
  }, delayMs);
}

// A seek loads older pages past the top guard until `isLoaded()` holds: a draft link's card in older history. It
// settles once. settle(true) runs when the target is loaded; settle(false) when the history ends or the list cannot
// load it. A seek of another session or view generation is dropped without settling.
function advanceOlderSeek(container, refused) {
  const seek = viewState.olderSeek;
  if (!seek) return;
  if (seek.sessionId !== SESSION_ID || seek.generation !== viewState.switchGeneration) {
    viewState.olderSeek = null;
    return;
  }
  const loaded = seek.isLoaded();
  if (!loaded && viewState.sessionHasMore && !refused) return;
  viewState.olderSeek = null;
  seek.settle(loaded);
}

// The seek this page still owes its target, or null. A seek of another session or view generation is no seek: the
// switch that replaced it dropped its page request, and the next advance clears the record.
function pendingOlderSeek() {
  const seek = viewState.olderSeek;
  if (!seek || seek.sessionId !== SESSION_ID || seek.generation !== viewState.switchGeneration) return null;
  return seek;
}

// The page size a pending seek asks for at `cursor`: its limitFor names the
// events (or transcript messages) still missing between the cursor and the
// target, clamped to one bounded page. Anything unusable falls back to the
// ordinary page — a bad ask must not stall the seek the way a bad cursor
// would.
function olderSeekLimit(seek, cursor) {
  const wanted = seek.limitFor(cursor);
  if (!Number.isFinite(wanted)) return OLDER_PAGE_LIMIT;
  return Math.min(Math.max(Math.floor(wanted), 1), OLDER_SEEK_PAGE_MAX);
}

function seekOlderUntil(container, isLoaded, settle, limitFor) {
  viewState.olderSeek = {
    sessionId: SESSION_ID, generation: viewState.switchGeneration, isLoaded, settle, limitFor
  };
  advanceOlderSeek(container, false);
  if (viewState.olderSeek) loadOlderIfNeeded(container, false);
}

// The turn engine's "new since your last visit" seek rides the same slot a
// draft link's seek uses: one older-page owner at a time, the same settle when
// the target loads or the history ends. The engine asks on every projection
// whose spec is still 'seek'; pending() answers the live seek so a draft
// link's seek and a projection never race — whichever holds the slot wins, and
// the loser re-arms on its next pass. A harness that loads this file without
// the turn engine registers nothing; the engine's seek check already answers
// for a missing module.
if (typeof Chat.registerOlderSeek === 'function') {
  Chat.registerOlderSeek({
    pending: () => pendingOlderSeek() !== null,
    seek: (container, isLoaded, settle, limitFor) => {
      if (pendingOlderSeek()) return;
      seekOlderUntil(container, isLoaded, settle, limitFor);
    },
  });
}

// `isContinuation` marks a call that continues a chain. Any other call (a user
// gesture, a click on the failed sentinel, a fresh fill) starts a burst and
// resets the trigger-zone counter.
async function loadOlderIfNeeded(container, isContinuation) {
  if (!isContinuation) viewState.triggerZoneFillCount = 0;
  const engine = Chat.activeTurnEngineFor(container);
  if (engine && engine.view === 'foryou' && Chat.ForYou.isWorker()) {
    advanceOlderSeek(container, true);
    return;
  }
  if (!viewState.sessionHasMore || viewState.sessionLoadingMore) return;
  // Trigger when within 80px of the top. A seek reads past the guard, since its card is in
  // history the reader has not reached.
  if (container.scrollTop > 80 && !pendingOlderSeek()) return;
  // An unusable cursor can never produce a page. Surface it: a silent return looks
  // the same as a sentinel that does nothing.
  if (!Number.isFinite(viewState.sessionOlderBeforeCursor)) {
    console.error('loadOlderMessages: unusable pagination cursor', viewState.sessionOlderBeforeCursor);
    ensureSentinel(container, 'failed');
    advanceOlderSeek(container, true);
    return;
  }

  // In-flight token: the landing paths below apply only while this session
  // and switch generation still own the view.
  const flight = {sessionId: SESSION_ID, generation: viewState.switchGeneration};
  stopOlderPageRetry();
  viewState.sessionLoadingMore = flight;
  ensureSentinel(container, 'loading');
  // A seek's page covers the gap its limitFor names; every other page is the ordinary 40.
  const seek = pendingOlderSeek();
  const limit = seek && typeof seek.limitFor === 'function'
    ? olderSeekLimit(seek, viewState.sessionOlderBeforeCursor)
    : OLDER_PAGE_LIMIT;
  const url = '/api/sessions/' + SESSION_ID + '/events?before=' + viewState.sessionOlderBeforeCursor + '&limit=' + limit;
  const abortCtrl = new AbortController();
  const timeout = setTimeout(() => abortCtrl.abort(), OLDER_PAGE_IDLE_TIMEOUT_MS);
  let pageLanded = false;
  let retryable = false;
  // A flight is stale once a switch supersedes it or its view stands down (teardown clears
  // sessionHasMore, and no flight starts without it).
  const stale = () => flight.generation !== viewState.switchGeneration || flight.sessionId !== SESSION_ID
    || !viewState.sessionHasMore;
  try {
    // The page's own timeout and the switch's view abort both cancel the flight.
    let res;
    try {
      res = await fetch(url, {signal: AbortSignal.any([abortCtrl.signal, viewRequestSignal()])});
    } catch (err) {
      // A network failure or the page's timeout: the same cursor retries.
      retryable = true;
      throw err;
    }
    clearTimeout(timeout);
    if (!res.ok) {
      retryable = res.status >= 500;
      throw new Error(res.status);
    }
    let data;
    try {
      data = await readOlderPageJson(res, abortCtrl);
    } catch (err) {
      // The connection dropping while the body reads is a network failure: the same cursor retries. A body that is not
      // JSON is the server's fault, so it stays a failure.
      retryable = !(err instanceof SyntaxError);
      throw err;
    }
    if (!Number.isFinite(data.next_before)) throw new Error('events page missing next_before');

    // A session switch superseded this flight: drop the page before any state
    // or DOM write (including the auto-continue chain below).
    if (stale()) return;

    viewState.sessionHasMore = !!data.has_more;
    // The marker's "+" floor reads the same flag: an older page that just
    // landed may hold rows the open's window could not see.
    if (engine && typeof engine.setHasMoreOlder === 'function') {
      engine.setHasMoreOlder(viewState.sessionHasMore);
    }

    const prevBeforeCursor = viewState.sessionOlderBeforeCursor;
    viewState.sessionOlderBeforeCursor = data.next_before;

    // If server says has_more but we made no progress, stop to avoid infinite loop
    if (viewState.sessionHasMore && viewState.sessionOlderBeforeCursor === prevBeforeCursor) {
      viewState.sessionHasMore = false;
    }

    const sentinel = document.getElementById('load-more-sentinel');

    if (engine) {
      // Incremental per-page ingestion: store prepend + boundary-span
      // derivation + height-estimate scroll adjustment, all engine-side. Keep
      // the pagination sentinel in place so its fixed top height cancels out
      // of the engine's scroll-anchor delta.
      const shift = engine.prependMessages(data.messages);
      if (!viewState.sessionHasMore && sentinel) {
        // Read the position before the removal: the browser clamps scrollTop to
        // the shorter list, so a reader at the bottom would otherwise lose the
        // removed height twice. The write keeps the rows above the reader in place.
        const scrollTopBeforeRemoval = container.scrollTop;
        const heightBeforeSentinelRemoval = container.scrollHeight;
        sentinel.remove();
        if (Chat.ForYou.isWorker()) engine.holdWorkerSentinel(null);
        const removedHeight = heightBeforeSentinelRemoval - container.scrollHeight;
        if (removedHeight) {
          engine.writeScrollTop(Math.max(0, scrollTopBeforeRemoval - removedHeight));
        }
      }
      // A page that merges entirely into the leading pending segment shifts
      // nothing. A viewport parked at scrollTop 0 then stays there, where no
      // scroll event can ever fire and pagination stalls. Lift by 1px so the
      // next wheel gesture always produces a scroll event.
      if (shift === 0 && viewState.sessionHasMore && container.scrollTop <= 0) {
        engine.writeScrollTop(1);
      }
    } else {
      // The legacy path builds at container top, so remove the sentinel while
      // inserting the detached message nodes.
      const prevHeight = container.scrollHeight;
      if (sentinel) sentinel.remove();

      // Build and prepend message elements that are not already present. Page
      // boundaries can re-emit a message whose aggregator id is already shown.
      const newMessages = data.messages.filter(msg => !isRenderedMessage(msg));
      const tempDiv = renderMessagesToDetachedContainer(newMessages, SESSION_ID);

      // Insert at top (sentinel was removed; recreate below if needed)
      while (tempDiv.lastChild) {
        container.prepend(tempDiv.lastChild);
      }

      applyTurnOutline(container);

      // Preserve scroll position — suppress the scroll event this dispatches
      viewState.suppressScrollLoad = true;
      container.scrollTop = container.scrollHeight - prevHeight;
      // Same 1px lift as the engine path: a page that only merged into the
      // leading segment restored scrollTop to <= 0, where no scroll event can
      // ever fire. Lift by 1px so the next wheel gesture keeps pagination alive.
      if (viewState.sessionHasMore && container.scrollTop <= 0) {
        container.scrollTop = 1;
      }
      setTimeout(() => { viewState.suppressScrollLoad = false; }, 0);
    }

    // Recreate sentinel if more pages remain
    if (viewState.sessionHasMore) {
      ensureSentinel(container, 'idle');
    } else if (!engine && sentinel) {
      sentinel.remove();
    }
    pageLanded = true;
    viewState.olderPageRetryDelayMs = PAGE_REQUEST_RETRY_BASE_MS;
  } catch (err) {
    clearTimeout(timeout);
    // Stale flight: the new session's view owns the sentinel — do not paint
    // this session's failure onto it.
    if (stale()) return;
    console.error('loadOlderMessages failed:', err);
    // Failure must NOT clear sessionHasMore — only a server has_more:false
    // or the no-progress guard may do that. Switch sentinel to failed state
    // so the user can retry the same cursor.
    if (viewState.sessionHasMore) {
      ensureSentinel(container, 'failed');
      if (retryable) scheduleOlderPageRetry(container);
    }
    // A failure that schedules no retry ends a draft link's seek. Without this, its guard keeps the top guard open
    // until some later page lands; the failed sentinel reports the failure.
    if (!retryable) viewState.olderSeek = null;
  } finally {
    if (viewState.sessionLoadingMore === flight) viewState.sessionLoadingMore = false;
  }

  // Auto-continue: only after a page actually lands. A failed page ends the
  // chain: the failed sentinel offers a retry by click, and the engine's next
  // projection of a short list asks the fill check again. Two cases:
  // - fill: the list is visible but too short to scroll, so no scroll event will
  //   ever fire; the fill check loads the next page. No count bounds this chain:
  //   each page moves the cursor strictly back, so it ends when the server
  //   reports has_more false or the cursor stops moving.
  // - trigger zone: the list scrolls but the viewport is still parked within
  //   80px of the top — e.g. pages that merged into the leading pending segment
  //   never moved the position; keep fetching until the position leaves the zone
  //   (at most 30 consecutive). A hidden list takes neither case.
  if (pageLanded) advanceOlderSeek(container, false);
  if (pageLanded && viewState.sessionHasMore) {
    // A seek still short of its target asks for the next page; the fill and trigger-zone checks do not apply to it.
    if (pendingOlderSeek()) {
      await loadOlderIfNeeded(container, true);
      return;
    }
    const fill = fillIfShort(container, true);
    if (fill) {
      await fill;
    } else if (container.clientHeight > 0 && container.scrollTop <= 80) {
      if (viewState.triggerZoneFillCount < 30) {
        viewState.triggerZoneFillCount++;
        await loadOlderIfNeeded(container, true);
      }
    }
  }
}

// The cost cell's tooltip when the cost is a sum, and its label when a native session's reading fell.
const USAGE_COST_TITLE = 'API list-price equivalent for this session\'s own turns; excludes delegated workers';
const USAGE_COST_ERROR_LABEL = 'cost error';
// The usage cell while the page is offline: the reading is not loaded, so the cell says so.
function paintUsageOffline() {
  document.getElementById('usage-indicator').classList.remove('hidden');
  document.getElementById('usage-bar').parentElement.classList.add('hidden');
  document.getElementById('usage-cost').classList.add('hidden');
  const text = document.getElementById('usage-text');
  text.classList.remove('hidden');
  text.innerHTML = offlinePanelMark();
}

function renderUsageFromData(usage) {
  if (pageIsOffline()) {
    paintUsageOffline();
    return;
  }
  const indicator = document.getElementById('usage-indicator');
  if (!usage) { if (indicator) indicator.classList.add('hidden'); return; }

  const contextTokens = usage.context_tokens;
  const contextFull = usage.context_full;
  const contextCompactAt = usage.context_compact_at;
  // The meter needs both numbers. A session whose backend reports only the window, or neither, keeps the text cell
  // and says "unknown" where the number is missing; the meter stays hidden rather than draw a guessed fill.
  const hasContext = contextTokens != null && contextFull != null;
  const costError = usage.total_cost_error || null;
  const showCost = usage.total_cost_usd != null || costError != null;

  // Every session shows its context cell, so a reader sees how full the context is or that the backend does not say.
  if (indicator) indicator.classList.remove('hidden');

  const bar = document.getElementById('usage-bar');
  const compactLine = document.getElementById('usage-compact-line');
  // The meter track is the bar's parent element, so hiding that parent hides
  // the track and its fill together.
  const meter = bar ? bar.parentElement : null;
  if (meter) meter.classList.toggle('hidden', !hasContext);
  if (bar) {
    if (hasContext) {
      const pct = contextFull > 0 ? (contextTokens / contextFull * 100) : 0;
      bar.style.width = Math.min(pct, 100).toFixed(1) + '%';
      let color;
      if (contextCompactAt != null) {
        // Colour relative to the compaction line: below 50% of it blue,
        // 50%–100% yellow, past it red.
        if (contextTokens > contextCompactAt) color = 'bg-red-500';
        else if (contextTokens >= contextCompactAt / 2) color = 'bg-yellow-500';
        else color = 'bg-blue-500';
      } else {
        // No line: fall back to the default thresholds (50% / 80% of full).
        color = pct > 80 ? 'bg-red-500' : pct > 50 ? 'bg-yellow-500' : 'bg-blue-500';
      }
      bar.className = PROGRESS_BAR_FILL_CLASS + ' ' + color;
    } else {
      // No per-request source: hide the bar rather than draw a 0% fill.
      bar.style.width = '0%';
      bar.className = PROGRESS_BAR_FILL_CLASS + ' hidden';
    }
  }
  if (compactLine) {
    if (hasContext && contextCompactAt != null && contextFull > 0) {
      const linePct = Math.min(contextCompactAt / contextFull * 100, 100);
      compactLine.style.left = linePct.toFixed(1) + '%';
      compactLine.title = String(contextCompactAt);
      compactLine.className = 'absolute top-0 h-full w-0.5 bg-white';
    } else {
      compactLine.style.left = '0%';
      compactLine.title = '';
      compactLine.className = 'absolute top-0 h-full w-0.5 bg-white hidden';
    }
  }
  const text = document.getElementById('usage-text');
  if (text) {
    text.classList.remove('hidden');
    text.textContent = (contextTokens != null ? formatTokens(contextTokens) : 'unknown') + ' / '
      + (contextFull != null ? formatTokens(contextFull) : 'unknown');
  }
  const cost = document.getElementById('usage-cost');
  if (cost) {
    cost.classList.toggle('hidden', !showCost);
    if (costError) {
      // The error text stays one hover away; the cell shows only the label.
      cost.textContent = USAGE_COST_ERROR_LABEL;
      cost.title = costError;
    } else {
      cost.textContent = formatUsageCostValue(usage.total_cost_usd);
      cost.title = USAGE_COST_TITLE;
    }
  }
}

  Object.assign(Sidebar.sessionViewParts, {
    paintUsageOffline, cancelOlderPageRetry, standDownOlderPages, renderUsageFromData, ensureSentinel,
    fillIfShort, initScrollPagination, loadOlderIfNeeded, seekOlderUntil
  });
})();
