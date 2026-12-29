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

function findById(node, id) {
  if (node.id === id) return node;
  for (const child of node.children || []) {
    const hit = findById(child, id);
    if (hit) return hit;
  }
  return null;
}

function buildPage({withMark = false} = {}) {
  const main = element('main');
  main.style.height = 'var(--app-h,100dvh)';
  const body = element('body');
  body.children.push(main);
  // The chat page's reserved mark sits inside the view-toggle row, not at the body's top level.
  const mark = element('button');
  mark.id = 'release-update-mark';
  if (withMark) {
    const row = element('div');
    row.children.push(mark);
    body.children.push(row);
  }
  const events = [];
  const reloaded = [];
  const sessionStorageData = new Map();
  const document = {
    body,
    createElement: (tag) => element(tag),
    getElementById: (id) => findById(body, id),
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
  return {context, body, main, mark, events, reloaded, sessionStorageData};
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

test('the update notice shows the reserved mark, not a strip, and its click records the cause before reloading', () => {
  const page = buildPage({withMark: true});
  page.context.showReleaseNotice('update', {peer_version: 'v2', script_path: null});

  assert.equal(page.body.children.some((child) => child.id === 'charliebot-release-notice'), false,
      'the update state draws no strip on a page with the mark');
  assert.equal(page.mark.style.visibility, 'visible');
  assert.equal(page.main.style.height, 'var(--app-h,100dvh)', 'the main column keeps its height');

  // A repeat of the same state refreshes the click's context and moves nothing.
  page.context.showReleaseNotice('update', {peer_version: 'v3', script_path: null});
  assert.equal(page.mark.style.visibility, 'visible');
  assert.equal(page.body.children.some((child) => child.id === 'charliebot-release-notice'), false);

  page.mark.onclick();
  assert.deepEqual(page.reloaded, ['http://localhost/?reloading=1'],
      'a page without the release update flow reloads past the stored shell');
  const cause = JSON.parse(page.sessionStorageData.get('charliebot-page-load-cause'));
  assert.equal(cause.cause, 'user_update');
  assert.equal(cause.peer_version, 'v3', 'the repeat refreshed the recorded peer version');
});

test('the feature and protocol kinds keep the strip and hide the mark', () => {
  const page = buildPage({withMark: true});
  page.context.showReleaseNotice('update', {peer_version: 'v2'});
  assert.equal(page.mark.style.visibility, 'visible');

  page.context.showReleaseNotice('feature', {peer_version: 'v2', script_path: '/features/usage/static/ext_usage.js'});
  assert.equal(page.mark.style.visibility, 'hidden', 'the strip state hides the mark');
  const banner = page.body.children.find((child) => child.id === 'charliebot-release-notice');
  assert.equal(banner.dataset.kind, 'feature');
  assert.match(page.main.style.height, /calc\(var\(--app-h,100dvh\) - 32px\)/);

  page.context.hideReleaseUpdateMark();
  assert.equal(page.mark.style.visibility, 'hidden', 'hiding leaves the mark hidden');
});

test('a more urgent strip keeps the update state from showing the mark', () => {
  const page = buildPage({withMark: true});
  page.context.showReleaseNotice('protocol', {});
  page.context.showReleaseNotice('update', {peer_version: 'v2'});

  assert.notEqual(page.mark.style.visibility, 'visible', 'the update state does not displace the protocol strip');
  assert.equal(page.body.children.find((child) => child.id === 'charliebot-release-notice').dataset.kind, 'protocol');
});
