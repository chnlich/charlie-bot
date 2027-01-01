// The concurrency badge: how many agents run right now, and the chart of that number over time.
//
// One template fragment (web/templates/partials/concurrency_badge.html) includes this script in every app page's
// document, and the fragment's own loader fetches it after the document parses. The badge's at-rest rules ride the
// fragment. The open panel's rules style the chart and the ranges, nothing the badge paints at rest, so the module
// fetches that stylesheet on the panel's first open. The server owns the counting
// (rust/crates/runtime/session-api/src/concurrency.rs): this module only displays /api/concurrency/now and
// /api/concurrency/history. Listeners are delegated from the document, because the page may replace its content — a
// session switch back to the welcome view replaces <main> — without reloading this script.
(function () {
  if (globalThis.ConcurrencyBadge) return;

  const POLL_MS = 5000;
  const DEBOUNCE_MS = 1000;
  const NOW_URL = '/api/concurrency/now';
  const HISTORY_URL = '/api/concurrency/history';
  const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
  const CHART_HEIGHT = 150;
  const PANEL_EDGE_MARGIN = 8;
  // Per range, the span of the moving average that the chart's line draws, and that span's name.
  const AVERAGES = {
    '24h': {seconds: 30 * 60, name: '30-min'},
    '7d': {seconds: 2 * 60 * 60, name: '2-hour'},
    all: {seconds: 24 * 60 * 60, name: '1-day'},
  };

  let range = '7d';
  let pollTimer = null;
  let debounceTimer = null;
  let requestSeq = 0;
  let points = [];
  let layout = null;

  // One instant in the browser's own time zone: "Oct 27, 14:05".
  function instantLabel(iso) {
    const when = new Date(iso);
    if (Number.isNaN(when.getTime())) return '';
    const minute = String(when.getMinutes()).padStart(2, '0');
    return `${MONTHS[when.getMonth()]} ${when.getDate()}, ${String(when.getHours()).padStart(2, '0')}:${minute}`;
  }

  // One day in the browser's own time zone: "Oct 27".
  function dayLabel(iso) {
    const when = new Date(iso);
    return Number.isNaN(when.getTime()) ? '' : `${MONTHS[when.getMonth()]} ${when.getDate()}`;
  }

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

  // The open panel's rules travel as a stylesheet on the first open: a reader whose badge is never opened never pays
  // for the chart's rules. The page holds at most one link, and a link that fails leaves the page so the next open
  // adds a fresh one.
  let panelStyles = null;
  function loadPanelStyles() {
    if (!panelStyles) {
      const badge = byId('concurrency-badge');
      const href = badge && badge.dataset ? badge.dataset.panelStyles : '';
      if (!href) return Promise.reject(new Error('the badge names no panel stylesheet'));
      panelStyles = new Promise((resolve, reject) => {
        const link = document.createElement('link');
        link.rel = 'stylesheet';
        link.href = href;
        link.onload = () => resolve();
        link.onerror = () => {
          link.remove();
          reject(new Error('the badge panel stylesheet did not load: ' + href));
        };
        document.head.appendChild(link);
      });
      panelStyles.catch(() => { panelStyles = null; });
    }
    return panelStyles;
  }

  // The panel's first frame carries its rules: the stylesheet arrives before the panel shows, so its width, position
  // and chart never paint unstyled. A stylesheet that fails still opens the panel, which stays readable without it. A
  // close while the sheet travels cancels the open that asked for it, and a second click cancels it too. The badge
  // toggles from its first click even when the sheet is still on its way.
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
    loadPanelStyles()
      .catch((error) => console.error('concurrency badge: ' + error.message))
      .then(() => {
        if (request !== openRequest) return;
        openPending = false;
        panel.hidden = false;
        badge.setAttribute('aria-expanded', 'true');
        hideHoverTip();
        keepPanelInViewport();
        loadHistory();
      });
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
    count.innerHTML = `${running}<span class="cb-word"> running</span>`;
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

  function setRange(next) {
    range = next;
    document.querySelectorAll('#concurrency-panel .cb-range').forEach((button) => {
      button.setAttribute('aria-pressed', button.dataset.range === next ? 'true' : 'false');
    });
    loadHistory();
  }

  function setStatus(text) {
    const status = byId('concurrency-status');
    if (!status) return;
    status.textContent = text;
    status.hidden = !text;
  }

  function loadHistory() {
    const seq = ++requestSeq;
    setStatus('Loading…');
    fetch(`${HISTORY_URL}?range=${encodeURIComponent(range)}`, {headers: {'Accept': 'application/json'}})
      .then((response) => (response.ok ? response.json() : Promise.reject(new Error(`HTTP ${response.status}`))))
      .then((history) => {
        if (seq !== requestSeq) return;
        setStatus('');
        renderPeak(history.peak);
        drawChart(history.points || [], history.peak != null, history.bucket_seconds);
      })
      .catch((error) => {
        if (seq !== requestSeq) return;
        setStatus('Could not load the history.');
        console.error('concurrency history failed:', error);
      });
  }

  function renderPeak(peak) {
    const label = byId('concurrency-peak');
    if (!label) return;
    label.textContent = peak ? `Peak ${peak.running} · ${instantLabel(peak.t)}` : '';
  }

  // The note a range shows when no agent ran in it. The plot of an all-zero series draws only its zero line,
  // and a reader cannot tell a flat week from a panel that never loaded; the range buttons beside the note
  // name the span it covers.
  function noRunNote() {
    if (range === '24h') return 'No agent ran in the last 24 hours.';
    if (range === '7d') return 'No agent ran in the last 7 days.';
    return 'No agent ran in the recorded period.';
  }

  // The key that names the line and the shade. An empty text hides it.
  function renderKey(text) {
    const key = byId('concurrency-key');
    if (!key) return;
    key.textContent = text;
    key.hidden = !text;
  }

  // Each point's mean over `size` neighbouring points, centred on it. Near an end of the series the window slides
  // inward and keeps its length, so the ends average as many points as the middle does.
  function movingAverage(values, size) {
    const window = Math.min(size, values.length);
    const sums = [0];
    values.forEach((value) => sums.push(sums[sums.length - 1] + value));
    return values.map((_, index) => {
      const start = Math.max(0, Math.min(values.length - window, index - Math.floor(window / 2)));
      return (sums[start + window] - sums[start]) / window;
    });
  }

  function drawChart(data, hasRun, bucketSeconds) {
    const container = byId('concurrency-chart');
    if (!container) return;
    points = data;
    layout = null;
    // A range with no run shows the note in place of the plot, so the note takes its own line and the
    // plot's 150 px floor leaves the box. The panel then ends under the note instead of holding a blank
    // box, which at a phone's width covers the page's first card.
    container.classList.toggle('cb-chart-empty', !points.length || !hasRun);
    renderKey(points.length && hasRun ? `Line: ${AVERAGES[range].name} average · Shade: peaks` : '');
    if (!points.length) {
      container.innerHTML = '<p class="cb-empty">No run records yet.</p>';
      return;
    }
    if (!hasRun) {
      container.innerHTML = '<p class="cb-empty">' + noRunNote() + '</p>';
      return;
    }
    const width = Math.max(240, container.clientWidth || 360);
    const height = CHART_HEIGHT;
    // The top margin holds the peak label above the maximum gridline; the bottom margin holds the day labels
    // below the zero line. The plot spans the two margins and 0 sits on its floor, where the area fill ends.
    const plotTop = 12;
    const plotBottom = height - 18;
    // Every drawn series holds a run, so its maximum is above zero and carries the gridline's axis label.
    const maximum = points.reduce((most, point) => Math.max(most, point.running), 0);
    const step = points.length > 1 ? (width - 2) / (points.length - 1) : 0;
    const xAt = (index) => 1 + index * step;
    const yAt = (value) => plotBottom - (plotBottom - plotTop) * (value / maximum);
    const pathThrough = (values) => values
      .map((value, index) => `${index === 0 ? 'M' : 'L'}${xAt(index).toFixed(1)},${yAt(value).toFixed(1)}`)
      .join('');
    const running = points.map((point) => point.running);
    const averages = movingAverage(running, Math.round(AVERAGES[range].seconds / bucketSeconds));
    const averagePath = pathThrough(averages);
    const area = `${pathThrough(running)}L${xAt(points.length - 1).toFixed(1)},${plotBottom}L1,${plotBottom}Z`;
    const first = points[0].t;
    const last = points[points.length - 1].t;
    const axisTop = `<line class="cb-grid" x1="1" y1="${yAt(maximum)}" x2="${width - 1}" y2="${yAt(maximum)}"></line>`
      + `<text class="cb-axis" x="1" y="${yAt(maximum) - 3}">${maximum}</text>`;
    container.innerHTML = `
      <svg width="${width}" height="${height}" viewBox="0 0 ${width} ${height}" role="img"
           aria-label="Running agents over the last ${range === 'all' ? 'recorded period' : range}">
        <line class="cb-grid" x1="1" y1="${yAt(0)}" x2="${width - 1}" y2="${yAt(0)}"></line>
        ${axisTop}
        <text class="cb-axis" x="1" y="${height - 4}">${dayLabel(first)}</text>
        <text class="cb-axis" x="${width - 1}" y="${height - 4}" text-anchor="end">${dayLabel(last)}</text>
        <path class="cb-area" d="${area}"></path>
        <path class="cb-line" d="${averagePath}"></path>
        <line class="cb-cursor" x1="0" y1="${plotTop}" x2="0" y2="${plotBottom}" visibility="hidden"></line>
        <circle class="cb-dot-mark" cx="0" cy="0" r="3" visibility="hidden"></circle>
      </svg>
      <div class="cb-ptip" hidden></div>`;
    layout = {width, step, xAt, yAt, averages, averageName: AVERAGES[range].name, box: container};
  }

  function showPointTip(clientX) {
    if (!layout || !points.length) return;
    const rect = layout.box.getBoundingClientRect();
    const offset = clientX - rect.left;
    const index = Math.max(0, Math.min(points.length - 1, Math.round((offset - 1) / (layout.step || 1))));
    const point = points[index];
    const x = layout.xAt(index);
    const y = layout.yAt(layout.averages[index]);
    const cursor = layout.box.querySelector('.cb-cursor');
    const mark = layout.box.querySelector('.cb-dot-mark');
    const tip = layout.box.querySelector('.cb-ptip');
    if (!cursor || !mark || !tip) return;
    cursor.setAttribute('x1', x.toFixed(1));
    cursor.setAttribute('x2', x.toFixed(1));
    cursor.setAttribute('visibility', 'visible');
    mark.setAttribute('cx', x.toFixed(1));
    mark.setAttribute('cy', y.toFixed(1));
    mark.setAttribute('visibility', 'visible');
    tip.textContent = `${instantLabel(point.t)} · peak ${point.running} (${point.manager} manager · ${point.worker} worker)\n`
      + `${layout.averageName} average of peaks: ${layout.averages[index].toFixed(1)}`;
    tip.hidden = false;
    // Keep the whole label inside the chart, so the panel's right edge never clips it.
    const half = tip.offsetWidth / 2;
    tip.style.left = `${Math.max(half + 2, Math.min(layout.width - half - 2, x)).toFixed(1)}px`;
    // The label stands 1.3 of its own height above `top` (.cb-ptip), so this floor keeps it under the chart's top edge.
    tip.style.top = `${Math.max(tip.offsetHeight * 1.3, y).toFixed(1)}px`;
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
    const rangeButton = closest(event, '#concurrency-panel .cb-range');
    if (rangeButton) {
      setRange(rangeButton.dataset.range);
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

  document.addEventListener('mousemove', (event) => {
    if (closest(event, '#concurrency-chart')) showPointTip(event.clientX);
  });

  document.addEventListener('mouseout', (event) => {
    const target = event.target instanceof Element ? event.target : null;
    const related = event.relatedTarget instanceof Node ? event.relatedTarget : null;
    const badge = target && target.closest('#concurrency-badge');
    if (badge && !(related && badge.contains(related))) {
      const tip = byId('concurrency-tip');
      if (tip) tip.hidden = true;
      return;
    }
    const chart = target && target.closest('#concurrency-chart');
    if (chart && !(related && chart.contains(related))) hidePointTip();
  });

  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'visible') refresh();
  });

  function poll() {
    if (document.visibilityState !== 'visible') return;
    // The chat page's poll waits out a reconnect's catch-up (page-timers.js); a page without that module has none.
    if (globalThis.deferDuringCatchup) globalThis.deferDuringCatchup('concurrency-badge', refresh);
    else refresh();
  }

  globalThis.ConcurrencyBadge = {
    refresh,
    refreshSoon,
  };

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', refresh);
  } else {
    refresh();
  }
  pollTimer = window.setInterval(poll, POLL_MS);
})();
