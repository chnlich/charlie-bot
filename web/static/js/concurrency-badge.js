// The concurrency badge: how many agents run right now. The badge paints its count and polls /api/concurrency/now.
//
// One template fragment (web/templates/partials/concurrency_badge.html) includes this script in every app page's
// document, and the fragment's own loader fetches it after the document parses. The badge's at-rest rules ride the
// fragment. The open panel's rules style the chart and the ranges, nothing the badge paints at rest, so the module
// fetches that stylesheet on the panel's first open, and the chart's script (concurrency-badge-chart.js) on the same
// open. The server owns the counting (rust/crates/runtime/session-api/src/concurrency.rs): this module only displays
// /api/concurrency/now, and the chart displays /api/concurrency/history. Listeners are delegated from the document,
// because the page may replace its content — a session switch back to the welcome view replaces <main> — without
// reloading this script.
(function () {
  if (globalThis.ConcurrencyBadge) return;

  const POLL_MS = 5000;
  const DEBOUNCE_MS = 1000;
  const NOW_URL = '/api/concurrency/now';
  const PANEL_EDGE_MARGIN = 8;

  let pollTimer = null;
  let debounceTimer = null;

  function turns(count) {
    return `${count} manager turn${count === 1 ? '' : 's'}`;
  }

  function runs(count) {
    return `${count} worker run${count === 1 ? '' : 's'}`;
  }

  function byId(name) {
    return document.getElementById(name);
  }

  // The nearest element a delegated event names, or null for an event whose target is not an element.
  function closest(event, selector) {
    return event.target instanceof Element ? event.target.closest(selector) : null;
  }

  function panelIsOpen() {
    const panel = byId('concurrency-panel');
    return !!panel && !panel.hidden;
  }

  // The hover tip repeats the live counts, and its z-index paints it over the open panel's range buttons and close
  // button. The tip waits for the panel to close.
  function hideHoverTip() {
    const tip = byId('concurrency-tip');
    if (tip) tip.hidden = true;
  }

  // The open panel's stylesheet and chart script travel on the first open: a reader whose badge is never opened never
  // pays for them. Each part loads once. A part that fails leaves the page, so the next open asks for it again.
  const panelParts = new Map();
  function loadPanelPart(key, element, label) {
    if (!panelParts.has(key)) {
      const badge = byId('concurrency-badge');
      const href = badge && badge.dataset ? badge.dataset[key] : '';
      if (!href) return Promise.reject(new Error(`the badge names no panel ${label}`));
      const part = new Promise((resolve, reject) => {
        const node = element(href);
        node.onload = () => resolve();
        node.onerror = () => {
          node.remove();
          reject(new Error(`the badge panel ${label} did not load: ${href}`));
        };
        document.head.appendChild(node);
      });
      panelParts.set(key, part);
      part.catch(() => { panelParts.delete(key); });
    }
    return panelParts.get(key);
  }

  function panelStylesheet(href) {
    const link = document.createElement('link');
    link.rel = 'stylesheet';
    link.href = href;
    return link;
  }

  function panelScript(href) {
    const script = document.createElement('script');
    script.src = href;
    return script;
  }

  // The panel's first frame carries its rules: the stylesheet arrives before the panel shows, so its width, position
  // and chart never paint unstyled. A part that fails still opens the panel, which stays readable without it. A close
  // while the parts travel cancels the open that asked for them, and a second click cancels it too. The badge toggles
  // from its first click even when the parts are still on their way.
  let openRequest = 0;
  let openPending = false;
  function setPanelOpen(open) {
    const badge = byId('concurrency-badge');
    const panel = byId('concurrency-panel');
    if (!badge || !panel) return;
    if (!open || openPending) {
      openRequest += 1;
      openPending = false;
      if (panel.hidden) return;
      panel.hidden = true;
      badge.setAttribute('aria-expanded', 'false');
      hidePointTip();
      return;
    }
    if (!panel.hidden) return;
    const request = ++openRequest;
    openPending = true;
    hideHoverTip();
    const parts = [
      loadPanelPart('panelStyles', panelStylesheet, 'stylesheet'),
      loadPanelPart('panelChart', panelScript, 'chart script'),
    ].map((part) => part.catch((error) => console.error('concurrency badge: ' + error.message)));
    Promise.all(parts).then(() => {
      if (request !== openRequest) return;
      openPending = false;
      panel.hidden = false;
      badge.setAttribute('aria-expanded', 'true');
      hideHoverTip();
      keepPanelInViewport();
      showHistory();
    });
  }

  // The history comes from the chart script. A panel whose chart script did not load says so in its status line.
  function showHistory() {
    if (globalThis.ConcurrencyBadgeChart) {
      globalThis.ConcurrencyBadgeChart.loadHistory();
      return;
    }
    const status = byId('concurrency-status');
    if (!status) return;
    status.textContent = 'Could not load the history.';
    status.hidden = false;
  }

  // The panel right-aligns to the badge, and on a phone that puts its left edge past the viewport.
  // Pull it back to the edge margin, so the whole panel stays readable.
  function keepPanelInViewport() {
    const panel = byId('concurrency-panel');
    if (!panel || panel.hidden) return;
    panel.style.left = '';
    panel.style.right = '';
    const rect = panel.getBoundingClientRect();
    const maxLeft = window.innerWidth - rect.width - PANEL_EDGE_MARGIN;
    const left = Math.min(Math.max(PANEL_EDGE_MARGIN, rect.left), maxLeft);
    if (left === rect.left) return;
    // The panel is absolutely positioned inside the anchor, so the offset is measured from the anchor's box.
    const anchorLeft = panel.offsetParent ? panel.offsetParent.getBoundingClientRect().left : 0;
    panel.style.left = `${left - anchorLeft}px`;
    panel.style.right = 'auto';
  }

  function hidePointTip() {
    const tip = document.querySelector('.cb-ptip');
    if (tip) tip.hidden = true;
    const cursor = document.querySelector('#concurrency-chart .cb-cursor');
    const mark = document.querySelector('#concurrency-chart .cb-dot-mark');
    if (cursor) cursor.setAttribute('visibility', 'hidden');
    if (mark) mark.setAttribute('visibility', 'hidden');
  }

  function renderLive(data) {
    const badge = byId('concurrency-badge');
    const count = byId('concurrency-count');
    if (!badge || !count) return;
    const running = Number(data.running) || 0;
    const manager = Number(data.manager) || 0;
    const worker = Number(data.worker) || 0;
    count.textContent = `${running} running`;
    badge.dataset.running = String(running);
    const breakdown = `${turns(manager)} · ${runs(worker)}`;
    badge.setAttribute('aria-label', `${running} running. ${breakdown}`);
    const tip = byId('concurrency-tip');
    if (tip) tip.textContent = breakdown;
  }

  // At most one request is in flight. A call during it queues one more, which runs when the first answers. A hidden
  // tab makes no request: the visibilitychange listener refreshes it once it is visible.
  let refreshInFlight = false;
  let refreshQueued = false;

  function refresh() {
    if (document.hidden) return;
    if (refreshInFlight) {
      refreshQueued = true;
      return;
    }
    refreshInFlight = true;
    fetch(NOW_URL, {headers: {'Accept': 'application/json'}})
      .then((response) => (response.ok ? response.json() : Promise.reject(new Error(`HTTP ${response.status}`))))
      .then(renderLive)
      .catch((error) => console.error('concurrency badge refresh failed:', error))
      .finally(() => {
        refreshInFlight = false;
        if (refreshQueued) {
          refreshQueued = false;
          refresh();
        }
      });
  }

  // The WebSocket's frames arrive in bursts — one manager turn moves several rows — so a refetch waits out the burst.
  function refreshSoon() {
    if (debounceTimer !== null) return;
    debounceTimer = window.setTimeout(() => {
      debounceTimer = null;
      refresh();
    }, DEBOUNCE_MS);
  }

  document.addEventListener('click', (event) => {
    if (closest(event, '#concurrency-badge')) {
      const panel = byId('concurrency-panel');
      setPanelOpen(!!panel && panel.hidden);
      return;
    }
    if (closest(event, '#concurrency-close')) {
      setPanelOpen(false);
      return;
    }
    if (!closest(event, '#concurrency-panel')) setPanelOpen(false);
  });

  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape') setPanelOpen(false);
  });

  document.addEventListener('mouseover', (event) => {
    if (panelIsOpen()) return;
    if (closest(event, '#concurrency-badge')) {
      const tip = byId('concurrency-tip');
      if (tip && tip.textContent) tip.hidden = false;
    }
  });

  document.addEventListener('mouseout', (event) => {
    const target = event.target instanceof Element ? event.target : null;
    const related = event.relatedTarget instanceof Node ? event.relatedTarget : null;
    const badge = target && target.closest('#concurrency-badge');
    if (badge && !(related && badge.contains(related))) {
      const tip = byId('concurrency-tip');
      if (tip) tip.hidden = true;
    }
  });

  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'visible') refresh();
  });

  function poll() {
    if (document.visibilityState === 'visible') refresh();
  }

  globalThis.ConcurrencyBadge = {
    refresh,
    refreshSoon,
    hidePointTip,
  };

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', refresh);
  } else {
    refresh();
  }
  pollTimer = window.setInterval(poll, POLL_MS);
})();
