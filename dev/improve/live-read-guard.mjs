// The request guard of an improve-ux side. A click on a page of a trial or a live server must not write to that server,
// so the guard has two layers, and each is installed on the page before the page's first navigation.
//
// The WebSocket layer (installWriteGuard) changes only the page's WebSocket.prototype.send. It drops each frame that a
// page sends, at send time, and the one frame that passes is `subscribe` on a session socket, which is the read path.
// The server takes no other frame from a session socket as input, and a chat message is a POST. Every frame of a
// terminal socket (pty_input, pty_resize) and of a voice socket is a write, and a socket on any other path is dropped
// too. A read is untouched: the server's frames, the page's onmessage handlers and its event listeners keep receiving.
// Each dropped frame is recorded on the page as `globalThis.__uxWriteGuard.dropped`, with its path and frame type. Each
// frame the guard lets through is counted in `globalThis.__uxWriteGuard.passed`, keyed by path and then by frame type,
// so a round can show that the guard was active on the page's socket. `passed` holds counts only, never frame content.
//
// The HTTP layer pauses each request of the page through the Fetch domain. Under installLiveReadGuard, a GET or HEAD
// whose path the read allow table below names continues. Under installCaptureGuard, which the release switch's capture
// uses, a GET or HEAD of any path continues, and so does a CORS preflight: the browser sends one before a cross-origin
// request with an Authorization header. The base URL's origin gets the access key in Authorization, no other origin
// does, and the page's own Authorization header is dropped from every request. Any other request is counted in
// `refused` and fails with BlockedByClient. The table form fails it when it is paused. The capture form holds it paused
// until `release()`, so the page shows no failed request while the capture runs (a page's on-load check is such a
// request); `release()` then fails each held request. A request that is refused is not a read, so the server takes
// nothing either way. The capture form has no path table because a switch captures views the table does not name
// (`/diff`, `/token-usage`, `/perfetto`); its refusals and its key rule are the same.
// WebSocket frames are not requests, so Fetch does not pause them, and both forms keep the WebSocket layer.
//
// The driver installs the guard with installWriteGuard before the page's first navigation, so the guard runs before any
// page script opens a socket. A page of a side's copy that needs the copy's Service Worker, such as the first-screen
// check, opens with installAccessKey instead: it sets the key and continues every request with the same header rule, and
// installs neither the WebSocket layer nor the read table. `node --test dev/improve/live-read-guard.test.mjs` runs each
// form against a fake socket and a fake CDP session.

