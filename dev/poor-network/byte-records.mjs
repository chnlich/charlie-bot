// The byte-attribution records of a bench rep: the builders behind the keys the analysis reads. The records stay in the
// bench run directory on host3; they enter neither the repository nor a page.
//
// Two sides are attributed apart, and each side's unattributed part is its total minus its keys. The browser side
// counts each byte when the browser received it, from the Network arrivals of its tabs, its service worker and the
// other sessions, and keys it by route. The tunnel side counts each byte when the shaping proxy sent it, and keys it by
// the target host:port of its tunnel. The two totals stay apart: their difference is a number of its own, and no key
// holds it.
//
// The rule for a new attribution key: it holds byte counts and route templates only. It holds no frame text, no body
// text, no URL value and no credential value. A key is built from the closed vocabularies below, or it is a target
// host:port. This is the one place the rule is stated. Each key passes the credential check of secret-scan.mjs before
// its rep returns, and the tests of this module, tabs.mjs and proxy.mjs check the keys of synthetic records. The worker
// lists of worker-records.mjs (workerTransfers, workerRequestSummary and workerLifecycle) follow the same rule with
// that module's closed sets, except a transfer row's urlKey: a hash of the request's method and exact URL (exactUrlKey
// below), which tells one request from another and holds no URL text. The stream frame summary (frameRouteSummaryOf)
// follows the rule too.
//
// A transfer the harness answered from its assets is keyed `harness <route template>`. It is attributed, and it never
// crosses the link, so the tunnel side does not hold it.
//
// The text fields the record keeps (frameTexts, statusPoll.unchangedBodyTexts) are not attribution keys. They pass the
// same credential check in their own callers.
//
// The builders read records the tabs already hold and add no request, wait, timer or CDP call.

import { createHash } from 'node:crypto';

import { credentialClasses } from './secret-scan.mjs';

// The record names of the sources that are not pages of the bench: the service worker, and every session that is
// neither a tab nor the worker.
export const SERVICE_WORKER_RECORD = 'service worker';
export const OTHER_SESSION_RECORD = 'other session';
const SHARED_RECORDS = new Set([SERVICE_WORKER_RECORD, OTHER_SESSION_RECORD]);

// The HTTP methods a key names. Any other method is written `unknown`.
const METHODS = new Set(['GET', 'POST', 'PUT', 'PATCH', 'DELETE', 'HEAD', 'OPTIONS']);
// The path segments a key keeps. Any other non-empty segment is written `{id}`.
const ROUTE_WORDS = new Set([
  'api', 'sessions', 'status', 'starred', 'chat-threads', 'bootstrap', 'usage', 'ext-usage', 'explain', 'read',
  'concurrency', 'now', 'cron', 'tasks', 'diag', 'client-events', 'ws', 'events', 'search', 'runs', 'star', 'chat',
  'message', 'cancel', 'internal', 'triggers', 'schedule-trigger',
]);
// The query parameter names a key keeps. Any other name is written `{param}`; a value is never read.
const QUERY_NAMES = new Set(['ids', 'since', 'compact', 'filter']);
// The schemes that get a key of their own, as `<scheme> <record>`. Any other scheme is written `other`.
const SCHEME_KEYS = new Set(['data', 'blob', 'about', 'chrome-extension', 'chrome']);
// The schemes of a transfer that crosses the link, which is keyed by its route.
const ROUTED_SCHEMES = new Set(['http', 'https', 'ws', 'wss']);

// Throws when an entry of a record field matches a credential class. The error names the field, the entry's index and
// the class, never the matched text, and the rep that holds the field fails with it.
export function assertNoCredentialTexts(field, texts) {
  texts.forEach((text, index) => {
    const classes = credentialClasses(text);
    if (classes.length > 0) {
      const names = classes.join(', ');
      throw new Error(`${field}[${index}] holds a credential-shaped text (class: ${names}); the rep fails`);
    }
  });
}

// The text record of each frame in a stream rep: its type, its bytes and its text, as the socket delivered them.
export function frameTextRecords(frames) {
  const records = frames.map(({ type, bytes, text }) => ({ type, bytes, text }));
  assertNoCredentialTexts('frameTexts', records.map(({ text }) => text));
  return records;
}

// The path of a URL as a template: a route word stays, any other non-empty segment becomes `{id}`.
function pathTemplate(url) {
  return new URL(url).pathname
    .split('/')
    .map((segment) => (segment === '' || ROUTE_WORDS.has(segment) ? segment : '{id}'))
    .join('/');
}

