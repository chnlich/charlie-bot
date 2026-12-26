// An open page through a config change: the status poll names the page's config fingerprint, and an answer that
// carries newer model tables replaces the page's tables and repaints what reads them.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const {runIconModule, loadScripts} = require('./lib/static_sources');

const TABLES_SOURCE = path.join(__dirname, '..', 'static', 'js', 'model-tables.js');

const option = (id, label) => ({id, label, type: 'kind'});

// The tables as the status answer carries them, for the given options; `hidden` ids leave the pickers.
function tables(options, {hidden = []} = {}) {
  return {
    backend_options: options,
    backend_pools: [],
    labels: Object.fromEntries(options.map((o) => [o.id, {'': [o.label, o.label]}])),
    picker_entries: options.filter((o) => !hidden.includes(o.id)).map(({id, label}) => ({id, label})),
    default_backend_id: options[0].id,
    backend_compact: {kind: {manual: true, hint: ''}},
  };
}

function makeBadge() {
  // One select per markup write, as the DOM makes one.
  let html = '';
  const badge = {textContent: '', select: null};
  Object.defineProperty(badge, 'innerHTML', {
    get: () => html,
    set: (markup) => {
      html = markup;
      badge.select = {addEventListener() {}};
    },
  });
  badge.querySelector = () => badge.select;
  return badge;
}

function loadPage({backend, config}) {
  const badge = makeBadge();
  const requested = [];
  const before = tables([option('model-a', 'Model A'), option('model-b', 'Model B')]);
  const listeners = {};
  const context = {
    CustomEvent,
    SESSION_ID: 'session-a',
    SHELL_CONFIG: 'old',
    ACTIVE_SESSION_BACKEND: backend,
    ACTIVE_BACKEND_ID: backend,
    BACKEND_OPTIONS: Object.fromEntries(before.backend_options.map((o) => [o.id, o.label])),
    BACKEND_TYPES: {},
    BACKEND_COMPACT: {},
    BACKEND_POOLS: [],
    BACKEND_LABELS: before.labels,
    BACKEND_PICKER_ENTRIES: before.picker_entries,
    DEFAULT_BACKEND_ID: 'model-a',
    console: {error: (...args) => assert.fail(args.join(' '))},
    navigator: {},
    document: {
      getElementById: (id) => (id === 'backend-badge' ? badge : null),
      querySelectorAll: () => [],
      addEventListener: (type, listener) => { listeners[type] = listener; },
      dispatchEvent: (event) => listeners[event.type]?.(event),
    },
    fetch: async (url) => {
      requested.push(url);
      return {ok: true, json: async () => ({token: '1-1', rows: {}, gone: [], config})};
    },
  };
  context.window = context;
  vm.createContext(context);
  runIconModule(context);
  loadScripts(context, ['sidebar/namespace.js', 'chat/namespace.js', 'chat/shared.js', 'session-header.js',
    'sidebar/owed-read.js', 'sidebar/status.js']);
  if (fs.existsSync(TABLES_SOURCE)) loadScripts(context, ['model-tables.js']);
  context.currentFilter = 'all';
  context.sidebarRowsRefreshable = () => false;
  return {context, badge, requested};
}

test('a status answer with new tables renames the open session\'s model and lists the added one', async () => {
  const config = {
    fingerprint: 'new',
    tables: tables([option('model-a', 'Model A2'), option('model-c', 'Model C'), option('model-h', 'Hidden')],
        {hidden: ['model-h']}),
  };
  const {context, badge, requested} = loadPage({backend: 'model-c', config});
  context.setSwitchableBackends(['model-c', 'model-a', 'model-b']);
  context.updateActiveBackendBadges();
  assert.match(badge.innerHTML, /model-c \(not in config\)/);

  await context.pollSessionStatus();

  assert.ok(requested[0].includes('config=old'), requested[0]);
  assert.equal(context.BACKEND_OPTIONS['model-c'], 'Model C');
  assert.ok(!badge.innerHTML.includes('not in config'), badge.innerHTML);
  assert.deepEqual([...badge.innerHTML.matchAll(/value="([^"]+)"/g)].map((m) => m[1]), ['model-a', 'model-c']);

  await context.pollSessionStatus();
  assert.ok(requested[1].includes('config=new'), requested[1]);
});

test('a model removed from the config is marked on the session that uses it', async () => {
  const config = {fingerprint: 'new', tables: tables([option('model-a', 'Model A')])};
  const {context, badge} = loadPage({backend: 'model-b', config});
  context.setSwitchableBackends(['model-a', 'model-b']);
  context.updateActiveBackendBadges();

  await context.pollSessionStatus();

  assert.match(badge.innerHTML, /model-b \(not in config\)/);
});

test('a switch the user is in keeps its options through a config change until it loses focus', async () => {
  const config = {fingerprint: 'new', tables: tables([option('model-a', 'Model A2'), option('model-b', 'Model B')])};
  const {context, badge} = loadPage({backend: 'model-a', config});
  context.setSwitchableBackends(['model-a', 'model-b']);
  context.updateActiveBackendBadges();
  const open = badge.select;
  context.document.activeElement = open;

  await context.pollSessionStatus();
  assert.equal(badge.select, open);
  assert.ok(!badge.innerHTML.includes('Model A2'));

  context.document.activeElement = null;
  open.onblur();
  assert.ok(badge.innerHTML.includes('Model A2'), badge.innerHTML);
});

test('removing the last alternative waits for the focused switch to lose focus', async () => {
  const config = {fingerprint: 'new', tables: tables([option('model-a', 'Model A')])};
  const {context, badge} = loadPage({backend: 'model-a', config});
  context.setSwitchableBackends(['model-a', 'model-b']);
  context.updateActiveBackendBadges();
  const open = badge.select;
  context.document.activeElement = open;

  await context.pollSessionStatus();

  assert.equal(badge.textContent, '');
  context.document.activeElement = null;
  open.onblur();
  assert.equal(badge.textContent, 'Model A');
});
