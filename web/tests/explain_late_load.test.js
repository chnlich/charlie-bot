// The chat page fetches the explain module after its document, so the module lands on rounds whose button groups
// were built before it registered anything. These tests hold the two cases: a parsed document, where the module adds
// its button to the rendered rounds and reads the shown session's statuses itself, and a document still parsing,
// where the page's own render adds the button and the module's session-data-load listener reads the statuses.
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic, runIconModule} = require('./read_static');

const EXPLAIN_JS = readPackageStatic('features', 'explain', 'explain.js');

function load({readyState = 'complete', sessionId = 'sid-1', statuses = {}, button = null, ratingButton = null} = {}) {
  const inserted = [];
  const repainted = [];
  const statusFetches = [];
  const wsHandlers = new Map();
  let separatorButton = null;
  const group = {
    dataset: {roundEventIndex: '7'},
    querySelector: (selector) => (ratingButton !== null && selector === '[data-round-rating]' ? ratingButton : null),
    insertAdjacentHTML(position, html) {
      inserted.push({position, html});
    },
  };
  const context = {
    Chat: {
      escapeHtmlAttr: (value) => String(value == null ? '' : value),
      escapeJsSingleQuoted: (value) => String(value).replace(/\\/g, '\\\\').replace(/'/g, '\\\''),
      registerSeparatorButton: (render) => { separatorButton = render; },
      registerSeparatorPanel: () => ({}),
      repaintRoundButtons: (root) => repainted.push(root),
      wire: (globals, chatOnly) => Object.assign(context, globals, chatOnly || {}),
    },
    document: {
      readyState,
      addEventListener() {},
      querySelector: () => null,
      // The rendered round group is what a parsed document holds; a parsing one holds only its button groups' absence.
      querySelectorAll: (selector) => {
        if (selector === '.explain-toggle[data-explain-state]') return button ? [button] : [];
        return readyState !== 'loading' && selector === '.round-buttons[data-round-event-index]' ? [group] : [];
      },
    },
    registerWsMessageHandler: (type, handler) => { wsHandlers.set(type, handler); },
    viewRequestSignal: () => undefined,
    fetch: async (url) => {
      statusFetches.push(url);
      return {ok: true, json: async () => statuses};
    },
    console: {error: () => {}},
    SESSION_ID: sessionId,
  };
  context.globalThis = context;
  vm.createContext(context);
  runIconModule(context);
  vm.runInContext(EXPLAIN_JS, context, {filename: 'explain.js'});
  return {inserted, repainted, statusFetches, wsHandlers, separatorButton};
}

test('a module that lands on a parsed document adds its button to the rendered rounds', () => {
  const {inserted, repainted} = load();
  assert.equal(inserted.length, 1);
  assert.equal(inserted[0].position, 'beforeend');
  assert.match(inserted[0].html, /class="explain-toggle/);
  assert.match(inserted[0].html, /explainSession\('sid-1', 7\)/);
  assert.equal(repainted.length, 1);
});

test('a module that lands on a rendered round with rating buttons puts its button before them', () => {
  // A fresh group orders its buttons as the separator buttons registered, then the ratings; the late button keeps that order.
  const inserted = [];
  const ratingButton = {insertAdjacentHTML(position, html) { inserted.push({position, html, on: 'rating'}); }};
  load({ratingButton});
  assert.equal(inserted.length, 1);
  assert.equal(inserted[0].on, 'rating');
  assert.equal(inserted[0].position, 'beforebegin');
});

test('a module that lands on a parsed document reads the shown session statuses itself', () => {
  const {statusFetches} = load();
  assert.deepEqual(statusFetches, ['/api/sessions/sid-1/explain/status']);
});

test('a module that lands while the document still parses leaves both to the page', () => {
  const {inserted, repainted, statusFetches} = load({readyState: 'loading'});
  assert.equal(inserted.length, 0);
  assert.equal(repainted.length, 0);
  assert.equal(statusFetches.length, 0);
});

// A round's explain button as the page holds it: every write to it is recorded.
function explainButton(state, group, writes) {
  return {
    dataset: new Proxy({explainState: state}, {
      set(target, key, value) {
        writes.push(`dataset.${key}`);
        target[key] = value;
        return true;
      },
    }),
    classList: {
      add: () => writes.push('classList.add'),
      remove: () => writes.push('classList.remove'),
    },
    set innerHTML(_html) {
      writes.push('innerHTML');
    },
    closest: () => group,
  };
}

// The module's status load runs on its own fetch; the test lets that fetch's answer land.
const settle = () => new Promise((resolve) => setImmediate(resolve));

test('a status load that repeats a round state writes no node of that round', async () => {
  const writes = [];
  const group = {dataset: {roundEventIndex: '7'}, querySelector: () => null, insertAdjacentHTML() {}};
  load({button: explainButton('none', group, writes), statuses: {}});
  await settle();
  assert.deepEqual(writes, []);
});

test('a status load that changes a round state paints that round', async () => {
  const writes = [];
  const group = {dataset: {roundEventIndex: '7'}, querySelector: () => null, insertAdjacentHTML() {}};
  const button = explainButton('none', group, writes);
  load({button, statuses: {7: {state: 'ready'}}});
  await settle();
  assert.equal(button.dataset.explainState, 'ready');
});

test('a state outside the state table throws instead of painting a fallback', () => {
  const {wsHandlers, separatorButton} = load();
  // `constructor` is an inherited property name, so a bare table lookup would answer it.
  wsHandlers.get('explain_status')({upto: 7, state: 'constructor', backend: 'test'});
  assert.throws(() => separatorButton('sid-1', 7), /unknown explain state: constructor/);
});
