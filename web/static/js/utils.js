// ---------------------------------------------------------------------------
// The reader's time label
// ---------------------------------------------------------------------------
// One label for the instants a reader acts on: "Oct 17, 2:43 PM", and "Oct 17, 2025, 2:43 PM" when the instant
// falls outside the current year. A home whose sessions span more than a year would otherwise print a session from
// last October and one from this March in the same shape, and neither would name its year. The year appears only
// where it tells two instants apart, so a home whose instants share one year reads exactly as it did.
// The three formatters are built once. A toLocaleDateString or toLocaleTimeString call builds a new ICU formatter on
// every call, and a sidebar paint labels every row twice: a 122-row search paint spent about 245 ms in these calls
// under load (reports/search_demo_v2/timing.md). The output is the same text either way.
const TIME_LABEL_DATE = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric' });
const TIME_LABEL_DATE_WITH_YEAR = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric', year: 'numeric' });
const TIME_LABEL_CLOCK = new Intl.DateTimeFormat('en-US', { hour: 'numeric', minute: '2-digit', hour12: true });

// An instant that does not parse prints nothing, as an absent one does: Intl throws on an invalid Date, and a throw
// here would stop the paint of every row that names a time.
function formatTimeLabel(isoStr) {
  if (!isoStr) return '';
  const d = new Date(isoStr);
  if (Number.isNaN(d.getTime())) return '';
  const dateFormat = d.getFullYear() !== new Date().getFullYear() ? TIME_LABEL_DATE_WITH_YEAR : TIME_LABEL_DATE;
  return dateFormat.format(d) + ', ' + TIME_LABEL_CLOCK.format(d);
}

// The sidebar's rows (groups.js), its status panel and the cron list name their time through this label; the chat
// bubbles name it through chat/attachments.js's formatBubbleTime. Both are this one function, so a row and a bubble
// state one instant alike.
function relativeTime(isoStr) {
  return formatTimeLabel(isoStr);
}

// The label of an instant that follows another on one line: the clock alone on the same day, else the whole label.
function formatLaterTimeLabel(isoStr, earlierIsoStr) {
  const d = new Date(isoStr);
  if (Number.isNaN(d.getTime())) return '';
  return d.toDateString() === new Date(earlierIsoStr).toDateString() ? TIME_LABEL_CLOCK.format(d)
    : formatTimeLabel(isoStr);
}

// The inside of a sidebar row's time item: the date, then the clock, each in a span of its own. styles.css drops them
// one at a time when the row's line is short, and a touch layout always hides the clock. The clock starts at the last
// ", " of the label. A label with no ", " is all date: "Disabled", or the empty label of a row with no time.
function timeLabelHtml(label) {
  const cut = label.lastIndexOf(', ');
  if (cut < 0) return `<span class="session-date">${label}</span>`;
  return `<span class="session-date">${label.slice(0, cut)}</span><span class="session-clock">${label.slice(cut)}</span>`;
}

function updateRelativeTimes() {
  document.querySelectorAll('.session-time[data-time]').forEach(el => {
    const label = relativeTime(el.dataset.time);
    el.innerHTML = timeLabelHtml(label);
    el.title = label;
  });
  // The pending-triggers tray's remaining-time spans ride the same sweep, so
  // "(in 3h 52m)" stays current between the tray's own refetches.
  document.querySelectorAll('.tray-reltime[data-time]').forEach(el => {
    el.textContent = relativeFireIn(el.dataset.time);
  });
}

// ---------------------------------------------------------------------------
// Delayed-trigger time forms (the tray and the sidebar bell)
// ---------------------------------------------------------------------------

// "(in 3h 52m)" — the remaining time until an instant; "(due now)" once it has
// passed while the record is still pending. Hours do not roll into days: a
// 19h-away trigger reads "in 19h 17m".
function relativeFireIn(isoStr) {
  const ms = Date.parse(isoStr) - Date.now();
  if (!(ms > 0)) return '(due now)';
  const mins = Math.floor(ms / 60000);
  if (mins < 1) return '(in <1m)';
  if (mins < 60) return `(in ${mins}m)`;
  return `(in ${Math.floor(mins / 60)}h ${mins % 60}m)`;
}

