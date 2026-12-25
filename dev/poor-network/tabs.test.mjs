// Tests of the switch step's row handling against a sidebar that keeps rows behind a group's "Show all". A bench that
// clicks a kept-back row directly makes a click no person can make, and stops once the page leaves the row out of its
// document; the step must go through the toggle, as a person does.

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { test } from 'node:test';
import vm from 'node:vm';

import {LOGIN_COOKIE_NAME, loginCookieValue} from '../../scripts/login_cookie.js';
import { arrivedBytes, routeBytes } from './byte-records.mjs';
import { BrowserTeardownError } from './chrome.mjs';
import { Tab, Tabs, sleep } from './tabs.mjs';

// The click records run the credential check on their keys, which reads the bench's access key from this variable.
process.env.CHARLIEBOT_SERVE_AUTH_HEADER = 'Authorization: Bearer synthetic-tabs-access-key';

// The toggle's listing fetch: the rows paint this long after its click.
const FETCH_MS = 30;

// A page whose sidebar holds one group with the key `group`. `painted` rows are on screen, `hidden` rows are in the
// document but not painted, and every other row of `full` is absent. A group that keeps rows back shows its Show all
// toggle, whose click paints every row of `full` once its fetch answers, as loadFullListing in
// web/static/js/sidebar/groups.js does. `clicks` records the row clicks and `toggles` the toggle clicks.
function sidebarPage({ group, painted, hidden = [], full }) {
  const visible = new Set(painted);
  let present = [...painted, ...hidden];
  const page = { clicks: [], toggles: 0 };
  const row = (id) => ({
    href: `https://front.test/?session=${id}`,
    checkVisibility: () => visible.has(id),
    click: () => page.clicks.push(id),
  });
  let expanded = false;
  const toggle = {
    dataset: { sgroupLimitToggleKey: group },
    getAttribute: (name) => (name === 'aria-expanded' ? String(expanded) : null),
    checkVisibility: () => true,
    click: () => {
      page.toggles += 1;
      setTimeout(() => {
        expanded = true;
        present = [...full];
        full.forEach((id) => visible.add(id));
      }, FETCH_MS);
    },
  };
  const keepsRowsBack = present.length < full.length || hidden.length > 0;
  const document = {
    querySelectorAll(selector) {
      if (selector === '#session-list a.session-row') return present.map(row);
      if (selector === '.session-group-limit-toggle') return keepsRowsBack ? [toggle] : [];
      throw new Error(`the page stub answers no selector ${selector}`);
    },
  };
  const context = vm.createContext({ document });
  page.tab = new Tab('visible', { evaluate: async (expression) => vm.runInContext(expression, context) });
  return page;
}

const PREVIEW = ['row-1', 'row-2', 'row-3', 'row-4', 'row-5'];
const FULL = [...PREVIEW, 'row-6', 'row-7', 'row-8'];

test('a row the page left out is reached through its group\'s Show all, then clicked', async () => {
  const page = sidebarPage({ group: '', painted: PREVIEW, full: FULL });
  await assert.rejects(page.tab.clickSession('row-7'), /no painted sidebar row for session row-7/);
  assert.equal(await page.tab.showRow({ id: 'row-7', group: '' }), true);
  await page.tab.clickSession('row-7');
  assert.deepEqual(page.clicks, ['row-7']);
  assert.equal(page.toggles, 1);
});

test('a hidden row is clicked only after the toggle paints it', async () => {
  const page = sidebarPage({ group: 'g', painted: PREVIEW, hidden: ['row-6', 'row-7', 'row-8'], full: FULL });
  await assert.rejects(page.tab.clickSession('row-7'), /no painted sidebar row/);
  assert.deepEqual(page.clicks, [], 'a person cannot click a row the page does not paint');
  assert.equal(await page.tab.showRow({ id: 'row-7', group: 'g' }), true);
  await page.tab.clickSession('row-7');
  assert.deepEqual(page.clicks, ['row-7']);
});

test('a painted row needs no toggle', async () => {
  const page = sidebarPage({ group: '', painted: PREVIEW, full: FULL });
  assert.equal(await page.tab.showRow({ id: 'row-2', group: '' }), false);
  assert.equal(page.toggles, 0);
});

test('a row that is neither painted nor behind its group\'s toggle fails the step', async () => {
  const page = sidebarPage({ group: '', painted: PREVIEW, full: FULL });
  await assert.rejects(page.tab.showRow({ id: 'row-9', group: 'other' }), /no sidebar row for session row-9/);
  assert.equal(page.toggles, 0);
});

