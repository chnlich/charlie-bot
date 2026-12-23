// Returning from a session to the no-session URL redraws the page in place.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const SOURCE = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'app.js'), 'utf8');

test('back to the no-session URL renders the no-session view without a full reload', () => {
  const windowListeners = new Map();
  const documentListeners = new Map();
  const messages = {scrollTop: 0, scrollHeight: 10};
  const rendered = [];
  let reloads = 0;
  const context = {
    document: {
      addEventListener: (type, listener) => documentListeners.set(type, listener),
      getElementById: (id) => id === 'messages' ? messages : null,
      body: {dataset: {}},
    },
    location: {search: '?session=session-a', reload: () => { reloads += 1; }},
    window: null,
    URLSearchParams,
    SESSION_ID: 'session-a',
    SESSION_BOOTSTRAP: {},
    DRAFT_KEY: null,
    switching: false,
    statusPollMs: 3000,
    Chat: {activeTurnEngineFor: () => null},
    postProcessRenderedMessages: () => {},
    initScrollPagination: () => {},
    startPageTimer: () => {},
    scheduleLazySessionDataLoad: () => {},
    onPageResume: () => {},
    resumeThinkingIfMidThought: () => {},
    ensureActiveSessionViewPolling: () => {},
    renderNoActiveSessionView: () => rendered.push('no-session'),
    windowAddEventListener: (type, listener) => windowListeners.set(type, listener),
  };
  context.window = {
    addEventListener: context.windowAddEventListener,
  };
  vm.createContext(context);
  vm.runInContext(SOURCE, context, {filename: 'app.js'});
  context.initPage();

  context.location.search = '';
  windowListeners.get('popstate')();

  assert.deepEqual(rendered, ['no-session']);
  assert.equal(reloads, 0);
  assert.equal(messages.scrollTop, 10);
});

// A page on an older web protocol reloads once (websocket.js); the next boot restores what was typed and not sent.
test('boot restores the unsent draft a reload left in storage', () => {
  const input = {value: ''};
  const context = {
    document: {
      addEventListener: () => {},
      getElementById: (id) => id === 'msg-input' ? input : null,
      body: {dataset: {}},
    },
    location: {search: '?session=session-a'},
    window: {addEventListener: () => {}},
    URLSearchParams,
    SESSION_ID: 'session-a',
    SESSION_BOOTSTRAP: {},
    DRAFT_KEY: 'draft-session-a',
    localStorage: {getItem: (key) => key === 'draft-session-a' ? 'half typed' : null},
    autoResize: () => {},
    switching: false,
    statusPollMs: 3000,
    Chat: {activeTurnEngineFor: () => null},
    postProcessRenderedMessages: () => {},
    initScrollPagination: () => {},
    startPageTimer: () => {},
    scheduleLazySessionDataLoad: () => {},
    onPageResume: () => {},
    resumeThinkingIfMidThought: () => {},
    ensureActiveSessionViewPolling: () => {},
  };
  vm.createContext(context);
  vm.runInContext(SOURCE, context, {filename: 'app.js'});
  context.initPage();

  assert.equal(input.value, 'half typed');
});
