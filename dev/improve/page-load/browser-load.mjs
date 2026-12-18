// The browser side of the page-load driver. A link is the bench's slow path to the trial server: a TLS front that
// forwards to the serve (dev/poor-network/front.mjs), and per session a shaping proxy at the bench's LINK profile in
// front of it (dev/poor-network/proxy.mjs). A session is one Chrome that the bench's launchBrowser
// (dev/poor-network/chrome.mjs) starts with a network log. Before each navigation, recordSession calls the session
// proxy's restartSpikeClock(), so the navigation's first 30 s hold no delay spike.

import { execFileSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

import { launchBrowser } from '../../poor-network/chrome.mjs';
import { startFront } from '../../poor-network/front.mjs';
import { ShapingProxy } from '../../poor-network/proxy.mjs';
import { CODE_BLOCK_TRANSIENT_SOURCE, readCodeBlockTransient } from './code-block-transient.mjs';
import { isStatusHref, STATUS_PATH } from './devtools-netlog-correlation.mjs';
import { SHELL_REPORT_INIT } from './shell-wait.mjs';

// The serve's access key is kept in this local storage item, as the bench's tabs and the capture keep it.
const ACCESS_KEY_NAME = 'charliebot_access_key';
// A navigation that has not settled in this time names the requests it still waits for and stops the run.
const NAVIGATION_TIMEOUT_MS = 120000;
// A request is finished only when DevTools reports a terminal loading event. A cache notification is not completion.
const FINISHED_EVENTS = new Set(['Network.loadingFinished', 'Network.loadingFailed']);
// The DevTools Network events that a navigation keeps, so a gate dump can name each event's request and timestamps.
const KEPT_NETWORK_EVENTS = new Set([
  'Network.requestWillBeSent', 'Network.responseReceived', 'Network.loadingFinished', 'Network.dataReceived',
]);

// The error of a navigation that did not settle in time. `settleTimeout` marks it for the driver's navigation records.
function settleTimeoutError(message) {
  return Object.assign(new Error(message), { settleTimeout: true });
}

// A self-signed certificate for the TLS front, and the base64 SHA-256 of its public key, which Chrome trusts by name.
// The same openssl call as dev/poor-network/bench.mjs's makeCertificate, which that file does not export.
function makeCertificate(dir) {
  fs.mkdirSync(dir, { recursive: true });
  const key = path.join(dir, 'key.pem');
  const cert = path.join(dir, 'cert.pem');
  try {
    execFileSync(
      'openssl',
      [
        'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes',
        '-keyout', key, '-out', cert, '-days', '2', '-subj', '/CN=localhost',
        '-addext', 'subjectAltName=DNS:localhost,IP:127.0.0.1',
      ],
      { stdio: 'ignore' },
    );
  } catch (error) {
    throw new Error(`openssl could not make the TLS front's certificate: ${error.message}`);
  }
  const certPem = fs.readFileSync(cert);
  const spkiDer = new crypto.X509Certificate(certPem).publicKey.export({ type: 'spki', format: 'der' });
  return {
    key: fs.readFileSync(key),
    cert: certPem,
    spki: crypto.createHash('sha256').update(spkiDer).digest('base64'),
  };
}

// The link every session shares: the TLS front in front of the serve. `origin` is the page's origin in the browser.
// `startProxy()` starts one session's shaping proxy and returns its port, `stop` and `restartSpikeClock`.
export async function startLink({ serve, dir }) {
  const tls = makeCertificate(dir);
  let front;
  try {
    front = await startFront({ key: tls.key, cert: tls.cert, target: serve });
  } catch (error) {
    throw new Error(`the TLS front did not start in front of ${serve.host}:${serve.port}: ${error.message}`);
  }
  return {
    origin: `https://localhost:${front.port}`,
    trustedSpki: tls.spki,
    async startProxy() {
      const proxy = new ShapingProxy({ target: { host: '127.0.0.1', port: front.port } });
      let port;
      try {
        port = await proxy.start();
      } catch (error) {
        throw new Error(`the shaping relay did not start in front of the TLS front: ${error.message}`);
      }
      return { port, stop: () => proxy.stop(), restartSpikeClock: () => proxy.restartSpikeClock() };
    },
    close: () => front.close(),
  };
}

// The page's own requests and load event, from the tab's DevTools events. Expected requests belong to the main-frame
// navigation only when their loaderId matches its Document request. The trace also retains requests from old loaders
// that begin late, so the netlog reader can exclude them from the new navigation.
export class NavigationWatch {
  #sessionId;
  #requests = new Map();
  #navigation = null;
  #wake = null;

  constructor(sessionId) {
    this.#sessionId = sessionId;
  }

  onMessage(message) {
    if (message.sessionId !== this.#sessionId || message.method === undefined) {
      return;
    }
    const { method, params } = message;
    if (this.#navigation === null) return;
    if (KEPT_NETWORK_EVENTS.has(method)) this.#navigation.events.push(this.#keptEventOf(method, params));
    if (method === 'Page.loadEventFired') {
      this.#navigation.loaded = true;
    } else if (method === 'Network.requestWillBeSent') {
      this.#requestWillBeSent(params);
    } else if (method === 'Network.responseReceived') {
      const request = this.#requests.get(params.requestId);
      if (request !== undefined) {
        request.status = params.response.status;
        request.fromServiceWorker = params.response.fromServiceWorker === true;
        request.serviceWorkerResponseSource = params.response.serviceWorkerResponseSource ?? null;
        request.fromDiskCache = params.response.fromDiskCache === true;
        request.fromPrefetchCache = params.response.fromPrefetchCache === true;
      }
    } else if (method === 'Network.requestServedFromCache') {
      const request = this.#requests.get(params.requestId);
      if (request !== undefined) request.servedFromCache = true;
    } else if (FINISHED_EVENTS.has(method)) {
      this.#requestFinished(method, params);
    } else {
      return;
    }
    this.#wake?.();
  }

  // A kept Network event: its method, its request and loader, its URL, and its timestamp and wallTime in DevTools
  // seconds (null where the event has none). A later event names no URL or loader of its own, so they come from its
  // request.
  #keptEventOf(method, params) {
    const request = this.#requests.get(params.requestId);
    return {
      method,
      request_id: params.requestId,
      loader_id: params.loaderId ?? request?.loaderId ?? null,
      url: params.request?.url ?? request?.href ?? null,
      timestamp: params.timestamp ?? null,
      wall_time: params.wallTime ?? null,
    };
  }

  #requestWillBeSent(params) {
    const href = new URL(params.request.url).href;
    const request = {
      requestId: params.requestId,
      loaderId: params.loaderId ?? '',
      href,
      method: params.request.method,
      type: params.type ?? 'Other',
      startMs: params.timestamp * 1000,
      endMs: null,
      status: null,
      fromServiceWorker: false,
      serviceWorkerResponseSource: null,
      fromDiskCache: false,
      fromPrefetchCache: false,
      servedFromCache: false,
      finished: false,
      failed: false,
    };
    this.#navigation.requests.push(request);
    this.#requests.set(params.requestId, request);

    if (request.type === 'Document' && href === this.#navigation.documentHref) {
      if (this.#navigation.loaderId !== null) {
        this.#navigation.error = new Error(`the navigation to ${href} sent more than one Document request`);
      } else if (request.loaderId === '') {
        this.#navigation.error = new Error(`the navigation to ${href} has no DevTools loaderId`);
      } else {
        this.#navigation.loaderId = request.loaderId;
      }
    }

    if (request.loaderId !== '' && request.loaderId === this.#navigation.loaderId) {
      this.#waitFor(params.requestId, href);
    }
  }

  // A request of the navigation's loader that matches an expected path answers that path: the path's entry gives way
  // to the request's own entry, keyed by its DevTools requestId. A second request for the same path adds its own entry.
  #waitFor(requestId, href) {
    const navigation = this.#navigation;
    const expectedKey = this.#expectedKeyOf(href);
    if (expectedKey === null) return;
    navigation.pending.delete(expectedKey);
    navigation.pending.set(requestId, expectedKey);
  }

  #expectedKeyOf(href) {
    const navigation = this.#navigation;
    if (isStatusHref(href)) {
      if (![...navigation.expected].some(isStatusHref)) return null;
      if (navigation.statusRequestSeen) return null;
      navigation.statusRequestSeen = true;
      return STATUS_PATH;
    }
    return navigation.expected.has(href) ? href : null;
  }

  // A request clears only its own entry, so another request for the same URL never clears it.
  #requestFinished(method, params) {
    const request = this.#requests.get(params.requestId);
    if (request === undefined) return;
    request.finished = method === 'Network.loadingFinished';
    request.failed = method === 'Network.loadingFailed';
    request.endMs = params.timestamp === undefined ? null : params.timestamp * 1000;
    this.#navigation.pending.delete(params.requestId);
  }

  // Starts a navigation's wait: the load event and each expected path are pending until the navigation settles. Each
  // entry of `pending` is keyed by its expected path until a request answers it, then by that request's DevTools
  // requestId; its value names the expected path. The status request is the first request from the navigation's
  // main-frame loader, matched by path.
  begin(documentHref, expectedHrefs) {
    this.#navigation = {
      documentHref,
      loaderId: null,
      requests: [],
      expected: new Set(expectedHrefs),
      pending: new Map(expectedHrefs.map((href) => {
        const key = isStatusHref(href) ? STATUS_PATH : href;
        return [key, key];
      })),
      statusRequestSeen: false,
      loaded: false,
      error: null,
      events: [],
    };
  }

  // The navigation's state as it ends: whether its load event fired, and each entry still pending, as { href, state }.
  // An entry keyed by a request's requestId was answered by that request, which is pending until it finishes. An entry
  // still keyed by its expected path has no request of its own yet, so the requests of that path from another loader
  // decide its state: none is not-requested, one that has not finished is requested-not-finished, and all of them
  // finished without answering the entry is finished-not-matched.
  endState() {
    const navigation = this.#navigation;
    const entries = [...navigation.pending].map(([key, expectedKey]) => {
      if (key !== expectedKey) return { href: expectedKey, state: 'requested-not-finished' };
      const answers = (href) => (expectedKey === STATUS_PATH ? isStatusHref(href) : href === expectedKey);
      const seen = navigation.requests.filter((request) => answers(request.href));
      if (seen.length === 0) return { href: expectedKey, state: 'not-requested' };
      const unfinished = seen.some((request) => !request.finished && !request.failed);
      return { href: expectedKey, state: unfinished ? 'requested-not-finished' : 'finished-not-matched' };
    });
    return { loadFired: navigation.loaded, entries };
  }

  settled() {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.#wake = null;
        const state = this.#navigation.loaded ? 'fired' : 'not fired';
        reject(settleTimeoutError(
          `the load did not settle within ${NAVIGATION_TIMEOUT_MS} ms: the load event has ${state}, `
          + `still waiting for ${[...this.#navigation.pending.values()].join(', ') || 'nothing'}`,
        ));
      }, NAVIGATION_TIMEOUT_MS);
      this.#wake = () => {
        if (this.#navigation.error !== null) {
          clearTimeout(timer);
          this.#wake = null;
          reject(this.#navigation.error);
          return;
        }
        if (!this.#navigation.loaded || this.#navigation.pending.size > 0) {
          return;
        }
        clearTimeout(timer);
        this.#wake = null;
        if (this.#navigation.loaderId === null) {
          reject(new Error(`the navigation to ${this.#navigation.documentHref} has no main-frame Document request`));
          return;
        }
        resolve({
          loaderId: this.#navigation.loaderId,
          events: this.#navigation.events,
          requests: this.#navigation.requests.map((request) => ({
            requestId: request.requestId,
            loaderId: request.loaderId,
            href: request.href,
            method: request.method,
            type: request.type,
            startMs: request.startMs,
            endMs: request.endMs,
            status: request.status,
            fromServiceWorker: request.fromServiceWorker,
            serviceWorkerResponseSource: request.serviceWorkerResponseSource,
            fromDiskCache: request.fromDiskCache,
            fromPrefetchCache: request.fromPrefetchCache,
            servedFromCache: request.servedFromCache,
            finished: request.finished,
            failed: request.failed,
          })),
        });
      };
      this.#wake();
    });
  }
}