test('a Show all click is recorded with its session and time, and a painted row records none', async () => {
  const page = sidebarPage({ group: 'g', painted: PREVIEW, hidden: ['row-6', 'row-7', 'row-8'], full: FULL });
  const before = Date.now();
  assert.equal(await page.tab.showRow({ id: 'row-2', group: 'g' }), false);
  assert.deepEqual(page.tab.showAllClicks, [], 'a painted row needs no click');
  assert.equal(await page.tab.showRow({ id: 'row-7', group: 'g' }), true);
  const after = Date.now();
  assert.equal(page.tab.showAllClicks.length, 1);
  const [click] = page.tab.showAllClicks;
  assert.equal(click.sessionId, 'row-7');
  assert.ok(click.at >= before && click.at <= after, 'the click is timed while showRow runs');
  assert.ok(click.paintedAt >= click.at && click.paintedAt <= Date.now(), 'the paint is timed after the click');
  assert.deepEqual(
    Object.keys(click),
    ['at', 'sessionId', 'paintedAt'],
    'the fields the background and held reps record',
  );
});

test('two Show all clicks give two entries in click order', async () => {
  // The step reports each toggle click as 'expanded', and the paint wait then finds the row on screen.
  const tab = new Tab('visible', {
    evaluate: async (expression) => (expression.includes('toggle.click()') ? 'expanded' : true),
  });
  assert.equal(await tab.showRow({ id: 'row-7', group: 'g' }), true);
  assert.equal(await tab.showRow({ id: 'row-9', group: 'h' }), true);
  assert.deepEqual(tab.showAllClicks.map((click) => click.sessionId), ['row-7', 'row-9']);
  assert.ok(tab.showAllClicks[0].at <= tab.showAllClicks[1].at, 'the entries are in the order the clicks ran');
});

test('each Network.dataReceived is a chunk, and the loading total adds its header residual as one more chunk', () => {
  const tab = new Tab('visible', { evaluate: async () => null }, () => ({}));
  tab.handle({
    method: 'Network.requestWillBeSent',
    params: { requestId: 'doc', request: { url: 'https://front.test/api/sessions/status?ids=a', method: 'GET' } },
  });
  tab.handle({ method: 'Network.dataReceived', params: { requestId: 'doc', dataLength: 100, encodedDataLength: 100 } });
  tab.handle({ method: 'Network.dataReceived', params: { requestId: 'doc', dataLength: 50, encodedDataLength: 50 } });
  tab.handle({ method: 'Network.loadingFinished', params: { requestId: 'doc', encodedDataLength: 170 } });
  assert.deepEqual(
    tab.dataChunks.map((chunk) => [chunk.requestId, chunk.bytes]),
    [['doc', 100], ['doc', 50], ['doc', 20]],
  );
  assert.equal(tab.requests.get('doc').bytes, 170, 'the request keeps the loading total');
  assert.equal(tab.requests.get('doc').method, 'GET', 'the request keeps its method');
});

test('a response with no request entry is kept by its URL, creates no request entry, and keeps its chunks', () => {
  const tab = new Tab('visible', { evaluate: async () => null }, () => ({}));
  const url = 'https://front.test/api/sessions/status?ids=b';
  tab.handle({
    method: 'Network.responseReceived',
    params: { requestId: 'late', type: 'Fetch', response: { url, status: 200 } },
  });
  tab.handle({ method: 'Network.dataReceived', params: { requestId: 'late', dataLength: 30, encodedDataLength: 30 } });
  tab.handle({ method: 'Network.loadingFinished', params: { requestId: 'late', encodedDataLength: 40 } });
  assert.equal(tab.requests.size, 0, 'no request entry is created, so the idle wait is unaffected');
  assert.deepEqual(tab.unmatchedResponses.get('late'), { type: 'Fetch', url });
  assert.deepEqual(tab.dataChunks.map((chunk) => chunk.bytes), [30, 10]);
});

