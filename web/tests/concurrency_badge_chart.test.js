// The concurrency chart's two paths over made-up histories: the area draws the points' own values, and the line draws
// their moving average. The module runs in a vm page whose chart box keeps the markup it is given.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const {historyAnswer, historyPoints} = require('./concurrency_badge_series');

const BADGE_JS = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'concurrency-badge.js'), 'utf8');
const BUCKET_SECONDS = {'24h': 60, '7d': 300, all: 3600};

const flush = () => new Promise((resolve) => setImmediate(resolve));

// The y values of the chart the module draws for `running`, one value per point, in the given range.
async function draw(range, running) {
  const listeners = new Map();
  const chart = {innerHTML: '', clientWidth: 400, classList: {toggle() {}}, querySelector: () => null};
  const key = {textContent: '', hidden: true};
  const nodes = {'concurrency-chart': chart, 'concurrency-key': key};
  const points = running.map((value, index) => (
    {t: new Date(Date.UTC(2030, 0, 1) + index * 60000).toISOString(), running: value, manager: 0, worker: value}));
  class Element {}
  const context = {
    Element,
    document: {
      readyState: 'complete',
      hidden: true,
      visibilityState: 'hidden',
      addEventListener(type, fn) { listeners.set(type, fn); },
      getElementById: (id) => nodes[id] || null,
      querySelectorAll: () => [],
    },
    window: {setInterval: () => 0},
    console,
    fetch: async () => ({ok: true, json: async () => historyAnswer(points, BUCKET_SECONDS[range])}),
  };
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(BADGE_JS, context, {filename: 'concurrency-badge.js'});
  const button = new Element();
  button.dataset = {range};
  button.closest = (selector) => (selector === '#concurrency-panel .cb-range' ? button : null);
  listeners.get('click')({target: button});
  await flush();
  const heights = (name) => [...chart.innerHTML.match(new RegExp(`class="${name}" d="([^"]*)"`))[1]
    .matchAll(/[ML][\d.]+,([\d.]+)/g)].map((match) => Number(match[1])).slice(0, running.length);
  const top = chart.innerHTML.match(/<text class="cb-axis" x="1" y="[\d.]+">(\d+)</)[1];
  // The zero line and the top gridline, in the chart's own pixels.
  const floor = 132;
  const ceiling = 12;
  const valuesOf = (name) => heights(name).map((y) => (floor - y) * Number(top) / (floor - ceiling));
  return {line: valuesOf('cb-line'), area: valuesOf('cb-area'), top: Number(top), key: key.textContent};
}

// A drawn y is rounded to a tenth of a pixel, so a value read back is off by under 0.1 for these scales.
function assertNear(actual, expected) {
  assert.equal(actual.length, expected.length);
  actual.forEach((value, index) => assert.ok(Math.abs(value - expected[index]) < 0.1,
    `point ${index}: ${value} is not ${expected[index]}`));
}

const mean = (values) => values.reduce((sum, value) => sum + value, 0) / values.length;

test('a constant series averages to itself', async () => {
  const chart = await draw('24h', Array(100).fill(7));
  assertNear(chart.line, Array(100).fill(7));
});

test('a single spike keeps its height in the peaks and the scale, and the line spreads it over the window', async () => {
  const running = Array(100).fill(0);
  running[50] = 60;
  const chart = await draw('24h', running);
  assert.equal(chart.top, 60);
  assertNear(chart.area, running);
  // 30 one-minute buckets hold the spike, each carrying a thirtieth of it.
  assertNear(chart.line, running.map((_, index) => (index >= 36 && index <= 65 ? 2 : 0)));
});

test('the first and last points of All average exactly 24 buckets', async () => {
  const running = Array.from({length: 100}, (_, index) => index);
  const chart = await draw('all', running);
  assertNear([chart.line[0], chart.line.at(-1)], [mean(running.slice(0, 24)), mean(running.slice(-24))]);
  assert.equal(chart.key, 'Line: 1-day average · Shade: peaks');
});

test('a series shorter than the window draws one constant line', async () => {
  const chart = await draw('7d', [1, 2, 6]);
  assertNear(chart.line, [3, 3, 3]);
});

test('over 2,095 hourly points the line turns far less often than the points do', async () => {
  const running = historyPoints(2095, 3600, 1).map((point) => point.running);
  const chart = await draw('all', running);
  const turns = (values) => {
    const moves = values.slice(1).map((value, index) => Math.sign(value - values[index])).filter(Boolean);
    return moves.slice(1).filter((move, index) => move !== moves[index]).length;
  };
  const counts = {points: turns(chart.area), line: turns(chart.line)};
  console.log(`direction changes: points ${counts.points}, line ${counts.line}`);
  assert.ok(counts.line * 2 < counts.points, JSON.stringify(counts));
});
