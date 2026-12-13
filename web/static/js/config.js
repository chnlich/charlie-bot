// ---------------------------------------------------------------------------
// Auth: global fetch wrapper to attach Bearer token and handle 401s
// ---------------------------------------------------------------------------
// The access key's one browser name: the localStorage key the fetch wrapper and
// the WS token read, and the cookie name a top-level navigation authenticates
// with. The server middleware reads the cookie by the same name
// (rust/crates/app/server/src/auth.rs); the served login page keeps its own
// literal because it is HTML, not this file.
const ACCESS_KEY_NAME = 'charliebot_access_key';

// The one reader of the access key for request auth: the fetch wrapper below and
// a package's own XHR (which no wrapper patches) both send this header.
function accessTokenAuthorization() {
  const key = localStorage.getItem(ACCESS_KEY_NAME);
  return key ? 'Bearer ' + key : null;
}

// A same-origin /static/ file takes no Authorization header. The server's auth gate passes every /static/ path
// without a credential (PUBLIC_PREFIXES, rust/crates/app/server/src/auth.rs), so the header is not needed there.
function carriesAccessKey(url) {
  const target = new URL(url, location.href);
  return target.origin !== location.origin || !target.pathname.startsWith('/static/');
}

const _origFetch = window.fetch;
window.fetch = function(url, opts = {}) {
  const authorization = carriesAccessKey(url) ? accessTokenAuthorization() : null;
  if (authorization) {
    opts.headers = { ...(opts.headers || {}), 'Authorization': authorization };
  }
  return _origFetch.call(window, url, opts).then(res => {
    if (res.status === 401) {
      showAuthOverlay();
      window.dispatchEvent(new CustomEvent('charliebot:unauthorized'));
    }
    return res;
  });
};

function showAuthOverlay() {
  const el = document.getElementById('auth-overlay');
  if (el) el.style.display = 'flex';
}

// Shared Content-Type for fetches that send a JSON body through the wrapper
// above. index.html loads this file before every consumer; diff.html and the
// package iframe pages do not, so their copies stay local there.
const JSON_HEADERS = { 'Content-Type': 'application/json' };

// Shared fill styling for every horizontal meter bar on index.html (the
// sidebar context bar and the package meter bars): one literal keeps the bars
// painting alike. index.html loads this file before every consumer; the static
// #usage-bar markup renders before any script, so its copy stays local there.
const PROGRESS_BAR_FILL_CLASS = 'h-full rounded-full transition-all duration-300';
// The page's freshness labels: the not-current mark, the switch placeholder without a copy, and the right-hand
// panels while the page is offline (sidebar/last-state.js and the panels that paint them).
const NOT_CURRENT_LABEL = 'Not current';
const NO_LOCAL_COPY_LABEL = 'No local copy';
const OFFLINE_PANEL_LABEL = 'Offline, loads after reconnect';
// The right-hand panels' offline mark: a crossed cloud, named by the label on hover and to assistive tech. The icon
// comes from the icon module at paint time, because this file loads before the icon module's script.
function offlinePanelMark() {
  return '<span class="inline-flex text-amber-400" title="' + OFFLINE_PANEL_LABEL + '" role="img" ' +
    'aria-label="' + OFFLINE_PANEL_LABEL + '">' + cbIcon('offline-panel', 16) + '</span>';
}

// A same-origin file takes the page's asset version, so a release that changes it also changes its URL. A file on
// another origin names its own version in its path (`xterm@5.3.0`), and a query the CDN does not serve would miss
// the entry its own pin already keyed, so it keeps the URL its module wrote. This file loads before utils.js and
// offline-shell.js, which both name it; diff.html loads neither config.js nor the loaders, so it has no use here.
function pageAssetUrl(path) {
  return /^https?:\/\//.test(path) ? path : path + '?v=' + encodeURIComponent(STATIC_ASSET_VERSION);
}

// WebSocket endpoints take the access key as a 'token' query param: the
// browser WebSocket API exposes no header channel for the fetch wrapper's
// Bearer header. Loads before every script that opens a WebSocket.
function withAccessToken(url) {
  const key = localStorage.getItem(ACCESS_KEY_NAME);
  if (!key) return url;
  // A path may already carry a query of its own (a package relay's ?backend=).
  const separator = url.includes('?') ? '&' : '?';
  return url + separator + 'token=' + encodeURIComponent(key);
}

