// ---------------------------------------------------------------------------
// The first screen's stored pieces: the last answer the page rendered for the usage strip, the pending-triggers
// tray and the session's usage cell.
// ---------------------------------------------------------------------------
// A warm open paints its first screen from the stored copy, and these three pieces are not in that copy, so they
// arrived after the first paint and moved the messages. Each piece's copy holds the answer the page last rendered for
// it, under the path the page fetched it from (the worker keeps it beside the session's other copies). A warm open
// reads those answers before its render and paints them in the same run as the messages, so the first frame already
// carries the rows the page ends with. The live answer that follows replaces what the open painted; a row changes only
// where the live state differs from the stored one.
//
// The packages that own the strip and the tray take part through two events, so this file names neither. The
// prepare event lets each package with a stored answer load its module, and the open waits for those loads. The
// paint event hands each stored answer to its package in the open's run, after the render has named the session.

// The copy paths of a session's pieces. The strip's answer is the same for every session.
function storedPiecePaths(sessionId) {
  return {
    extUsage: '/api/ext-usage',
    pendingTriggers: '/api/sessions/' + sessionId + '/pending-triggers',
    usage: '/api/sessions/' + sessionId + '/usage',
  };
}

// Stores the answer the page last rendered for a piece, under the piece's path. A first load's worker may still be
// activating, so the store waits for its active worker: an answer that lands first is kept, not dropped.
function storePieceCopy(path, body) {
  if (!offlineShellSupported()) return;
  navigator.serviceWorker.ready.then((registration) => {
    registration.active.postMessage({type: 'store-pieces', copies: [{url: path, body}]});
  });
}

const NO_STORED_PIECES = Object.freeze({extUsage: null, pendingTriggers: null, usage: null});
// The read's cap. A worker that does not answer (a retired one, or an earlier release's, which predates the message)
// must not hold the open, so the open goes on without the pieces past this wait. The cap leaves room for a worker
// that has just started: its cache index settles within the worker's own wait cap (WAIT_CAP_MS), and a read may wait.
const PIECE_READ_CAP_MS = 2000;

// The copies at the paths, in order: an array, or undefined when no worker holds this page.
function readPieceCopies(paths) {
  return withOfflineShellWorker((worker) => new Promise((resolve, reject) => {
    const channel = new MessageChannel();
    channel.port1.onmessage = (event) => {
      if (event.data.error) reject(new Error(event.data.error));
      else resolve(event.data.copies);
    };
    worker.postMessage({type: 'read-pieces', urls: paths}, [channel.port2]);
  }));
}

// The stored answers a warm open paints, each null where no copy is stored or no worker holds this page. The packages
// that own a stored answer load their modules first (the prepare event), so the open's render paints them.
async function readStoredPieces(sessionId) {
  const paths = storedPiecePaths(sessionId);
  let timer;
  const timedOut = new Promise((resolve) => {
    timer = setTimeout(() => resolve(null), PIECE_READ_CAP_MS);
  });
  try {
    const order = [paths.extUsage, paths.pendingTriggers, paths.usage];
    const copies = await Promise.race([readPieceCopies(order), timedOut]);
    if (copies === null) {
      console.error('stored first-screen pieces: the worker did not answer within ' + PIECE_READ_CAP_MS + ' ms');
      return NO_STORED_PIECES;
    }
    if (copies === undefined) return NO_STORED_PIECES;
    const pieces = {extUsage: copies[0], pendingTriggers: copies[1], usage: copies[2]};
    const waits = [];
    document.dispatchEvent(new CustomEvent('charliebot:stored-pieces-prepare', {detail: {sessionId, pieces, waits}}));
    await Promise.all(waits);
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
  if (pieces.usage !== null) renderUsageFromData(pieces.usage);
  document.dispatchEvent(new CustomEvent('charliebot:stored-pieces-paint', {detail: {sessionId, pieces}}));
}
