// The browser's tabs for the bench: each tab records its network events (request bytes, WebSocket frames, handshakes) and
// answers the page's CDN requests from the local assets. A tab also drives the page: it clicks a session row, sends a
// message, and reports when a text shows in the chat, all with timestamps in wall-clock milliseconds, which the bench
// shares with the server and the proxy.

import zlib from 'node:zlib';

import {LOGIN_COOKIE_NAME, loginCookieValue} from '../../scripts/login_cookie.js';
import { INTERCEPT_PATTERNS } from './assets.mjs';
import { OTHER_SESSION_RECORD, SERVICE_WORKER_RECORD, clickRecord } from './byte-records.mjs';
import { BrowserTeardownError } from './chrome.mjs';
import { pageAccessScript } from './page-access.mjs';
import { redactTokenText } from './netlog-redact.mjs';
import { ABORTED_ERROR, initiatorFunctionOf, lifecycleOf, workerPathOf } from './worker-records.mjs';

const POLL_MS = 25;
// The wait for a background tab to report hidden after the visible tab is activated: Chrome's visibility change
// follows the activation command by a frame or more, and later while the host is loaded.
const VISIBILITY_TIMEOUT_MS = 30000;
// The wait for a row that a group's "Show all" fetches: the full listing crosses the link beside the background load.
const ROW_PAINT_TIMEOUT_MS = 180000;

// A page expression for the session's row anchor in the sidebar list, or undefined when the list has no such row.
function sessionRowExpression(sessionId) {
  return `Array.from(document.querySelectorAll('#session-list a.session-row'))
    .find((link) => link.href.includes('session=${sessionId}&') || link.href.endsWith('session=${sessionId}'))`;
}

// The sidebar spinner probe the page runs while the bench measures a turn: it
// counts the full sidebar repaints — the paints that replace the session
// list's rows wholesale — and the spinner restarts, a visible running
// spinner's rotation jumping against its steady turn, which is the stutter a
// repaint gives every recreated spinner. The restart check samples every
// running spinner's rotation angle on each frame and flags a move that leaves
// the angle the steady turn predicts by more than 45 degrees (a frame's
// sampling lag stays under 10 degrees). The counts ride in
// window.__pnSidebarProbe for sidebarProbeCounts().
const SIDEBAR_PROBE_SOURCE = `(() => {
  if (window.__pnSidebarProbe) return;
  const probe = { repaints: 0, restarts: 0 };
  window.__pnSidebarProbe = probe;
  const hasRow = (nodes) => [...nodes].some((node) =>
    node.nodeType === 1 && (node.matches('a.session-row') || node.querySelector('a.session-row')));
  const list = document.getElementById('session-list');
  if (list) {
    new MutationObserver((records) => {
      for (const record of records) {
        if (hasRow(record.removedNodes) && hasRow(record.addedNodes)) probe.repaints += 1;
      }
    }).observe(list, { childList: true, subtree: true });
  }
  const phase = new Map();
  const angleOf = (el) => {
    const matrix = getComputedStyle(el).transform.match(/matrix\\(([^)]+)\\)/);
    if (!matrix) return null;
    const parts = matrix[1].split(',').map(Number);
    const angle = (Math.atan2(parts[1], parts[0]) * 180) / Math.PI;
    return angle < 0 ? angle + 360 : angle;
  };
  const sample = () => {
    if (!window.__pnSidebarProbe) return;
    const now = Date.now();
    const seen = new Set();
    document.querySelectorAll('svg[id^="spinner-"]').forEach((el) => {
      if (el.classList.contains('hidden')) return;
      seen.add(el.id);
      const angle = angleOf(el);
      if (angle === null) return;
      const prev = phase.get(el.id);
      if (prev) {
        const expected = (prev.angle + (now - prev.at) * 0.36) % 360;
        const drift = Math.abs(((angle - expected) % 360 + 540) % 360 - 180);
        if (drift > 45) probe.restarts += 1;
      }
      phase.set(el.id, { at: now, angle });
    });
    for (const id of [...phase.keys()]) {
      if (!seen.has(id)) phase.delete(id);
    }
    requestAnimationFrame(sample);
  };
  requestAnimationFrame(sample);
})()`;

// The error Chrome reports on the requests it drops when the host's network changes: a veth interface added or
// removed beside the browser closes every connection and fails the requests in flight, a document cut mid-body
// included. A load failure with this error says what the host did, not what the page did.
export const NETWORK_CHANGED_ERROR = 'net::ERR_NETWORK_CHANGED';

// An aborted request (ABORTED_ERROR: Chrome's ERR_ABORTED, which endReplacedRequests also writes for a request its
// replaced document left) does not invalidate a held repetition, and a fail-fast wait does not end on it.
function isAborted(error) {
  return error.startsWith(ABORTED_ERROR);
}

// The binding a measured page reports through: `window[PAGE_REPORT_BINDING](json)` hands the tab one JSON report. A
// binding outlives a reload, so the reports of every document of a tab arrive on the tab.
export const PAGE_REPORT_BINDING = '__pnReport';

export function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

// Polls `check` until it returns a truthy value, and returns that value; null when `timeoutMs` passes first.
export async function pollFor(check, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const value = await check();
    if (value) {
      return value;
    }
    if (Date.now() > deadline) {
      return null;
    }
    await sleep(POLL_MS);
  }
}

