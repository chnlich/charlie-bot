// Artifact-page links and the viewing session they answer to. The chat page loads this file ahead of utils.js, and the
// home page inlines it alone.

// The fragment of a stamped artifact link is `cbsession=<session>`, then `&section=<name>` when the link named a
// section. The comment layer (artifact-comments-install.js) scrolls to it, because the browser finds no element for
// this fragment. stamp_pages in chat_threads' file_links.rs writes the same form.
function stampViewingSessionFragment(href, sessionId = typeof SESSION_ID === 'undefined' ? null : SESSION_ID) {
  if (!sessionId) return href;
  var raw = String(href || '');
  var hashIdx = raw.indexOf('#');
  var base = hashIdx === -1 ? raw : raw.slice(0, hashIdx);
  var fragment = hashIdx === -1 ? '' : raw.slice(hashIdx + 1);
  var section = fragment.startsWith('cbsession=')
    ? (/&section=([^&]*)/.exec(fragment)?.[1] ?? '')
    : fragment.replace(/&/g, '%26').replace(/\+/g, '%2B');
  return base + '#cbsession=' + encodeURIComponent(String(sessionId)) + (section ? '&section=' + section : '');
}

function isArtifactPage(url) {
  return url.origin === window.location.origin && /^\/absolute_filepath\/.*\/artifacts\/[^/]+\.html$/.test(url.pathname);
}

function waitingPageLink(href, sessionId) {
  if (!href || !href.includes('/artifacts/')) return null;
  let url;
  try {
    url = new URL(href, window.location.href);
  } catch {
    return null;
  }
  return isArtifactPage(url) ? stampViewingSessionFragment(href, sessionId) : null;
}