test('Network events from a session that is neither a tab nor the worker go to the other-session record', () => {
  let onMessage;
  const browser = {
    send: async () => ({}),
    onMessage: (listener) => {
      onMessage = listener;
    },
    newPage: async () => ({ targetId: 'page-1', send: async () => ({}) }),
  };
  const tabs = new Tabs({ browser, assets: new Map(), accessKey: 'k', origin: 'https://front.test', cdn: 'link' });
  onMessage({
    sessionId: 'stranger',
    method: 'Network.dataReceived',
    params: { requestId: 'x', dataLength: 9, encodedDataLength: 9 },
  });
  onMessage({ sessionId: 'stranger', method: 'Runtime.consoleAPICalled', params: { args: [{ value: 'synthetic' }] } });
  onMessage({ sessionId: 'stranger', id: 4, result: {} });
  const other = tabs.recordContext().sources.find((source) => source.name === 'other session');
  assert.deepEqual(other.dataChunks.map((chunk) => chunk.bytes), [9]);
  assert.deepEqual(other.consoleLines, [], 'a non-Network event of an unknown session is dropped, as before');
});

test('the record context names the harness assets only when the harness answers the CDN files', () => {
  const assets = new Map([['https://cdn.test/static/app.js', { type: 'text/javascript', body: Buffer.from('') }]]);
  const browser = {
    send: async () => ({}),
    onMessage: () => {},
    newPage: async () => ({ targetId: 'page-1', send: async () => ({}) }),
  };
  const linked = new Tabs({ browser, assets, accessKey: 'k', origin: 'https://front.test', cdn: 'link' });
  assert.equal(
    linked.recordContext().assets.size,
    0,
    'a CDN file the browser fetches over the link has no harness class',
  );
  const local = new Tabs({ browser, assets, accessKey: 'k', origin: 'https://front.test', cdn: 'local' });
  assert.equal(local.recordContext().assets, assets);
});

test('a Show all click is recorded with the bytes its byte window carried, by route', () => {
  const tab = new Tab('visible', { evaluate: async () => null }, () => ({
    sources: [tab], origin: 'https://front.test', assets: new Map(),
  }));
  tab.requests.set('a', { url: 'https://front.test/api/sessions/status', method: 'GET' });
  tab.dataChunks.push({ at: 12, requestId: 'a', bytes: 300 }, { at: 40, requestId: 'a', bytes: 900 });
  tab.showAllClicks.push({ at: 10, sessionId: 'row-7', paintedAt: 30 });
  assert.deepEqual(tab.clickRecords(), [
    { at: 10, sessionId: 'row-7', paintedAt: 30, bytesByRoute: { 'GET /api/sessions/status': 300 } },
  ]);
});

// The harness answers a paused CDN request from its assets, and the page's Network events for that request still reach
// the tab: the response is keyed harness with its route template, and its bytes leave no browser byte unattributed.
test('a harness-answered response reaches its tab\'s Network events and is keyed harness with its bytes', () => {
  const assetUrl = 'https://cdn.test/static/app.js';
  const assets = new Map([[assetUrl, { type: 'text/javascript', body: Buffer.from('synthetic-asset') }]]);
  const sent = [];
  const tab = new Tab('visible', {
    send: async (method) => {
      sent.push(method);
      return {};
    },
  }, () => ({ sources: [tab], origin: 'https://front.test', assets }));
  tab.handle({
    method: 'Network.requestWillBeSent',
    params: { requestId: 'n1', request: { url: assetUrl, method: 'GET' }, type: 'Script' },
  });
  tab.handle({
    method: 'Fetch.requestPaused',
    params: { requestId: 'f1', networkId: 'n1', request: { url: assetUrl, method: 'GET' } },
  }, assets);
  tab.handle({
    method: 'Network.responseReceived',
    params: { requestId: 'n1', response: { url: assetUrl, status: 200 } },
  });
  tab.handle({ method: 'Network.dataReceived', params: { requestId: 'n1', dataLength: 40, encodedDataLength: 40 } });
  tab.handle({ method: 'Network.loadingFinished', params: { requestId: 'n1', encodedDataLength: 60 } });
  assert.deepEqual(sent, ['Fetch.fulfillRequest']);
  const context = tab.recordContext();
  assert.deepEqual(routeBytes(context, 0, Infinity), { 'harness GET /{id}/{id}': 60 });
  assert.equal(arrivedBytes(context, 0, Infinity), 60);
});

