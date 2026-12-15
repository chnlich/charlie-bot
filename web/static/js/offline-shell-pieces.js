// ---------------------------------------------------------------------------
// The first screen's pieces: the usage strip, the pending-triggers tray and the session's usage cell.
// ---------------------------------------------------------------------------
// A warm open paints its first screen from the stored copy, and these three pieces are not in that copy, so they
// arrived after the first paint and moved the messages. Each piece's copy holds the answer the page last rendered for
// it, under the URL the page fetched it from (the worker keeps it beside the session's other copies). A warm open reads
// those answers before its render and paints them in the same run, so the first frame already carries the rows the
// page ends with. The live answer that follows replaces what the open painted; a row changes only where the live state
// differs from the stored one.

// The copy URLs of a session's pieces. The strip's answer is the same for every session.
function pieceUrls(sessionId) {
  return {
    extUsage: new URL('/api/ext-usage', location.href).href,
    pendingTriggers: new URL('/api/sessions/' + sessionId + '/pending-triggers', location.href).href,
    usage: new URL('/api/sessions/' + sessionId + '/usage', location.href).href,
  };
}

// Stores the answer the page last rendered for a piece, under the piece's URL. A first load's worker may still be
// activating, so the store waits for its active worker: an answer that lands first is kept, not dropped.
function storePieceCopy(path, body) {
  if (!offlineShellSupported()) return;
  const url = new URL(path, location.href).href;
  navigator.serviceWorker.ready.then((registration) => {
    registration.active.postMessage({type: 'store-pieces', copies: [{url, body}]});
  });
}

const NO_STORED_PIECES = Object.freeze({extUsage: null, pendingTriggers: null, usage: null});
// The read's cap. A worker that does not answer (a retired one, or an earlier release's, which predates the message)
// must not hold the open, so the open goes on without the pieces past this wait. The cap leaves room for a worker that
// has just started: its cache index settles within the worker's own wait cap (WAIT_CAP_MS) and a read may wait for it.
const PIECE_READ_CAP_MS = 2000;

// The copies of the URLs in order: an array, or undefined when no worker holds this page.
function readPieceCopies(urls) {
  return withOfflineShellWorker((worker) => new Promise((resolve, reject) => {
    const channel = new MessageChannel();
    channel.port1.onmessage = (event) => {
      if (event.data.error) reject(new Error(event.data.error));
      else resolve(event.data.copies);
    };
    worker.postMessage({type: 'read-pieces', urls}, [channel.port2]);
  }));
}

// The stored answers a warm open paints, each null where no copy is stored or no worker holds this page. A stored tray
// with triggers loads its module first, so the tray paints in the same run as the messages.
async function readStoredPieces(sessionId) {
  const urls = pieceUrls(sessionId);
  let timer;
  const timedOut = new Promise((resolve) => {
    timer = setTimeout(() => resolve(null), PIECE_READ_CAP_MS);
  });
  try {
    const copies = await Promise.race([readPieceCopies([urls.extUsage, urls.pendingTriggers, urls.usage]), timedOut]);
    if (copies === null) {
      console.error('stored first-screen pieces: the worker did not answer within ' + PIECE_READ_CAP_MS + ' ms');
      return NO_STORED_PIECES;
    }
    if (copies === undefined) return NO_STORED_PIECES;
    const pieces = {extUsage: copies[0], pendingTriggers: copies[1], usage: copies[2]};
    // A stored strip or tray paints through its module, which the page loads after the document: the open waits for it.
    if (pieces.extUsage !== null) await globalThis.loadExternalUsage();
    if (pieces.pendingTriggers !== null && pieces.pendingTriggers.length > 0) {
      await globalThis.loadPendingTriggersTray();
    }
    return pieces;
  } catch (err) {
    // The copies are an optimization of the open: the open goes on without them, and the log names the failure.
    console.error('stored first-screen pieces did not read:', err);
    return NO_STORED_PIECES;
  } finally {
    clearTimeout(timer);
  }
}

// Paints the stored answers in the open's run, after its render names the session, so the first frame carries them.
function applyStoredPieces(sessionId, pieces) {
  if (pieces.extUsage !== null) renderExtUsage(pieces.extUsage);
  if (pieces.usage !== null) renderUsageFromData(pieces.usage);
  if (pieces.pendingTriggers !== null && pieces.pendingTriggers.length > 0) {
    globalThis.renderStoredPendingTriggers(sessionId, pieces.pendingTriggers);
  }
}
