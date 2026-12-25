// Tests of the open scenario's invocation-level decisions: the CPU rate the sides of one run share, the host
// interference a repetition names, and the bounded rerun of a repetition the host spoiled. A mistake here leaves
// the two sides of one run at different CPU speeds, or dresses the host's behaviour as the page's result. The open
// record folds a tab's reports, across a reload, into the times and the case one open reports.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import {LOGIN_COOKIE_NAME, loginCookieValue} from '../../scripts/login_cookie.js';
import { chromeBinary, launchBrowser } from './chrome.mjs';
import {
  assetVersionOf, assertOpenTarget, failIfNavigatedAfter, hostInterference, openCpuRecord, openMeasuredTab,
  openRecord, openSettled, runRepetitions, warmFailure,
} from './open.mjs';
import { LIVE_CPU_TAIL, OPEN } from './profile.mjs';
import { assertSameTargetAsBefore, expectedTargetsFrom, newestRowMessage, targetIdentity } from './newest-row.mjs';
import { accessKeyFiles } from './secret-scan.mjs';
import { Tabs, waitFor } from './tabs.mjs';

// The access key of the warm-profile test. accessKeyFiles reads the bench's key from CHARLIEBOT_SERVE_AUTH_HEADER, so the
// suite names the same synthetic key there.
const WARM_ACCESS_KEY = 'synthetic-warm-profile-access-key-5c1e';
process.env.CHARLIEBOT_SERVE_AUTH_HEADER = `Authorization: Bearer ${WARM_ACCESS_KEY}`;

// The suite drives the Chrome that chrome-binary.mjs resolves: POOR_NETWORK_CHROME when it is set, else the bench
// browser. The check runs at load, so a missing Chrome exits here, before any test starts a server.
chromeBinary();

const DOC_URL = 'https://localhost:8443/?session=open';

test('the asset version is read from the folded declaration the server serves, and from the spaced one', () => {
  assert.equal(assetVersionOf('<script>const STATIC_ASSET_VERSION="-c648d5b36ecf";</script>'), '-c648d5b36ecf');
  assert.equal(assetVersionOf('const STATIC_ASSET_VERSION = "v9";\n'), 'v9');
  assert.throws(() => assetVersionOf('<html></html>'), /carries no STATIC_ASSET_VERSION/);
});

test('a reply tab that navigates after its send fails the rep; a navigation before the send does not', () => {
  const tab = { navigations: [{ at: 100, url: 'https://localhost:8443/?session=x' }] };
  failIfNavigatedAfter(tab, 101);
  assert.throws(() => failIfNavigatedAfter(tab, 100), /navigated after its send: https:\/\/localhost:8443\/\?session=x/);
});

// A repetition's record, with the fields the decisions read.
function repOf({ navigationError = null, networkChanged = [], openInHoldMs = null } = {}) {
  return { navigationError, networkChanged, openInHoldMs, newestMs: 20000 };
}

// A reference repetition whose document is case A's revalidated copy: a 304's headers on the wire for the cached body.
function referenceRep(rep, tailMs, { documentTransferBytes = 300, documentBodyBytes = 84566 } = {}) {
  return { rep, navigationError: null, tailMs, documentTransferBytes, documentBodyBytes };
}

test('one invocation, one CPU rate: a shared rate stands beside the one this side derives', () => {
  const reps = [referenceRep(1, 80), referenceRep(2, 84), referenceRep(3, 82)];
  const own = openCpuRecord(null, reps);
  assert.equal(own.rate, own.derivedRate);
  assert.equal(own.derivedRate, Math.max(1, Math.round((LIVE_CPU_TAIL.medianMs / 82) * 100) / 100));
  assert.deepEqual(own.referenceTails, [80, 84, 82]);

  const shared = openCpuRecord(3.56, reps);
  assert.equal(shared.rate, 3.56, 'the cells run at the rate the invocation passed');
  assert.equal(shared.derivedRate, own.derivedRate, 'the gap to this side\'s own rate stays readable');
  assert.notEqual(shared.rateSource, own.rateSource);
});

