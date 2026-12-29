// ---------------------------------------------------------------------------
// Pending triggers tray: the loader the document carries in place of the module.
// ---------------------------------------------------------------------------
// The tray lists the open session's pending delayed triggers and cancels them.
// A session with none shows nothing. The module stays at
// web/static/js/chat/triggers-tray.js, which the static route serves and the
// page tests read. This file is what the document carries: the loader's search
// path reads web/templates before web/static, and the page includes the same
// name.
//
// The page asks for the tray on every session open, but only the session's
// pending count tells whether there is anything to show. A session open that
// carries a pending trigger reserves the slot and starts the download itself,
// since a delta poll omits a session's row when it has not moved, so the poll may
// never hand that count over. A session open without one waits for the status
// poll, whose first nonzero count starts the download. The open session, the
// bell's expand request and the poll's handoff are kept here, and the module
// replays them when it runs.
(function() {
  const Chat = globalThis.Chat;
  const SOURCE = '/static/js/chat/triggers-tray.js';

  let loading = null;
  // The session the page opened, and the bell click whose session asked for an
  // expanded tray. The bell may name a session the page switches to after the
  // click, so the two names stay apart.
  let openedSession = null;
  let expandSession = null;

  // The slot's reservation before the module runs: a shown slot holds the
  // collapsed card's height (styles.css, .tray-reserved), and the module's
  // renderTray ends the reservation with its first draw.
  // The reservation's height moves the list's rows like a draw does, so it goes through keepRowsWhileTrayChanges too.
  function setTrayReserved(reserved) {
    const tray = document.getElementById('pending-triggers-tray');
    Chat.keepRowsWhileTrayChanges(() => {
      tray.classList.toggle('tray-reserved', reserved);
      tray.classList.toggle('hidden', !reserved);
    });
  }

  // A failed download drops the memo, so the next nonzero count or bell click
  // retries. The page keeps its message view, the tray section stays empty and
  // the reservation ends.
  function load() {
    if (loading === null) {
      const styles = loadPageStyles('chat-triggers-tray', ['/static/css/triggers-tray.css'])
        .catch((error) => console.error(error.message));
      loading = loadPageScripts('chat-triggers-tray', [SOURCE], {after: styles});
      loading.then(() => {
        const session = openedSession;
        // A bell for another session marks the tray to open expanded once the
        // page switches there, as the module's own expand does.
        if (expandSession !== null && expandSession !== session) {
          globalThis.expandPendingTriggersTray(expandSession);
        }
        if (session) {
          globalThis.renderPendingTriggersTray(session);
          if (expandSession === session) globalThis.expandPendingTriggersTray(session);
        }
        expandSession = null;
      }, (error) => {
        loading = null;
        setTrayReserved(false);
        console.error('the pending triggers tray did not load: ' + error.message);
      });
    }
    return loading;
  }

  // The session open: a session whose records carry a pending trigger reserves
  // the collapsed card's height now and starts the download, so the list keeps
  // its place until the module draws the tray. Without such records the tray
  // asks for nothing until the status poll reports a pending trigger. An offline
  // page reserves nothing and starts nothing. A bell's expand
  // intent stays until the module consumes it, as the module's own expand flag
  // outlives the session open it starts.
  function renderPendingTriggersTray(sessionId, records) {
    openedSession = sessionId;
    const reserve = !!sessionId && Array.isArray(records) && records.length > 0 && !pageIsOffline();
    setTrayReserved(reserve);
    if (reserve) load();
  }

  // The status poll's handoff: the tray follows the open session only, and a
  // nonzero pending count is its first need, so that count starts the download.
  // A zero count ends a reservation. The module's own definition replaces this
  // one when it runs.
  function setSessionPendingTriggerTrayStatus(sid, status) {
    if (sid !== openedSession) return;
    if ((Number(status && status.pending_trigger_count) || 0) > 0) load();
    else setTrayReserved(false);
  }

  // The bell: on the open session the tray expands in place and the answer is
  // true. Another session switches there first and takes false. The module's
  // expand replay keeps that answer true once the tray arrives.
  function expandPendingTriggersTray(sid) {
    expandSession = sid;
    load();
    return sid === SESSION_ID && openedSession === sid;
  }

  function togglePendingTriggersTray() {}

  function trayCancelClick() {}

  Chat.wire({
    renderPendingTriggersTray,
    setSessionPendingTriggerTrayStatus,
    togglePendingTriggersTray,
    expandPendingTriggersTray,
    trayCancelClick,
  }, {});
})();