test('the tab records a request the host\'s network change dropped, and leaves other failures out', () => {
  const tab = new Tab('open', { evaluate: async () => null });
  const request = (requestId, url) => ({
    method: 'Network.requestWillBeSent',
    params: { requestId, request: { url } },
  });
  const failure = (requestId, errorText) => ({ method: 'Network.loadingFailed', params: { requestId, errorText } });
  tab.handle(request('doc', 'https://front.test/?session=s'));
  tab.handle(request('poll', 'https://front.test/api/concurrency/now'));
  tab.handle(failure('doc', 'net::ERR_NETWORK_CHANGED'));
  tab.handle(failure('poll', 'net::ERR_CONNECTION_RESET'));
  assert.equal(tab.requests.get('doc').failed, 'net::ERR_NETWORK_CHANGED');
  assert.equal(tab.requests.get('poll').failed, 'net::ERR_CONNECTION_RESET');
  assert.equal(tab.networkChanged.length, 1, 'only the network-change error names the host\'s doing');
  assert.equal(tab.networkChanged[0].url, 'https://front.test/?session=s');
});

test('a committed navigation ends the requests of the document it replaces, and no other', () => {
  const tab = new Tab('warm', { evaluate: async () => null });
  const request = (requestId, loaderId) => ({
    method: 'Network.requestWillBeSent',
    params: { requestId, loaderId, request: { url: `https://front.test/${requestId}` } },
  });
  tab.handle(request('old-poll', 'loader-1'));
  tab.handle(request('old-done', 'loader-1'));
  tab.handle({ method: 'Network.loadingFinished', params: { requestId: 'old-done', encodedDataLength: 10 } });
  tab.handle({ method: 'Page.frameNavigated', params: { frame: { id: 'main', loaderId: 'loader-2' } } });
  tab.handle(request('new-doc', 'loader-2'));
  assert.match(tab.requests.get('old-poll').failed, /document was replaced/);
  assert.equal(tab.requests.get('old-done').failed, null);
  assert.equal(tab.requests.get('new-doc').failed, null);
});

test('a worker that closes during Network.enable ends its attach', async () => {
  const targetId = 'worker-1';
  const events = [];
  let onMessage;
  const originalWarn = console.warn;
  console.warn = (message) => events.push(message);
  try {
    const browser = {
      send: async (method) => (method === 'Target.attachToTarget' ? {sessionId: 'worker-session'} : {}),
      onMessage: (listener) => { onMessage = listener; },
      sendTo: (sessionId, method) => {
        setImmediate(() => {
          events.push('target destroyed');
          onMessage({method: 'Target.targetDestroyed', params: {targetId}});
        });
        return Promise.reject(new Error(method + ': Inspected target navigated or closed'));
      },
    };
    new Tabs({browser, assets: new Map(), accessKey: '', origin: 'https://front.test', cdn: 'link'});
    onMessage({
      method: 'Target.targetCreated',
      params: {targetInfo: {targetId, type: 'service_worker', url: 'https://front.test/offline-shell-worker.js'}},
    });
    await new Promise((resolve) => setImmediate(resolve));
    await new Promise((resolve) => setImmediate(resolve));
    assert.deepEqual(events, [
      'service worker target worker-1 closed during Network.enable',
      'target destroyed',
    ]);
  } finally {
    console.warn = originalWarn;
  }
});

// The chat page refuses a document request without the access key, and a document request carries no localStorage. A
// tab that opens without the cookie loads the login page, so the bench's warm-up waits for a chat page that never comes.
test('opening a tab sets the access key cookie on the page origin', async () => {
  const browserCalls = [];
  const browser = {
    send: async (method, params) => {
      browserCalls.push({method, params});
      return {};
    },
    onMessage: () => {},
    newPage: async () => ({targetId: 'page-1', send: async () => ({})}),
  };
  const tabs = new Tabs({browser, assets: new Map(), accessKey: 'key-123', origin: 'https://front.test', cdn: 'link'});
  await tabs.open('warm');
  const cookies = browserCalls.filter((call) => call.method === 'Storage.setCookies');
  assert.deepEqual(cookies, [{
    method: 'Storage.setCookies',
    params: {cookies: [
      {name: LOGIN_COOKIE_NAME, value: loginCookieValue('key-123'), url: 'https://front.test', httpOnly: true},
    ]},
  }]);
});