test('a reference document that crossed the link in full gives no CPU rate', () => {
  // Round 4's reference: the whole 85.6 KB page streamed over 7.4 s, and its 10 ms tail made the rate 24.55.
  const streamed = referenceRep(2, 10.3, { documentTransferBytes: 85936, documentBodyBytes: 85636 });
  assert.throws(() => openCpuRecord(null, [referenceRep(1, 80), streamed]), /reference repetition 2 gives no CPU tail/);
  const failed = { rep: 1, navigationError: 'net::ERR_TIMED_OUT', tailMs: null, documentTransferBytes: null,
    documentBodyBytes: null };
  assert.throws(() => openCpuRecord(3.56, [failed]), /net::ERR_TIMED_OUT/);
});

test('a request the host\'s network change dropped names the interference', () => {
  const cause = hostInterference(repOf({ networkChanged: [{ at: 5, url: DOC_URL }] }));
  assert.match(cause, /network change/);
  assert.match(cause, /\/\?session=/);
});

test('a navigation that failed with the network-change error is interference without a request record', () => {
  const cause = hostInterference(repOf({ navigationError: 'net::ERR_NETWORK_CHANGED' }));
  assert.match(cause, /net::ERR_NETWORK_CHANGED/);
});

test('a release open the bench host pushed late into the hold is interference, an open in place is the page\'s', () => {
  const late = hostInterference(repOf({ navigationError: 'net::ERR_TIMED_OUT', openInHoldMs: OPEN.openByMs + 700 }));
  assert.match(late, /bench host stalled/);
  assert.equal(hostInterference(repOf({ navigationError: 'net::ERR_TIMED_OUT', openInHoldMs: OPEN.openAfterMs + 400 })),
    null);
});

test('another load failure stays the repetition\'s own record', () => {
  assert.equal(hostInterference(repOf({ navigationError: 'net::ERR_CONNECTION_RESET' })), null);
  assert.equal(hostInterference(repOf()), null);
});

test('a spoiled repetition is rerun, and its rerun is recorded with its cause', async () => {
  let calls = 0;
  const reps = await runRepetitions(async () => {
    calls += 1;
    return calls === 1 ? repOf({ networkChanged: [{ at: 5, url: DOC_URL }] }) : repOf();
  }, 1);
  assert.equal(calls, 2, 'the repetition was measured again');
  assert.equal(reps.length, 1);
  assert.equal(reps[0].interferenceReruns.length, 1);
  assert.match(reps[0].interferenceReruns[0].cause, /network change/);
  assert.equal(reps[0].newestMs, 20000, 'the rerun\'s record, not the spoiled one, is kept');
});

test('the rerun bound fails the run and keeps every rerun in the repetition record', async () => {
  let calls = 0;
  const reps = [];
  await assert.rejects(
    runRepetitions(async () => {
      calls += 1;
      return repOf({ networkChanged: [{ at: calls, url: DOC_URL }] });
    }, 1, reps),
    /host interference/,
  );
  assert.equal(calls, 1 + OPEN.interferenceReruns, 'the first measurement plus the bounded reruns');
  assert.equal(reps.length, 1);
  assert.equal(reps[0].interferenceReruns.length, OPEN.interferenceReruns);
  assert.match(reps[0].hostInterference, /network change/);
  assert.equal(reps[0].networkChanged.length, 1, 'the final spoiled attempt is recorded, not counted as a page result');
});

test('a repetition that fails any other way is not rerun', async () => {
  let calls = 0;
  const reps = await runRepetitions(async () => {
    calls += 1;
    return repOf({ navigationError: 'net::ERR_CONNECTION_RESET' });
  }, 1);
  assert.equal(calls, 1);
  assert.deepEqual(reps[0].interferenceReruns, []);
});

