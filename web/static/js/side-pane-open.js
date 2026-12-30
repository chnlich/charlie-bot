// ---------------------------------------------------------------------------
// Side pane, the part every chat page carries: which clicks open a page beside the chat, and whether the window has
// room for it. The pane itself (side-pane.js and its stylesheet) loads when a page with room is idle, else with the first
// open.
// ---------------------------------------------------------------------------
(function() {
  // The widths the chat and the page keep beside each other, and the room one dragged edge takes: the 6 px handle and
  // its 1 px border.
  const MIN_CHAT = 560;
  const MIN_PAGE = 740;
  const EDGE = 7;
  // The room for a window `width` px wide with a sidebar `sidebar` px wide: `free` is what chat and page share, and
  // `coversSidebar` says the sidebar gives its room up. Null when the pane does not fit.
  function sidePaneRoom(width, sidebar) {
    const beside = width - sidebar - 2 * EDGE;
    if (beside >= MIN_CHAT + MIN_PAGE) return {coversSidebar: false, free: beside};
    if (width - EDGE >= MIN_CHAT + MIN_PAGE) return {coversSidebar: true, free: width - EDGE};
    return null;
  }

  // The room now. A touch-only device has none. The sidebar's inline width holds while the pane hides the sidebar.
  function currentRoom() {
    if (window.matchMedia('(hover: none)').matches) return null;
    const sidebar = document.getElementById('sidebar');
    return sidePaneRoom(document.documentElement.clientWidth, Number.parseFloat(sidebar.style.width));
  }

  // The page `href` names when the pane can show it: a served artifact page, or a /diff address that names a repo.
  function sidePaneTarget(href) {
    const url = new URL(href, window.location.href);
    // The isolated view of a page has no origin of its own, so it opens in a tab.
    if (url.origin !== window.location.origin || url.searchParams.get('scripts') === 'isolated') return null;
    if (isArtifactPage(url)) return {kind: 'artifact', url};
    if (url.pathname === '/diff' && url.searchParams.get('repo')) return {kind: 'diff', url};
    return null;
  }

  // The href a plain left click on `element` asks the chat page to show: an artifact card's Expand control, or a link
  // in a message, a card or the Status view. A card's "Open in tab" keeps its new tab.
  function clickedHref(element) {
    const expand = element.closest('[data-artifact-expand]');
    if (expand) return expand.closest('.html-artifact').dataset.artifactFetchUrl;
    const link = element.closest('#messages a[href], #status-panel a[href]');
    if (!link || link.hasAttribute('download') || link.closest('.html-artifact-toolbar')) return null;
    return link.href;
  }

  function loadSidePane({quiet = false} = {}) {
    return Promise.all([
      loadPageStyles('side-pane', ['/static/css/side-pane.css']),
      loadPageScripts('side-pane', ['/static/js/side-pane.js'], {quiet}),
    ]);
  }

  // The load ahead of the first click: once per page, settled whether it worked or not. It runs early so that a page
  // left open across a release switch already holds the pane, which the version check would otherwise refuse.
  let pageIdle = false;
  let aheadLoad = null;

  // Runs when the room may have changed. The class gives a card's control its "Open beside" label (artifacts.css).
  function followRoom() {
    const room = currentRoom() !== null;
    document.documentElement.classList.toggle('side-pane-room', room);
    if (room && pageIdle && !aheadLoad) aheadLoad = loadSidePane({quiet: true}).catch(() => {});
  }

  // Opens `target` for the displayed session once the pane's files are here, unless the session changed meanwhile.
  function openInSidePane(target) {
    const sessionId = SESSION_ID;
    // A load ahead that failed has dropped its entry by now, so this asks again.
    Promise.resolve(aheadLoad).then(() => loadSidePane()).then(() => {
      if (SESSION_ID === sessionId) globalThis.showSidePane(target, sessionId);
    }).catch((error) => {
      console.error('side pane:', error);
      window.open(target.url.href, '_blank', 'noopener');
    });
  }

  // Capture phase, so the card's own Expand handler never runs for a click the pane takes.
  document.addEventListener('click', (event) => {
    if (event.button !== 0 || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
    if (!SESSION_ID) return;
    const href = clickedHref(event.target);
    const target = href ? sidePaneTarget(href) : null;
    if (!target || !currentRoom()) return;
    if (target.kind === 'artifact' && event.target.closest('#status-panel')) {
      target.itemSession = new URLSearchParams(target.url.hash.slice(1)).get('cbsession');
    }
    event.preventDefault();
    event.stopPropagation();
    openInSidePane(target);
  }, true);

  window.addEventListener('resize', followRoom);
  window.matchMedia('(hover: none)').addEventListener('change', followRoom);
  // The sidebar's inline width changes on a drag of its edge and when the stored width is restored.
  new MutationObserver(followRoom).observe(document.getElementById('sidebar'), {attributeFilter: ['style']});
  followRoom();
  // page-current ends the open's catch-up (last-state.js), so the files never compete with the first paint.
  document.addEventListener('charliebot:page-current', () => {
    const whenIdle = globalThis.requestIdleCallback || setTimeout;
    whenIdle(() => {
      pageIdle = true;
      followRoom();
    });
  }, {once: true});

  globalThis.SidePane = {currentRoom, sidePaneRoom, sidePaneTarget, openInSidePane, MIN_CHAT, MIN_PAGE};
})();
