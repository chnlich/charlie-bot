// ---------------------------------------------------------------------------
// The draft messages of the chat. The registered draft is its card (the shared
// module draft-card.js, drawn dark), and a later send, failure, hold, withdrawal
// or replacement makes that card read its state again.
// ---------------------------------------------------------------------------
(function() {
  const Chat = globalThis.Chat;
  const escapeHtml = Chat.escapeHtml;
  const escapeHtmlAttr = Chat.escapeHtmlAttr;

  // The message roles this module renders: the registered draft card and its outcome lines.
  const DRAFT_ROLE = {
    DRAFT: 'draft',
    SENT: 'draft_sent',
    FAILED: 'draft_failed',
    WITHDRAWN: 'draft_withdrawn',
    HELD: 'draft_held',
  };

  function draftCardHtml(msg, sessionId) {
    const replaces = msg.replaces == null ? '' : ' data-draft-replaces="' + escapeHtmlAttr(msg.replaces) + '"';
    return '<div class="max-w-[90%]"' + Chat.messageIdentityAttrs(msg)
      + ' data-draft-card="' + escapeHtmlAttr(msg.draft_id) + '"'
      + ' data-session-id="' + escapeHtmlAttr(sessionId || '') + '"' + replaces + '></div>';
  }

  function draftSentLineHtml(msg) {
    return '<div class="draft-outcome w-full bg-slate-700/40 border border-slate-600/30 rounded-lg px-4 py-2 text-xs text-slate-300"'
      + ' data-draft-changed="' + escapeHtmlAttr(msg.draft_id) + '">'
      + 'Draft sent by ' + escapeHtml(msg.sender == null ? '' : String(msg.sender)) + '</div>';
  }

  function draftFailedLineHtml(msg) {
    return '<div class="draft-outcome w-full bg-red-900/20 border border-red-700/30 rounded-lg px-4 py-2 text-xs text-red-400"'
      + ' data-draft-changed="' + escapeHtmlAttr(msg.draft_id) + '">'
      + 'Draft send failed</div>';
  }

  function draftWithdrawnLineHtml(msg) {
    return '<div class="draft-outcome w-full bg-slate-700/40 border border-slate-600/30 rounded-lg px-4 py-2 text-xs text-slate-300"'
      + ' data-draft-changed="' + escapeHtmlAttr(msg.draft_id) + '">'
      + 'Draft withdrawn</div>';
  }

  // Draws nothing: the card shows the new text itself, and this node only makes it read again.
  function draftHeldLineHtml(msg) {
    return '<div class="hidden" data-draft-changed="' + escapeHtmlAttr(msg.draft_id) + '"></div>';
  }

  function queryAll(root, selector) {
    return root && root.querySelectorAll ? Array.from(root.querySelectorAll(selector)) : [];
  }

  // Draw each card that is not drawn yet, then let each new outcome or replacement line refresh the card it names.
  function applyDrafts(root) {
    queryAll(root, '[data-draft-card]').forEach((node) => {
      if (node.shadowRoot) return;
      globalThis.DraftCard.mount(node, {
        sessionId: node.getAttribute('data-session-id'),
        draftId: node.getAttribute('data-draft-card'),
        theme: 'dark',
        // The replacing draft is its own message further down.
        follow: false,
      });
    });
    queryAll(root, '[data-draft-changed], [data-draft-replaces]').forEach((node) => {
      if (node.dataset.draftApplied) return;
      node.dataset.draftApplied = 'true';
      globalThis.DraftCard.refresh(
          node.getAttribute('data-draft-changed') || node.getAttribute('data-draft-replaces'));
    });
  }

  // The page part's loader registers a placeholder for each of these roles and
  // starts this download from the first draft message. Replacing keeps a
  // re-render of the placeholder's root on the card path once this file lands.
  Chat.replaceMessageRoleRenderer(DRAFT_ROLE.DRAFT, draftCardHtml);
  Chat.replaceMessageRoleRenderer(DRAFT_ROLE.SENT, draftSentLineHtml);
  Chat.replaceMessageRoleRenderer(DRAFT_ROLE.FAILED, draftFailedLineHtml);
  Chat.replaceMessageRoleRenderer(DRAFT_ROLE.WITHDRAWN, draftWithdrawnLineHtml);
  Chat.replaceMessageRoleRenderer(DRAFT_ROLE.HELD, draftHeldLineHtml);
  Chat.registerMessagePostProcessor(applyDrafts);

  // Every draft message the loader stood in for before this file landed. The
  // turn engine owns the message nodes and keeps each entry's node, so a
  // message the engine holds is replaced through the engine. The engine renders
  // the entry again with this file's renderer and rebuilds the list, and its
  // cached node becomes the card. A message no engine holds sits in a plain
  // container, where the placeholder element is replaced in place.
  function fillPlaceholders(entries) {
    for (const entry of entries) {
      if (!replaceInEngine(entry)) replaceInDocument(entry);
    }
    entries.length = 0;
    Chat.postProcessRenderedMessages(document);
  }

  function replaceInEngine(entry) {
    const container = document.getElementById('messages');
    const engine = container && Chat.activeTurnEngineFor ? Chat.activeTurnEngineFor(container) : null;
    if (!engine || entry.msg.id == null) return false;
    if (engine.entries.some((candidate) => candidate.msg && candidate.msg.id === entry.msg.id)) {
      engine.replaceMessage(entry.msg);
      // replaceMessage rebuilds the list for Everything. The For-you view needs
      // the reproject itself, and a second one is a no-op for Everything.
      engine.reproject('replace');
      return true;
    }
    // Older For-you rows live outside the main list.
    return engine.replaceForYouHeadMessage(entry.msg);
  }

  function replaceInDocument(entry) {
    const node = document.getElementById(entry.id);
    if (!node) return;
    switch (entry.msg.role) {
      case DRAFT_ROLE.DRAFT:
        node.outerHTML = draftCardHtml(entry.msg, entry.sessionId);
        return;
      case DRAFT_ROLE.SENT:
        node.outerHTML = draftSentLineHtml(entry.msg);
        return;
      case DRAFT_ROLE.FAILED:
        node.outerHTML = draftFailedLineHtml(entry.msg);
        return;
      case DRAFT_ROLE.HELD:
        node.outerHTML = draftHeldLineHtml(entry.msg);
        return;
      case DRAFT_ROLE.WITHDRAWN:
        node.outerHTML = draftWithdrawnLineHtml(entry.msg);
        return;
      default:
        throw new Error('unknown draft role: ' + entry.msg.role);
    }
  }

  const pending = Chat.__draftCardsPending || [];
  if (pending.length) fillPlaceholders(pending);
})();
