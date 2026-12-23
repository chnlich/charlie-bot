// The tab-local state that carries a reload cause and distinguishes one tab from another.
const PAGE_LOAD_CAUSE_KEY = 'charliebot-page-load-cause';
const PAGE_LOAD_CAUSE_TTL_MS = 10000;
const PAGE_TAB_ID_KEY = 'charliebot-tab-id';
const PROTOCOL_RECOVERY_KEY = 'charliebot-protocol-recovery';

// A new window opened by another tab starts with a copy of its sessionStorage. Those copied marks belong to the
// opener, so discard them before this page reads them and sever the opener.
if (globalThis.opener) {
  sessionStorage.removeItem(PROTOCOL_RECOVERY_KEY);
  sessionStorage.removeItem(PAGE_TAB_ID_KEY);
  sessionStorage.removeItem(PAGE_LOAD_CAUSE_KEY);
  globalThis.opener = null;
}

function recordPageLoadCause(detail) {
  sessionStorage.setItem(PAGE_LOAD_CAUSE_KEY, JSON.stringify({
    cause: detail.cause,
    page_version: detail.page_version,
    peer_version: detail.peer_version,
    script_path: detail.script_path,
  }));
  // A navigation that never commits leaves the page alive, so its mark is removed here. A navigation that commits
  // unloads this page, and the new page reads the mark once.
  setTimeout(() => sessionStorage.removeItem(PAGE_LOAD_CAUSE_KEY), PAGE_LOAD_CAUSE_TTL_MS);
}

function consumePageLoadCause() {
  const raw = sessionStorage.getItem(PAGE_LOAD_CAUSE_KEY);
  if (raw === null) return {cause: 'open', page_version: null, peer_version: null, script_path: null};
  sessionStorage.removeItem(PAGE_LOAD_CAUSE_KEY);
  return JSON.parse(raw);
}

// Whether the protocol recovery loaded this page (websocket.js handleProtocolClose): a reload nobody asked for. The mark
// leaves at the first catch-up against the new protocol, so an open reads it as it lands.
function isProtocolRecoveryLoad() {
  return sessionStorage.getItem(PROTOCOL_RECOVERY_KEY) !== null;
}

function pageTabId() {
  let id = sessionStorage.getItem(PAGE_TAB_ID_KEY);
  if (id === null) {
    id = 'tab-' + Date.now().toString(36) + '-' + Math.random().toString(36).slice(2, 10);
    sessionStorage.setItem(PAGE_TAB_ID_KEY, id);
  }
  return id;
}
