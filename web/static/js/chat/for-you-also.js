(function() {
  const Chat = globalThis.Chat;

// ---------------------------------------------------------------------------
// "Also in <Platform>": For you folds a chat post that repeats a web reply of its round into that reply.
//
// A round is the rows between two separators. A post (a thread reply, a legacy
// `Posted to <Platform>:` line included) repeats a web reply when both link the same page of this server, or when at
// least half of the post's distinct 4-character pieces of visible text are in the reply. A folded post gets no row:
// the reply's time row carries a button that opens the post inside the reply's bubble. Everything never shows any of
// this (strip).
// ---------------------------------------------------------------------------
  const PIECE = 4;
  const MIN_SHARE = 0.5;
  const PAGE_LINK = /(?:https?:\/\/[^/\s<>]+|(?<![\w:/=?#]))\/absolute_filepath\/[^\s<>()[\]|?#"'`]*?\.html(?![\w/-]|\.\w)/gi;

  function pagePaths(content) {
    const paths = new Set();
    for (const [link] of content.matchAll(PAGE_LINK)) {
      if (!URL.canParse(link, location.href)) continue;
      const url = new URL(link, location.href);
      if (url.hostname === location.hostname && url.pathname.startsWith('/absolute_filepath/')
          && url.pathname.endsWith('.html')) paths.add(url.pathname);
    }
    return paths;
  }

  // The text a reader sees: link labels without their addresses, no bare address, mention, markup, space or
  // punctuation, lower case. Slack and Discord write links and mentions as <...> tokens.
  function visibleText(text) {
    return text
      .replace(/\[([^\]]*)\]\((?:[^()]|\([^()]*\))*\)/g, '$1')
      .replace(/<(?:https?|mailto):[^|<>]*\|([^<>]*)>/g, '$1')
      .replace(/<[^\s<>][^<>]*>/g, ' ')
      .replace(/(?<!\S)\/absolute_filepath\/[^\s<>]+/g, ' ')
      .replace(/https?:\/\/[A-Za-z0-9\-._~:/?#[\]@!$&'()*+,;=%]+/g, ' ')
      .replace(/@[\p{L}\p{N}_]+/gu, ' ')
      .replace(/[^\p{L}\p{N}]/gu, '')
      .toLowerCase();
  }

  // What the rule reads of one message, computed once per message object. An update brings a new object.
  const features = new WeakMap();

  function featuresOf(msg) {
    let found = features.get(msg);
    if (found) return found;
    const reply = Chat.threadReplyOf(msg);
    const content = reply ? reply.content : String(msg.content ?? '');
    const chars = Array.from(visibleText(content));
    const pieces = new Set();
    for (let i = 0; i + PIECE <= chars.length; i++) pieces.add(chars.slice(i, i + PIECE).join(''));
    found = {pieces, pages: pagePaths(content)};
    features.set(msg, found);
    return found;
  }

  // The share of the post's pieces that the web reply holds, and whether the post repeats the reply.
  function compare(webMsg, postMsg) {
    const web = featuresOf(webMsg);
    const post = featuresOf(postMsg);
    if (!post.pieces.size) return {share: 0, repeats: false};
    let held = 0;
    for (const piece of post.pieces) if (web.pieces.has(piece)) held++;
    const share = held / post.pieces.size;
    const samePage = [...post.pages].some((page) => web.pages.has(page));
    return {share, repeats: samePage || share >= MIN_SHARE};
  }

  const isWebReply = (msg) => msg.role === 'web_reply';

  // [post, web reply] for each post of one round that folds: the reply with the greatest share, the newest on a tie.
  function matchRound(replies) {
    const webs = replies.filter((entry) => isWebReply(entry.msg));
    const pairs = [];
    if (!webs.length) return pairs;
    for (const post of replies) {
      if (isWebReply(post.msg)) continue;
      let best = null;
      let bestShare = -1;
      for (const web of webs) {
        const {share, repeats} = compare(web.msg, post.msg);
        if (repeats && share >= bestShare) {
          best = web;
          bestShare = share;
        }
      }
      if (best) pairs.push([post, best]);
    }
    return pairs;
  }

  // Each round's last result, keyed by the round's first reply entry. It holds while the round's replies keep their
  // message objects, so a projection compares a round again only after that round changed.
  const rounds = new WeakMap();

  function pairsOfRound(replies) {
    const cached = rounds.get(replies[0]);
    if (cached && cached.msgs.length === replies.length && replies.every((entry, i) => entry.msg === cached.msgs[i])) {
      return cached.pairs;
    }
    const pairs = matchRound(replies);
    rounds.set(replies[0], {msgs: replies.map((entry) => entry.msg), pairs});
    return pairs;
  }

  // The folds of a list of entries in store order: each folded post entry to the web reply entry that holds it.
  function folds(entries) {
    const found = new Map();
    let replies = [];
    const close = () => {
      if (replies.length > 1) pairsOfRound(replies).forEach(([post, web]) => found.set(post, web));
      replies = [];
    };
    for (const entry of entries) {
      if (entry.msg.role === Chat.SEPARATOR_ROLE) close();
      else if (isWebReply(entry.msg) || Chat.threadReplyOf(entry.msg) !== null) replies.push(entry);
    }
    close();
    return found;
  }

  // The rows For you lists out of `shown`, and the posts each listed web reply holds, in list order.
  function fold(shown, entries) {
    const found = folds(entries);
    const postsOf = new Map();
    const rows = shown.filter((entry) => {
      const web = found.get(entry);
      if (!web) return true;
      if (!postsOf.has(web)) postsOf.set(web, []);
      postsOf.get(web).push(entry);
      return false;
    });
    return {rows, postsOf};
  }

  // The buttons the reader left open, as session, reply and platform. It outlives a reply's node.
  const opened = new Set();

  // The post as its own row draws it: badge, line, text with its mention names. The time moves up to the badge line.
  function postSection(msg, sessionId) {
    const holder = document.createElement('div');
    holder.innerHTML = globalThis.renderMessage(msg, sessionId);
    Chat.postProcessRenderedMessages(holder);
    const timeRow = holder.querySelector('.bubble-time-row');
    const bubble = timeRow.parentElement;
    // The web reply that holds this post has the buttons; the header takes the time alone.
    timeRow.querySelector('.round-buttons')?.remove();
    bubble.firstElementChild.append(...timeRow.childNodes);
    timeRow.remove();
    const section = document.createElement('div');
    section.className = 'also-in-post';
    section.dataset.foldedMessageId = msg.id;
    section.append(...bubble.childNodes);
    return section;
  }

  function platformPart(webEntry, platform, msgs, sessionId) {
    const key = JSON.stringify([sessionId, webEntry.msg.id, platform]);
    const panel = document.createElement('div');
    panel.className = 'also-in-panel';
    panel.append(...msgs.map((msg) => postSection(msg, sessionId)));
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'also-in-toggle';
    button.textContent = 'Also in ' + Chat.platformLabel(platform);
    const show = (open) => {
      panel.hidden = !open;
      button.setAttribute('aria-expanded', String(open));
    };
    show(opened.has(key));
    button.onclick = () => {
      const open = !opened.has(key);
      if (open) opened.add(key);
      else opened.delete(key);
      show(open);
      if (open) Chat.activeTurnEngineFor(document.getElementById('messages')).showExpanded(panel);
    };
    return {button, panel};
  }

  // Takes the buttons and the posts off a reply's node.
  function strip(entry) {
    if (!entry.alsoIn) return;
    entry.alsoIn.added.forEach((el) => el.remove());
    delete entry.alsoIn;
  }

  // Puts the buttons for `posts` (entries, or undefined) on the web reply's time row, one per platform. A node that
  // already holds these posts is left as it is.
  function attach(webEntry, posts, sessionId) {
    const msgs = posts ? posts.map((entry) => entry.msg) : [];
    const current = webEntry.alsoIn;
    if (current && current.node === webEntry.node && current.msgs.length === msgs.length
        && msgs.every((msg, i) => msg === current.msgs[i])) {
      return;
    }
    strip(webEntry);
    if (!msgs.length) return;
    const timeRow = webEntry.node.querySelector('.bubble-time-row');
    const platforms = new Map();
    for (const msg of msgs) {
      const {platform} = Chat.threadReplyOf(msg);
      if (!platforms.has(platform)) platforms.set(platform, []);
      platforms.get(platform).push(msg);
    }
    const parts = [...platforms].map(([platform, own]) => platformPart(webEntry, platform, own, sessionId));
    const buttons = document.createElement('span');
    buttons.className = 'also-in';
    buttons.append(...parts.map((part) => part.button));
    timeRow.insertBefore(buttons, timeRow.querySelector('.round-buttons'));
    const panels = parts.map((part) => part.panel);
    timeRow.parentElement.append(...panels);
    webEntry.alsoIn = {node: webEntry.node, msgs, added: [buttons, ...panels]};
  }

  // The id of the listed reply that holds a folded post's message id, or null.
  function holderId(container, messageId) {
    const section = container.querySelector('[data-folded-message-id="' + CSS.escape(String(messageId)) + '"]');
    return section ? section.closest('[data-message-id]').dataset.messageId : null;
  }

  Chat.AlsoIn = {folds, fold, attach, strip, holderId, compare};

})();
