// ---------------------------------------------------------------------------
// Side pane, the part every chat page carries: which clicks open a page beside the chat, and whether the window has
// room for it. The pane itself (side-pane.js and its stylesheet) loads with the first open.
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

  function loadSidePane() {
    return Promise.all([
      loadPageStyles('side-pane', ['/static/css/side-pane.css']),
      loadPageScripts('side-pane', ['/static/js/side-pane.js']),
    ]);
  }

  // Opens `target` for the displayed session once the pane's files are here, unless the session changed meanwhile.
  function openInSidePane(target) {
    const sessionId = SESSION_ID;
    loadSidePane().then(() => {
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

  globalThis.SidePane = {currentRoom, sidePaneRoom, sidePaneTarget, openInSidePane, MIN_CHAT, MIN_PAGE};
})();