test('waitIdle skips requests matched by ignore while waiting on others', async () => {
  const browser = {
    send: async () => ({}),
    onMessage: () => {},
    newPage: async () => ({targetId: 'page-1', send: async () => ({})}),
  };
  const tabs = new Tabs({browser, assets: new Map(), accessKey: 'k', origin: 'https://front.test', cdn: 'link'});
  const tab = await tabs.open('shot');
  const req = (requestId, url) => ({
    method: 'Network.requestWillBeSent',
    params: {requestId, request: {url}},
  });
  tab.handle(req('poll', 'https://front.test/api/ext-usage'));
  tab.handle(req('asset', 'https://front.test/static/app.js'));
  setTimeout(() => {
    tab.handle({method: 'Network.loadingFinished', params: {requestId: 'asset', encodedDataLength: 10}});
  }, 40);
  await tabs.waitIdle(500, {ignore: (request) => request.url.includes('/api/ext-usage')});
  assert.equal(tab.requests.get('poll').finishAt, null);
  assert.notEqual(tab.requests.get('asset').finishAt, null);
});

// The session the browser attaches the service worker target under, as quietTabs answers it.
const WORKER_SESSION = 'worker-session';

// Tabs on a browser that answers every call and reports no events: the test feeds each tab's events itself. `deliver`
// hands the browser's own messages to the Tabs, such as a service worker target's attach and the worker's events.
async function quietTabs(name) {
  let handler = () => {};
  const browser = {
    send: async (method) => (method === 'Target.attachToTarget' ? {sessionId: WORKER_SESSION} : {}),
    sendTo: async () => ({}),
    onMessage: (listener) => {
      handler = listener;
    },
    newPage: async () => ({targetId: 'page-1', send: async () => ({})}),
  };
  const tabs = new Tabs({browser, assets: new Map(), accessKey: 'k', origin: 'https://front.test', cdn: 'link'});
  return {tabs, tab: await tabs.open(name), deliver: (message) => handler(message)};
}

const sent = (requestId, url) => ({method: 'Network.requestWillBeSent', params: {requestId, request: {url}}});
const failed = (requestId) => ({
  method: 'Network.loadingFailed',
  params: {requestId, errorText: 'net::ERR_SSL_PROTOCOL_ERROR'},
});
const aborted = (requestId) => ({
  method: 'Network.loadingFailed',
  params: {requestId, errorText: 'net::ERR_ABORTED'},
});

test('a failed request is recorded with its time, error, tab and whether it invalidates', async () => {
  const {tabs, tab} = await quietTabs('visible');
  tab.handle(sent('api', 'https://front.test/api/sessions/'));
  const before = Date.now();
  tab.handle(failed('api'));
  const failures = tabs.failures();
  assert.equal(failures.length, 1);
  assert.deepEqual(
    {url: failures[0].url, error: failures[0].error, source: failures[0].source, invalidates: failures[0].invalidates},
    {
      url: 'https://front.test/api/sessions/',
      error: 'net::ERR_SSL_PROTOCOL_ERROR',
      source: 'visible',
      invalidates: true,
    },
  );
  assert.ok(failures[0].at >= before && failures[0].at <= Date.now(), 'the failure carries the time it was reported');
});

test('a fail-fast wait ends at a failed request, which it does not count as finished', async () => {
  const {tabs, tab} = await quietTabs('visible');
  tab.handle(sent('slow', 'https://front.test/api/a'));
  tab.handle(sent('failing', 'https://front.test/api/b'));
  const waiting = tabs.waitIdle(5000, {failFast: true});
  setTimeout(() => tab.handle(failed('failing')), 40);
  await waiting;
  assert.equal(tab.requests.get('failing').finishAt, null, 'the failed request is not counted as finished');
  assert.equal(tab.requests.get('slow').finishAt, null, 'the wait does not go on for the request still in flight');
  assert.deepEqual(tabs.failures().map((failure) => failure.url), ['https://front.test/api/b']);
});

test('an idle wait without failFast counts a failed request as settled, as the other scenarios expect', async () => {
  const {tabs, tab} = await quietTabs('visible');
  tab.handle(sent('failing', 'https://front.test/api/b'));
  setTimeout(() => tab.handle(failed('failing')), 40);
  await tabs.waitIdle(5000);
  assert.equal(tab.requests.get('failing').finishAt, null);
  assert.equal(tab.requests.get('failing').failed, 'net::ERR_SSL_PROTOCOL_ERROR');
});