test('a reload inside an open keeps the first navigation as the start', () => {
  // The first document loads, its socket answers 4409, and the reloaded document shows the newest message 10.6 s
  // after the first navigation.
  const record = openRecord([
    { kind: 'document', timeOrigin: 1000, recordAtStart: null },
    { kind: 'cause', timeOrigin: 1000, cause: 'stale_asset' },
    { kind: 'document', timeOrigin: 11000, recordAtStart: null },
    { kind: 'newest', timeOrigin: 11000, at: 11600 },
    { kind: 'load', timeOrigin: 11000, loadMs: 700, openCase: 'C' },
  ]);
  assert.equal(record.startWall, 1000, 'the open starts at the first navigation');
  assert.equal(record.newestWall - record.startWall, 10600, 'the reloaded newest message counts from the first navigation');
  assert.equal(record.loadWall, 11700, 'the open ends with the last document\'s load');
});

test('the newest-row target is the last message the For you view paints, and a side that differs from the before side stops', () => {
  const screen = [
    { id: 'u1', role: 'user', content: 'hi' },
    { id: 'w1', role: 'web_reply', content: 'answer' },
    { id: 's1', role: 'separator', kind: 'run_end' },
    { id: 'a1', role: 'assistant', content: 'worker text' },
    { id: 'x1', role: 'system', content: 'Error: boom' },
    { id: 'y1', role: 'system', content: 'note' },
    { id: 'z1', role: 'separator' },
  ];
  assert.equal(newestRowMessage(screen).id, 'x1');
  assert.equal(newestRowMessage(screen.slice(0, 2)).id, 'w1');
  assert.equal(newestRowMessage([{ id: 'a', role: 'assistant' }, { role: 'user', content: 'no id' }]), null);
  const before = expectedTargetsFrom({
    reference: { id: 'reference A link rate 1', reps: [{ rep: 1, newestTargetIdentity: 'system@4' }] },
    cells: [],
  });
  assertSameTargetAsBefore(before, 'reference A link rate 1', 1, 'system@4');
  assert.throws(() => assertSameTargetAsBefore(before, 'reference A link rate 1', 1, 'user@2'),
    /this side user@2, the before side system@4/);
  assertSameTargetAsBefore(null, 'A link', 1, 'user@2');
});

test('the segment probe skips the pre-background target while the reference open checks its post-background target', () => {
  const expectedTargets = expectedTargetsFrom({
    reference: {
      id: 'reference A link rate 1',
      reps: [{ rep: 1, newestTargetIdentity: 'web_reply_notice@139' }],
    },
    cells: [],
  });
  const ctx = { expectedTargets };
  const reference = { id: 'reference A link rate 1', case: 'A', condition: 'link', rate: 1 };

  assert.doesNotThrow(() => assertOpenTarget(ctx, reference, 1, { role: 'web_reply_notice', event_index: 61 }, {
    checkTarget: false,
  }));
  assert.throws(() => assertOpenTarget(ctx, reference, 1, { role: 'web_reply_notice', event_index: 61 }),
    /this side web_reply_notice@61, the before side web_reply_notice@139/);
  assert.doesNotThrow(() => assertOpenTarget(ctx, reference, 1, { role: 'web_reply_notice', event_index: 139 }));
});

test('a warm of a shell page is measured only when its shell and its on-demand files both stored', () => {
  const stored = { stored: 2, revalidated: 0 };
  assert.equal(warmFailure({ carriesShell: false, caseName: 'A', report: null, filesStored: null }), null);
  assert.equal(warmFailure({ carriesShell: true, caseName: 'A', report: { stored: true }, filesStored: stored }), null);
  // The before side's page carries the shell too: a warm that reports nothing is a failure on either side.
  assert.notEqual(warmFailure({ carriesShell: true, caseName: 'A', report: null, filesStored: null }), null);
  assert.notEqual(
    warmFailure({ carriesShell: true, caseName: 'A', report: { stored: false }, filesStored: stored }),
    null,
  );
  assert.notEqual(
    warmFailure({ carriesShell: true, caseName: 'B', report: { stored: true }, filesStored: null }),
    null,
  );
  assert.notEqual(
    warmFailure({ carriesShell: true, caseName: 'B', report: { stored: true }, filesStored: { error: 'fetch failed' } }),
    null,
  );
});