// The query of a URL as its parameter names: the kept names, sorted and unique, and `{param}` for any other. No value.
function queryTemplate(url) {
  const kept = [...new URL(url).searchParams.keys()].map((name) => (QUERY_NAMES.has(name) ? name : '{param}'));
  const names = [...new Set(kept)].sort();
  return names.length > 0 ? `?${names.join('&')}` : '';
}

// The key of an HTTP transfer: its method, which is `unknown` outside the closed set, and its route template.
export function routeTemplate(method, url) {
  const verb = METHODS.has(method) ? method : 'unknown';
  return `${verb} ${pathTemplate(url)}${queryTemplate(url)}`;
}

// The one-way key of an exact request: the SHA-256 of its method and its whole URL, in lowercase hex. The URL is not
// kept, so the key holds no URL text, and two requests share it only when their method and URL are equal. The method
// and the URL go in as one JSON array, so no two pairs can share a serialization.
export function exactUrlKey(method, url) {
  return createHash('sha256').update(JSON.stringify([method, url])).digest('hex');
}

// The key of one transfer in `record`, from its URL and, for HTTP, its method. A transfer of the service worker or of
// another session takes that record as its prefix. A transfer to a host other than the bench's takes `external`.
function transferKey(record, url, method, origin) {
  const parsed = new URL(url);
  const scheme = parsed.protocol.slice(0, -1);
  if (!ROUTED_SCHEMES.has(scheme)) {
    return `${SCHEME_KEYS.has(scheme) ? scheme : 'other'} ${record}`;
  }
  const route = scheme.startsWith('ws') ? `WS ${pathTemplate(url)}` : routeTemplate(method, url);
  const prefix = SHARED_RECORDS.has(record) ? `${record} ` : '';
  const external = parsed.host === new URL(origin).host ? '' : 'external ';
  return `${prefix}${external}${route}`;
}

// The key of a transfer whose URL is known. The harness answers a page tab's CDN request from its assets, so that
// transfer takes the harness class; the service worker and the other sessions are not answered, so their transfers
// keep their own record.
function urlKey(record, url, method, context) {
  if (!SHARED_RECORDS.has(record) && context.assets.has(url)) {
    return `harness ${routeTemplate(method, url)}`;
  }
  return transferKey(record, url, method, context.origin);
}

// The key of a chunk. A chunk of a response that had no request entry takes the URL of its response, when it has one;
// otherwise it is `no-url`.
function chunkKey(source, chunk, context) {
  const request = source.requests.get(chunk.requestId);
  if (request) {
    return urlKey(source.name, request.url, request.method, context);
  }
  const response = source.unmatchedResponses.get(chunk.requestId);
  if (response?.url) {
    return urlKey(source.name, response.url, null, context);
  }
  return `no-url ${source.name} ${response?.type ?? 'unknown'}`;
}

// The key of a WebSocket frame: its socket's connection template, or `no-url` when no socket has its requestId.
function frameKey(source, frame, context) {
  const socket = source.sockets.find((entry) => entry.requestId === frame.requestId);
  return socket ? transferKey(source.name, socket.url, null, context.origin) : `no-url ${source.name} WebSocket`;
}

// One entry per frame of `frames` that `source` received, as {route, bytes}, largest bytes first. Each route is the key
// that frameKey gives the frame, so an entry names the key the byte records hold for it. A frame that matches no socket
// keeps its `no-url` key, and no frame is left out.
export function frameRouteSummaryOf(source, frames, context) {
  const entries = frames.map((frame) => ({ route: frameKey(source, frame, context), bytes: frame.bytes }));
  assertNoCredentialTexts('frameRouteSummary route', entries.map(({ route }) => route));
  return entries.sort((left, right) => right.bytes - left.bytes);
}

// Throws when a response's chunks sum past its loading total, which is a negative header residual. The message names
// the record and the request, never a URL.
function assertResidualsNonNegative(source) {
  for (const chunk of source.dataChunks) {
    if (chunk.bytes < 0) {
      throw new Error(
        `negative header residual on ${source.name} request ${chunk.requestId}: its chunks are larger than its total`,
      );
    }
  }
}

