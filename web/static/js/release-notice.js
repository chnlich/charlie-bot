// ---------------------------------------------------------------------------
// The release notice: an update the page offers instead of an automatic reload
// ---------------------------------------------------------------------------
// A compatible release the page can keep working through shows as a mark in space the chat page reserves for it
// (#release-update-mark), so nothing on screen moves. A feature script whose version does not match the page and a
// protocol break show a top strip: the main column is shortened by its height, so it covers no content. A page without
// the mark's place (the diff view, the welcome view) shows every state as the strip. A later and more urgent state
// replaces an earlier one; the button is always the user's own update, never an automatic one.

const RELEASE_NOTICE_ID = 'charliebot-release-notice';
const RELEASE_UPDATE_MARK_ID = 'release-update-mark';
const RELEASE_NOTICE_KINDS = {
  update: {
    priority: 1,
    label: 'New version available',
    text: 'This page still works.',
    background: '#1e3a5f', border: '#3b82f6', color: '#bfdbfe', buttonBackground: '#2563eb', buttonColor: '#eff6ff',
  },
  feature: {
    priority: 2,
    label: 'New version available',
    text: 'This feature works after the update.',
    background: '#4a3410', border: '#d97706', color: '#fde68a', buttonBackground: '#b45309', buttonColor: '#fffbeb',
  },
  protocol: {
    priority: 3,
    label: 'Connection unavailable',
    text: 'Update to continue.',
    background: '#5f1d1d', border: '#ef4444', color: '#fecaca', buttonBackground: '#b91c1c', buttonColor: '#fff1f2',
  },
};

function releaseNoticeElements() {
  return {banner: document.getElementById(RELEASE_NOTICE_ID), main: document.querySelector('body > .flex:not(.fixed)')};
}

function holdReleaseNoticeSpace() {
  const {banner, main} = releaseNoticeElements();
  if (!banner) return;
  if (!main) throw new Error('the release notice has no app layout to make room for it');
  if (main.dataset.releaseNoticeHeight === undefined) main.dataset.releaseNoticeHeight = main.style.height;
  main.style.height = `calc(var(--app-h,100dvh) - ${banner.offsetHeight}px)`;
}

function releaseNoticeSpaceRelease() {
  const {main} = releaseNoticeElements();
  if (!main) throw new Error('the release notice has no app layout to restore');
  if (main.dataset.releaseNoticeHeight === undefined) return;
  main.style.height = main.dataset.releaseNoticeHeight;
  delete main.dataset.releaseNoticeHeight;
}

// The detail of the update the mark is showing, kept for a view that removes the mark's place.
let releaseUpdateMarked = null;

// The click both forms share: record why the page is about to load, then start the update.
function releaseNoticeClick(kind, detail, button) {
  recordPageLoadCause({
    cause: 'user_update',
    page_version: STATIC_ASSET_VERSION,
    peer_version: detail.peer_version,
    script_path: detail.script_path,
  });
  // The registered handler is the chat page's release update flow; a page without one (the diff view) reloads.
  releaseUpdateClick(kind, button);
}

// The update state as the reserved mark. A repeat changes nothing on screen; it only refreshes the click's context.
function showReleaseUpdateMark(mark, detail) {
  mark.onclick = () => releaseNoticeClick('update', detail, mark);
  releaseUpdateMarked = detail;
  if (mark.style.visibility === 'visible') return;
  if (typeof adoptPreparingUpdateButton === 'function') adoptPreparingUpdateButton('update', mark);
  mark.style.visibility = 'visible';
}

function hideReleaseUpdateMark() {
  releaseUpdateMarked = null;
  const mark = document.getElementById(RELEASE_UPDATE_MARK_ID);
  if (mark) mark.style.visibility = 'hidden';
}

// A view change that replaced the chat column took the mark with it (the welcome view): the update it offered moves
// to the strip.
function releaseNoticeRehome() {
  if (releaseUpdateMarked === null || document.getElementById(RELEASE_UPDATE_MARK_ID)) return;
  showReleaseNotice('update', releaseUpdateMarked);
}

// Shows `kind` with the comparison context the update's page-load record carries: the page's version, the peer it
// compared with, and the feature script's path when one triggered the notice. A same-kind call refreshes that context;
// a less urgent state does not replace a more urgent one already on screen.
function showReleaseNotice(kind, detail) {
  const shape = RELEASE_NOTICE_KINDS[kind];
  if (!shape) throw new Error('unknown release notice kind: ' + kind);
  const existing = document.getElementById(RELEASE_NOTICE_ID);
  if (existing && Number(existing.dataset.priority) > shape.priority) return;
  const mark = document.getElementById(RELEASE_UPDATE_MARK_ID);
  if (kind === 'update' && mark) {
    showReleaseUpdateMark(mark, detail);
    return;
  }
  hideReleaseUpdateMark();
  if (existing) existing.remove();

  const banner = document.createElement('div');
  banner.id = RELEASE_NOTICE_ID;
  banner.dataset.priority = String(shape.priority);
  banner.dataset.kind = kind;
  banner.setAttribute('role', 'status');
  banner.style.cssText = 'display:flex;align-items:center;justify-content:center;gap:14px;flex-wrap:wrap;' +
    `padding:7px 12px;border-bottom:1px solid ${shape.border};background:${shape.background};color:${shape.color};` +
    'font-size:13px;line-height:1.35;flex:none;';
  const text = document.createElement('span');
  const label = document.createElement('strong');
  label.textContent = shape.label;
  text.textContent = shape.text;
  const button = document.createElement('button');
  button.type = 'button';
  button.textContent = 'Update now';
  button.style.cssText = `padding:3px 11px;border-radius:6px;border:none;background:${shape.buttonBackground};` +
    `color:${shape.buttonColor};font-size:12.5px;font-weight:600;cursor:pointer;white-space:nowrap;`;
  button.onclick = () => releaseNoticeClick(kind, detail, button);
  banner.appendChild(label);
  banner.appendChild(text);
  banner.appendChild(button);
  // A repeat of this notice (every catch-up repeats the update one) builds a new button: a preparing wait moves to it
  // through release-reload.js's entry; a page without it has no wait to move.
  if (typeof adoptPreparingUpdateButton === 'function') adoptPreparingUpdateButton(kind, button);

  document.body.insertBefore(banner, document.body.firstChild);
  holdReleaseNoticeSpace();
}

function hideReleaseNotice() {
  hideReleaseUpdateMark();
  const existing = document.getElementById(RELEASE_NOTICE_ID);
  if (!existing) return;
  existing.remove();
  releaseNoticeSpaceRelease();
}

window.addEventListener('resize', holdReleaseNoticeSpace);
