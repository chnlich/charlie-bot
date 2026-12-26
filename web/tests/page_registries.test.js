// ---------------------------------------------------------------------------
// The core registration entries a package page part uses: registerTab
// (tabs.js), registerWsMessageHandler (websocket.js),
// Chat.registerMessagePostProcessor and Chat.registerMessageRoleRenderer
// (chat/rendering.js) and Chat.registerFileLinkFamily (chat/file-links.js).
// Each package registers its tab, its event types and its chat rendering
// through them, so deleting a package leaves no name of it in the core files.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const { readPackageStatic, createVmContext } = require('./lib/static_sources');
const { loadChatRendering } = require('./chat_rendering_context_stub');
const { loadWebsocketContext } = require('./websocket_context_stub');

function fakeElement(id) {
  const classes = new Set();
  return {
    id,
    style: {},
    classList: {
      add: (...names) => names.forEach((name) => classes.add(name)),
      remove: (...names) => names.forEach((name) => classes.delete(name)),
      contains: (name) => classes.has(name),
      toggle: (name, force) => (force ? classes.add(name) : classes.delete(name)),
    },
  };
}

function loadTabsContext({isMobile = false} = {}) {
  const elements = new Map(
      ['tab-chat', 'btn-chat', 'btn-pkg'].map((id) => [id, fakeElement(id)]));
  const calls = [];
  const context = {
    document: {getElementById: (id) => elements.get(id) || null},
    platform: {isMobile},
  };
  context.globalThis = context;
  createVmContext(context, ['tabs.js']);
  return {context, elements, calls};
}

function packageTab(calls, overrides = {}) {
  return {
    id: 'pkg',
    showsChat: true,
    fullScreenOnMobile: true,
    keepOnSessionSwitch: true,
    onShow: () => calls.push('pkg.onShow'),
    onHide: () => calls.push('pkg.onHide'),
    ...overrides,
  };
}

test('registerTab refuses an incomplete entry and a second entry for one id', () => {
  const {context, calls} = loadTabsContext();
  const {onHide, ...withoutOnHide} = packageTab(calls);

  assert.throws(() => context.registerTab(withoutOnHide), /Invalid tab registration/);
  assert.throws(() => context.registerTab(packageTab(calls, {id: 'chat'})), /Duplicate tab: chat/);
  assert.throws(() => context.switchTab('pkg'), /Unknown tab: pkg/);
});

test('switchTab shows the chosen tab, hides every other, and marks its button', () => {
  const {context, elements, calls} = loadTabsContext();
  context.registerTab(packageTab(calls));

  context.switchTab('pkg');
  const afterShow = [...calls];
  context.switchTab('chat');

  assert.deepEqual(afterShow, ['pkg.onShow']);
  assert.ok(calls.includes('pkg.onHide'));
  assert.equal(elements.get('tab-chat').classList.contains('hidden'), false);
  assert.ok(elements.get('btn-chat').classList.contains('bg-blue-600/20'));
  assert.ok(elements.get('btn-pkg').classList.contains('text-slate-400'));
});

test('a full-screen tab hides the chat column on a phone and keeps it on a desktop', () => {
  const desktop = loadTabsContext({isMobile: false});
  const phone = loadTabsContext({isMobile: true});
  desktop.context.registerTab(packageTab(desktop.calls));
  phone.context.registerTab(packageTab(phone.calls));

  desktop.context.switchTab('pkg');
  phone.context.switchTab('pkg');

  assert.equal(desktop.elements.get('tab-chat').classList.contains('hidden'), false);
  assert.ok(phone.elements.get('tab-chat').classList.contains('hidden'));
});

test('a session switch keeps a tab that keeps, and returns to chat from one that does not', () => {
  const {context, calls} = loadTabsContext();
  context.registerTab(packageTab(calls));
  context.registerTab(packageTab(calls, {id: 'full-area', keepOnSessionSwitch: false}));

  context.switchTab('pkg');
  const fromKeepingTab = context.tabAfterSessionSwitch();
  context.switchTab('full-area');
  const fromFullAreaTab = context.tabAfterSessionSwitch();

  assert.equal(fromKeepingTab, 'pkg');
  assert.equal(fromFullAreaTab, 'chat');
});

test('a registered message handler runs for its event type after the event cursor advances', () => {
  const {context} = loadWebsocketContext({SESSION_ID: 'session-a'});
  const seen = [];
  context.registerWsMessageHandler(
    'pkg_event',
    (ev) => seen.push([ev.payload, context.eventCursor]),
    {advancesCursor: true},
  );

  context.handleWSEvent({type: 'pkg_event', payload: 'p', event_index: 7}, 'session-a', 0);

  assert.deepEqual(seen, [['p', 8]]);
  assert.throws(
    () => context.registerWsMessageHandler('pkg_event', () => {}, {advancesCursor: true}),
    /Duplicate WebSocket message handler/,
  );
  assert.throws(
    () => context.registerWsMessageHandler('', () => {}, {advancesCursor: true}),
    /Invalid WebSocket message handler/,
  );
});