test('two runs of one seed name the same newest-row target, though the server minted their message ids', () => {
  // Each run's events are stored under ids the server mints, and the seed's own text carries a random tag, so the id
  // and the text differ between runs. The event index is the seed's order, so the identity is the same in both.
  const run = (id, text) => [{ id, role: 'user', event_index: 12, content: `pn-seed ${text} 2 3` }];
  const identityOf = (screen) => targetIdentity(newestRowMessage(screen));
  const before = expectedTargetsFrom({
    reference: {
      id: 'reference A link rate 1',
      reps: [{ rep: 1, newestTargetIdentity: identityOf(run('b-1', 'a1b2c3d4')) }],
    },
    cells: [],
  });
  const reference = 'reference A link rate 1';
  assertSameTargetAsBefore(before, reference, 1, identityOf(run('a-9', 'e5f6a7b8')));
  const later = [{ id: 'a-9', role: 'user', event_index: 13, content: 'pn-seed later' }];
  assert.throws(() => assertSameTargetAsBefore(before, reference, 1, identityOf(later)),
    /this side user@13, the before side user@12/);
});

test('the newest message counts at the first document that shows it', () => {
  const record = openRecord([
    { kind: 'document', timeOrigin: 1000, recordAtStart: null },
    { kind: 'newest', timeOrigin: 1000, at: 1900 },
    { kind: 'cause', timeOrigin: 1000, cause: 'stale_asset' },
    { kind: 'document', timeOrigin: 11000, recordAtStart: null },
    { kind: 'newest', timeOrigin: 11000, at: 11600 },
  ]);
  assert.equal(record.newestWall, 1900);
});

test('the measured byte window settles without waiting for a catch-up frame', () => {
  const record = { newestWall: 1000, loadWall: 1200 };
  assert.equal(openSettled(record, 1200 + OPEN.postLoadWindowMs - 1), false);
  assert.equal(openSettled(record, 1200 + OPEN.postLoadWindowMs), true);
  assert.equal(openSettled({ ...record, newestWall: null }, 1200 + OPEN.postLoadWindowMs), false);
});

test('a newest paint settles when its document has no load event', () => {
  const record = { newestWall: 1000, loadWall: null };
  assert.equal(openSettled(record, 1000 + OPEN.postLoadWindowMs - 1), false);
  assert.equal(openSettled(record, 1000 + OPEN.postLoadWindowMs), true);
});

test('the open case and the record it starts from come from the first document', () => {
  // The first document finds the browser's record without this session (case B) and writes the session into it; the
  // reloaded document reads the record with the session in it, which would name case A.
  const first = JSON.stringify({ first_open_ms: 1, sessions: { probe: 1 } });
  const reloaded = JSON.stringify({ first_open_ms: 1, sessions: { probe: 1, target: 9 } });
  const record = openRecord([
    { kind: 'document', timeOrigin: 1000, recordAtStart: first },
    { kind: 'load', timeOrigin: 1000, loadMs: 300, openCase: 'B' },
    { kind: 'cause', timeOrigin: 1000, cause: 'stale_asset' },
    { kind: 'document', timeOrigin: 11000, recordAtStart: reloaded },
    { kind: 'load', timeOrigin: 11000, loadMs: 300, openCase: 'A' },
  ]);
  assert.equal(record.openCase, 'B');
  assert.equal(record.recordAtStart, first);
});

test('each reload is recorded with its cause, and a reload whose document named none is recorded as null', () => {
  const once = openRecord([
    { kind: 'document', timeOrigin: 1000, recordAtStart: null },
    { kind: 'cause', timeOrigin: 1000, cause: 'stale_asset' },
    { kind: 'document', timeOrigin: 11000, recordAtStart: null },
  ]);
  assert.deepEqual(once.reloadCauses, ['stale_asset']);

  const twice = openRecord([
    { kind: 'document', timeOrigin: 1000, recordAtStart: null },
    { kind: 'cause', timeOrigin: 1000, cause: 'stale_asset' },
    { kind: 'document', timeOrigin: 11000, recordAtStart: null },
    { kind: 'document', timeOrigin: 21000, recordAtStart: null },
  ]);
  assert.deepEqual(twice.reloadCauses, ['stale_asset', null]);

  assert.deepEqual(openRecord([{ kind: 'document', timeOrigin: 1000, recordAtStart: null }]).reloadCauses, []);
});

