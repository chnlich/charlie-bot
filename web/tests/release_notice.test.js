// The release notice: the state strip that offers the user's update and records the click's page-load cause.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const SOURCE = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'release-notice.js'), 'utf8');
const RELOAD_STATE = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'reload-state.js'), 'utf8');
const RELOAD = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'release-reload.js'), 'utf8');

function element(tag) {
  return {
    tag,
    children: [],
    dataset: {},
    style: {},
    textContent: '',
    appendChild(child) { child.parent = this; this.children.push(child); },
    insertBefore(child, before) {
      child.parent = this;
      if (before === null) this.children.push(child);
      else this.children.splice(this.children.indexOf(before), 0, child);
    },
    remove() {
      const index = this.parent?.children.indexOf(this) ?? -1;
      if (index >= 0) this.parent.children.splice(index, 1);
    },
    setAttribute(name, value) { this[name] = value; },
    get firstChild() { return this.children[0] ?? null; },
    get offsetHeight() { return 32; },
  };
}

function buildPage() {
  const main = element('main');
  main.style.height = 'var(--app-h,100dvh)';
  const body = element('body');
  body.children.push(main);
  const events = [];
  const reloaded = [];
  const sessionStorageData = new Map();
  const document = {
    body,
    createElement: (tag) => element(tag),
    getElementById: (id) => body.children.find((child) => child.id === id) ?? null,
    querySelector: (selector) => selector === 'body > .flex:not(.fixed)' ? main : null,
    dispatchEvent: (event) => events.push(event),
  };
  const context = {
    document,
    window: {addEventListener: () => {}},
    STATIC_ASSET_VERSION: 'v1',
    URL,
    location: {href: 'http://localhost/', replace: (url) => reloaded.push(url)},
    navigator: {},
    history: {replaceState: () => {}},
    sessionStorage: {
      getItem: (key) => sessionStorageData.get(key) ?? null,
      setItem: (key, value) => sessionStorageData.set(key, String(value)),
      removeItem: (key) => sessionStorageData.delete(key),
    },
    setTimeout: () => 1,
    CustomEvent,
  };
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(RELOAD_STATE, context, {filename: 'reload-state.js'});
  vm.runInContext(RELOAD, context, {filename: 'release-reload.js'});
  vm.runInContext(SOURCE, context, {filename: 'release-notice.js'});
  return {context, body, main, events, reloaded, sessionStorageData};
}

test('the update notice reserves its height and its click records the versions before reloading', () => {
  const page = buildPage();
  page.context.showReleaseNotice('update', {peer_version: 'v2', script_path: null});

  const banner = page.body.children[0];
  assert.equal(banner.dataset.kind, 'update');
  assert.match(page.main.style.height, /calc\(var\(--app-h,100dvh\) - 32px\)/);
  banner.children[2].onclick();
  assert.deepEqual(page.reloaded, ['http://localhost/?reloading=1'],
      'a page without the release update flow reloads past the stored shell');
  const cause = JSON.parse(page.sessionStorageData.get('charliebot-page-load-cause'));
  assert.equal(cause.cause, 'user_update');
  assert.equal(cause.page_version, 'v1');
  assert.equal(cause.peer_version, 'v2');
});

test('a failed cause write stops the update reload', () => {
  const page = buildPage();
  page.context.showReleaseNotice('update', {peer_version: 'v2', script_path: null});
  page.context.sessionStorage.setItem = () => { throw new Error('session storage is unavailable'); };

  assert.throws(() => page.body.children[0].children[2].onclick(), /session storage is unavailable/);
  assert.deepEqual(page.reloaded, []);
});

test('a protocol notice replaces a compatible update notice, while the reverse does not', () => {
  const page = buildPage();
  page.context.showReleaseNotice('update', {peer_version: 'v2'});
  page.context.showReleaseNotice('protocol', {});
  assert.equal(page.body.children.length, 2, 'the main column and one notice');
  assert.equal(page.body.children[0].dataset.kind, 'protocol');
  page.context.showReleaseNotice('update', {peer_version: 'v2'});
  assert.equal(page.body.children[0].dataset.kind, 'protocol');
});