test('a fail-fast wait counts an aborted request as finished, and ends at a failure that is not aborted', async () => {
  const {tabs, tab} = await quietTabs('visible');
  tab.handle(sent('cancelled', 'https://front.test/api/a'));
  tab.handle(sent('failing', 'https://front.test/api/b'));
  tab.handle(sent('slow', 'https://front.test/api/c'));
  let ended = false;
  const waiting = tabs.waitIdle(5000, {failFast: true}).then(() => {
    ended = true;
  });
  setTimeout(() => tab.handle(aborted('cancelled')), 20);
  await sleep(70);
  assert.equal(ended, false, 'the wait goes on past the aborted request');
  tab.handle(failed('failing'));
  await waiting;
  assert.equal(tab.requests.get('slow').finishAt, null, 'the wait does not go on for the request still in flight');
});

test('a fail-fast wait goes on past an aborted service-worker request', async () => {
  const {tabs, tab, deliver} = await quietTabs('visible');
  deliver({
    method: 'Target.targetCreated',
    params: {targetInfo: {type: 'service_worker', targetId: 'sw-1', url: 'https://front.test/sw.js'}},
  });
  await sleep(0);
  tab.handle(sent('slow', 'https://front.test/api/a'));
  let ended = false;
  const waiting = tabs.waitIdle(5000, {failFast: true}).then(() => {
    ended = true;
  });
  deliver({
    sessionId: WORKER_SESSION,
    method: 'Network.requestWillBeSent',
    params: {requestId: 'fetch', request: {url: 'https://front.test/api/sessions/'}},
  });
  deliver({
    sessionId: WORKER_SESSION,
    method: 'Network.loadingFailed',
    params: {requestId: 'fetch', errorText: 'net::ERR_ABORTED'},
  });
  await sleep(70);
  assert.equal(ended, false, 'the wait goes on past the aborted worker request');
  tab.handle({method: 'Network.loadingFinished', params: {requestId: 'slow', encodedDataLength: 10}});
  await waiting;
  assert.deepEqual(
    tabs.failures().map(({source, error, invalidates}) => ({source, error, invalidates})),
    [{source: 'service worker', error: 'net::ERR_ABORTED', invalidates: false}],
  );
});

test('the failure list keeps an aborted request of either form, marked as not invalidating', async () => {
  const {tabs, tab} = await quietTabs('visible');
  tab.handle(sent('cancelled', 'https://front.test/api/a'));
  tab.handle(aborted('cancelled'));
  tab.handle(sent('replaced', 'https://front.test/api/b'));
  tab.handle({method: 'Page.frameNavigated', params: {frame: {loaderId: 'new-document', url: 'https://front.test/'}}});
  tab.handle(sent('failing', 'https://front.test/api/c'));
  tab.handle(failed('failing'));
  assert.deepEqual(
    tabs.failures().map(({url, error, source, invalidates}) => ({url, error, source, invalidates})),
    [
      {url: 'https://front.test/api/a', error: 'net::ERR_ABORTED', source: 'visible', invalidates: false},
      {
        url: 'https://front.test/api/b',
        error: 'net::ERR_ABORTED: the document was replaced',
        source: 'visible',
        invalidates: false,
      },
      {url: 'https://front.test/api/c', error: 'net::ERR_SSL_PROTOCOL_ERROR', source: 'visible', invalidates: true},
    ],
  );
});

// A browser whose tabs report their document's visibility. The activation reaches the other documents after
// `hideDelayMs`, as Chrome's does: Target.activateTarget returns before the other tabs report hidden.
function visibilityBrowser(hideDelayMs) {
  const pages = [];
  return {
    pages,
    activate: async (page) => {
      setTimeout(() => {
        for (const other of pages) {
          if (other !== page) other.state = 'hidden';
        }
      }, hideDelayMs);
    },
    send: async () => ({}),
    onMessage: () => {},
    newPage: async () => {
      const page = {
        targetId: `page-${pages.length + 1}`,
        state: 'visible',
        send: async () => ({}),
        evaluate: async () => page.state,
      };
      pages.push(page);
      return page;
    },
  };
}

test('show waits for a background tab whose hidden state follows the activation', async () => {
  const browser = visibilityBrowser(80);
  const tabs = new Tabs({browser, assets: new Map(), accessKey: 'k', origin: 'https://front.test', cdn: 'link'});
  const shown = await tabs.open('visible');
  await tabs.open('hidden-1');
  await tabs.open('hidden-2');
  await tabs.show(shown);
  assert.equal(browser.pages[0].state, 'visible');
  assert.deepEqual(browser.pages.slice(1).map((page) => page.state), ['hidden', 'hidden']);
});