test('registered connect handlers run after opening without sending a cursor frame', () => {
  const {context, FakeWebSocket} = loadWebsocketContext({SESSION_ID: 'session-a', eventCursor: 12});
  const sentBeforeHandler = [];
  const handler = () => sentBeforeHandler.push(FakeWebSocket.instances.at(-1).sent.length);
  context.registerWsConnectHandler(handler);

  context.connectWS();
  const socket = FakeWebSocket.instances.at(-1);
  assert.equal(socket.url, '/ws/sessions/session-a?cursor=12&protocol=2');
  socket.emitOpen();

  assert.deepEqual(sentBeforeHandler, [0]);
  assert.deepEqual(socket.sent, []);
  assert.throws(() => context.registerWsConnectHandler(handler), /Duplicate WebSocket connect handler/);
  assert.throws(() => context.registerWsConnectHandler(null), /Invalid WebSocket connect handler/);
});

// A package's scripts loaded in page order, with the core entries recording what they register.
function loadPackageScripts(name, files, extra = {}) {
  const tabs = [];
  const handlers = new Map();
  const listeners = new Map();
  const context = {
    registerTab: (tab) => tabs.push(tab),
    registerWsMessageHandler: (type, handler) => handlers.set(type, handler),
    window: {addEventListener: () => {}},
    navigator: {onLine: true},
    document: {
      readyState: 'loading',
      addEventListener: (type, listener) => listeners.set(type, listener),
      getElementById: () => null,
    },
    ...extra,
  };
  context.globalThis = context;
  vm.createContext(context);
  for (const file of files) vm.runInContext(readPackageStatic('features', name, file), context, {filename: file});
  return {context, tabs, handlers, listeners};
}

function tabLayouts(tabs) {
  return tabs.map(({id, showsChat, fullScreenOnMobile, keepOnSessionSwitch}) => ({id, showsChat, fullScreenOnMobile, keepOnSessionSwitch}));
}

test('the terminal package registers its tab', () => {
  const {tabs} = loadPackageScripts(
      'terminal', ['terminal_b64.js', 'terminal_clipboard.js', 'terminal_mount.js', 'terminal_panel.js']);

  assert.deepEqual(tabLayouts(tabs), [{id: 'terminal', showsChat: false, fullScreenOnMobile: false, keepOnSessionSwitch: true}]);
});

// The talk adapter binds to the #tab-talk panel at load, so its registration test gives the page part's elements.
function talkPageDom() {
  const elements = new Map();
  const listeners = new Map();
  const element = (id) => {
    if (!elements.has(id)) {
      elements.set(id, {
        id, hidden: false, disabled: false, checked: false, textContent: '', dataset: {}, style: {},
        classList: {add() {}, remove() {}, contains: () => false, toggle() {}},
        addEventListener: (type, fn) => listeners.set(`${id}:${type}`, fn),
        append() {}, appendChild() {}, replaceChildren() {}, scrollIntoView() {}, closest: () => null,
      });
    }
    return elements.get(id);
  };
  return {
    document: {
      visibilityState: 'visible',
      getElementById: element,
      createElement: element,
      addEventListener: (type, fn) => listeners.set(`document:${type}`, fn),
    },
  };
}

test('the talk package registers its tab', () => {
  const {tabs} = loadPackageScripts('talk', ['talk-text.js', 'talk-page.js'], {
    ...talkPageDom(),
    localStorage: {getItem: () => null, setItem() {}, removeItem() {}},
    SESSION_ID: 'session-a',
    location: {href: 'https://app.test/?session=session-a', search: '?session=session-a', pathname: '/'},
    history: {state: null, replaceState() {}},
    navigator: {},
  });

  assert.deepEqual(tabLayouts(tabs), [{id: 'talk', showsChat: false, fullScreenOnMobile: false, keepOnSessionSwitch: true}]);
});

test('the artifacts package registers the Plans tab, its plan events and its session listener', () => {
  const connectHandlers = [];
  const {context, tabs, handlers, listeners} = loadPackageScripts('artifacts', ['plan-events.js', 'plan-panel.js'], {
    registerWsConnectHandler: (handler) => connectHandlers.push(handler),
  });
  const panel = vm.runInContext('planPanel', context);
  const calls = [];
  for (const name of ['invalidate', 'onPlanUpdated', 'onActiveSessionChanged']) {
    panel[name] = (...args) => calls.push([name, ...args]);
  }

  // A page-driven reconnect (a switch) stales nothing; a network loss does.
  connectHandlers.forEach((handler) => handler({afterNetworkLoss: false}));
  connectHandlers.forEach((handler) => handler({afterNetworkLoss: true}));
  handlers.get('plan_updated')({plan_id: 7});
  listeners.get('charliebot:active-session-changed')();

  assert.deepEqual(tabLayouts(tabs), [{id: 'chat-plans', showsChat: false, fullScreenOnMobile: false, keepOnSessionSwitch: false}]);
  assert.deepEqual(calls, [['invalidate'], ['onPlanUpdated', 7], ['onActiveSessionChanged']]);
});