// The guard as the page runs it. The page evaluates this function's source alone, so it names no module binding.
export function writeGuard() {
  const nativeSend = WebSocket.prototype.send;
  const record = { dropped: [], passed: {} };
  globalThis.__uxWriteGuard = record;
  WebSocket.prototype.send = function send(data) {
    const path = String(this.url).replace(/^[a-z][a-z0-9+.-]*:\/\/[^/?#]*/i, '').split(/[?#]/)[0];
    const type = typeof data === 'string' ? (/"type":"([^"]*)"/.exec(data)?.[1] ?? 'text') : 'binary';
    if (path.startsWith('/ws/sessions/') && typeof data === 'string' && /^\{"type":"subscribe"[,}]/.test(data)) {
      nativeSend.call(this, data);
      const counts = record.passed[path] ??= {};
      counts[type] = (counts[type] ?? 0) + 1;
      return;
    }
    record.dropped.push({ path, type });
  };
}

// installWriteGuard SEND installs the guard on the page of the CDP session that SEND sends to: SEND(method, params).
export async function installWriteGuard(send) {
  await send('Page.addScriptToEvaluateOnNewDocument', { source: `(${writeGuard})();` });
}

// The read allow table. Each row is the path of one GET that the page makes, and a row holds the path only. `{id}` is a
// session id, which is lowercase hex and dashes, so a fixed collection word such as `status` or `tree` is no session id
// and its GET is refused. `{draft}` is a draft id, a lowercase version 4 UUID. `{file}` and `{path}` take the rest of
// the path. The query string is not part of the match.
const READ_PATH_TEMPLATES = [
  '/',
  '/home',
  '/sessions/{id}/events',
  '/static/{file}',
  '/absolute_filepath/{path}',
  '/ws/sessions/{id}',
  '/api/sessions/{id}',
  '/api/sessions/{id}/drafts/{draft}',
  '/api/sessions/{id}/bootstrap',
  '/api/sessions/{id}/events',
  '/api/sessions/{id}/events.jsonl',
  '/api/sessions/{id}/transcript',
  '/api/sessions/{id}/usage',
  '/api/sessions/{id}/pending-triggers',
  '/api/sessions/{id}/plans',
  '/api/concurrency/now',
  '/api/artifacts/page-answers',
];

const TEMPLATE_PARAMETERS = {
  id: '[0-9a-f-]+',
  draft: '[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}',
  file: '.+',
  path: '.+',
};

// The regular expression of the paths that one template names.
function templatePattern(template) {
  const source = template
    .split(/(\{\w+\})/)
    .map((part) => {
      const parameter = /^\{(\w+)\}$/.exec(part);
      return parameter ? TEMPLATE_PARAMETERS[parameter[1]] : part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    })
    .join('');
  return new RegExp(`^${source}$`);
}

const READ_PATHS = READ_PATH_TEMPLATES.map(templatePattern);
const READ_METHODS = new Set(['GET', 'HEAD']);

// Whether a paused request is a CORS preflight: the browser's OPTIONS that asks a server whether the request that
// follows, named by Access-Control-Request-Method, may be sent. A preflight carries no credential and no body. The
// browser sends the request it asks about only when the preflight succeeds, so that request is judged by its own
// method.
function isPreflight({ method, headers }) {
  return method === 'OPTIONS' &&
    Object.keys(headers).some((name) => name.toLowerCase() === 'access-control-request-method');
}

// Whether the page may make a paused request under the read table: a GET or HEAD whose path the table names.
function readAllowed({ method, url }) {
  if (!READ_METHODS.has(method)) return false;
  const { pathname } = new URL(url);
  return READ_PATHS.some((pattern) => pattern.test(pathname));
}

// Whether the page may make a paused request under the capture form: a GET or HEAD of any path, or a preflight.
const captureAllowed = (request) => READ_METHODS.has(request.method) || isPreflight(request);

// The origin of the server a request URL names. A WebSocket URL names the same server as the HTTP URL of its scheme,
// so its origin is the HTTP origin of that server.
function serverOrigin(url) {
  return new URL(url.replace(/^ws(s?):/, 'http$1:')).origin;
}

// The script that a document runs before its own scripts. It sets the access key in localStorage on the base URL's
// origin, where the page's own script reads it (ACCESS_KEY_NAME in web/static/js/config.js).
function seedSource(origin, key) {
  // A sandboxed file keeps its URL origin but has an opaque document origin and no storage access.
  return `if (globalThis.origin === ${JSON.stringify(origin)} && location.origin === globalThis.origin) ` +
    `localStorage.setItem('charliebot_access_key', ${JSON.stringify(key)});`;
}

// The live guard's document script: the key, then the removal of the Service Worker registration, so the page's offline
// shell (offlineShellSupported in web/static/js/offline-shell.js) finds no Service Worker and registers none. A Service
// Worker's requests run outside the page's Fetch domain, so without this removal the read table would not hold.
function documentScript(origin, key) {
  return seedSource(origin, key) + 'delete Navigator.prototype.serviceWorker;';
}

// Continues one paused request with the page's headers. The page's own Authorization is dropped, and the access key is
// set on the base URL's origin only.
function continueWithKey(send, { requestId, request }, origin, key) {
  const headers = Object.entries(request.headers)
    .filter(([name]) => name.toLowerCase() !== 'authorization')
    .map(([name, value]) => ({ name, value }));
  if (serverOrigin(request.url) === origin) headers.push({ name: 'Authorization', value: `Bearer ${key}` });
  return send('Fetch.continueRequest', { requestId, headers });
}

// The HTTP layer of both forms: the document script, then Fetch pauses every request. `allowed(request)` says whether
// a paused request continues; any other request is counted in `refused`. With `holdRefused` false it fails with
// BlockedByClient when paused; with `holdRefused` true it stays paused until `release()` fails it. A preflight
// continues with the browser's own headers, since it carries no credential for the key to replace.
async function installHttpGuard(send, origin, key, allowed, holdRefused) {
  await send('Page.addScriptToEvaluateOnNewDocument', { source: documentScript(origin, key) });
  await send('Fetch.enable', { patterns: [{ urlPattern: '*' }] });
  const held = [];
  const failRefused = (requestId) => send('Fetch.failRequest', { requestId, errorReason: 'BlockedByClient' });
  const guard = {
    refused: 0,
    async answer({ requestId, request }) {
      if (!allowed(request)) {
        guard.refused += 1;
        if (holdRefused) held.push(requestId);
        else await failRefused(requestId);
        return;
      }
      if (isPreflight(request)) {
        await send('Fetch.continueRequest', { requestId });
        return;
      }
      await continueWithKey(send, { requestId, request }, origin, key);
    },
    // Fails each held request, in the order it was paused. A request that is held after the release waits for the next.
    async release() {
      for (const requestId of held.splice(0)) await failRefused(requestId);
    },
  };
  return guard;
}

// installLiveReadGuard SEND ORIGIN KEY installs both layers on the page of the CDP session that SEND sends to, and
// resolves once the page's scripts and the request interception are registered, so the caller can navigate. The
// result's `answer(paused)` takes the params of one Fetch.requestPaused event and resolves once the request is
// answered; `refused` counts the requests that answer refused.
export async function installLiveReadGuard(send, origin, key) {
  await installWriteGuard(send);
  return installHttpGuard(send, origin, key, readAllowed, false);
}

// installCaptureGuard SEND ORIGIN KEY installs the capture form of the guard, with the same result as
// installLiveReadGuard: both layers, and the HTTP layer continues every GET and HEAD of any path and holds each refused
// request until `release()`.
export async function installCaptureGuard(send, origin, key) {
  await installWriteGuard(send);
  return installHttpGuard(send, origin, key, captureAllowed, true);
}

// installAccessKey SEND ORIGIN KEY installs the driver form on the page of the CDP session that SEND sends to: the
// document script sets the key, and Fetch continues every request with it. The result's `answer(paused)` takes the
// params of one Fetch.requestPaused event and resolves once the request is continued.
export async function installAccessKey(send, origin, key) {
  await send('Page.addScriptToEvaluateOnNewDocument', { source: seedSource(origin, key) });
  await send('Fetch.enable', { patterns: [{ urlPattern: '*' }] });
  return {
    answer: ({ requestId, request }) => continueWithKey(send, { requestId, request }, origin, key),
  };
}