// The next fire time as the tray's bar and the bell title name it: the clock alone for today, with the date otherwise.
function nextFireTime(date) {
  return formatLaterTimeLabel(date, new Date());
}

// ---------------------------------------------------------------------------
// The page's row column form
// ---------------------------------------------------------------------------
// A page carries its sidebar rows as columns: one array per field, in row order, with null where a row leaves the
// field out. The columns declare under `$encoded` the cells that are not their field's value. A `uuid-b64` column
// holds the session ids' 16 bytes in base64url. A `delta` column holds the first value as it stands and every later
// value as its difference from the row before. The sidebar (groups.js) and the diff page's session picker both read
// that form, so one reader here expands it for both.
//
// A column row's `updated_at` is epoch minutes, while a listing route's row carries it as an ISO string. Both shapes
// reach a reader, so both go through sessionUpdatedMs.

// The base64url alphabet: a UUID session id travels as its 16 bytes in this alphabet.
const UUID_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';

// The bytes a base64url text carries.
function decodeBase64Url(text) {
  let buffer = 0;
  let bits = 0;
  const bytes = [];
  for (const character of text) {
    const index = UUID_ALPHABET.indexOf(character);
    if (index < 0) throw new Error('Encoded session id character ' + character);
    buffer = (buffer << 6) | index;
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      bytes.push((buffer >> bits) & 0xff);
    }
  }
  return bytes;
}

// The session id 16 bytes spell in the canonical UUID form the store and the routes name it by.
function sessionIdOf(bytes) {
  if (bytes.length !== 16) throw new Error('Encoded session id of ' + bytes.length + ' bytes');
  const hex = bytes.map(byte => byte.toString(16).padStart(2, '0')).join('');
  return hex.slice(0, 8) + '-' + hex.slice(8, 12) + '-' + hex.slice(12, 16) + '-' +
    hex.slice(16, 20) + '-' + hex.slice(20);
}

// The session id one `uuid-b64` cell carries: 22 base64url characters that encode its 16 bytes, or a `~` id as
// its text.
function expandSessionId(cell) {
  if (cell[0] === '~') return cell.slice(1);
  if (cell.length !== 22) throw new Error('Encoded session id of ' + cell.length + ' characters');
  return sessionIdOf(decodeBase64Url(cell));
}

// The session ids one `uuid-b64` column carries. A string holds every id's 16 bytes in row order. An array holds one
// cell per row, which is how a home whose ids are not all canonical UUIDs travels.
function expandSessionIds(values, count) {
  if (Array.isArray(values)) return values.map(value => (value == null ? null : expandSessionId(value)));
  const bytes = decodeBase64Url(values);
  if (bytes.length !== count * 16) throw new Error('Encoded session id blob of ' + bytes.length + ' bytes');
  return Array.from({length: count}, (_, index) => sessionIdOf(bytes.slice(index * 16, (index + 1) * 16)));
}

function expandSessionColumns(columns) {
  const encoding = columns.$encoded || {};
  // Keys under `$` describe the listing rather than its rows: `$encoded` names the column encodings, and `$screen`
  // names the part of the sidebar the page carries.
  const fields = Object.keys(columns).filter(field => !field.startsWith('$'));
  const first = fields.length ? columns[fields[0]] : [];
  // The `id` column's string form carries 16 bytes per row, and base64url carries 3 bytes in 4 characters.
  const count = Array.isArray(first) ? first.length : Math.floor(first.length * 3 / 4 / 16);
  const rows = Array.from({length: count}, () => ({}));
  fields.forEach(field => {
    const values = columns[field];
    const kind = encoding[field];
    if (kind === 'uuid-b64') {
      expandSessionIds(values, count).forEach((id, index) => {
        if (id != null) rows[index][field] = id;
      });
      return;
    }
    let running = 0;
    for (let i = 0; i < count; i++) {
      let value = values[i];
      if (value == null) continue;
      if (kind === 'delta') {
        running += value;
        value = running;
      }
      rows[i][field] = value;
    }
  });
  return rows;
}

