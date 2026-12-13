// ---------------------------------------------------------------------------
// The concurrency badge's own poll: a hidden tab makes no request until it is
// visible, and at most one request is in flight at a time.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const BADGE_JS = fs.readFileSync(
    path.join(__dirname, '..', 'static', 'js', 'concurrency-badge.js'), 'utf8');

const flush = () => new Promise((resolve) => setImmediate(resolve));

// The badge script loaded into a page with the given visibility. Requests answer only when the test says so.
function loadBadge({hidden}) {
  const listeners = new Map();
  const timers = [];
  const page = {requests: []};
  const document = {
    hidden,
    visibilityState: hidden ? 'hidden' : 'visible',
    readyState: 'complete',
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    dispatch(type) {
      (listeners.get(type) || []).forEach((fn) => fn());
    },
    getElementById: () => null,
    querySelector: () => null,
    querySelectorAll: () => [],
    createElement: () => ({style: {}, classList: {add() {}, remove() {}, toggle() {}}, setAttribute() {}}),
  };
  const context = {
    document,
    console: {error() {}, warn() {}, log() {}},
    window: {addEventListener() {}, setInterval: () => 0, clearInterval() {}, setTimeout: () => 0},
    setTimeout: (fn) => {
      timers.push(fn);
      return timers.length;
    },
    clearTimeout() {},
    fetch: (url) => new Promise((resolve, reject) => {
      page.requests.push({url, respond: (body) => resolve({ok: true, json: async () => body}), fail: reject});
    }),
    Date,
    Math,
    Number,
    String,
    Array,
    Object,
    JSON,
  };
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(BADGE_JS, context, {filename: 'concurrency-badge.js'});
  page.context = context;
  page.document = document;
  page.show = () => {
    document.hidden = false;
    document.visibilityState = 'visible';
    document.dispatch('visibilitychange');
  };
  page.hide = () => {
    document.hidden = true;
    document.visibilityState = 'hidden';
    document.dispatch('visibilitychange');
  };
  page.runTimers = () => timers.splice(0).forEach((fn) => fn());
  return page;
}

test('a hidden tab makes no badge request until it is visible, then makes one', async () => {
  const page = loadBadge({hidden: true});
  page.context.ConcurrencyBadge.refreshSoon();
  page.runTimers();
  await flush();
  assert.deepEqual(page.requests, [], 'a hidden tab makes no request');

  page.show();
  assert.equal(page.requests.length, 1, 'the badge refreshes once the tab is visible');
});

test('the badge keeps one request in flight, and a refresh during it queues exactly one more', async () => {
  const page = loadBadge({hidden: false});
  assert.equal(page.requests.length, 1, 'the load-time refresh is the first request');

  page.context.ConcurrencyBadge.refresh();
  page.context.ConcurrencyBadge.refresh();
  page.context.ConcurrencyBadge.refreshSoon();
  page.runTimers();
  assert.equal(page.requests.length, 1, 'no second request starts while the first is in flight');

  page.requests[0].respond({});
  await flush();
  assert.equal(page.requests.length, 2, 'the calls made in flight run as one queued request');

  page.requests[1].respond({});
  await flush();
  assert.equal(page.requests.length, 2, 'nothing else queued, so no third request');
});

// ---------------------------------------------------------------------------
// The open panel's parts: the badge at rest carries neither the panel's
// stylesheet nor the chart's script. The first open fetches both, and the
// panel shows once both have loaded.
// ---------------------------------------------------------------------------
const PANEL_STYLES = '/static/css/concurrency-badge-panel.css?v=v1';
const PANEL_CHART = '/static/js/concurrency-badge-chart.js?v=v1';
const CHART_JS = fs.readFileSync(
    path.join(__dirname, '..', 'static', 'js', 'concurrency-badge-chart.js'), 'utf8');

function loadBadgeWithPanel() {
  const listeners = new Map();
  const links = [];
  const scripts = [];
  const errors = [];
  const requests = [];
  const badge = {
    dataset: {panelStyles: PANEL_STYLES, panelChart: PANEL_CHART},
    attributes: {},
    setAttribute(name, value) { this.attributes[name] = value; },
  };
  const panel = {
    hidden: true,
    style: {},
    offsetParent: null,
    getBoundingClientRect: () => ({left: 0, width: 0}),
  };
  const tip = {hidden: true, textContent: '3 manager turns · 1 worker run'};
  const status = {hidden: true, textContent: ''};
  const document = {
    hidden: false,
    visibilityState: 'visible',
    readyState: 'complete',
    head: {appendChild(node) { (node.tagName === 'SCRIPT' ? scripts : links).push(node); }},
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    getElementById: (id) => (
      {'concurrency-badge': badge, 'concurrency-panel': panel, 'concurrency-tip': tip,
        'concurrency-status': status}[id] || null),
    querySelector: () => null,
    querySelectorAll: () => [],
    createElement: (tag) => ({tagName: tag.toUpperCase(), removed: false, remove() { this.removed = true; }}),
  };
  class Element {}
  const context = {
    document,
    Element,
    console: {error(...args) { errors.push(args.join(' ')); }, warn() {}, log() {}},
    window: {addEventListener() {}, setInterval: () => 0, clearInterval() {}, setTimeout: () => 0, innerWidth: 1024},
    setTimeout: () => 0,
    clearTimeout() {},
    fetch: (url) => {
      requests.push(url);
      return Promise.resolve({ok: true, json: async () => ({points: []})});
    },
    Date,
    Math,
    Number,
    String,
    Array,
    Object,
    JSON,
  };
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(BADGE_JS, context, {filename: 'concurrency-badge.js'});
  // One delegated event whose target matches one selector of the handlers.
  const dispatch = (type, selector) => {
    const target = new Element();
    target.closest = (name) => (name === selector ? target : null);
    (listeners.get(type) || []).forEach((fn) => fn({target}));
  };
  const click = (selector) => dispatch('click', selector);
  const hover = (selector) => dispatch('mouseover', selector);
  // The chart script runs once the browser has fetched it: its listeners and its global appear in the page.
  const runChartScript = () => vm.runInContext(CHART_JS, context, {filename: 'concurrency-badge-chart.js'});
  return {badge, panel, tip, status, links, scripts, errors, requests, click, hover, runChartScript};
}