// The tab of one session. It sends the serve's access key as the capture does, with the Authorization header and the
// local storage item. Returns `{ navigate, page }`: `navigate(url, expectedPaths)` loads the URL and resolves once it
// has settled, and `page` is the tab's CDP page. Each tab adds the shell's warm report before the page's scripts, for
// the repeat row's wait (shell-wait.mjs). With `enableCodeBlockTransient` the code-block observer is added before the
// page's scripts too, and each navigation's trace carries its record as `code_block_transient`.
export async function openTab(browser, { accessKey, origin, enableCodeBlockTransient }) {
  const page = await browser.newPage();
  await page.send('Network.setExtraHTTPHeaders', { headers: { Authorization: `Bearer ${accessKey}` } });
  await page.send('Page.addScriptToEvaluateOnNewDocument', {
    source: `if (location.origin === ${JSON.stringify(origin)}) `
      + `localStorage.setItem(${JSON.stringify(ACCESS_KEY_NAME)}, ${JSON.stringify(accessKey)});`,
  });
  await page.send('Page.addScriptToEvaluateOnNewDocument', { source: SHELL_REPORT_INIT });
  if (enableCodeBlockTransient) {
    await page.send('Page.addScriptToEvaluateOnNewDocument', { source: CODE_BLOCK_TRANSIENT_SOURCE });
  }
  const watch = new NavigationWatch(page.sessionId);
  browser.onMessage((message) => watch.onMessage(message));
  const navigate = async (url, expectedPaths) => {
    watch.begin(new URL(url).href, expectedPaths.map((expected) => new URL(expected, origin).href));
    try {
      const navigation = await page.send('Page.navigate', { url });
      if (navigation.errorText) {
        throw new Error(`the navigation to ${url} failed: ${navigation.errorText}`);
      }
      const settled = await watch.settled();
      if (!enableCodeBlockTransient) return settled;
      return { ...settled, code_block_transient: await readCodeBlockTransient(page) };
    } catch (error) {
      // The end state travels with the error, so the driver's navigation record reads how the navigation ended.
      error.navigationEnd = watch.endState();
      throw error;
    }
  };
  return { navigate, page };
}