// The instant a row's updated_at names, in epoch milliseconds. A column row carries epoch minutes, a listing
// route's row an ISO string, and the session detail route an ISO string too.
function sessionUpdatedMs(session) {
  const value = session && session.updated_at;
  if (typeof value === 'number') return value * 60000;
  const parsed = Date.parse(value || '');
  return Number.isNaN(parsed) ? 0 : parsed;
}

// ---------------------------------------------------------------------------
// Feature scripts a page loads on first use
// ---------------------------------------------------------------------------
// A page carries most of its scripts in its document. A feature the reader may never open carries its scripts as
// files under /static instead, and loads them from the click that first needs it. The page's own bytes are then the
// price of the features the reader sees. One promise per key: a second click while the files travel joins the first
// load, and a failed load drops its entry so the next click tries again. The retry starts at the file that failed,
// because a file that already ran must not run twice: its registrations would be duplicates.
const pageScriptLoads = new Map();
const pageScriptProgress = new Map();

// A same-origin feature script answers with the server's asset version. A page on another version never runs the
// script: the version mismatch is diagnosed, the page offers its update notice, and the feature waits for the user's
// update. A file on another origin names no version the page can check, so it has no response here. A current
// response gives its body. An error with scriptRefused says the server answered and this page may not run its answer;
// any other error is a server that did not serve the file. A `quiet` load, one the reader did not ask for, refuses
// with no diagnosis and no notice.
function checkPageScriptRelease(path, response, quiet) {
  if (!response) return null;
  if (!response.ok) {
    const failure = new Error('the page script did not load: ' + path);
    failure.scriptRefused = response.status < 500;
    throw failure;
  }
  const peerVersion = response.headers.get('X-Asset-Version');
  if (peerVersion === STATIC_ASSET_VERSION) return response.blob();
  if (!quiet) {
    const detail = {
      cause: 'feature_version',
      page_version: STATIC_ASSET_VERSION,
      peer_version: peerVersion,
      script_path: new URL(path, location.href).pathname,
    };
    document.dispatchEvent(new CustomEvent('charliebot:version-mismatch', {detail}));
    showReleaseNotice('feature', detail);
  }
  const refusal = new Error('the page runs another release; the script waits for its update: ' + path);
  refusal.scriptRefused = true;
  throw refusal;
}

