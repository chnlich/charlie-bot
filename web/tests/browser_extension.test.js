// The Chrome extension's boundaries, with a fake `chrome` and fake sockets: a server reaches only the tabs its own
// connection opened, no server's own address is opened, and one step holds the front at a time.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const SOURCE = path.join(__dirname, '../features/browser/extension/background.js');

function event() {
  const listeners = [];
  return {addListener: listener => listeners.push(listener), fire: (...args) => listeners.map(one => one(...args))};
}

function area(initial) {
  const data = structuredClone(initial);
  return {
    data,
    get: async defaults => structuredClone({...defaults, ...data}),
    set: async values => { Object.assign(data, structuredClone(values)); },
  };
}

const until = async found => {
  for (const end = Date.now() + 2000; Date.now() < end;) {
    const value = found();
    if (value) return value;
    await new Promise(done => setTimeout(done, 1));
  }
  throw new Error('nothing arrived');
};

async function extension() {
  const tabs = new Map();
  const focused = [];
  const notices = [];
  const sockets = [];
  const down = new Set();
  const clock = {ahead: 0};
  const quiet = async () => {};
  const chrome = {
    storage: {
      local: area({servers: [
        {id: 'a', name: 'Work', address: 'https://a.example:8443', secret: 'sa'},
        {id: 'b', name: 'Home', address: 'https://b.example', secret: 'sb'},
      ]}),
      session: area({}),
    },
    action: {setBadgeText: quiet, setBadgeBackgroundColor: quiet, setTitle: quiet, onClicked: event()},
    alarms: {onAlarm: event(), create() {}},
    runtime: {id: 'me', getURL: () => 'chrome-extension://me/', onMessage: event(), onStartup: event(),
      onInstalled: event()},
    windows: {
      create: async ({url}) => {
        const id = tabs.size + 1;
        tabs.set(id, {id, url, windowId: id, status: 'complete'});
        return {tabs: [tabs.get(id)]};
      },
      update: async (id, change) => { if (change.focused) focused.push(id); },
      get: async () => ({focused: true}),
    },
    tabs: {
      get: async id => tabs.get(id),
      create: async (id, url) => { tabs.set(id, {id, url, windowId: id, status: 'complete'}); },
      update: async (id, change) => Object.assign(tabs.get(id), change),
      remove: async ids => [ids].flat().forEach(id => tabs.delete(id)),
      onUpdated: event(), onRemoved: event(),
    },
    debugger: {attach: quiet, detach: quiet, onDetach: event(), sendCommand: async (target, method) =>
      method === 'Runtime.evaluate' ? {result: {value: tabs.get(target.tabId).url}} : {}},
    notifications: {create: async (id, options) => { notices.push({id, ...options}); }, clear: quiet,
      onClicked: event()},
    webNavigation: {onCreatedNavigationTarget: event()},
  };
  class Socket {
    constructor(url) {
      Object.assign(this, {url, readyState: 1, sent: []});
      sockets.push(this);
      setTimeout(async () => {
        if (down.has(new URL(url).hostname)) return this.close();
        await this.onopen();
        this.onmessage({data: '{"ready":true}'});
      });
    }

    send(text) { this.sent.push(JSON.parse(text)); }

    close() {
      this.readyState = 3;
      setTimeout(() => this.onclose({code: 1000}));
    }
  }
  // The extension's waits for pages and sockets run 100 times as fast, in the same order.
  const soon = (done, ms = 0) => setTimeout(done, ms / 100);
  vm.runInNewContext(fs.readFileSync(SOURCE, 'utf8'), {chrome, WebSocket: Socket, setTimeout: soon, clearTimeout,
    setInterval: () => 0, clearInterval() {}, URL, atob, btoa, crypto,
    Date: {now: () => Date.now() + clock.ahead}});
  chrome.alarms.onAlarm.fire();
  await until(() => sockets.length === 2 && sockets.every(socket => socket.sent.length));
  let number = 0;
  const run = (server, command) => {
    const socket = sockets[server === 'a' ? 0 : 1];
    const id = ++number;
    socket.onmessage({data: JSON.stringify({id, ...command})});
    return until(() => socket.sent.find(message => message.id === id));
  };
  return {run, tabs, focused, notices, sockets, chrome, down, clock};
}

test('a server reaches only the tabs that its own connection opened', async () => {
  const {run, tabs, sockets} = await extension();
  assert.deepEqual(sockets.map(socket => socket.url),
    ['wss://a.example:8443/ws/browser', 'wss://b.example/ws/browser']);
  await run('a', {do: 'open', site: 'shop', url: 'https://shop.example/'});
  // A message cannot name the server it wants to be.
  for (const command of [{do: 'text'}, {do: 'click', x: 1, y: 1}, {do: 'ask', task: 'pay'}]) {
    const answer = await run('b', {...command, site: 'shop', server: 'a'});
    assert.equal(answer.error, 'no tab is open for this site', command.do);
  }
  await run('b', {do: 'close', site: 'shop'});
  assert.equal(tabs.size, 1);
  assert.match((await run('a', {do: 'text', site: 'shop'})).text, /shop\.example/);
});

