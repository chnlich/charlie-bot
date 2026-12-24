// ---------------------------------------------------------------------------
// Draft links: `/?session=<id>#draft-<draft id>` opens its session at the draft
// card, with the card's bottom (its send button) in view.
//
// The link names the card by its draft id. The id is compared as data against
// each loaded message's draft_id; it never goes into markup or a selector. A
// card that a newer draft replaced resolves to the newest replacing card. A
// card in older history loads older pages first (session-older.js). The link
// sends nothing: the card's own button does.
// ---------------------------------------------------------------------------
(function() {
  const Sidebar = globalThis.Sidebar;
  const Chat = globalThis.Chat;

  const DRAFT_FRAGMENT = 'draft-';
  const DRAFT_ROLE = 'draft';
  const FLASH_CLASS = 'draft-card-flash';
  const FLASH_MS = 1600;
  const NOT_FOUND_TEXT = 'This session has no draft for that link.';
  const HIDDEN_TEXT = 'That draft is not shown in this view.';
  const SESSION_PARAM = /[?&]session=([^&#]*)/;

  // The session and draft id a link names, or null when the link is not a draft link.
  function parseLink(href) {
    const hashAt = href.indexOf('#');
    if (hashAt < 0) return null;
    const fragment = href.slice(hashAt + 1);
    if (!fragment.startsWith(DRAFT_FRAGMENT)) return null;
    const session = SESSION_PARAM.exec(href.slice(0, hashAt));
    if (!session) return null;
    return {sessionId: session[1], draftId: fragment.slice(DRAFT_FRAGMENT.length)};
  }

  function activeEngine() {
    const container = document.getElementById('messages');
    const engine = container ? Chat.activeTurnEngineFor(container) : null;
    if (!engine) throw new Error('a draft link needs the chat turn engine, and this page has none');
    return engine;
  }

  // Every message the engine holds for the open session, oldest first.
  function loadedMessages(engine) {
    return engine.forYouHead.concat(engine.entries).map((entry) => entry.msg);
  }

  // The card a link names. A replacing card comes after the card it replaces, so one pass in transcript order follows
  // the chain from the linked draft id to its newest card. Loaded messages hold every message newer than the oldest
  // loaded one, so a loaded replacer means the chain's end is loaded. When nothing replaced the linked draft, the
  // linked card is the answer; when it is not loaded either, the answer is null.
  function resolveCard(messages, draftId) {
    let card = null;
    let wanted = draftId;
    for (const msg of messages) {
      if (msg.role === DRAFT_ROLE && msg.replaces != null && String(msg.replaces) === wanted) {
        card = msg;
        wanted = String(msg.draft_id);
      }
    }
    if (card) return card;
    return messages.find((msg) => msg.role === DRAFT_ROLE && String(msg.draft_id) === draftId) || null;
  }

  // The reader's jump: the engine places the card with its bottom in view, and the card is marked for a moment.
  function reveal(card) {
    const node = activeEngine().revealMessage(card.id);
    if (!node) {
      showToast(HIDDEN_TEXT, true);
      return;
    }
    // A card that is not drawn yet grows when its draft is read, so this jump is made again then.
    awaited = node.shadowRoot && node.shadowRoot.querySelector('.c') ? null : card;
    node.classList.add(FLASH_CLASS);
    setTimeout(() => node.classList.remove(FLASH_CLASS), FLASH_MS);
  }

  let awaited = null;
  document.addEventListener('draft-card-ready', (event) => {
    if (awaited && event.detail.draftId === String(awaited.draft_id)) reveal(awaited);
  });

  // The Status view hides the list, and a jump into a hidden list lands nowhere. The view returns to the message view
  // the engine holds, as the toggle's own switch does, before the card is placed.
  function showList() {
    if (document.getElementById('messages').classList.contains('hidden')) Chat.setChatView(activeEngine().view);
  }

  // Jumps to the card a link names. A card that is not loaded yet is sought in older history; a card the history does
  // not hold says so once.
  function jump(draftId) {
    showList();
    const find = () => resolveCard(loadedMessages(activeEngine()), draftId);
    if (find()) {
      reveal(find());
      return;
    }
    const container = document.getElementById('messages');
    Sidebar.sessionViewParts.seekOlderUntil(container, () => find() !== null, (loaded) => {
      if (loaded) reveal(find());
      else showToast(NOT_FOUND_TEXT, true);
    });
  }

  // A click on a link. A link into the open session's draft card jumps there; any other link is left to the browser.
  function followLink(href) {
    const link = parseLink(href);
    if (!link || link.sessionId !== SESSION_ID) return false;
    jump(link.draftId);
    return true;
  }

  // The page opened `sessionId` from its own URL: a draft link in that URL names the card the open goes to.
  function revealOpened(sessionId) {
    const link = parseLink(location.search + location.hash);
    if (!link || link.sessionId !== sessionId) return;
    jump(link.draftId);
  }

  // A plain click on a link into the open session jumps in place, so the browser does not reload the page. A link
  // opened in a new tab (target _blank, or a modifier click) is a fresh page load, which reads its link at its open.
  document.addEventListener('click', (event) => {
    const anchor = event.target && event.target.closest ? event.target.closest('a[href]') : null;
    if (!anchor || anchor.getAttribute('target') === '_blank') return;
    if (event.button !== 0 || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
    if (followLink(anchor.getAttribute('href'))) event.preventDefault();
  }, true);

  Sidebar.draftLink = {followLink, revealOpened};
})();
