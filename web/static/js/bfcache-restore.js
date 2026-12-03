// ---------------------------------------------------------------------------
// Back/forward cache restores: reload only when the release changed
// ---------------------------------------------------------------------------
// A page answer revalidates instead of forbidding a cache, so the browser may keep the page in its back/forward
// cache. A restored page carries the DOM and the scripts it froze. The restore probes the server's current asset
// version with a HEAD request the service worker does not intercept; the same version resumes in place, and another
// version navigates past the stored shell with the bfcache_version cause. A probe that cannot answer leaves the restored
// page usable and logs the failure.

if (typeof PAGE_ASSET_VERSION !== 'string' || PAGE_ASSET_VERSION.length === 0) {
  throw new Error('the page carries no static asset version for its back/forward restore check');
}

function probeCurrentAssetVersion() {
  const probe = '/static/js/bfcache-restore.js?release-probe=' + encodeURIComponent(String(performance.now()));
  return fetch(probe, {method: 'HEAD', cache: 'no-store', credentials: 'same-origin'}).then((response) => {
    if (!response.ok) throw new Error('the release probe failed: ' + response.status);
    const peerVersion = response.headers.get('X-Asset-Version');
    if (!peerVersion) throw new Error('the release probe returned no asset version');
    return peerVersion;
  });
}

addEventListener('pageshow', (event) => {
  if (!event.persisted) return;
  probeCurrentAssetVersion().then((peerVersion) => {
    if (peerVersion === PAGE_ASSET_VERSION) return;
    recordPageLoadCause({
      cause: 'bfcache_version',
      page_version: PAGE_ASSET_VERSION,
      peer_version: peerVersion,
      script_path: null,
    });
    reloadPastStoredShell();
  }).catch((error) => console.warn('back/forward release check failed:', error));
});