test('at rest the badge fetches neither the panel stylesheet nor the chart script', async () => {
  const page = loadBadgeWithPanel();
  await flush();
  assert.deepEqual(page.links, [], 'no panel stylesheet at rest');
  assert.deepEqual(page.scripts, [], 'no chart script at rest');
});

test('the panel shows only once its stylesheet and chart script have loaded, and one of each serves every open', async () => {
  const page = loadBadgeWithPanel();
  page.click('#concurrency-badge');
  await flush();
  assert.deepEqual(page.links.map((link) => link.href), [PANEL_STYLES]);
  assert.deepEqual(page.scripts.map((script) => script.src), [PANEL_CHART]);
  assert.equal(page.panel.hidden, true, 'the panel waits for the rules it paints with');

  page.links[0].onload();
  await flush();
  assert.equal(page.panel.hidden, true, 'the panel also waits for the chart script');

  page.runChartScript();
  page.scripts[0].onload();
  await flush();
  assert.equal(page.panel.hidden, false);
  assert.equal(page.badge.attributes['aria-expanded'], 'true');

  page.click('#concurrency-close');
  assert.equal(page.panel.hidden, true);
  page.click('#concurrency-badge');
  await flush();
  assert.equal(page.links.length, 1, 'the second open reuses the loaded stylesheet');
  assert.equal(page.scripts.length, 1, 'the second open reuses the loaded chart script');
});

test('the open panel loads the history it draws once its chart script has run', async () => {
  const page = loadBadgeWithPanel();
  page.click('#concurrency-badge');
  await flush();
  page.links[0].onload();
  page.runChartScript();
  page.scripts[0].onload();
  await flush();
  assert.deepEqual(page.requests.filter((url) => url.startsWith('/api/concurrency/history')),
    ['/api/concurrency/history?range=7d']);
});

test('a panel stylesheet that fails still opens the panel, and the next open retries', async () => {
  const page = loadBadgeWithPanel();
  page.click('#concurrency-badge');
  await flush();
  page.links[0].onerror();
  page.runChartScript();
  page.scripts[0].onload();
  await flush();
  assert.equal(page.panel.hidden, false, 'the panel stays readable without its rules');
  assert.equal(page.links[0].removed, true, 'the failed link leaves the page');
  assert.match(page.errors[0], /concurrency badge: the badge panel stylesheet did not load/);

  page.click('#concurrency-close');
  page.click('#concurrency-badge');
  await flush();
  assert.deepEqual(page.links.map((link) => link.href), [PANEL_STYLES, PANEL_STYLES],
    'a failed link is dropped, so the next open asks again');
});

test('a chart script that fails still opens the panel, which says the history did not load', async () => {
  const page = loadBadgeWithPanel();
  page.click('#concurrency-badge');
  await flush();
  page.links[0].onload();
  page.scripts[0].onerror();
  await flush();
  assert.equal(page.panel.hidden, false, 'the panel opens without its chart');
  assert.equal(page.status.hidden, false);
  assert.equal(page.status.textContent, 'Could not load the history.');
  assert.match(page.errors[0], /concurrency badge: the badge panel chart script did not load/);

  page.click('#concurrency-close');
  page.click('#concurrency-badge');
  await flush();
  assert.deepEqual(page.scripts.map((script) => script.src), [PANEL_CHART, PANEL_CHART],
    'a failed script is dropped, so the next open asks again');
});

test('closing the panel while its parts travel cancels that open', async () => {
  const page = loadBadgeWithPanel();
  page.click('#concurrency-badge');
  await flush();
  page.click('#concurrency-close');
  page.links[0].onload();
  page.runChartScript();
  page.scripts[0].onload();
  await flush();
  assert.equal(page.panel.hidden, true, 'the closed panel does not reopen when the parts land');
});

test('a second badge click while the parts travel closes the badge instead of opening it', async () => {
  const page = loadBadgeWithPanel();
  page.click('#concurrency-badge');
  await flush();
  page.click('#concurrency-badge');
  page.links[0].onload();
  page.runChartScript();
  page.scripts[0].onload();
  await flush();
  assert.equal(page.panel.hidden, true, 'the second click toggled the badge shut');
  assert.notEqual(page.badge.attributes['aria-expanded'], 'true');
});

test('a hover during the wait leaves the tooltip hidden once the panel opens', async () => {
  const page = loadBadgeWithPanel();
  page.click('#concurrency-badge');
  await flush();
  page.hover('#concurrency-badge');
  assert.equal(page.tip.hidden, false, 'the hover tip paints while the panel is not up yet');

  page.links[0].onload();
  page.runChartScript();
  page.scripts[0].onload();
  await flush();
  assert.equal(page.panel.hidden, false);
  assert.equal(page.tip.hidden, true, 'the open panel hides the tip it would paint over');
});