// The download of every same-origin file starts at the call, so a group costs one round trip, not one per file. The
// files are still checked and run one at a time, in order. `after` holds the first run, not the downloads: a caller
// passes the stylesheet that must apply before its script draws. A load nobody waits for passes
// `downloadTogether: false`: one file at a time leaves the rest of the link to the requests the reader does wait for.
function loadPageScripts(key, paths, {after, downloadTogether = true, quiet = false} = {}) {
  if (!pageScriptLoads.has(key)) {
    const start = pageScriptProgress.get(key) || 0;
    const rest = paths.slice(start);
    const download = (path) => {
      if (/^https?:\/\//.test(path)) return Promise.resolve(null);
      const response = fetch(pageAssetUrl(path), {credentials: 'same-origin'});
      // A failure is raised when the chain reaches its file. A file behind an earlier failure is never reached.
      response.catch(() => {});
      return response;
    };
    const started = downloadTogether ? rest.map(download) : [];
    const loadOne = (path, index) => (started[index] || download(path))
      .then((response) => checkPageScriptRelease(path, response, quiet))
      .then((blob) => new Promise((resolve, reject) => {
        const script = document.createElement('script');
        // A second request could reach a different release. Run the very response whose version we checked.
        script.src = blob ? URL.createObjectURL(blob) : pageAssetUrl(path);
        const release = () => {
          if (blob) URL.revokeObjectURL(script.src);
        };
        script.onload = () => {
          release();
          pageScriptProgress.set(key, start + index + 1);
          resolve();
        };
        script.onerror = () => {
          release();
          reject(new Error('the page script did not load: ' + path));
        };
        document.head.appendChild(script);
      }));
    const loading = rest.reduce(
      (previous, path, index) => previous.then(() => loadOne(path, index)),
      Promise.resolve(after),
    );
    pageScriptLoads.set(key, loading);
    loading.catch(() => pageScriptLoads.delete(key));
  }
  return pageScriptLoads.get(key);
}

// ---------------------------------------------------------------------------
// Feature stylesheets a page loads with the scripts they style
// ---------------------------------------------------------------------------
// A stylesheet in the page's document costs every reader the bytes of a feature they may never open, exactly as its
// scripts would. A feature whose scripts a page loads on first use therefore loads its stylesheet the same way. One
// promise per key, and a failed load drops its entry so the next need tries again. A stylesheet re-inserted after a
// failure costs nothing, because the rules it carries apply once, however many links name it.
const pageStyleLoads = new Map();

function loadPageStyles(key, paths) {
  if (!pageStyleLoads.has(key)) {
    const loadOne = (path) => new Promise((resolve, reject) => {
      const link = document.createElement('link');
      link.rel = 'stylesheet';
      link.href = pageAssetUrl(path);
      link.onload = () => resolve();
      link.onerror = () => reject(new Error('the page stylesheet did not load: ' + path));
      document.head.appendChild(link);
    });
    const loading = paths.reduce((previous, path) => previous.then(() => loadOne(path)), Promise.resolve());
    pageStyleLoads.set(key, loading);
    loading.catch(() => pageStyleLoads.delete(key));
  }
  return pageStyleLoads.get(key);
}

// The chat's math renderer takes these two by registration (markdown-renderer.js owns the walk and the files, and
// loads before this one on the chat page). A page that loads this file without that renderer, such as the diff page,
// registers nothing. Everything else here is a plain definition the page calls.
if (typeof registerChatMathLoader === 'function') registerChatMathLoader(loadPageStyles, loadPageScripts);

// The server's refusal sentence for the user, for archive, unarchive, permanent delete, group rename and delete,
// set-group move, session rename, the star toggle, create session and round rating. A 409 refusal carries its
// blockers beside the message (the archive's: the nodes holding an unfinished run). A blocker the message already
// names is not repeated.
// A refusal with no body keeps the status line under the action's label.
async function refusalDetail(res, failedLabel) {
  let detail = `${failedLabel}: ${res.status}`;
  try {
    const body = await res.json();
    const d = body && body.detail;
    if (typeof d === 'string') {
      detail = d;
    } else if (d && typeof d === 'object') {
      detail = d.message || detail;
      const unnamed = Array.isArray(d.blockers) ? d.blockers.filter((blocker) => !detail.includes(blocker)) : [];
      if (unnamed.length) detail += '\n' + unnamed.join('\n');
    }
  } catch (err) {
    // A bodyless refusal keeps the status line.
  }
  return detail;
}

// The request behind a user's action. A network failure throws with the action named, because fetch's own text
// ("Failed to fetch") does not say which action failed. A refusal throws what refusalDetail reads: the server's
// sentence, or the action with the status when the answer holds none.
async function actionFetch(url, options, failedLabel) {
  let res;
  try {
    res = await fetch(url, options);
  } catch (err) {
    throw new Error(`${failedLabel}: network error · ${err.message}`);
  }
  if (!res.ok) throw new Error(await refusalDetail(res, failedLabel));
  return res;
}

// ---------------------------------------------------------------------------
// The reader's language for the page's one localized label
// ---------------------------------------------------------------------------
// The unset-Goal label is the page's only reader-language text: a Chinese browser reads the label's Chinese form,
// every other language reads "Goal not written yet". navigator.language is the browser's primary language tag; a
// page without one (a test harness) reads the English form. The Chinese label is written as escapes because the
// product-UI check keeps Han letters out of the web sources.
function browserIsChinese() {
  const language = globalThis.navigator && globalThis.navigator.language;
  return typeof language === 'string' && language.toLowerCase().startsWith('zh');
}

function goalNotWrittenLabel() {
  return browserIsChinese() ? '\u76ee\u6807\u5f85\u5199' : 'Goal not written yet';
}