test('no server opens or acts on the address of a server in the list', async () => {
  const {run, tabs} = await extension();
  for (const url of ['https://a.example:8443/', 'https://b.example./login', 'http://b.example:443/x']) {
    const answer = await run('a', {do: 'open', site: 'bot', url});
    assert.match(answer.error, /address of a CharlieBot server/, url);
  }
  await run('a', {do: 'open', site: 'shop', url: 'https://shop.example/'});
  tabs.get(1).url = 'https://b.example/';
  assert.match((await run('a', {do: 'text', site: 'shop'})).error, /address of a CharlieBot server/);
});

test('a second step stays behind with its notice until the first one ends', async () => {
  const {run, focused, notices} = await extension();
  await run('a', {do: 'open', site: 'shop', url: 'https://shop.example/'});
  await run('b', {do: 'open', site: 'shop', url: 'https://bank.example/'});
  await run('a', {do: 'ask', site: 'shop', task: 'sign in'});
  await run('b', {do: 'ask', site: 'shop', task: 'approve'});
  assert.deepEqual(focused, [1]);
  assert.deepEqual(notices.map(notice => notice.title), ['Work: your turn on shop', 'Home: your turn on shop']);
  await run('a', {do: 'click', site: 'shop', x: 1, y: 1});
  assert.deepEqual(focused, [1, 2]);
});

test('a step of a server that stays away for 10 minutes stops holding the front', async () => {
  const {run, focused, sockets, chrome, down, clock} = await extension();
  await run('a', {do: 'open', site: 'shop', url: 'https://shop.example/'});
  await run('b', {do: 'open', site: 'shop', url: 'https://bank.example/'});
  await run('a', {do: 'ask', site: 'shop', task: 'sign in'});
  await run('b', {do: 'ask', site: 'shop', task: 'approve'});
  // Reading the page leaves the step open.
  await run('a', {do: 'text', site: 'shop'});
  down.add('a.example');
  sockets[0].close();
  await new Promise(done => setTimeout(done, 20));
  clock.ahead = 9 * 60 * 1000;
  chrome.alarms.onAlarm.fire();
  await new Promise(done => setTimeout(done, 20));
  assert.deepEqual([...focused], [1]);
  clock.ahead = 11 * 60 * 1000;
  chrome.alarms.onAlarm.fire();
  await until(() => focused.length === 2);
  assert.deepEqual([...focused], [1, 2]);
});

test('removing a server closes its connection and leaves the other one working', async () => {
  const {run, chrome, sockets} = await extension();
  await run('a', {do: 'open', site: 'shop', url: 'https://shop.example/'});
  await run('b', {do: 'open', site: 'shop', url: 'https://bank.example/'});
  const reply = await new Promise(done => chrome.runtime.onMessage.fire({remove: 'a'},
    {id: 'me', url: 'chrome-extension://me/options.html'}, done));
  assert.equal(reply.error, undefined);
  assert.equal(sockets[0].readyState, 3);
  assert.match((await run('b', {do: 'text', site: 'shop'})).text, /bank\.example/);
});

test('closing the asked tab ends the step and lets the next one forward, while the site keeps a tab', async () => {
  const {run, focused, sockets, chrome} = await extension();
  await run('a', {do: 'open', site: 'shop', url: 'https://shop.example/'});
  await chrome.tabs.create(9, 'https://shop.example/terms');
  await run('a', {do: 'click', site: 'shop', x: 1, y: 1});
  chrome.webNavigation.onCreatedNavigationTarget.fire({sourceTabId: 1, tabId: 9});
  await run('b', {do: 'open', site: 'shop', url: 'https://bank.example/'});
  const {step} = await run('a', {do: 'ask', site: 'shop', task: 'sign in'});
  await run('b', {do: 'ask', site: 'shop', task: 'approve'});
  chrome.tabs.onUpdated.fire(1, {url: 'https://shop.example/redirect'});
  await run('b', {do: 'text', site: 'shop'});
  assert.ok(!sockets[0].sent.some(message => message.event === 'used'));
  await chrome.tabs.remove(9);
  chrome.tabs.onRemoved.fire(9);
  await until(() => focused.length === 2);
  const used = await until(() => sockets[0].sent.find(message => message.event === 'used'));
  assert.equal(used.step, step);
  assert.ok(!sockets[0].sent.some(message => message.event === 'closed'));
});