// Polls `check` until it returns a truthy value, and returns that value. Fails after `timeoutMs`.
export async function waitFor(check, timeoutMs, label) {
  const value = await pollFor(check, timeoutMs);
  if (value === null) {
    throw new Error(`timed out after ${timeoutMs} ms waiting for ${label}`);
  }
  return value;
}

export class Tab {
  name;
  page;
  // requestId -> {url, startAt, finishAt, bytes, status, wireStatus, failed, failedAt, path}, in the order the browser
  // sent them. `status` is the answer the page got. `wireStatus` is the one the server sent: a revalidated answer
  // reaches the page as the cached 200, while its wire status is 304. `failedAt`, `path` (the worker path tag of
  // worker-records.mjs), `initiatorFunction` (the innermost frame's function name) and `tab` (this tab's name) feed the
  // worker record and the background rows. `url` and `initiatorUrl` hold their token values redacted.
  requests = new Map();
  // Every WebSocket frame the page received: {at, bytes, type, text, requestId}.
  frames = [];
  // Every WebSocket the page opened: {at, url, requestId}, with the url's token value redacted.
  sockets = [];
  // Every WebSocket handshake answer: {at, status, requestId}.
  handshakes = [];
  // Every WebSocket handshake the browser started sending: {at, requestId}. Creation precedes it when the request
  // waits in the browser's connection pool.
  handshakeSends = [];
  // Every WebSocket close the browser saw: {at, requestId, error}.
  socketCloses = [];
  // The page's console calls and uncaught exceptions, oldest first, capped so a chatty page cannot grow them
  // without bound: what the page said about its own sockets and failures.
  consoleLines = [];
  pageErrors = [];
  // Every main-frame navigation the tab's page committed: {at, url}. A send that fails names the navigations it
  // overlapped (sendText).
  navigations = [];
  // Every request the host's network change dropped: {at, url}. A document among them means the measurement
  // recorded the host's behaviour, not the page's.
  networkChanged = [];
  // Every request that failed, as {at, url, error, invalidates}, oldest first. `invalidates` is false for an aborted
  // request: a held repetition with an invalidating failure before its blackout is invalid, and an aborted one is not.
  failures = [];
  // Every report the page sent through PAGE_REPORT_BINDING, oldest first, as the page wrote it.
  reports = [];
  // Every Show all click showRow made on this tab, oldest first, as {at, sessionId, paintedAt}. `at` is read on the
  // Node side after the page's click returned, so it lags the click by one round trip; `paintedAt` is read once the
  // row shows.
  showAllClicks = [];
  // Every chunk of response body the browser received, oldest first, as {at, requestId, bytes}: one per
  // Network.dataReceived, and one per loadingFinished for what the response's total adds beyond its chunks (headers).
  dataChunks = [];
  // The bytes of the chunks each request has so far, by requestId.
  chunkBytes = new Map();
  // The responses that came without a request entry, by requestId, as {type, url}.
  unmatchedResponses = new Map();
  // The wire headers of each request, by requestId, as Chrome's ExtraInfo events report them: `request` is the request
  // headers Chrome sent, with the validators and encodings it adds itself, and `response` the headers the server
  // answered with. `servedFromMemoryCache` is set when Chrome answered from its memory cache. document-record.mjs reads
  // them; the trace does not carry them.
  wireHeaders = new Map();
  // The URLs whose 200 bodies the tab keeps, as `request.body` text: a request's body reads after it finishes. A
  // request that finished before keepBodies has no `body`.
  #bodyPattern = null;
  #bodyReads = new Set();
  // Reads the byte records' context of the browser the tab belongs to (Tabs.recordContext).
  #recordContext;

  // `recordContext` is a function that returns that context.
  constructor(name, page, recordContext) {
    this.name = name;
    this.page = page;
    this.#recordContext = recordContext;
  }

  // The byte records' context of the browser this tab belongs to.
  recordContext() {
    return this.#recordContext();
  }

