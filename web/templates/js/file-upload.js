// ---------------------------------------------------------------------------
// File upload: the loader the document carries in place of the module.
// ---------------------------------------------------------------------------
// A reader meets the attachment UI only through the composer's Attach button, a
// paste that carries an image, or an input-work window another feature opens.
// The upload code stays at web/static/js/file-upload.js, which the static route
// serves and the page tests read. This file is what the document carries: the
// loader's search path reads web/templates before web/static, and the page
// includes the same name.
//
// The first attachment action fetches the module: the Attach button's pick, a
// pasted image, or an input-work window. Until it lands, the work that trigger
// started stays here, held: the send gate refuses while a file waits to be
// uploaded or an input-work window is open. The send button shows it, so a
// message cannot leave without its attachment or during a transcription. Each
// wired name is a function declaration, so the module's own declaration
// replaces this one when it runs. The held work moves to the module in the
// same turn the download lands.
//
// A failed download never drops a held file. The loader tries again by itself,
// and each file attaches once, in the session it was attached to. While the
// server cannot be reached the send stays refused. When the server answers and
// refuses the script, text can be sent and the files stay held.
(function() {
  const SOURCE = '/static/js/file-upload.js';
  const MAX_RETRY_DELAY_MS = 30000;
  let loading = null;
  let ready = false;

  // The files waiting for the module, in attach order, and the input-work windows another feature opened, by message.
  let held = [];
  const pendingWork = new Map();

  // Why the last download failed: null, 'unreachable' or 'refused'.
  let failure = null;
  let retryDelay = 1000;
  let retryTimer = null;

  // The sentence the module's gate shows for an open upload window, and the loader's own for a lost connection.
  const UPLOAD_PENDING_MESSAGE = 'Please wait for the attachment upload to finish';
  const UPLOAD_WAITING_MESSAGE = 'The attachment is waiting for the connection';
  const UPLOAD_REFUSED_MESSAGE = 'The attachment is not added yet. A message sent now goes without it.';

  function displayedId() {
    return typeof composerTargetSession === 'function' ? composerTargetSession().id : SESSION_ID;
  }

  // A service worker can answer the module from its cache while the server is down, and the upload would then fail.
  // It passes a HEAD request through, so that one tells whether the server is there.
  async function serverReached() {
    if (!globalThis.navigator?.serviceWorker?.controller) return;
    const response = await fetch(pageAssetUrl(SOURCE), {method: 'HEAD', cache: 'no-store'});
    if (response.status >= 500) throw new Error('the server answered ' + response.status);
  }

  function load() {
    if (loading === null) {
      clearTimeout(retryTimer);
      retryTimer = null;
      loading = serverReached()
        .then(() => {
          const styles = loadPageStyles('file-upload', ['/static/css/file-upload.css'])
            .catch((error) => console.error(error.message));
          return loadPageScripts('file-upload', [SOURCE], {after: styles});
        });
      loading.then(
        () => {
          ready = true;
          failure = null;
          attachHeld();
        },
        (error) => {
          loading = null;
          pendingWork.clear();
          keepHeld(error.scriptRefused ? 'refused' : 'unreachable');
          console.error('the upload module did not load: ' + error.message);
        },
      );
    }
    return loading;
  }

  // Tells the user once per kind of failure, and tries again after a growing wait while files are held.
  function keepHeld(kind) {
    if (held.length) {
      if (kind !== failure) {
        showToast(kind === 'refused' ? UPLOAD_REFUSED_MESSAGE : UPLOAD_WAITING_MESSAGE, true);
      }
      failure = kind;
      retryTimer = setTimeout(load, retryDelay);
      retryDelay = Math.min(retryDelay * 2, MAX_RETRY_DELAY_MS);
    }
    globalThis.refreshSendLock();
  }

  // Attaches the held files of the displayed session. Files of another session wait for its view.
  function attachHeld() {
    const here = displayedId();
    const due = held.filter((entry) => entry.session === here);
    held = held.filter((entry) => entry.session !== here);
    due.forEach((entry) => entry.attach());
    globalThis.refreshSendLock();
  }

  function retryNow() {
    if (!ready && held.length) load();
  }

  function gateMessage() {
    const here = displayedId();
    if (failure !== 'refused' && held.some((entry) => entry.session === here)) {
      return failure === null ? UPLOAD_PENDING_MESSAGE : UPLOAD_WAITING_MESSAGE;
    }
    return pendingWork.size ? pendingWork.keys().next().value : null;
  }

  globalThis.heldAttachmentCount = () => held.reduce((count, entry) => count + entry.count, 0);

  // The send button's single disabled writer until the module lands, as the
  // module's refreshSendLock is after it. Once the module is evaluated this
  // global is the module's, which reads the counters it now owns.
  globalThis.refreshSendLock = function refreshSendLock() {
    const btn = document.getElementById('send-btn');
    if (!btn) return;
    if (gateMessage() === null) {
      btn.removeAttribute('disabled');
      btn.classList.remove('opacity-50', 'cursor-not-allowed');
      btn.classList.add('hover:bg-blue-500');
      return;
    }
    btn.setAttribute('disabled', '');
    btn.classList.add('opacity-50', 'cursor-not-allowed');
    btn.classList.remove('hover:bg-blue-500');
  };

  globalThis.getUploadedFilesForPayload = () => [];
  globalThis.toPayloadFiles = () => [];
  globalThis.clearSentUploadedFiles = () => {};
  globalThis.blockIfUploadsInFlight = () => {
    const message = gateMessage();
    if (message === null) return false;
    showToast(message, true);
    return true;
  };
  globalThis.renderFileChips = () => {};

  globalThis.inputWorkStarted = (message) => {
    pendingWork.set(message, (pendingWork.get(message) || 0) + 1);
    globalThis.refreshSendLock();
    load().then(() => {
      const open = pendingWork.get(message) || 0;
      for (let index = 0; index < open; index += 1) globalThis.inputWorkStarted(message);
      pendingWork.delete(message);
      globalThis.refreshSendLock();
    }, () => {});
  };
  globalThis.inputWorkSettled = (message) => {
    if (ready) {
      globalThis.inputWorkSettled(message);
      return;
    }
    const open = (pendingWork.get(message) || 0) - 1;
    if (open > 0) pendingWork.set(message, open);
    else pendingWork.delete(message);
    globalThis.refreshSendLock();
  };

  // Holds `count` files until the module lands, then runs `attach`. Holds attach in call order. `attach` must carry
  // the files themselves: the browser empties a paste event's clipboard data when the dispatch ends, and a later pick
  // replaces the input's files.
  function holdFiles(count, attach) {
    held.push({session: displayedId(), count, attach});
    globalThis.refreshSendLock();
    load();
  }

  globalThis.handleFiles = (input) => {
    const files = Array.from(input.files);
    input.value = ''; // Reset so the same file can be re-selected
    holdFiles(files.length, () => globalThis.uploadFiles(files));
  };

  // A pasted image would be lost without this listener. The default action is
  // cancelled here, while the event dispatches, because the module's own
  // preventDefault would run after the paste has already inserted its text.
  // Only an image paste downloads the module; any other paste is the input's.
  function onPaste(event) {
    if (ready) return;
    const data = event.clipboardData;
    const items = data && data.items ? Array.from(data.items) : [];
    const images = items.filter((item) => item.kind === 'file' && item.type && item.type.startsWith('image/'))
      .map((item) => item.getAsFile())
      .filter(Boolean);
    if (!images.length) return;
    event.preventDefault();
    holdFiles(images.length, () => globalThis.uploadPastedImages(images));
  }
  const input = document.getElementById('msg-input');
  if (input) input.addEventListener('paste', onPaste);
  window.addEventListener('online', retryNow);
  document.addEventListener('charliebot:client-socket-open', retryNow);
  // A switch empties the composer: the gate follows the displayed session, and its held files attach when it returns.
  document.addEventListener('charliebot:session-view-teardown', () => {
    if (!ready) globalThis.refreshSendLock();
  });
  document.addEventListener('charliebot:session-data-load', () => {
    if (ready && held.length) attachHeld();
  });
})();