test('the usage package renders its strip from its event type', () => {
  const {context, handlers} = loadPackageScripts('usage', ['ext_usage.js']);

  assert.deepEqual([...handlers.keys()], ['ext_usage']);
  assert.equal(handlers.get('ext_usage'), context.renderExtUsage);
});

test('a registered message post-processor runs over each rendered root', () => {
  const context = loadChatRendering();
  const seen = [];
  const processor = (root) => seen.push(root.id);
  context.Chat.registerMessagePostProcessor(processor);

  context.postProcessRenderedMessages({id: 'root-1', querySelectorAll: () => []});

  assert.deepEqual(seen, ['root-1']);
  assert.throws(() => context.Chat.registerMessagePostProcessor(processor), /Duplicate message post-processor/);
  assert.throws(() => context.Chat.registerMessagePostProcessor(null), /Invalid message post-processor/);
});

test('a registered message role renders through its renderer, and an unknown role draws one line', () => {
  const context = loadChatRendering();
  const logged = [];
  context.console = {...console, error: (...args) => logged.push(args.join(' '))};
  context.Chat.registerMessageRoleRenderer('pkg_message', () => '<div class="pkg"></div>');

  assert.equal(context.renderMessage({role: 'pkg_message'}, 'sess-1'), '<div class="pkg"></div>');
  const html = ['pkg_unrendered', 'pkg_unrendered', '<b>'].map(
      (role) => context.renderMessage({role, content: 'private text'}, 'sess-1'));

  for (const line of html) {
    assert.match(line, /This page is older than the server\. Reload it to see this message\./);
    assert.doesNotMatch(line, /private text|<b>/);
  }
  assert.deepEqual(logged, ['Unknown message role: pkg_unrendered', 'Unknown message role: <b>']);
});

// The roles the server's chat lines carry, read from the Rust sources that render them: `"role":` followed by a string
// or a constant. Test modules are left out.
function serverRoles() {
  const root = path.join(__dirname, '..', '..', 'rust', 'crates');
  const constants = new Map();
  const sources = [];
  for (const file of fs.readdirSync(root, {recursive: true})) {
    if (!file.endsWith('.rs') || /(^|\/|_)tests?(\.rs|\/|_support)/.test(file)) continue;
    const source = fs.readFileSync(path.join(root, file), 'utf8').split('#[cfg(test)]\nmod ')[0];
    for (const [, name, value] of source.matchAll(/const (\w+): &str = "(\w+)";/g)) constants.set(name, value);
    if (/^(runtime\/store|features\/[^/]+)\/src\//.test(file)) sources.push(source);
  }
  const roles = new Set();
  for (const source of sources) {
    for (const [, literal, name] of source.matchAll(/"role": *(?:"(\w+)"|(?:event_types::)?([A-Z_]+)\b)/g)) {
      assert.ok(literal || constants.has(name), `role constant ${name} has no string value`);
      roles.add(literal || constants.get(name));
    }
  }
  return roles;
}

test('every role the server sends has a branch or a package renderer', () => {
  const context = loadChatRendering();
  const webDir = path.join(__dirname, '..');
  const packageRoles = new Set();
  for (const dir of ['features', 'templates']) {
    for (const file of fs.readdirSync(path.join(webDir, dir), {recursive: true})) {
      if (!file.endsWith('.js')) continue;
      const source = fs.readFileSync(path.join(webDir, dir, file), 'utf8');
      for (const [, role] of source.matchAll(/(?:register|replace)MessageRoleRenderer\('(\w+)'/g)) packageRoles.add(role);
    }
  }
  packageRoles.forEach((role) => context.Chat.registerMessageRoleRenderer(role, () => ''));
  const roles = serverRoles();
  // One role from each kind of source, so a scan that reads nothing fails.
  for (const role of ['user', 'separator', 'web_reply', 'draft_withdrawn', 'listener']) assert.ok(roles.has(role), role);

  const unknown = [...roles].filter((role) => context.renderMessage(
      {role, content: 'text', platform: 'slack'}, 'sess-1').includes('This page is older than the server'));

  assert.deepEqual(unknown, []);
});

test('the artifacts package registers its cards and its file link family', () => {
  const processors = [];
  const context = {
    console,
    URL: globalThis.URL,
    window: {addEventListener: () => {}},
    Chat: {registerMessagePostProcessor: (processor) => processors.push(processor)},
  };
  createVmContext(context, ['chat/namespace.js', 'chat/file-links.js']);
  vm.runInContext(readPackageStatic('features', 'artifacts', 'artifact-link-family.js'), context, {filename: 'artifact-link-family.js'});
  vm.runInContext(readPackageStatic('features', 'artifacts', 'artifact-cards.js'), context, {filename: 'artifact-cards.js'});
  const family = {name: 'artifact-pages', textSource: 'x', answersFor: () => false, recognizes: () => false};

  assert.deepEqual(processors, [context.Chat.embedLinkedHtmlArtifacts]);
  assert.throws(() => context.Chat.registerFileLinkFamily(family), /Duplicate file link family: artifact-pages/);
  assert.throws(() => context.Chat.registerFileLinkFamily({...family, name: ''}), /Invalid file link family/);
});