  // The Show all clicks of this tab as byte records, each with the bytes of its window by route.
  clickRecords() {
    return this.showAllClicks.map((click) => clickRecord(click, this.#recordContext()));
  }

  // Keeps the body of every later 200 answer whose URL matches `pattern`.
  keepBodies(pattern) {
    this.#bodyPattern = pattern;
  }

  // Waits until every kept body that a finished request owes has been read, also the ones whose requests finish while
  // this waits: a read that starts after the loop took its snapshot is awaited on the next pass.
  async bodiesRead() {
    while (this.#bodyReads.size > 0) {
      await Promise.all([...this.#bodyReads]);
    }
  }

  // The DOM. Each call runs in the page.
  evaluate(expression) {
    return this.page.evaluate(expression);
  }

  // Waits for the page's load event and the app's mount of the chat area. A load that hangs is the harness's, not the
  // page's: a CDN request the harness paused and then failed to answer stops the load event, and nothing in the page
  // retries it. One reload starts the load again instead of losing the rep to it. Every scenario times its windows
  // from after this call, so the retry moves no figure. A second stall fails the rep with the tab's state at the stall.
  async ready() {
    try {
      await waitFor(() => this.#loaded(), 240000, `${this.name} to load the chat`);
    } catch {
      const state = await this.diagnose(0).catch((error) => `the tab did not answer: ${error.message}`);
      await this.page.send('Page.reload', { ignoreCache: true }).catch(() => {});
      await waitFor(
        () => this.#loaded(),
        240000,
        `${this.name} to load the chat after one stalled load; at the stall: ${state.slice(0, 500)}`,
      );
    }
  }

  // The page has run its load event and mounted the chat area.
  #loaded() {
    return this.evaluate("document.readyState === 'complete' && !!document.getElementById('msg-input')")
      .catch(() => false);
  }

  // Installs the sidebar spinner probe (SIDEBAR_PROBE_SOURCE above) on this tab. Call on the visible tab before the
  // window whose counts the scenario reports.
  async installSidebarProbe() {
    await this.evaluate(SIDEBAR_PROBE_SOURCE);
  }

  // The probe's counts since its install: {repaints, restarts}, or null when the probe is not installed.
  async sidebarProbeCounts() {
    return this.evaluate(
      'window.__pnSidebarProbe ? {repaints: window.__pnSidebarProbe.repaints, restarts: window.__pnSidebarProbe.restarts} : null');
  }

  // Puts the session's sidebar row on screen, as a person does before clicking it. A group paints its first five roots
  // and keeps the others behind its "Show all" toggle (web/static/js/sidebar/groups.js). A kept-back row is either
  // hidden in the document, or absent when the page carries only the first screen's rows; in that case the toggle
  // fetches the full listing and repaints the list. A painted row needs nothing. Otherwise the bench clicks the toggle
  // of the session's group and waits for the row. When the row is not painted and the group shows no toggle to click,
  // the call fails. The toggle's fetch shares the link, so call this before a timed click. Returns whether it clicked
  // the toggle.
  async showRow(session) {
    const step = await this.evaluate(`(() => {
      const row = ${sessionRowExpression(session.id)};
      if (row && row.checkVisibility()) return 'painted';
      const toggle = Array.from(document.querySelectorAll('.session-group-limit-toggle')).find((button) =>
        button.dataset.sgroupLimitToggleKey === ${JSON.stringify(session.group)}
          && button.getAttribute('aria-expanded') === 'false' && button.checkVisibility());
      if (!toggle) return 'unreachable';
      toggle.click();
      return 'expanded';
    })()`);
    if (step === 'unreachable') {
      throw new Error(`no sidebar row for session ${session.id} on ${this.name}, and its group ` +
        `${JSON.stringify(session.group)} shows no Show all toggle`);
    }
    if (step === 'painted') {
      return false;
    }
    const click = { at: Date.now(), sessionId: session.id, paintedAt: null };
    this.showAllClicks.push(click);
    await waitFor(
      () => this.evaluate(`(() => { const row = ${sessionRowExpression(session.id)}; return !!row && row.checkVisibility(); })()`),
      ROW_PAINT_TIMEOUT_MS,
      `${this.name} to paint the row of session ${session.id} after its group's Show all`,
    );
    click.paintedAt = Date.now();
    return true;
  }

  // Clicks the session's row, which runs the page's own switch as a person's click does. The row must be on screen:
  // showRow puts a row that its group keeps back there.
  async clickSession(sessionId) {
    const clicked = await this.evaluate(`(() => {
      const anchor = ${sessionRowExpression(sessionId)};
      if (!anchor || !anchor.checkVisibility()) return null;
      const at = Date.now();
      anchor.click();
      return at;
    })()`);
    if (clicked === null) {
      throw new Error(`no painted sidebar row for session ${sessionId} on ${this.name}`);
    }
    return clicked;
  }

  // Writes the text into the composer and clicks send, as a person does. Returns the click's wall-clock time.
  // A failed send names what the page did while it ran: the URL before and after, and the navigations, page errors and
  // console lines since the send began. The error keeps its cause, so a page failure is not a bare 'Uncaught'.
  async sendText(text) {
    const sendStart = Date.now();
    const urlBefore = await this.evaluate('location.href');
    try {
      return await this.evaluate(`(() => {
        const input = document.getElementById('msg-input');
        const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set;
        setter.call(input, ${JSON.stringify(text)});
        input.dispatchEvent(new Event('input', { bubbles: true }));
        const at = Date.now();
        document.getElementById('send-btn').click();
        return at;
      })()`);
    } catch (err) {
      const urlAfter = await this.evaluate('location.href').catch((readErr) => `unreadable: ${readErr.message}`);
      const evidence = {
        urlBefore: redactTokenText(urlBefore),
        urlAfter: redactTokenText(urlAfter),
        navigations: this.navigations.filter((nav) => nav.at >= sendStart),
        pageErrors: this.pageErrors.filter((error) => error.at >= sendStart),
        consoleLines: this.consoleLines.filter((line) => line.at >= sendStart),
      };
      throw new Error(`${err.message}; the send window: ${JSON.stringify(evidence)}`, { cause: err });
    }
  }

  // Starts watching the chat for `marker`. The page records the wall-clock time the marker first shows in the chat.
  async watchChat(name, marker) {
    await this.evaluate(`(() => {
      window.__pnWatch = window.__pnWatch || {};
      const entry = { at: null };
      window.__pnWatch[${JSON.stringify(name)}] = entry;
      const check = () => {
        if (entry.at === null && (document.getElementById('messages')?.textContent || '').includes(${JSON.stringify(marker)})) {
          entry.at = Date.now();
        }
      };
      new MutationObserver(check).observe(document.body, { subtree: true, childList: true, characterData: true });
      check();
    })()`);
  }

  // Starts watching the page's own switch telemetry for `sessionId`: the switch's completed phase,
  // which the page dispatches when the first screen has rendered. The detection reads the phase
  // and not the chat's text, because the first screen renders the session's newest turn, and a
  // turn a reminder woke can sit between the switch's click and the text a watcher might seek.
  async watchSwitchPhase(name, sessionId) {
    await this.evaluate(`(() => {
      window.__pnWatch = window.__pnWatch || {};
      const entry = { at: null };
      window.__pnWatch[${JSON.stringify(name)}] = entry;
      document.addEventListener('charliebot:session-switch-phase', (ev) => {
        if (entry.at === null && ev.detail && ev.detail.phase === 'completed'
            && ev.detail.to_session === ${JSON.stringify(sessionId)}) {
          entry.at = Date.now();
        }
      });
    })()`);
  }

  // When the watched marker showed after `from`, and whether it did so only at the cap. A marker that has not shown
  // within `capMs` is recorded at `from + capMs`, so the time it reports is a lower bound.
  async shownBy(name, from, capMs) {
    const at = await pollFor(
      () => this.evaluate(`window.__pnWatch?.[${JSON.stringify(name)}]?.at ?? null`),
      capMs,
    );
    return at === null ? { at: from + capMs, capped: true } : { at, capped: false };
  }

  // Waits until the watched marker shows, and returns its wall-clock time.
  async whenShown(name, timeoutMs) {
    return waitFor(
      () => this.evaluate(`window.__pnWatch?.[${JSON.stringify(name)}]?.at ?? null`),
      timeoutMs,
      `${this.name} to show ${name}`,
    ).catch(async (caught) => {
      throw new Error(`${caught.message}; the tab since the start: ${await this.diagnose(0)}`);
    });
  }

  // Frames that arrived in [from, to] (wall-clock milliseconds), inclusive.
  framesBetween(from, to) {
    return this.frames.filter((frame) => frame.at >= from && frame.at <= to);
  }

  // The frames received in [from, to], counted and sized by type: what the window's socket bytes are made of.
  frameBreakdown(from, to) {
    const byType = {};
    for (const frame of this.framesBetween(from, to)) {
      const entry = byType[frame.type] ?? { count: 0, bytes: 0 };
      entry.count += 1;
      entry.bytes += frame.bytes;
      byType[frame.type] = entry;
    }
    return byType;
  }

  // What the tab has seen since `from`, for a timeout's message: the frame types, the sockets, and the chat's end.
  async diagnose(from) {
    const frameTypes = {};
    for (const frame of this.frames) {
      if (frame.at >= from) {
        frameTypes[frame.type] = (frameTypes[frame.type] ?? 0) + 1;
      }
    }
    const page = await this.evaluate(
      "({ href: location.href, chatEnd: (document.getElementById('messages')?.innerText ?? '').slice(-200) })",
    );
    const bootstraps = [...this.requests.values()]
      .filter((request) => request.url.includes('/bootstrap'))
      .map((request) => ({ finished: request.finishAt !== null, failed: request.failed }));
    return JSON.stringify({
      frameTypes,
      sockets: this.sockets.length,
      handshakes: this.handshakes.map((handshake) => handshake.status),
      bootstraps,
      page,
    });
  }

  // Bytes of every request whose URL matches `pattern` and that finished in [from, to].
  bytesOf(pattern, from, to) {
    let bytes = 0;
    for (const request of this.requests.values()) {
      if (pattern.test(request.url) && request.finishAt !== null && request.finishAt >= from && request.finishAt <= to) {
        bytes += request.bytes;
      }
    }
    return bytes;
  }

  // How often each request path went out in [from, to], for the requests whose URL matches
  // `pattern`. The path is the URL without its query, so a repeated download of one endpoint
  // shows as a count above one.
  requestPathCounts(pattern, from, to) {
    const counts = {};
    for (const request of this.requests.values()) {
      if (pattern.test(request.url) && request.startAt >= from && request.startAt <= to) {
        const path = new URL(request.url).pathname;
        counts[path] = (counts[path] ?? 0) + 1;
      }
    }
    return counts;
  }

  // The tab's requests and sockets as the trace records them, with times in ms from `origin`: every request in the order
  // the browser sent it, with its type, initiator, connection and whether a service worker or the disk cache answered.
  traceFrom(origin) {
    const ms = (t) => (t === null || t === undefined ? null : Math.round(t - origin));
    return {
      requests: [...this.requests.entries()].map(([id, r]) => ({
        id,
        url: r.url,
        type: r.type,
        initiator: r.initiator,
        initiatorUrl: r.initiatorUrl,
        connectionId: r.connectionId,
        fromServiceWorker: r.fromServiceWorker,
        fromDiskCache: r.fromDiskCache,
        status: r.status,
        wireStatus: r.wireStatus,
        failed: r.failed,
        startMs: ms(r.startAt),
        finishMs: ms(r.finishAt),
        bytes: r.bytes,
      })).sort((a, b) => a.startMs - b.startMs),
      sockets: this.sockets.map((s) => ({ at: ms(s.at), url: s.url, requestId: s.requestId })),
      handshakes: this.handshakes.map((h) => ({ at: ms(h.at), status: h.status })),
      socketCloses: this.socketCloses.map((c) => ({ at: ms(c.at), error: c.error })),
      frames: this.frames.map((f) => ({ at: ms(f.at), bytes: f.bytes, type: f.type })),
    };
  }

  // Chrome reports no event for a request that a navigation cancels, so the requests of a replaced document end at the
  // commit of the document that replaces it. A settle that waited on them would wait until its timeout. Each one is
  // recorded as an aborted failure.
  endReplacedRequests(loaderId) {
    const at = Date.now();
    for (const request of this.requests.values()) {
      if (request.finishAt === null && request.failed === null && request.loaderId !== loaderId) {
        this.recordFailure(request, 'net::ERR_ABORTED: the document was replaced', at);
      }
    }
  }

  // Marks `request` failed with `error`, and records the failure in `failures`: its time, and whether it invalidates.
  recordFailure(request, error, at) {
    request.failed = error;
    request.failedAt = at;
    this.failures.push({ at, url: request.url, error, invalidates: !isAborted(error) });
  }

  // The wire headers entry of a request, made on first use: Chrome's ExtraInfo events may arrive before or after the
  // request's own event, so either one creates it.
  #wireEntry(requestId) {
    let entry = this.wireHeaders.get(requestId);
    if (entry === undefined) {
      entry = { request: null, response: null, servedFromMemoryCache: false };
      this.wireHeaders.set(requestId, entry);
    }
    return entry;
  }

  // Routes one CDP event of this tab.
  handle(message, assets) {
    const at = Date.now();
    switch (message.method) {
      case 'Network.requestWillBeSent': {
        const { requestId, request } = message.params;
        const initiatorUrl = message.params.initiator?.url ?? null;
        this.requests.set(requestId, {
          url: redactTokenText(request.url),
          method: request.method ?? null,
          startAt: at,
          finishAt: null,
          bytes: 0,
          status: null,
          wireStatus: null,
          failed: null,
          failedAt: null,
          loaderId: message.params.loaderId ?? null,
          type: message.params.type ?? null,
          initiator: message.params.initiator?.type ?? null,
          initiatorUrl: initiatorUrl === null ? null : redactTokenText(initiatorUrl),
          initiatorFunction: initiatorFunctionOf(message.params.initiator),
          tab: this.name,
          path: workerPathOf(message.params.initiator),
          connectionId: null,
          fromServiceWorker: null,
          fromDiskCache: null,
          // The body of a POST, as the browser sent it (the page's telemetry carries its counts in it).
          postData: request.postData ?? null,
        });
        return;
      }
      case 'Network.responseReceived': {
        const request = this.requests.get(message.params.requestId);
        if (request) {
          request.status = message.params.response.status;
          request.connectionId = message.params.response.connectionId ?? null;
          request.fromServiceWorker = message.params.response.fromServiceWorker ?? null;
          request.fromDiskCache = message.params.response.fromDiskCache ?? null;
        } else {
          // A response without a request entry keeps its URL, so the bytes it carries still name their route.
          this.unmatchedResponses.set(message.params.requestId, {
            type: message.params.type ?? null,
            url: redactTokenText(message.params.response.url),
          });
        }
        return;
      }
      case 'Network.requestWillBeSentExtraInfo': {
        this.#wireEntry(message.params.requestId).request = message.params.headers;
        return;
      }
      case 'Network.responseReceivedExtraInfo': {
        const request = this.requests.get(message.params.requestId);
        if (request) request.wireStatus = message.params.statusCode;
        this.#wireEntry(message.params.requestId).response = message.params.headers;
        return;
      }
      case 'Network.requestServedFromCache': {
        this.#wireEntry(message.params.requestId).servedFromMemoryCache = true;
        return;
      }
      case 'Network.dataReceived': {
        const { requestId, encodedDataLength } = message.params;
        this.dataChunks.push({ at, requestId, bytes: encodedDataLength });
        this.chunkBytes.set(requestId, (this.chunkBytes.get(requestId) ?? 0) + encodedDataLength);
        return;
      }
      case 'Network.loadingFinished': {
        // The response's total covers its headers as well, and its chunks cover the rest: the difference is one more
        // chunk, at the time the response ended. A response with no request entry keeps the chunk too.
        const { requestId, encodedDataLength } = message.params;
        this.dataChunks.push({ at, requestId, bytes: encodedDataLength - (this.chunkBytes.get(requestId) ?? 0) });
        const request = this.requests.get(requestId);
        if (request) {
          request.finishAt = at;
          request.bytes = encodedDataLength;
          if (request.status === 200 && this.#bodyPattern?.test(request.url)) {
            this.#readBody(requestId, request);
          }
        }
        return;
      }
      case 'Page.frameNavigated': {
        // The main frame's new document has committed: the requests of the document it replaces end with it.
        if (!message.params.frame.parentId) {
          this.endReplacedRequests(message.params.frame.loaderId);
          this.navigations.push({ at, url: redactTokenText(message.params.frame.url) });
        }
        return;
      }
      case 'Network.loadingFailed': {
        const request = this.requests.get(message.params.requestId);
        if (request) {
          this.recordFailure(request, message.params.errorText, at);
          if (message.params.errorText === NETWORK_CHANGED_ERROR) {
            this.networkChanged.push({ at, url: request.url });
          }
        }
        return;
      }
      case 'Network.webSocketCreated':
        this.sockets.push({ at, url: redactTokenText(message.params.url), requestId: message.params.requestId });
        return;
      case 'Network.webSocketWillSendHandshakeRequest':
        this.handshakeSends.push({ at, requestId: message.params.requestId });
        return;
      case 'Network.webSocketHandshakeResponseReceived':
        this.handshakes.push({ at, status: message.params.response.status, requestId: message.params.requestId });
        return;
      case 'Network.webSocketClosed':
        this.socketCloses.push({ at, requestId: message.params.requestId, error: null });
        return;
      case 'Network.webSocketFrameError':
        this.socketCloses.push({ at, requestId: message.params.requestId, error: message.params.errorMessage });
        return;
      case 'Network.webSocketFrameReceived': {
        const payload = message.params.response.payloadData;
        // A binary frame is one catch-up's gzip batch: its members record as the text frames they
        // replace, stamped with the batch's own arrival, so the replay reads as it always did.
        if (message.params.response.opcode === 2) {
          let members;
          for (const encoding of ['base64', 'latin1']) {
            try {
              members = JSON.parse(zlib.gunzipSync(Buffer.from(payload, encoding)).toString('utf8'));
              break;
            } catch {
              members = null;
            }
          }
          members ??= [];
          for (const member of Array.isArray(members) ? members : []) {
            const text = JSON.stringify(member);
            this.frames.push({ at, bytes: Buffer.byteLength(text), type: member?.type ?? null, text, requestId: message.params.requestId });
          }
          return;
        }
        const text = payload;
        let type = null;
        try {
          type = JSON.parse(text).type ?? null;
        } catch {
          type = null;
        }
        this.frames.push({ at, bytes: Buffer.byteLength(text), type, text, requestId: message.params.requestId });
        return;
      }
      case 'Fetch.requestPaused':
        this.answerAsset(message.params, assets);
        return;
      case 'Runtime.consoleAPICalled': {
        const text = message.params.args.map((arg) => arg.value ?? arg.description ?? arg.type).join(' ');
        this.consoleLines.push({ at, text: text.slice(0, 200) });
        if (this.consoleLines.length > 50) this.consoleLines.shift();
        return;
      }
      case 'Runtime.exceptionThrown': {
        const details = message.params.exceptionDetails;
        const text = `${details.text} ${details.exception?.description ?? details.url ?? ''}`.trim();
        this.pageErrors.push({ at, text: text.slice(0, 300) });
        return;
      }
      case 'Runtime.bindingCalled':
        if (message.params.name === PAGE_REPORT_BINDING) {
          this.reports.push(JSON.parse(message.params.payload));
        }
        return;
      default:
    }
  }

  // Reads a finished request's body into `request.body`, which is null until the read ends. A read that fails leaves
  // the body null and its error in `request.bodyError`.
  #readBody(requestId, request) {
    request.body = null;
    const read = this.page
      .send('Network.getResponseBody', { requestId })
      .then(({ body, base64Encoded }) => {
        request.body = base64Encoded ? Buffer.from(body, 'base64').toString('utf8') : body;
      })
      .catch((caught) => {
        request.bodyError = caught.message;
      })
      .finally(() => this.#bodyReads.delete(read));
    this.#bodyReads.add(read);
  }

  // Serves a CDN request from the local assets, or fails it, so an unknown host never reaches the link. A fulfill the
  // browser refuses is answered with a failure instead: a request left paused blocks the page's load event for good.
  answerAsset(params, assets) {
    const asset = assets.get(params.request.url);
    const fail = () =>
      this.page.send('Fetch.failRequest', { requestId: params.requestId, errorReason: 'AddressUnreachable' })
        .catch(() => {});
    if (asset) {
      this.page.send('Fetch.fulfillRequest', {
        requestId: params.requestId,
        responseCode: 200,
        responseHeaders: [
          { name: 'Content-Type', value: asset.type },
          { name: 'Access-Control-Allow-Origin', value: '*' },
          { name: 'Cache-Control', value: 'max-age=31536000' },
        ],
        body: asset.body.toString('base64'),
      }).catch(fail);
    } else {
      fail();
    }
  }
}

// Opens tabs on one browser. Events are routed to the tab whose page they came from.
export class Tabs {
  #browser;
  #assets;
  #accessKey;
  #origin;
  #cdn;
  #tabs = [];
  // ENABLE_WORKER_TRANSFER_RECORD: whether the worker lifecycle is kept. Off, no ServiceWorker command is sent and no
  // lifecycle entry is kept.
  #recordWorkers;
  // The page session of the first tab, which enables ServiceWorker. The browser session refuses that domain, so the
  // lifecycle events arrive on this session.
  #lifecycleSession = null;
  // The worker lifecycle entries since attach, {at, event}, oldest first; and the versions whose first status is seen.
  #lifecycle = [];
  #seenVersionEvents = new Set();
  #workerTargets = 0;
  // The origin's service worker targets, which the browser attaches to as they start. Their network events go to one
  // record, so a trace can name the requests a worker sent for the page.
  #worker = new Tab(SERVICE_WORKER_RECORD, null, () => this.recordContext());
  #workerSessions = new Set();
  // The Network events of the sessions that are neither a tab nor the worker: a target the browser opens through the
  // proxy that is not a page of the bench. They are recorded here, so no transfer of the browser goes unattributed.
  #other = new Tab(OTHER_SESSION_RECORD, null, () => this.recordContext());

  // `origin` is the TLS front's https origin; the page and its socket live there. `cdn` says where the CDN files come
  // from: `local` answers them in the browser from the assets, so they never cross the link; `link` lets the browser
  // fetch them, through the proxy, from the CDN stand-in.
  constructor({ browser, assets, accessKey, origin, cdn, enableWorkerTransferRecord = false }) {
    if (cdn !== 'local' && cdn !== 'link') {
      throw new Error(`cdn must be local or link, got ${cdn}`);
    }
    if (typeof enableWorkerTransferRecord !== 'boolean') {
      throw new Error(`enableWorkerTransferRecord must be a boolean, got ${enableWorkerTransferRecord}`);
    }
    this.#browser = browser;
    this.#assets = assets;
    this.#accessKey = accessKey;
    this.#origin = origin;
    this.#cdn = cdn;
    this.#recordWorkers = enableWorkerTransferRecord;
    // A bench close ends the browser before this call answers, and the discovery has no later use then. Any other
    // failure is re-raised, so it stays unhandled and fails the run.
    browser.send('Target.setDiscoverTargets', { discover: true }).catch((error) => {
      if (error instanceof BrowserTeardownError) {
        console.warn('Target.setDiscoverTargets closed during the bench teardown');
        return;
      }
      throw error;
    });
    browser.onMessage((message) => {
      if (message.method === 'Target.targetCreated' && message.params.targetInfo.type === 'service_worker' &&
          message.params.targetInfo.url.startsWith(this.#origin)) {
        if (this.#recordWorkers) {
          this.#noteWorkerTarget();
        }
        const { targetId } = message.params.targetInfo;
        browser.send('Target.attachToTarget', { targetId, flatten: true })
          .then(({ sessionId }) => {
            this.#workerSessions.add(sessionId);
            return browser.sendTo(sessionId, 'Network.enable');
          })
          .catch((error) => {
            // The target ended before the call answered: Chrome answers a dead target's session with this message. A
            // bench close fails the call the closed browser never answered, as BrowserTeardownError. Only the worker's
            // own trace is lost in either case.
            if (error.message.endsWith(': Inspected target navigated or closed') ||
                error instanceof BrowserTeardownError) {
              console.warn('service worker target ' + targetId + ' closed during ' + error.message.split(':')[0]);
              return;
            }
            throw error;
          });
        return;
      }
      if (message.sessionId && this.#workerSessions.has(message.sessionId)) {
        this.#worker.handle(message);
        return;
      }
      if (!message.sessionId) {
        return;
      }
      if (message.sessionId === this.#lifecycleSession) {
        this.#noteLifecycle(message);
      }
      const tab = this.#tabs.find((candidate) => candidate.page.sessionId === message.sessionId);
      if (tab) {
        tab.handle(message, this.#assets);
        return;
      }
      // A command's answer has no method; only the Network events of an unknown session are kept.
      if (message.method?.startsWith('Network.')) {
        this.#other.handle(message);
      }
    });
  }

  get all() {
    return this.#tabs;
  }

  // The origin's service worker record: the requests its workers sent, in the shape a page's record has.
  get serviceWorker() {
    return this.#worker;
  }

  // What the byte records read: every tab, the service worker and the other sessions, with the bench origin and the
  // harness's assets. The assets count only when the harness answers the CDN files (`cdn: local`): in `link` mode the
  // browser fetches them over the link, so they take no harness class.
  recordContext() {
    const assets = this.#cdn === 'local' ? this.#assets : new Map();
    return {
      sources: [...this.#tabs, this.#worker, this.#other],
      origin: this.#origin,
      assets,
      lifecycle: this.#lifecycle,
    };
  }

  // A second service_worker target of the origin is a restart of the worker, as worker-records.mjs names it.
  #noteWorkerTarget() {
    this.#workerTargets += 1;
    if (this.#workerTargets > 1) {
      this.#lifecycle.push({ at: Date.now(), event: 'worker-restart' });
    }
  }

  // Keeps the first event of each worker version's install and activate, from a message of the lifecycle session.
  #noteLifecycle(message) {
    const at = Date.now();
    for (const { versionId, event } of lifecycleOf(message)) {
      const key = `${versionId} ${event}`;
      if (!this.#seenVersionEvents.has(key)) {
        this.#seenVersionEvents.add(key);
        this.#lifecycle.push({ at, event });
      }
    }
  }

  // The service worker requests of this browser, as Tab.traceFrom lists a tab's requests.
  workerTrace(origin) {
    return this.#worker.traceFrom(origin).requests;
  }

  // Every request that failed on a tab or on the service worker, oldest first: {at, url, error, invalidates, source},
  // where `source` is the tab's name, or 'service worker'. Aborted requests are included, with `invalidates` false.
  failures() {
    return [...this.#tabs, this.#worker]
      .flatMap((tab) => tab.failures.map((failure) => ({ ...failure, source: tab.name })))
      .sort((left, right) => left.at - right.at);
  }

  // Opens a tab, with the login cookie, the access key in its page's memory (page-access.mjs) and, for `local` CDN
  // files, the intercepted CDN patterns.
  // `initScript`, when given, runs in each document of the tab before the page's own scripts. A background tab opens
  // hidden, so a scenario's other tabs never take the active state from the tab it shows.
  async open(name, initScript = null, { background = false } = {}) {
    const page = await this.#browser.newPage({ background });
    const tab = new Tab(name, page, () => this.recordContext());
    this.#tabs.push(tab);
    if (this.#recordWorkers && this.#lifecycleSession === null) {
      // The first tab is a link's visible tab, which navigates first and so registers the worker. The call goes out
      // here, before that navigation, so the install and activate events reach this session. A failure other than a
      // teardown is re-raised, so it stays unhandled and fails the run.
      this.#lifecycleSession = page.sessionId;
      page.send('ServiceWorker.enable').catch((error) => {
        if (error instanceof BrowserTeardownError) {
          console.warn('ServiceWorker.enable closed during the bench teardown');
          return;
        }
        throw error;
      });
    }
    if (this.#cdn === 'local') {
      await page.send('Fetch.enable', {
        patterns: INTERCEPT_PATTERNS.map((urlPattern) => ({ urlPattern, requestStage: 'Request' })),
      });
    }
    // The page holds the key in memory only (page-access.mjs): nothing is written to localStorage, and the fetch wrapper's
    // Authorization header never leaves the page, so the offline shell's cache stores no credential. The script runs
    // before each document's own scripts.
    await page.send('Page.addScriptToEvaluateOnNewDocument', { source: pageAccessScript(this.#accessKey) });
    // The server reads the login of a page's HTTP requests from this cookie, the chat page's navigation included: a
    // document request carries no page script's state, so the cookie is the page's only HTTP credential.
    await this.#browser.send('Storage.setCookies', {
      cookies: [
        {name: LOGIN_COOKIE_NAME, value: loginCookieValue(this.#accessKey), url: this.#origin, httpOnly: true},
      ],
    });
    if (initScript !== null) {
      await page.send('Page.addScriptToEvaluateOnNewDocument', { source: initScript });
    }
    return tab;
  }

  // Navigates the tab. Resolves with the navigation's answer: its errorText names a navigation that failed.
  async navigate(tab, path) {
    return tab.page.send('Page.navigate', { url: `${this.#origin}${path}` });
  }

  // Closes the tab's target: its sockets and requests end with it.
  async close(tab) {
    await this.#browser.send('Target.closeTarget', { targetId: tab.page.targetId });
    this.#tabs = this.#tabs.filter((candidate) => candidate !== tab);
  }

  // Shows `tab` and hides every other tab, as the window does for the tab a person looks at. The activation reaches
  // the other tabs' documents after the DevTools command returns, later while the host is loaded, so this waits for
  // their hidden state; a tab that never reports it fails the step.
  async show(tab) {
    await this.#browser.activate(tab.page);
    const others = this.#tabs.filter((other) => other !== tab);
    const deadline = Date.now() + VISIBILITY_TIMEOUT_MS;
    for (;;) {
      const visible = [];
      for (const other of others) {
        const state = await other.evaluate('document.visibilityState');
        if (state !== 'hidden') {
          visible.push(`${other.name} is ${state}`);
        }
      }
      if (visible.length === 0) {
        return;
      }
      if (Date.now() >= deadline) {
        throw new Error(`${visible.join(', ')} while ${tab.name} is shown`);
      }
      await sleep(POLL_MS);
    }
  }

  // Waits until every request that is in flight now has finished. The page's own polls keep starting and finishing
  // while it runs, and over the shaped link some are always in flight; a request that starts after this call does not
  // hold the settle, so the wait ends with the load that was under way when it began. When `ignore` is passed, requests
  // matching `ignore(request)` are left out of the wait. A failed request counts as settled, unless `failFast` is set:
  // then an aborted request still counts as settled, any other failed request never counts as finished, and the wait
  // ends at the first failure that invalidates, which failures() lists.
  async waitIdle(timeoutMs, { ignore = null, failFast = false } = {}) {
    const pending = this.#tabs.flatMap((tab) =>
      [...tab.requests.entries()]
        .filter(([, request]) => request.finishAt === null && request.failed === null && (!ignore || !ignore(request)))
        .map(([requestId]) => ({ tab, requestId })),
    );
    const settled = (request) =>
      request.finishAt !== null || (request.failed !== null && (!failFast || isAborted(request.failed)));
    await waitFor(
      () =>
        (failFast && this.failures().some((failure) => failure.invalidates)) ||
        pending.every(({ tab, requestId }) => settled(tab.requests.get(requestId))),
      timeoutMs,
      'the page to settle',
    ).catch((caught) => {
      const stuck = pending
        .filter(({ tab, requestId }) => !settled(tab.requests.get(requestId)))
        .map(({ tab, requestId }) => `${tab.name} ${tab.requests.get(requestId).url.slice(0, 120)}`);
      throw new Error(`${caught.message}; still in flight: ${stuck.slice(0, 10).join(' | ')}`);
    });
  }
}
