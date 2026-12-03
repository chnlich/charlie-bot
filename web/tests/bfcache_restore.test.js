// The back/forward restore probe: an unchanged release resumes the restored page, a changed release reloads it,
// and a failed probe leaves the restored page usable.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const SOURCE = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'bfcache-restore.js'), 'utf8');
const RELOAD_STATE = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'reload-state.js'), 'utf8');

function buildPage({peerVersion = 'v1', probeError = null} = {}) {
  const pageshow = [];
  const events = [];
  const reloaded = [];
  const requests = [];
  const sessionStorageData = new Map();
  const context = {
    PAGE_ASSET_VERSION: 'v1',
    performance: {now: () => 10},
    encodeURIComponent,
    fetch: (url, options) => {
      requests.push({url, options});
      if (probeError) return Promise.reject(probeError);
      return Promise.resolve({ok: true, headers: {get: (name) => name === 'X-Asset-Version' ? peerVersion : null}});
    },
    addEventListener: (type, listener) => { if (type === 'pageshow') pageshow.push(listener); },
    document: {dispatchEvent: (event) => events.push(event)},
    sessionStorage: {
      getItem: (key) => sessionStorageData.get(key) ?? null,
      setItem: (key, value) => sessionStorageData.set(key, String(value)),
      removeItem: (key) => sessionStorageData.delete(key),
    },
    setTimeout: () => 1,
    reloadPastStoredShell: () => reloaded.push('past-shell'),
    console: {warn: () => {}},
  };
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(RELOAD_STATE, context, {filename: 'reload-state.js'});
  vm.runInContext(SOURCE, context, {filename: 'bfcache-restore.js'});
  return {pageshow, events, reloaded, requests, sessionStorageData};
}

const settled = () => new Promise((resolve) => setImmediate(resolve));

test('a persisted restore with the same release resumes in place', async () => {
  const page = buildPage({peerVersion: 'v1'});
  page.pageshow[0]({persisted: true});
  await settled();
  assert.equal(page.requests.length, 1);
  assert.equal(page.requests[0].options.method, 'HEAD');
  assert.equal(page.requests[0].options.cache, 'no-store');
  assert.deepEqual(page.reloaded, []);
  assert.deepEqual(page.events, []);
});

test('a persisted restore with another release reloads with the bfcache cause and versions', async () => {
  const page = buildPage({peerVersion: 'v2'});
  page.pageshow[0]({persisted: true});
  await settled();
  assert.deepEqual(page.reloaded, ['past-shell']);
  const cause = JSON.parse(page.sessionStorageData.get('charliebot-page-load-cause'));
  assert.equal(cause.cause, 'bfcache_version');
  assert.equal(cause.page_version, 'v1');
  assert.equal(cause.peer_version, 'v2');
});

test('an ordinary pageshow and a failed probe reload nothing', async () => {
  const page = buildPage();
  page.pageshow[0]({persisted: false});
  await settled();
  assert.equal(page.requests.length, 0);

  const offline = buildPage({probeError: new Error('offline')});
  offline.pageshow[0]({persisted: true});
  await settled();
  assert.deepEqual(offline.reloaded, []);
  assert.deepEqual(offline.events, []);
});

test('a successful probe without an asset version leaves the restored page in place', async () => {
  const page = buildPage({peerVersion: null});
  page.pageshow[0]({persisted: true});
  await settled();
  assert.deepEqual(page.reloaded, []);
  assert.deepEqual(page.events, []);
});