// The socket scheme must track the page scheme: an https page cannot open a
// plain ws: socket (browser mixed-content rule).
function wsUrlWithToken(path) {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  return withAccessToken(`${proto}//${location.host}${path}`);
}

function hideAuthOverlay() {
  const el = document.getElementById('auth-overlay');
  if (el) el.style.display = 'none';
}

// Mirror the localStorage key into a cookie so top-level browser navigations
// (which carry no Authorization header) authenticate. localStorage stays the
// source of truth for the fetch wrapper / WS; the cookie only serves navigations.
// SameSite=Strict closes the CSRF surface cookie auth would otherwise open;
// Secure is appropriate since the server is reached only over HTTPS (Tailscale).
function writeAccessCookie(key) {
  // Secure only on https: a loopback-HTTP deployment cannot set Secure cookies,
  // and without the cookie every top-level navigation would 401 back to the
  // login page.
  const secure = location.protocol === 'https:' ? '; Secure' : '';
  document.cookie = ACCESS_KEY_NAME + '=' + key + '; path=/; SameSite=Strict' + secure;
}

function submitAccessKey() {
  const input = document.getElementById('auth-key-input');
  const key = (input && input.value || '').trim();
  if (!key) return;
  localStorage.setItem(ACCESS_KEY_NAME, key);
  writeAccessCookie(key);
  // Reload so all connections use the new key. If invalid, 401 will re-show the overlay.
  hideAuthOverlay();
  location.reload();
}

function initAuth() {
  if (typeof AUTH_ENABLED === 'undefined' || !AUTH_ENABLED) return;
  const key = localStorage.getItem(ACCESS_KEY_NAME);
  if (key) {
    // Already-authenticated users get the cookie automatically so navigations start passing.
    writeAccessCookie(key);
  } else {
    showAuthOverlay();
  }
}

// ---------------------------------------------------------------------------
// Config (non-Jinja2 parts; SESSION_ID, DRAFT_KEY, THINKING_SINCE,
// eventCursor, BACKEND_OPTIONS are injected inline by index.html)
// ---------------------------------------------------------------------------
let _draftTimer = null;

// The one writer of the msg-input draft: every switch path and the debounced
// input handler flush through here, keyed by the live DRAFT_KEY.
function saveDraftNow() {
  if (!DRAFT_KEY) return;
  const v = document.getElementById('msg-input').value;
  if (v) localStorage.setItem(DRAFT_KEY, v);
  else localStorage.removeItem(DRAFT_KEY);
}

function saveDraft() {
  clearTimeout(_draftTimer);
  _draftTimer = setTimeout(saveDraftNow, 300);
}
let masterThinking = !!THINKING_SINCE;

function showToast(msg, isError, {aboveComposer = false, reserveMessageSpace = false} = {}) {
  const messages = reserveMessageSpace ? document.getElementById('messages') : null;
  const originalPaddingBottom = messages ? messages.style.paddingBottom : '';
  if (messages) {
    const currentPaddingBottom = Number.parseFloat(getComputedStyle(messages).paddingBottom);
    messages.style.paddingBottom = `${currentPaddingBottom + 80}px`;
    messages.scrollTop = messages.scrollHeight;
  }
  const existing = document.getElementById('backend-toast');
  if (existing) existing.remove();
  const toast = document.createElement('div');
  toast.id = 'backend-toast';
  toast.textContent = msg;
  toast.className = 'fixed ' + (aboveComposer ? 'bottom-28 ' : 'bottom-6 ')
    + 'left-1/2 -translate-x-1/2 px-4 py-2 rounded-lg text-xs font-medium shadow-lg z-50 transition-opacity '
    + (isError ? 'bg-red-700 text-red-100' : 'bg-slate-700 text-slate-100');
  document.body.appendChild(toast);
  setTimeout(() => {
    toast.style.opacity = '0';
    setTimeout(() => {
      toast.remove();
      if (messages) {
        messages.style.paddingBottom = originalPaddingBottom;
        messages.scrollTop = messages.scrollHeight;
      }
    }, 300);
  }, 2000);
}
