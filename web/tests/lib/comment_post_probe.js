// Browser-test helpers for comment_post.js: the keepalive flag of each POST a page makes, and the pending-send record
// that a closed page leaves in the store. The store is read from a page of the probe's own on the page's origin, so
// the read sees what the closed tab wrote.
const {until} = require('../session_page_fixture');

// Runs in the page: records the keepalive flag of each POST the page makes, in window.postKeepalive.
const RECORD_POST_KEEPALIVE = '(() => { const fetchNow = window.fetch; window.postKeepalive = [];'
  + ' window.fetch = (url, options) => { if (options && options.method === "POST") {'
  + ' window.postKeepalive.push(Boolean(options.keepalive)); } return fetchNow(url, options); }; })()';

// Returns the record list that the session's pending-send store holds at `origin`, or null when none is stored.
async function readPendingSendRecord(cdp, origin, sessionId) {
  const {Page} = await import('../../../dev/poor-network/chrome.mjs');
  const {targetId} = await cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId: cdpSessionId} = await cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const probe = new Page(cdp, cdpSessionId, targetId);
  try {
    await probe.send('Page.enable');
    await probe.send('Runtime.enable');
    await probe.send('Page.navigate', {url: `${origin}/api/git/repos`});
    await until(() => probe.evaluate('document.readyState === "complete"'), 'the probe page to load');
    const key = JSON.stringify(`charliebot-pending-send-${sessionId}`);
    const raw = await probe.evaluate(`localStorage.getItem(${key})`);
    return raw === null ? null : JSON.parse(raw);
  } finally {
    await cdp.send('Target.closeTarget', {targetId});
  }
}

// Waits for the record that a closed page leaves, and returns the list. Target.closeTarget answers before the page's
// pagehide listener has run, so a single read right after the close can find an empty store.
async function waitForPendingSendRecord(cdp, origin, sessionId) {
  let sends = null;
  await until(async () => {
    sends = await readPendingSendRecord(cdp, origin, sessionId);
    return sends !== null;
  }, 'the closed page to leave its pending-send record');
  return sends;
}

module.exports = {RECORD_POST_KEEPALIVE, readPendingSendRecord, waitForPendingSendRecord};