// Every transfer that reached the browser in [from, to], one per chunk and per frame of each source, as {at, bytes,
// key, initiatorFunction}. A chunk takes the initiatorFunction of its request; a frame and a chunk with no request
// take null.
export function arrivals(context, from, to) {
  const found = [];
  for (const source of context.sources) {
    assertResidualsNonNegative(source);
    for (const chunk of source.dataChunks) {
      if (chunk.at >= from && chunk.at <= to) {
        found.push({
          at: chunk.at,
          bytes: chunk.bytes,
          key: chunkKey(source, chunk, context),
          initiatorFunction: source.requests.get(chunk.requestId)?.initiatorFunction ?? null,
        });
      }
    }
    for (const frame of source.frames) {
      if (frame.at >= from && frame.at <= to) {
        found.push({
          at: frame.at, bytes: frame.bytes, key: frameKey(source, frame, context), initiatorFunction: null,
        });
      }
    }
  }
  return found;
}

// Admits every arrival: the `keep` default of the readers below.
const KEEP_ALL = () => true;

// The bytes that reached the browser in [from, to] and that `keep` admits, by key. A key is written only for bytes that
// arrived, so the record holds only keys with traffic: a key that a window lacks has 0 bytes there.
export function routeBytes(context, from, to, keep = KEEP_ALL) {
  const bytes = {};
  for (const { bytes: size, key } of arrivals(context, from, to).filter(keep)) {
    if (size > 0) {
      bytes[key] = (bytes[key] ?? 0) + size;
    }
  }
  assertNoCredentialTexts('route key', Object.keys(bytes));
  return bytes;
}

// The browser total of [from, to] that `keep` admits: every byte the browser received in the window, the harness's
// assets included, unless `keep` leaves some out.
export function arrivedBytes(context, from, to, keep = KEEP_ALL) {
  return arrivals(context, from, to).filter(keep).reduce((total, arrival) => total + arrival.bytes, 0);
}

// The bytes of each route in [from, to] that `keep` admits, in KB per minute.
export function routeKbPerMin(context, from, to, minutes, keep = KEEP_ALL) {
  return Object.fromEntries(
    Object.entries(routeBytes(context, from, to, keep)).map(([key, bytes]) => [key, bytes / 1000 / minutes]),
  );
}

// The bounds of a window, in wall-clock milliseconds, and its length.
export function windowRecord(startAt, endAt) {
  return { startAt, endAt, lengthMs: endAt - startAt };
}

// One Show all click: its time, the session whose row it opened, the time its row painted, and the bytes of each route
// that arrived between the two. A click whose row has not painted has no byte window, so it throws.
export function clickRecord(click, context) {
  if (click.paintedAt === null) {
    throw new Error('a Show all click has no paint time, so its byte window is still open');
  }
  return {
    at: click.at,
    sessionId: click.sessionId,
    paintedAt: click.paintedAt,
    bytesByRoute: routeBytes(context, click.at, click.paintedAt),
  };
}

// The downstream bytes of each tunnel target, summed over the tunnels given.
function tunnelBytesByTarget(tunnels) {
  const bytes = {};
  for (const { target, downstreamBytes } of tunnels) {
    bytes[target] = (bytes[target] ?? 0) + downstreamBytes;
  }
  return bytes;
}

// The tunnel side of a window, in KB per minute by target: the downstream bytes each target received between the two
// snapshots. A tunnel record only grows, so the difference is what the proxy counted in the window.
export function tunnelKbPerMin(before, after, minutes) {
  const start = tunnelBytesByTarget(before);
  const kbPerMin = Object.fromEntries(
    Object.entries(tunnelBytesByTarget(after)).map(([target, bytes]) => [
      target,
      (bytes - (start[target] ?? 0)) / 1000 / minutes,
    ]),
  );
  assertNoCredentialTexts('tunnel target', Object.keys(kbPerMin));
  return kbPerMin;
}

// The byte records of one window [startAt, endAt]: its bounds, the KB per minute each tunnel target received, and the
// tunnel records as the proxy held them at the window's end. The tunnel snapshots are taken at the window's two ends.
// The background rows of the window (background-rows.mjs) split the browser total; no row here is keyed by endpoint.
export function windowBytes({ context, tunnelsBefore, tunnelsAfter, startAt, endAt }) {
  const minutes = (endAt - startAt) / 60000;
  return {
    window: windowRecord(startAt, endAt),
    tunnelReceivedByTarget: tunnelKbPerMin(tunnelsBefore, tunnelsAfter, minutes),
    tunnels: tunnelsAfter,
  };
}
