// The concurrency badge's chart: the history that the open panel draws, its range buttons, its point tips and its peak
// label. The badge script (concurrency-badge.js) fetches this file on the panel's first open, next to the panel's
// stylesheet, so a page load never pays for the chart's code. The history comes from /api/concurrency/history; the
// server owns the counting (rust/crates/runtime/session-api/src/concurrency.rs).
(function () {
  if (globalThis.ConcurrencyBadgeChart) return;

  const HISTORY_URL = '/api/concurrency/history';
  const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
  const CHART_HEIGHT = 150;

  let range = '7d';
  let requestSeq = 0;
  let points = [];
  let layout = null;

  function byId(name) {
    return document.getElementById(name);
  }

  // The nearest element a delegated event names, or null for an event whose target is not an element.
  function closest(event, selector) {
    return event.target instanceof Element ? event.target.closest(selector) : null;
  }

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
        drawChart(history.points || [], history.peak != null);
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

  function drawChart(data, hasRun) {
    const container = byId('concurrency-chart');
    if (!container) return;
    points = data;
    layout = null;
    // A range with no run shows the note in place of the plot, so the note takes its own line and the
    // plot's 150 px floor leaves the box. The panel then ends under the note instead of holding a blank
    // box, which at a phone's width covers the page's first card.
    container.classList.toggle('cb-chart-empty', !points.length || !hasRun);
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
    const segments = points.map((point, index) => `${index === 0 ? 'M' : 'L'}${xAt(index).toFixed(1)},${yAt(point.running).toFixed(1)}`);
    const area = `${segments.join('')}L${xAt(points.length - 1).toFixed(1)},${plotBottom}L1,${plotBottom}Z`;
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
        <path class="cb-line" d="${segments.join('')}"></path>
        <line class="cb-cursor" x1="0" y1="${plotTop}" x2="0" y2="${plotBottom}" visibility="hidden"></line>
        <circle class="cb-dot-mark" cx="0" cy="0" r="3" visibility="hidden"></circle>
      </svg>
      <div class="cb-ptip" hidden></div>`;
    layout = {width, height, plotTop, plotBottom, step, xAt, yAt, box: container, svg: container.querySelector('svg')};
  }

  function showPointTip(clientX) {
    if (!layout || !points.length) return;
    const rect = layout.box.getBoundingClientRect();
    const offset = clientX - rect.left;
    const index = Math.max(0, Math.min(points.length - 1, Math.round(offset / (layout.step || 1))));
    const point = points[index];
    const x = layout.xAt(index);
    const y = layout.yAt(point.running);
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
    tip.textContent = `${instantLabel(point.t)} · ${point.running} running (${point.manager} manager · ${point.worker} worker)`;
    tip.hidden = false;
    // Keep the whole label inside the chart, so the panel's right edge never clips it.
    const half = tip.offsetWidth / 2;
    tip.style.left = `${Math.max(half + 2, Math.min(layout.width - half - 2, x)).toFixed(1)}px`;
    tip.style.top = `${Math.max(28, y).toFixed(1)}px`;
  }

  document.addEventListener('click', (event) => {
    const rangeButton = closest(event, '#concurrency-panel .cb-range');
    if (rangeButton) setRange(rangeButton.dataset.range);
  });

  document.addEventListener('mousemove', (event) => {
    if (closest(event, '#concurrency-chart')) showPointTip(event.clientX);
  });

  document.addEventListener('mouseout', (event) => {
    const target = event.target instanceof Element ? event.target : null;
    const related = event.relatedTarget instanceof Node ? event.relatedTarget : null;
    const chart = target && target.closest('#concurrency-chart');
    if (chart && !(related && chart.contains(related))) ConcurrencyBadge.hidePointTip();
  });

  globalThis.ConcurrencyBadgeChart = {
    loadHistory,
  };
})();
