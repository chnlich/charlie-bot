// The concurrency panel in a headless Chrome over made-up histories: the two paths, the key and the pointer label of
// each range, and the note of a range where no agent ran.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {historyAnswer, historyPoints} = require('./concurrency_badge_series');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {until} = require('./session_page_fixture');

const WEB_DIR = path.join(__dirname, '..');
const read = (...parts) => fs.readFileSync(path.join(WEB_DIR, ...parts), 'utf8');
// Each range's points, their bucket, the average's window in points and its name.
const RANGES = [
  {range: '24h', count: 1440, bucket: 60, window: 30, name: '30-min'},
  {range: '7d', count: 2016, bucket: 300, window: 24, name: '2-hour'},
  {range: 'all', count: 2095, bucket: 3600, window: 24, name: '1-day'},
];
const HISTORIES = Object.fromEntries(
  RANGES.map(({range, count, bucket}) => [range, historyAnswer(historyPoints(count, bucket, count), bucket)]));
let emptyHistory = false;

// The badge partial as a standalone page carries it: the markup, its at-rest sheet and the module.
function pageHtml() {
  const partial = read('templates', 'partials', 'concurrency_badge.html')
    .split('{% if concurrency_badge_markup_only %}')[0]
    .replace(/\{#[\s\S]*?-#\}/g, '')
    .replace("{% include 'css/concurrency-badge.css' %}", () => read('static', 'css', 'concurrency-badge.css'))
    .replace(/\?v=\{\{[^}]*\}\}/, '')
    .replace(/\{\{[^}]*\}\}/g, '');
  return '<!doctype html><meta charset="utf-8"><body style="margin:0;padding:26px 24px;font:14px sans-serif">'
    + partial + '<script src="/badge.js"></script>';
}

let server = null;
let chrome = null;
let profileDir = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'concurrency-chart-'));
  chrome = await launchChrome(profileDir, '411,830');
  server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://localhost');
    const send = (type, body) => {
      res.writeHead(200, {'Content-Type': type});
      res.end(body);
    };
    if (url.pathname === '/') return send('text/html; charset=utf-8', pageHtml());
    if (url.pathname === '/badge.js') return send('text/javascript', read('static', 'js', 'concurrency-badge.js'));
    if (url.pathname.endsWith('.css')) return send('text/css', read('static', 'css', path.basename(url.pathname)));
    if (url.pathname === '/api/concurrency/now') return send('application/json', '{"running":3}');
    if (url.pathname !== '/api/concurrency/history') {
      res.writeHead(404);
      return res.end();
    }
    const range = url.searchParams.get('range');
    const history = emptyHistory
      ? {...HISTORIES[range], peak: null, points: HISTORIES[range].points.map((point) => ({...point, running: 0}))}
      : HISTORIES[range];
    return send('application/json', JSON.stringify(history));
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
});

after(async () => {
  if (chrome !== null) await stopChrome(chrome);
  if (server !== null) {
    server.closeAllConnections();
    server.close();
  }
  if (profileDir !== null) fs.rmSync(profileDir, {recursive: true, force: true});
});

async function withPanel(run) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  try {
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await page.send('Emulation.setDeviceMetricsOverride',
      {width: 411, height: 830, deviceScaleFactor: 1, mobile: false});
    await page.send('Page.navigate', {url: `http://127.0.0.1:${server.address().port}/`});
    await until(() => page.evaluate('!!globalThis.ConcurrencyBadge'), 'the badge module', 30000);
    await page.evaluate(`document.getElementById('concurrency-badge').click()`);
    await run(page);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId});
  }
}

// The panel's form of an instant, "Mar 15, 04:05", in the time zone the test and its browser share.
const instant = (iso) => new Date(iso).toLocaleString('en-US',
  {month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit', hourCycle: 'h23'});

// Moves the pointer onto the chart's point `index` and returns what the chart shows there.
function pointAt(page, index, count) {
  return page.evaluate(`(() => {
    const chart = document.getElementById('concurrency-chart');
    const box = chart.getBoundingClientRect();
    const width = Number(chart.querySelector('svg').getAttribute('width'));
    const clientX = box.left + 1 + ${index} * (width - 2) / ${count - 1};
    chart.dispatchEvent(new MouseEvent('mousemove', {bubbles: true, clientX}));
    const tip = chart.querySelector('.cb-ptip').getBoundingClientRect();
    return {
      text: chart.querySelector('.cb-ptip').textContent,
      insideChart: tip.left >= box.left && tip.right <= box.right && tip.top >= box.top,
      lineVertices: chart.querySelector('.cb-line').getAttribute('d').split(/[ML]/).length - 1,
      areaPath: chart.querySelector('.cb-area').getAttribute('d'),
      linePath: chart.querySelector('.cb-line').getAttribute('d'),
      dot: Number(chart.querySelector('.cb-dot-mark').getAttribute('cy')),
    };
  })()`);
}

test('each range draws the peaks and their average, names both, and labels a point with both numbers', async () => {
  await withPanel(async (page) => {
    for (const {range, count, window, name} of RANGES) {
      await page.evaluate(`document.querySelector('[data-range="${range}"]').click()`);
      await until(() => page.evaluate(`document.getElementById('concurrency-key').textContent.includes('${name}')`),
        `the ${range} chart`, 30000);
      const {points, peak} = HISTORIES[range];
      const shown = await pointAt(page, Math.floor(count / 3), count);
      // A pixel holds several points, so the label's instant says which one the pointer took.
      const index = points.findIndex((each) => shown.text.startsWith(`${instant(each.t)} ·`));
      const point = points[index];
      const start = index - window / 2;
      const average = points.slice(start, start + window).reduce((sum, each) => sum + each.running, 0) / window;
      if (range === 'all') await saveProofScreenshot(page);
      assert.equal(await page.evaluate(`document.getElementById('concurrency-key').textContent`),
        `Line: ${name} average · Shade: peaks`);
      const [first, second] = shown.text.split('\n');
      assert.ok(first.endsWith(`· peak ${point.running} (${point.manager} manager · ${point.worker} worker)`), first);
      assert.equal(second, `${name} average of peaks: ${average.toFixed(1)}`);
      assert.ok(shown.insideChart, `${range}: the label stays inside the chart`);
      // The chart plots 0 at y=132 and the peak at y=12: the dot is on the average, and the area on the point.
      const yAt = (value) => (132 - 120 * value / peak.running).toFixed(1);
      assert.equal(shown.dot.toFixed(1), yAt(average));
      assert.equal(shown.lineVertices, count);
      assert.equal(shown.areaPath.match(/[\d.]+,[\d.]+/g)[index].split(',')[1], yAt(point.running));
      assert.equal(shown.linePath.match(/[\d.]+,[\d.]+/g)[index].split(',')[1], yAt(average));
    }
  });
});

test('a range where no agent ran shows only its note', async () => {
  emptyHistory = true;
  await withPanel(async (page) => {
    await until(() => page.evaluate(`document.getElementById('concurrency-chart').textContent.includes('No agent ran')`),
      'the note', 30000);
    assert.deepEqual(await page.evaluate(`[document.getElementById('concurrency-key').offsetWidth,
      document.querySelector('#concurrency-chart svg') === null]`), [0, true]);
  });
});
