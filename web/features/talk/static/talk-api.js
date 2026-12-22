// The page's calls to the routes it uses. Each call takes the fetch function it runs with, so the browser tests answer
// them without a server. A failed response throws with the server's detail and the status.
async function talkRequest(fetchFn, path, init) {
  const response = await fetchFn(path, init);
  if (!response.ok) {
    let body;
    try {
      body = await response.json();
    } catch (error) {
      throw new Error(`HTTP ${response.status} on ${path}, and the body is not JSON: ${error.message}`);
    }
    // The server's cause as text: a detail that is a list of field errors is shown as its JSON.
    const cause = body.detail ?? body.error;
    let message = `HTTP ${response.status} on ${path}`;
    if (typeof cause === 'string') message = cause;
    else if (cause !== undefined) message = JSON.stringify(cause);
    const error = new Error(message);
    error.status = response.status;
    throw error;
  }
  return response;
}

async function talkRequestJson(fetchFn, path, init) {
  return (await talkRequest(fetchFn, path, init)).json();
}

// The live session the page opens: its token works for that one session. `text` is the reply to read first, with its
// session's name first, or '' for none; `context` is the recent talk, or ''.
function talkCreateSession(fetchFn, text, context) {
  return talkRequestJson(fetchFn, '/api/voice/talk', {
    method: 'POST',
    headers: {'Content-Type': 'application/json'},
    body: JSON.stringify({text, context}),
  });
}

// The speech of a waiting message: the response's body is raw PCM, which the caller reads as it arrives.
function talkSpeak(fetchFn, text) {
  return talkRequest(fetchFn, '/api/voice/talk/speak', {
    method: 'POST',
    headers: {'Content-Type': 'application/json'},
    body: JSON.stringify({text}),
  });
}

// The socket the page opens on the relay path: the server's own socket at `path`, behind the access key that the page's
// other sockets carry as their `token` query. `origin` is the page's origin, `key` the stored access key or null.
function talkRelayUrl(origin, path, key) {
  const socket = origin.replace(/^http/, 'ws') + path;
  return key ? `${socket}?token=${encodeURIComponent(key)}` : socket;
}

// One page of the task tree under `parent` (null for the roots). Pass the previous page's `next_cursor` to continue.
function talkTreePage(fetchFn, parent, cursor) {
  const params = new URLSearchParams({limit: '500'});
  if (parent) params.set('parent_id', parent);
  if (cursor) params.set('cursor', cursor);
  return talkRequestJson(fetchFn, `/api/sessions/tree?${params}`, {headers: {Accept: 'application/json'}});
}

// The `limit` messages of a session before the event index `before`. The route requires `before` on every request, and
// the newest page names TALK_NEWEST_BEFORE, which the route clamps to the end of the log.
const TALK_NEWEST_BEFORE = Number.MAX_SAFE_INTEGER;
function talkEvents(fetchFn, sessionId, limit, before) {
  const params = new URLSearchParams({limit: String(limit), before: String(before)});
  return talkRequestJson(fetchFn, `/api/sessions/${encodeURIComponent(sessionId)}/events?${params}`, {
    headers: {Accept: 'application/json'},
  });
}

function talkMarkRead(fetchFn, sessionId) {
  return talkRequestJson(fetchFn, `/api/sessions/${encodeURIComponent(sessionId)}/read`, {method: 'POST'});
}

// A request id of sixteen lowercase hex digits. `random` returns a number in [0, 1).
function talkRequestId(random) {
  const bytes = new Uint32Array(2);
  for (let i = 0; i < bytes.length; i++) bytes[i] = Math.floor(random() * 2 ** 32);
  return Array.from(bytes, (word) => word.toString(16).padStart(8, '0')).join('');
}
