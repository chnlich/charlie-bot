// ---------------------------------------------------------------------------
// Draft cards: the loader the document carries in place of the module.
// ---------------------------------------------------------------------------
// A draft card is the operator's own message waiting for the operator's click.
// A page carries one only when a draft message is on its first screen. The
// drafts page part includes this loader, and the modules stay at
// web/features/drafts/static, which the static route serves and
// the page tests read. The template loader reads web/templates before the
// package trees, so the include name finds this file.
//
// The first draft message starts the download. Each placeholder keeps the
// message's place in the list, and the loader hands the module the messages it
// stood in for. The module's own renderers take the roles over and fill
// the placeholders when it lands. A failed download drops the memo, so the next
// draft message retries.
(function() {
  const Chat = globalThis.Chat;
  // The card itself, then the chat messages that hold it.
  const SOURCES = ['/static/features/drafts/draft-card.js', '/static/features/drafts/draft-cards.js'];

  let loading = null;
  const pending = [];
  Chat.__draftCardsPending = pending;

  function placeholder(msg, sessionId) {
    const id = 'draft-pending-' + pending.length;
    pending.push({id, msg, sessionId});
    if (loading === null) {
      loading = loadPageScripts('drafts-draft-cards', SOURCES);
      loading.catch((error) => {
        loading = null;
        console.error('the draft cards did not load: ' + error.message);
      });
    }
    // The placeholder is the message's node until the card lands, so a draft link can already jump to it.
    return '<div id="' + id + '"' + Chat.messageIdentityAttrs(msg) + '></div>';
  }

  Chat.replaceMessageRoleRenderer('draft', placeholder);
  Chat.replaceMessageRoleRenderer('draft_sent', placeholder);
  Chat.replaceMessageRoleRenderer('draft_failed', placeholder);
  Chat.replaceMessageRoleRenderer('draft_withdrawn', placeholder);
  Chat.replaceMessageRoleRenderer('draft_held', placeholder);
})();
