// The explain button is registered by the page's first render, not by the explain module that loads after the
// document. These tests hold three cases: the first build of a round group carries the button (before its rating
// buttons); a module that lands on a parsed document writes no node of the rounds built before it; and a module that
// lands while the document still parses leaves both to the page.
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic, readStatic, runIconModule, FOR_YOU_RULE} = require('./lib/static_sources');
const {makeChatRenderContext} = require('./chat_rendering_context_stub');

const EXPLAIN_BUTTON_JS = readPackageStatic('features', 'explain', 'explain-button.js');
const EXPLAIN_JS = readPackageStatic('features', 'explain', 'explain.js');

// The chat render sequence of the page, with the explain button module loaded after rendering.js the way the page
// part loads it (before the first render). A rating stub gives the group a second button to order against.
function loadFirstRender({ratingHtml = ''} = {}) {
  const context = makeChatRenderContext();
  vm.createContext(context);
  vm.runInContext(readStatic('utils.js'), context, {filename: 'utils.js'});
  runIconModule(context);
  vm.runInContext(readStatic('chat/namespace.js'), context, {filename: 'chat/namespace.js'});
  context.FOR_YOU_RULE = FOR_YOU_RULE;
  vm.runInContext(readStatic('chat/shared.js'), context, {filename: 'chat/shared.js'});
  context.Chat.renderRoundRatingButtons = () => ratingHtml;
  context.Chat.markFileLinks = () => {};
  vm.runInContext(readStatic('chat/rendering.js'), context, {filename: 'chat/rendering.js'});
  vm.runInContext(readStatic('chat/rendering-messages.js'), context, {filename: 'chat/rendering-messages.js'});
  vm.runInContext(EXPLAIN_BUTTON_JS, context, {filename: 'explain-button.js'});
  return context;
}

function load({readyState = 'complete', sessionId = 'sid-1', statuses = {}, button = null, groups = null} = {}) {
  const inserted = [];
  const repainted = [];
  const statusFetches = [];
  const wsHandlers = new Map();
  let separatorButton = null;
  const roundGroups = groups || [];
  const context = {
    Chat: {
      escapeHtmlAttr: (value) => String(value == null ? '' : value),
      registerSeparatorButton: (render) => { separatorButton = render; },
      registerSeparatorPanel: () => ({}),
      repaintRoundButtons: (root) => repainted.push(root),
      wire: (globals, chatOnly) => Object.assign(context, globals, chatOnly || {}),
    },
    document: {
      readyState,
      addEventListener() {},
      querySelector: () => null,
      // The round groups the page built before this module landed; a parsing document has none yet.
      querySelectorAll: (selector) => {
        if (selector === '.explain-toggle[data-explain-state]') return button ? [button] : [];
        return readyState !== 'loading' && selector === '.round-buttons[data-round-event-index]' ? roundGroups : [];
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
  vm.runInContext(EXPLAIN_BUTTON_JS, context, {filename: 'explain-button.js'});
  vm.runInContext(EXPLAIN_JS, context, {filename: 'explain.js'});
  return {inserted, repainted, statusFetches, wsHandlers, separatorButton};
}

test('the first build of a round group carries the explain button, before its rating buttons', () => {
  const context = loadFirstRender({ratingHtml: '<button data-round-rating class="round-rating-btn"></button>'});
  const group = context.Chat.buildRoundButtonGroup('sid-1', {event_index: 7, id: 'round-7', kind: 'turn_end'});
  const html = group.innerHTML;
  assert.match(html, /class="explain-toggle/);
  assert.ok(html.indexOf('explain-toggle') < html.indexOf('data-round-rating'));
});

test('the explain button names no handler: the page delegates its click to the module', () => {
  const context = loadFirstRender();
  const group = context.Chat.buildRoundButtonGroup('sid-1', {event_index: 7, id: 'round-7', kind: 'turn_end'});
  assert.doesNotMatch(group.innerHTML, /onclick/);
  assert.match(group.innerHTML, /data-session-id="sid-1" data-explain-event="7"/);
});

test('a module that lands on a parsed document writes no node of the rounds built before it', () => {
  // The round the first render built holds its button already; the module adds nothing to it and repaints nothing.
  const group = {dataset: {roundEventIndex: '7'}, querySelector: () => null, insertAdjacentHTML() {}, appendChild() {}};
  const {inserted, repainted, statusFetches} = load({groups: [group]});
  assert.equal(inserted.length, 0);
  assert.equal(repainted.length, 0);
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