// A page that reloads once, the way a stale page does: its first document reports the cause, then reloads. It holds
// an iframe, as a chat page holds its artifact frames, so a frame's own load must not count as a document.
const RELOADING_PAGE = `<!doctype html><html><body><iframe srcdoc="<p>frame</p>"></iframe><script>
if (sessionStorage.getItem('reloaded') === null) {
  sessionStorage.setItem('reloaded', '1');
  document.dispatchEvent(new CustomEvent('charliebot:page-load-cause', { detail: { cause: 'stale_asset' } }));
  location.reload();
}
</script></body></html>`;

test('a page reload reports its cause through the binding that outlives it, and a frame adds no document', async () => {
  const server = http.createServer((request, response) => {
    response.writeHead(200, { 'Content-Type': 'text/html' });
    response.end(RELOADING_PAGE);
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  // The browser sends the page's plain-HTTP requests to the proxy the launch names, with their absolute URLs. This
  // forward proxy passes each one to the page server.
  const forward = http.createServer((request, response) => {
    const upstream = http.request(new URL(request.url), { method: request.method, headers: request.headers }, (answer) => {
      response.writeHead(answer.statusCode, answer.headers);
      answer.pipe(response);
    });
    upstream.on('error', (error) => response.destroy(error));
    request.pipe(upstream);
  });
  await new Promise((resolve) => forward.listen(0, '127.0.0.1', resolve));
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-reload-'));
  let browser = null;
  try {
    browser = await launchBrowser({
      binary: chromeBinary(),
      proxyPort: forward.address().port,
      userDataDir: path.join(dir, 'profile'),
      logPath: path.join(dir, 'chrome.log'),
      trustedSpki: '',
    });
    const tabs = new Tabs({
      browser, assets: new Map(), accessKey: 'test-key', origin: `http://127.0.0.1:${server.address().port}`, cdn: 'link',
    });
    // Three tabs, each with its own session storage, so each reloads once: the cause and the reload repeat.
    for (let attempt = 1; attempt <= 3; attempt++) {
      const tab = await openMeasuredTab(tabs, 'no-such-message');
      await tabs.navigate(tab, '/');
      const record = await waitFor(() => {
        const current = openRecord(tab.reports);
        return current.loadWall !== null && current.reloadCauses.length > 0 ? current : null;
      }, 20000, `the reloaded document of attempt ${attempt} to report its load`);
      assert.deepEqual(record.reloadCauses, ['stale_asset'], `attempt ${attempt}: the reload names its cause and no frame counts`);
      await tabs.close(tab);
    }
  } finally {
    if (browser !== null) {
      await browser.shutdown();
    }
    forward.close();
    server.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The page a warm profile opens. It loads the product's own fetch wrapper (web/static/js/config.js), then fetches a
// same-origin file and an API path, which the worker below stores as the offline shell stores a fetched file.
const WARM_PAGE = `<!doctype html><title>warm</title>
<script src="/static/js/config.js"></script>
<script>
  (async () => {
    await navigator.serviceWorker.register('/warm-worker.js');
    await navigator.serviceWorker.ready;
    if (!navigator.serviceWorker.controller) {
      await new Promise((resolve) => navigator.serviceWorker.addEventListener('controllerchange', resolve, {once: true}));
    }
    const file = await fetch('/static/warm.js');
    const ping = await fetch('/api/ping');
    window.__warm = {file: file.status, ping: ping.status, websocketToken: withAccessToken('/ws').includes('token=')};
  })();
</script>`;

// The worker stores each same-origin file the page fetches with its request, as the offline shell's file cache does.
const WARM_WORKER = `
self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (event) => event.waitUntil(self.clients.claim()));
self.addEventListener('fetch', (event) => {
  if (!new URL(event.request.url).pathname.startsWith('/static/')) return;
  event.respondWith((async () => {
    const response = await fetch(event.request);
    await (await caches.open('warm-files')).put(event.request, response.clone());
    return response;
  })());
});`;

// The trial server's gate for the page: the API takes the key as a bearer or as the login cookie, as the server does.
function warmServer() {
  const cookie = `${LOGIN_COOKIE_NAME}=${loginCookieValue(WARM_ACCESS_KEY)}`;
  return http.createServer((request, response) => {
    const { pathname } = new URL(request.url, 'http://127.0.0.1');
    const send = (type, body) => {
      response.writeHead(200, { 'Content-Type': type });
      response.end(body);
    };
    if (pathname === '/') {
      send('text/html', WARM_PAGE);
    } else if (pathname === '/static/js/config.js') {
      send('text/javascript', fs.readFileSync(new URL('../../web/static/js/config.js', import.meta.url)));
    } else if (pathname === '/static/warm.js') {
      send('text/javascript', 'window.__warmFile = true;');
    } else if (pathname === '/warm-worker.js') {
      send('text/javascript', WARM_WORKER);
    } else if (pathname === '/api/ping') {
      const cookies = (request.headers.cookie ?? '').split(';').map((pair) => pair.trim());
      const authorized = request.headers.authorization === `Bearer ${WARM_ACCESS_KEY}` || cookies.includes(cookie);
      response.writeHead(authorized ? 200 : 401, { 'Content-Type': 'application/json' });
      response.end(authorized ? '{"ok":true}' : '{"detail":"Unauthorized"}');
    } else {
      response.writeHead(404);
      response.end();
    }
  });
}

// A warm profile is an evidence directory: the bench keeps it and the run's evidence copies it. The page's file and its
// API call reach the server, and the profile's files hold no byte of the access key. The worker's file is stored, so the
// scan has a cache entry to read.
test('a warm profile holds no access key bytes after the page fetches through its offline shell worker', async () => {
  const server = warmServer();
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  // The browser sends the page's plain-HTTP requests to the proxy the launch names, as the reload test does.
  const forward = http.createServer((request, response) => {
    const upstream = http.request(new URL(request.url), { method: request.method, headers: request.headers }, (answer) => {
      response.writeHead(answer.statusCode, answer.headers);
      answer.pipe(response);
    });
    upstream.on('error', (error) => response.destroy(error));
    request.pipe(upstream);
  });
  await new Promise((resolve) => forward.listen(0, '127.0.0.1', resolve));
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pn-warm-key-'));
  const profile = path.join(dir, 'profile');
  let browser = null;
  try {
    browser = await launchBrowser({
      binary: chromeBinary(),
      proxyPort: forward.address().port,
      userDataDir: profile,
      logPath: path.join(dir, 'chrome.log'),
      trustedSpki: '',
    });
    const tabs = new Tabs({
      browser,
      assets: new Map(),
      accessKey: WARM_ACCESS_KEY,
      origin: `http://127.0.0.1:${server.address().port}`,
      cdn: 'link',
    });
    const tab = await tabs.open('warm');
    await tabs.navigate(tab, '/');
    const warm = await waitFor(() => tab.evaluate('window.__warm ?? null'), 30000, 'the warm page to report its fetches');
    assert.deepEqual(warm, { file: 200, ping: 200, websocketToken: true }, 'the page reaches the server with no header');
    await tabs.close(tab);
  } finally {
    if (browser !== null) {
      await browser.shutdown();
    }
    forward.close();
    server.close();
  }
  try {
    const cacheDir = path.join(profile, 'Default', 'Service Worker', 'CacheStorage');
    const cached = fs.readdirSync(cacheDir, { recursive: true })
      .filter((name) => fs.statSync(path.join(cacheDir, name)).isFile());
    assert.ok(cached.length > 0, 'the worker stored no file in the profile, so the scan would prove nothing');
    assert.deepEqual(accessKeyFiles(profile), [], 'files of the warm profile hold the access key');
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