// One Chrome session: a fresh profile behind a fresh shaping proxy, and one tab. `drive(navigate, page)` loads the
// pages it needs, and `page` is the tab's CDP page. The browser then shuts down, which completes the network log at
// `netLogPath`. `afterShutdown(profileDir)`, when given, reads the profile once the browser has shut down, and the
// profile is removed after it returns or throws.
export async function recordSession(
  { link, binary, accessKey, profileDir, logPath, netLogPath, enableCodeBlockTransient, afterShutdown = null },
  drive,
) {
  const proxy = await link.startProxy();
  let result;
  try {
    const browser = await launchBrowser({
      binary,
      proxyPort: proxy.port,
      userDataDir: profileDir,
      logPath,
      trustedSpki: link.trustedSpki,
      netLogPath,
    });
    try {
      const { navigate, page } = await openTab(browser, { accessKey, origin: link.origin, enableCodeBlockTransient });
      // Each navigation restarts the spike clock first, so the navigation's first 30 s hold no spike, whenever in the
      // session it starts.
      result = await drive(async (url, expectedPaths) => {
        proxy.restartSpikeClock();
        return navigate(url, expectedPaths);
      }, page);
    } finally {
      await browser.shutdown();
    }
    if (afterShutdown !== null) afterShutdown(profileDir);
  } finally {
    await proxy.stop();
    fs.rmSync(profileDir, { recursive: true, force: true });
  }
  if (!fs.existsSync(netLogPath)) {
    throw new Error(`Chrome wrote no network log at ${netLogPath}`);
  }
  return result;
}
