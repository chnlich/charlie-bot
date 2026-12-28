// ---------------------------------------------------------------------------
// Host-global terminal frontend — mounts xterm.js into #tab-terminal and
// bridges /ws/terminal pty_input / pty_output / pty_resize / pty_exit.
// ---------------------------------------------------------------------------
(function() {
  let term = null;
  let fitAddon = null;
  let resizeObs = null;
  let socket = null;
  let reconnectTimer = null;
  let reconnectDelay = 1000;
  let terminalOpen = false;

  function getContainer() {
    return document.getElementById('tab-terminal');
  }

  // The tab label carries an outage: a line written into the grid takes a row of the user's output.
  function setOffline(offline) {
    document.getElementById('btn-terminal').textContent = offline ? 'Terminal (offline)' : 'Terminal';
  }

  function sendJson(obj) {
    if (!socket || socket.readyState !== WebSocket.OPEN) return;
    try {
      socket.send(JSON.stringify(obj));
    } catch (err) {
      console.warn('Terminal ws send failed', err);
    }
  }

  const {sendInput, sendResize} = makePtySenders(sendJson);
  // The socket opens from the fit callback: the pty then starts at the measured grid. The shell's first
  // output is wrapped at the width the user sees instead of being rewrapped by a later resize.
  const {fitAndSendResize, scheduleFitAndSendResize} =
      makeTerminalFitBridge(sendResize, () => term, () => fitAddon, () => terminalOpen, connect);

  function ensureMount() {
    const container = getContainer();
    if (!container) return false;
    if (!terminalScriptsReady()) return false;
    if (term) {
      scheduleFitAndSendResize();
      term.focus();
      return true;
    }

    const mounted = createTerminal(container);
    term = mounted.term;
    fitAddon = mounted.fitAddon;
    term.onData(sendInput);

    wireTerminalTouchScroll(container, term);

    resizeObs = wireTerminalRelayout(container, fitAndSendResize);
    window.addEventListener('resize', scheduleFitAndSendResize);
    return true;
  }

  function connect() {
    if (socket && (socket.readyState === WebSocket.OPEN || socket.readyState === WebSocket.CONNECTING)) return;
    if (reconnectTimer) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
    // The pty is created for this grid. A resize sent after it started makes tmux redraw content it laid out at
    // the old width. The phone frame then shows the first line from its middle.
    const grid = term ? `?cols=${term.cols}&rows=${term.rows}` : '';
    const url = wsUrlWithToken('/ws/terminal' + grid);

    socket = new WebSocket(url);
    socket.onopen = () => {
      reconnectDelay = 1000;
      ensureMount();
      scheduleFitAndSendResize();
    };
    socket.onmessage = e => {
      let data;
      try { data = JSON.parse(e.data); } catch { return; }
      switch (data.type) {
        case 'ping':
          return;
        case 'pty_output':
          if (!term) return;
          setOffline(false);
          try {
            term.write(decodeB64ToBytes(data.data || ''));
          } catch (err) {
            console.warn('terminal pty_output decode failed', err);
          }
          break;
        case 'pty_exit':
          if (term) term.write('\r\n\x1b[33m[terminal detached]\x1b[0m\r\n');
          break;
        default:
          throw new Error('unknown terminal message type: ' + data.type);
      }
    };
    socket.onclose = () => {
      socket = null;
      if (!terminalOpen) return;
      // Keys typed with no socket are dropped, and a first connect that fails leaves the pane empty.
      setOffline(true);
      reconnectTimer = setTimeout(connect, reconnectDelay);
      reconnectDelay = Math.min(reconnectDelay * 2, 30000);
    };
    socket.onerror = () => {
      if (socket) socket.close();
    };
  }

  function show() {
    terminalOpen = true;
    const container = getContainer();
    if (container) container.classList.remove('hidden');
    if (!ensureMount()) return;
    scheduleFitAndSendResize();
    term.focus();
  }

  function hide() {
    terminalOpen = false;
    const container = getContainer();
    if (container) container.classList.add('hidden');
    // A hidden tab stops retrying, so its label would report an outage that may have ended.
    setOffline(false);
  }

  registerTab({
    id: 'terminal',
    showsChat: false,
    fullScreenOnMobile: false,
    keepOnSessionSwitch: true,
    onShow: show,
    onHide: hide,
  });
})();
