// ---------------------------------------------------------------------------
// Sandbox globals the vm render harnesses inject in place of the browser's
// own: `escapeHtml` / `escapeHtmlAttr`, the hljs surface markdown-renderer.js
// touches, and the one staged session dir window.SESSIONS_ROOT names.
//
// escapeHtml stands in for the browser helper (web/static/js/chat/shared.js).
// The real function escapes through `document.createElement('div')`, so it
// cannot run without a DOM, and its textContent -> innerHTML round-trip escapes
// only `& < >`: escapeHtmlText mirrors that one-for-one. Use it for sandbox
// `escapeHtml` globals. Production interpolates the output into single-quoted
// JS inside onclick attributes (the cron badge's openCronErrorView,
// sidebar/groups.js startRename), so a quote-escaping fake hides a break the
// browser would hit. escapeHtml keeps the `"` and `'` escapes for building
// expected values in attribute assertions, and wrapped as
// `(value) => escapeHtml(value == null ? '' : String(value))` it reproduces
// production escapeHtmlAttr for sandbox `escapeHtmlAttr` globals.
//
// hljs is dereferenced only when a code block renders, never at load:
// highlight/highlightAuto return the input unchanged. A harness that must count
// or shape calls builds its own stand-in instead.
// ---------------------------------------------------------------------------

function escapeHtmlText(value) {
  return String(value)
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;');
}

function escapeHtml(value) {
  return String(value)
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll('\'', '&#39;');
}

const hljsStub = {
  getLanguage: () => null,
  highlightAuto: (s) => ({value: String(s)}),
  highlight: (s) => ({value: String(s)}),
};

// One fake staged session dir, standing in for the server-rendered window.SESSIONS_ROOT
// (web/templates/index.html). Every vm harness injects the same root; tests that do path
// math use the one staged session id and its derived dir.
const SESSIONS_ROOT = '/home/user/.charliebot/sessions';
const SESSION_ID = 'sess-42';
const SESSION_DIR = SESSIONS_ROOT + '/' + SESSION_ID;

module.exports = {escapeHtml, escapeHtmlText, hljsStub, SESSIONS_ROOT, SESSION_ID, SESSION_DIR};
