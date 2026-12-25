// ---------------------------------------------------------------------------
// Side pane: one artifact page or diff framed to the right of the chat. side-pane-open.js decides what opens and
// whether it fits; this file builds the pane, sizes it, and keeps the framed page's links out of the chat page.
// ---------------------------------------------------------------------------
(function() {
  const {currentRoom, sidePaneTarget, openInSidePane, MIN_CHAT, MIN_PAGE} = globalThis.SidePane;
  const WIDTH_KEY = 'side-pane-width';
  const MAX_DEFAULT_PAGE = 1400;
  const DEFAULT_CHAT = 640;
  const BUTTON_CLASS = 'text-xs px-2 py-1 rounded border border-slate-600 text-slate-300 hover:bg-slate-700 '
    + 'transition-colors whitespace-nowrap';

  // The open pane: {handle, aside, title, tabLink, frame, sessionId}, or null.
  let pane = null;

  function pageWidth(free) {
    const stored = Number.parseInt(localStorage.getItem(WIDTH_KEY), 10);
    const wanted = Number.isFinite(stored) ? stored : Math.min(free - DEFAULT_CHAT, MAX_DEFAULT_PAGE);
    return Math.min(Math.max(wanted, MIN_PAGE), free - MIN_CHAT);
  }

  // Applies the width rule to the window as it is now; a window with no room closes the pane.
  function fit() {
    if (!pane) return;
    const room = currentRoom();
    if (!room) {
      close();
      return;
    }
    document.body.classList.toggle('side-pane-covers-sidebar', room.coversSidebar);
    pane.aside.style.width = pageWidth(room.free) + 'px';
  }

  function close() {
    if (!pane) return;
    pane.handle.remove();
    pane.aside.remove();
    pane = null;
    document.body.classList.remove('side-pane-covers-sidebar', 'resizing');
    window.removeEventListener('resize', fit);
  }

  // A wider sidebar takes its room from the chat, so the width rule applies again when its drag ends.
  document.getElementById('resize-handle').addEventListener('mousedown', () => {
    document.addEventListener('mouseup', fit, {once: true});
  });

  function drag(event) {
    if (event.button !== 0) return;
    event.preventDefault();
    const {handle, aside} = pane;
    const startX = event.clientX;
    const startWidth = aside.offsetWidth;
    handle.setPointerCapture(event.pointerId);
    handle.classList.add('active');
    document.body.classList.add('resizing');
    const move = (ev) => {
      const room = currentRoom();
      if (!room) return;
      const width = Math.min(Math.max(startWidth + startX - ev.clientX, MIN_PAGE), room.free - MIN_CHAT);
      aside.style.width = width + 'px';
    };
    const end = () => {
      handle.removeEventListener('pointermove', move);
      handle.removeEventListener('lostpointercapture', end);
      handle.classList.remove('active');
      document.body.classList.remove('resizing');
      if (aside.isConnected) localStorage.setItem(WIDTH_KEY, aside.offsetWidth);
    };
    handle.addEventListener('pointermove', move);
    handle.addEventListener('lostpointercapture', end);
  }

  function build() {
    const handle = document.createElement('div');
    handle.id = 'side-pane-handle';
    handle.className = 'resize-handle';
    const aside = document.createElement('aside');
    aside.id = 'side-pane';
    aside.setAttribute('aria-label', 'Side pane');
    aside.innerHTML = '<div class="side-pane-bar">'
      + '<h2 class="side-pane-title text-sm font-semibold text-slate-200 truncate"></h2>'
      + '<a class="' + BUTTON_CLASS + '" target="_blank" rel="noopener noreferrer">Open in tab</a>'
      + '<button type="button" class="' + BUTTON_CLASS + '">Close</button>'
      + '</div>';
    aside.querySelector('button').addEventListener('click', close);
    handle.addEventListener('pointerdown', drag);
    document.querySelector('main').after(handle, aside);
    window.addEventListener('resize', fit);
    pane = {handle, aside, title: aside.querySelector('h2'), tabLink: aside.querySelector('a'), frame: null};
  }

  // The address the pane frames, or with `framed` false the one a tab opens. Comments and picks go to the displayed
  // session, so its id replaces any session the link named. The `cbpanel` marker gives a framed artifact page its
  // comment tray (artifact-comments.js).
  function pageAddress(target, sessionId, framed) {
    const url = new URL(target.url.href);
    if (target.kind === 'diff') {
      url.searchParams.set('session', sessionId);
      url.hash = '';
    } else {
      return stampViewingSessionFragment(url.href, target.itemSession || sessionId) + (framed ? '&cbpanel=1' : '');
    }
    return url.href;
  }

  function baseName(pathname) {
    return decodeURIComponent(pathname.slice(pathname.lastIndexOf('/') + 1));
  }

  function titleOf(target, doc) {
    if (target.kind === 'artifact') return (doc && doc.title.trim()) || baseName(target.url.pathname);
    const query = target.url.searchParams;
    const repo = query.get('repo').replace(/\/+$/, '');
    return repo.slice(repo.lastIndexOf('/') + 1) + ' · ' + (query.get('base') || 'main') + '...'
      + (query.get('head') || 'HEAD');
  }

  // Writes the bar from the page the frame holds now.
  function paintBar(target, doc) {
    const title = titleOf(target, doc);
    pane.title.textContent = title;
    pane.title.title = title;
    pane.frame.title = title;
    pane.tabLink.href = pageAddress(target, pane.sessionId, false);
  }

  // A plain click on a link inside the framed page: another artifact page or diff replaces this one, and any other
  // link opens a new tab.
  function followLink(event) {
    if (event.defaultPrevented || event.button !== 0) return;
    if (event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
    const link = event.target.closest('a[href]');
    if (!link || link.hasAttribute('download') || link.getAttribute('href').startsWith('#')) return;
    const url = new URL(link.href, link.baseURI);
    const here = link.ownerDocument.location;
    if (url.hash && url.href.split('#')[0] === here.href.split('#')[0]) return;
    const target = sidePaneTarget(url.href);
    event.preventDefault();
    if (target) openInSidePane(target);
    else window.open(url.href, '_blank', 'noopener');
  }

  function framePage(target) {
    const frame = document.createElement('iframe');
    frame.id = 'side-pane-frame';
    frame.addEventListener('load', () => {
      if (!pane || pane.frame !== frame) return;
      // A file the server isolates has no origin: it renders, and the pane cannot read it.
      if (frame.contentDocument === null) return;
      const win = frame.contentWindow;
      // The chat page refuses to run in this frame and blanks it (index.html), so there is nothing to show.
      if (win.location.href === 'about:blank') {
        close();
        return;
      }
      const shown = sidePaneTarget(win.location.href) || target;
      shown.itemSession = target.itemSession;
      paintBar(shown, win.document);
      win.document.addEventListener('click', followLink);
      // The diff page's Compare rewrites its address in place, which fires no load.
      win.document.addEventListener('submit', () => setTimeout(() => {
        if (pane && pane.frame === frame) paintBar(sidePaneTarget(win.location.href) || shown, win.document);
      }));
    });
    frame.src = pageAddress(target, pane.sessionId, true);
    return frame;
  }

  // A new frame for each open: a new address in an old frame would add a history entry, and one that differs only in
  // its fragment would not load at all.
  globalThis.showSidePane = function(target, sessionId) {
    if (!currentRoom()) return;
    // The two panes share the right side of the chat.
    globalThis.closeSideQuestion?.();
    if (!pane) build();
    pane.sessionId = sessionId;
    if (pane.frame) pane.frame.remove();
    pane.frame = framePage(target);
    paintBar(target, null);
    fit();
    pane.aside.appendChild(pane.frame);
  };

  globalThis.SidePane.pageAddress = pageAddress;
  globalThis.closeSidePane = close;

  // A switch, a new session and the welcome view all announce the session they show.
  document.addEventListener('charliebot:active-session-changed', () => {
    if (pane && pane.sessionId !== SESSION_ID) close();
  });
})();