test('a background tab opens hidden, and the first tab of a link opens visible', async () => {
  const options = [];
  const browser = {
    send: async () => ({}),
    onMessage: () => {},
    newPage: async (given) => {
      options.push(given);
      return {targetId: `page-${options.length}`, send: async () => ({})};
    },
  };
  const tabs = new Tabs({browser, assets: new Map(), accessKey: 'k', origin: 'https://front.test', cdn: 'link'});
  await tabs.open('visible');
  await tabs.open('hidden', null, {background: true});
  assert.deepEqual(options, [{background: false}, {background: true}]);
});

test('a worker whose Network.enable is still pending at the browser close ends its attach', async () => {
  const targetId = 'worker-1';
  const events = [];
  let onMessage;
  const originalWarn = console.warn;
  console.warn = (message) => events.push(message);
  try {
    const browser = {
      send: async (method) => (method === 'Target.attachToTarget' ? {sessionId: 'worker-session'} : {}),
      onMessage: (listener) => { onMessage = listener; },
      sendTo: (sessionId, method) => Promise.reject(new BrowserTeardownError(method)),
    };
    new Tabs({browser, assets: new Map(), accessKey: '', origin: 'https://front.test', cdn: 'link'});
    onMessage({
      method: 'Target.targetCreated',
      params: {targetInfo: {targetId, type: 'service_worker', url: 'https://front.test/offline-shell-worker.js'}},
    });
    await new Promise((resolve) => setImmediate(resolve));
    await new Promise((resolve) => setImmediate(resolve));
    assert.deepEqual(events, ['service worker target worker-1 closed during Network.enable']);
  } finally {
    console.warn = originalWarn;
  }
});

const TABS_URL = new URL('./tabs.mjs', import.meta.url).href;
const CHILD_TIMEOUT_MS = 20000;

// The child's script: a page whose ServiceWorker.enable rejects, a browser that answers every other call, and a Tabs
// with the worker record on. It opens one tab, then waits, so the process ends by the rejection or by its own exit.
const ENABLE_REFUSED_SCRIPT = `
import { Tabs } from ${JSON.stringify(TABS_URL)};
class ServiceWorkerEnableRefused extends Error {
  constructor(message) {
    super(message);
    this.name = 'ServiceWorkerEnableRefused';
  }
}
const page = {
  targetId: 'page-1',
  sessionId: 'page-session',
  send: async (method) => {
    if (method === 'ServiceWorker.enable') {
      throw new ServiceWorkerEnableRefused("'ServiceWorker.enable' refused by the synthetic page");
    }
    return {};
  },
};
const browser = {
  send: async () => ({}),
  sendTo: async () => ({}),
  onMessage: () => {},
  newPage: async () => page,
};
const tabs = new Tabs({
  browser,
  assets: new Map(),
  accessKey: 'k',
  origin: 'https://front.test',
  cdn: 'link',
  enableWorkerTransferRecord: true,
});
await tabs.open('visible');
await new Promise((resolve) => setTimeout(resolve, 50));
`;

// Runs `script` as an ES module in a child Node process. Resolves with its exit code, its signal and its stderr.
function runChild(script) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, ['--input-type=module', '-e', script], {
      stdio: ['ignore', 'ignore', 'pipe'],
      timeout: CHILD_TIMEOUT_MS,
    });
    let stderr = '';
    child.stderr.on('data', (chunk) => {
      stderr += chunk;
    });
    child.on('error', reject);
    child.on('close', (code, signal) => resolve({ code, signal, stderr }));
  });
}

// Tabs.open does not reject when ServiceWorker.enable fails: the catch in open re-throws inside a promise that nothing
// awaits, so the failure is an unhandled rejection, and Node ends the process on one. This process cannot observe
// that exit, so the child process opens the tab and reports how it ended.
test('a failed ServiceWorker.enable fails the run, as an unhandled rejection in a child process', async () => {
  const child = await runChild(ENABLE_REFUSED_SCRIPT);
  assert.equal(child.signal, null, 'the child ends by its own exit, not by the timeout');
  assert.notEqual(child.code, 0, 'the child exits non-zero, so the run fails');
  assert.match(
    child.stderr,
    /ServiceWorkerEnableRefused: 'ServiceWorker\.enable' refused by the synthetic page/,
    'stderr names the rejected error',
  );
});
