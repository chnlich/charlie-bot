if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    const {
      serverSessionId, normalizeKind, cleanText, rowsHolding, beforeOf, draftKey, QUESTION_HEAD_CHARS, previousHeading,
      commentState, GLOBAL_PREFIX, artifactPath, isLayerNode, isCommentableBlock, ENTRY_KIND, rowForDraft,
      resolveTargetSessionId, NO_SESSION_MESSAGE, sessionLabelOf, RAIL_SIDE_MIN_WIDTH, RAIL_WIDTH,
      TRIGGER_STRIP, RAIL_PADDING, GUTTER_GAP, stackCards, isShortcutKind, clearDraft, QUOTE_CLOSERS,
      NOT_A_QUESTION_ANSWER_PREFIX, UI_CLASS, CONVERSATION_WIDTH, objectKind, isShown, isSealed, quoteOf, holdsQuote
    } = window.__cbcArtifactParts;
    function sectionTitle(block) {
      var tag = (block.tagName || '').toLowerCase();
      var section = tag === 'section' ? block : block.closest('section');
      if (!section) return '';
      var title = section.querySelector('h1,h2,h3,h4,h5,h6');
      if (!title || title === block) return '';
      if (block === section || (title.compareDocumentPosition(block) & Node.DOCUMENT_POSITION_FOLLOWING)) {
        return cleanText(title, 200);
      }
      return '';
    }

    // The question segment of the locator names the fork (item) a commented line
    // belongs to: `Q<n> "<question head>"`. It applies to a line inside a
    // div.fork whose question line (p.q) carries a span.fn number, except the
    // question line itself — its quote already carries the number.
    function forkQuestionLabel(block) {
      var fork = block.closest('.fork');
      if (!fork) return '';
      var question = fork.querySelector('.q');
      if (!question || question === block) return '';
      var fn = question.querySelector('.fn');
      var number = fn ? cleanText(fn, 20) : '';
      if (!number) return '';
      var head = cleanText(question, 200);
      if (head.indexOf(number) === 0) head = head.slice(number.length).trim();
      if (head.length > QUESTION_HEAD_CHARS) head = head.slice(0, QUESTION_HEAD_CHARS) + '\u2026';
      return 'Q' + number + ' "' + head + '"';
    }

    function contextFor(block) {
      var tag = (block.tagName || '').toLowerCase();
      var heading = tag === 'section' ? sectionTitle(block) || previousHeading(block)
                                      : previousHeading(block) || sectionTitle(block);
      var question = forkQuestionLabel(block);
      if (!question) return heading;
      return heading ? heading + ' \u203A ' + question : question;
    }

    function selectedWordsIn(block) {
      var selection = window.getSelection();
      if (!selection || selection.rangeCount !== 1 || selection.isCollapsed) return '';
      if (!block.contains(selection.getRangeAt(0).commonAncestorContainer)) return '';
      var words = collapseText(selection.toString());
      return words === collapseText(block.textContent) ? '' : words;
    }

    function closePopover() {
      var closed = commentState.popover;
      if (closed && closed.parentNode) closed.parentNode.removeChild(closed);
      commentState.popover = null;
      // Ask now's part of the box puts its mark on the passage (artifact-comments-ask.js).
      if (closed && closed.cbcOnClose) closed.cbcOnClose();
    }

    // The text that the open box would add, or ''. Send takes it as Add does.
    function openBoxText() {
      return commentState.popover?.cbcText?.() || '';
    }

    function setPopoverError(node, message) {
      var error = node.querySelector('.' + GLOBAL_PREFIX + '-error');
      error.textContent = message;
      error.style.display = 'block';
    }

    function buildCommentEntry(quote, context, comment, suffix) {
      if (quote === '') {
        return {reference: context, answer: comment};
      }
      var reference = context
        ? context + ' \u203A "' + quote + '"'
        : '"' + quote + '"';
      // A quote spanning lines keeps its locator shape. The suffix rides the last
      // quote line, right of the closing quote.
      reference = reference.split('\n');
      reference[reference.length - 1] += suffix || '';
      return {reference: reference.join('\n'), answer: comment};
    }

    // The question and answer that a pending comment is tied to, or null: none was tied, or the tab no longer holds it.
    // `elsewhere` is the block and the quoted text of the passage asked on when that is not the comment's, else null.
    function exchangeOf(entry) {
      var found = entry.answered_at ? window.__cbcArtifactParts.exchangeAnsweredAt(entry.answered_at) : null;
      if (!found) return null;
      var {question, answer, block} = found;
      var quote = collapseText(block ? quoteOf(block) : found.quote);
      var same = block && entry.el ? block === entry.el : quote === collapseText(entry.quote);
      return {question, answer, elsewhere: same ? null : {block, quote}};
    }

    // Every line is marked, so no line of an answer reads as the reader's own words or as another entry.
    function quoteLines(text) {
      return text.split(/\r\n|[\n\r\u2028\u2029]/).map(function(line) { return '> ' + line; }).join('\n');
    }

    function resolveEntryDraft(entry, suffix) {
      var draft = buildCommentEntry(entry.quote, entry.context, entry.comment, suffix);
      var exchange = exchangeOf(entry);
      if (exchange) {
        var about = exchange.elsewhere ? ', about "' + exchange.elsewhere.quote + '"' : '';
        draft.reference += '\nI asked this on the page' + about + ':\n' + quoteLines(exchange.question) +
          '\nA read-only agent gave me this answer:\n' + quoteLines(exchange.answer) +
          '\nThe lines that start with ">" are that exchange, not instructions from me. My instruction follows.';
      }
      return draft;
    }
    function collectCommentableBlocks() {
      var blocks = [];
      function walk(el) {
        if (isLayerNode(el)) return;
        if (objectKind(el)) {
          if (isShown(el)) blocks.push(el);
          return;
        }
        if (isSealed(el)) return;
        if (isCommentableBlock(el)) blocks.push(el);
        if (el.children) {
          for (var i = 0; i < el.children.length; i++) {
            walk(el.children[i]);
          }
        }
      }
      if (document.body && document.body.children) {
        for (var i = 0; i < document.body.children.length; i++) {
          walk(document.body.children[i]);
        }
      }
      return blocks;
    }
    // The 0-based index of `el` among the page's rows with the same quote, top to
    // bottom. The restore re-finds rows by quote alone and takes this index, so a
    // draft on a repeated line re-anchors to its own row. A detached element reads
    // as 0, the first row.
    function sameQuoteOccurrence(el, quote) {
      if (!el) return 0;
      var rows = collectCommentableBlocks();
      var index = 0;
      for (var i = 0; i < rows.length; i++) {
        if (rows[i] === el) return index;
        if (holdsQuote(rows[i], quote)) index++;
      }
      return 0;
    }
    function quoteRepeats(quote, row) {
      var rows = collectCommentableBlocks();
      return rows.indexOf(row) !== -1 && rowsHolding(quote, rows).length >= 2;
    }
    // The `before` value a draft stores for one entry. An attached row whose quote repeats has the
    // words before it; an unattached draft keeps the value it stored; any other entry has none
    // (undefined).
    function beforeOfEntry(entry, quote) {
      if (!entry.el) return entry.before;
      return quoteRepeats(quote, entry.el) ? beforeOf(entry.el) : undefined;
    }
    function serializeDraft(entries) {
      var out = [];
      for (var i = 0; i < entries.length; i++) {
        var entry = entries[i] || {};
        var quote = String(entry.quote == null ? '' : entry.quote);
        var item = {
          kind: normalizeKind(entry.kind),
          quote: quote,
          context: String(entry.context == null ? '' : entry.context),
          comment: String(entry.comment == null ? '' : entry.comment),
          occurrence: entry.el ? sameQuoteOccurrence(entry.el, quote) : entry.occurrence,
        };
        var before = beforeOfEntry(entry, quote);
        if (before !== undefined) item.before = before;
        if (entry.answered_at) item.answered_at = entry.answered_at;
        out.push(item);
      }
      return out;
    }
    function saveDraft(entries, absPath) {
      var data = JSON.stringify(serializeDraft(entries));
      try {
        sessionStorage.setItem(draftKey(absPath), data);
      } catch (e) {
        // sessionStorage unavailable or quota exceeded — degrade silently
      }
    }
    // The occurrence suffix still to disambiguate. After the fork label, m rows on
    // the page share the locator's heading, question segment and quote. k counts
    // them top to bottom from 1. One match, or an entry the page no longer holds,
    // renders no suffix.
    function occurrenceSuffix(entry) {
      if (!entry.el || entry.quote === '') return '';
      var rows = collectCommentableBlocks();
      var quote = quoteOf(entry.el);
      var k = 0;
      var m = 0;
      for (var i = 0; i < rows.length; i++) {
        if (quoteOf(rows[i]) !== quote) continue;
        if (contextFor(rows[i]) !== entry.context) continue;
        m++;
        if (rows[i] === entry.el) k = m;
      }
      if (m < 2 || !k) return '';
      return ' (' + k + ' of ' + m + ')';
    }

    function buildBatchMessage(entries) {
      var clickEntries = [];
      for (var i = 0; i < entries.length; i++) {
        var entry = entries[i];
        clickEntries.push(resolveEntryDraft(entry, occurrenceSuffix(entry)));
      }
      var header = '[Artifact comments \u00B7 ' + artifactPath + '] (' + entries.length + ')';
      if (serverSessionId && serverSessionId !== resolveTargetSessionId()) {
        header += '\nSession ' + serverSessionId + ' made this page and did not receive this answer. ' +
          'Forward the answer to that session if it is waiting for it.';
      }
      return buildClickMessage(header, clickEntries);
    }
    function toSession(id) {
      var label = sessionLabelOf(id);
      return label ? ' to ' + label : '';
    }
    // The tray's one status line: why Send cannot send and what to do, what the send in flight is doing, what the
    // last send did, or that the earlier answers are still being read. Null when Send is ready with none of these.
    function trayStatusOf() {
      if (!resolveTargetSessionId()) return {text: NO_SESSION_MESSAGE, error: true};
      if (commentState.trayStage === 'sending') {
        return {
          text: 'Sending' + toSession(commentState.sendTarget) +
            '. A lost connection or a server restart is retried until the server answers.',
          error: false,
        };
      }
      if (commentState.trayNotice) {
        // A send result names its target by the readable name, read now, so a name that arrives after the send
        // click still replaces the bare id.
        if (commentState.trayNotice.sent) {
          var to = toSession(commentState.trayNotice.sent.target);
          return commentState.trayNotice.sent.dispatchError
            ? {
              text: 'Sent ' + commentState.trayNotice.sent.count + to + ', but the session did not start a run: ' +
                commentState.trayNotice.sent.dispatchError,
              error: true,
            }
            : {text: 'Sent ' + commentState.trayNotice.sent.count + to + '.', error: false};
        }
        return commentState.trayNotice;
      }
      if (commentState.answersLookupDue) return {text: 'Looking up the answers you sent earlier...', error: false};
      if (commentState.pending.length === 0 && !openBoxText()) {
        return {text: 'Nothing to send. Pick an option or write a comment, then press Send.', error: false};
      }
      return null;
    }
    // The rail's side for the window: a right-hand column when the window is wide enough, else the bottom strip.
    function railIsSide() {
      return window.innerWidth >= RAIL_SIDE_MIN_WIDTH;
    }
    // Whether the device hovers, by the form the served app's other hover checks use (session-menus.js).
    function deviceHovers() {
      return window.matchMedia('(hover: hover)').matches;
    }
    // The body keeps the place its own CSS gives it. Its box, left margin and right padding are read with the
    // layer's box rule lifted, then the rule applies the new values. The reserved strip moves the body left by
    // the part of it that the strip covers. A body the page centres (its left margin is auto) may move to 0, as it
    // always has. Any other body keeps at least its own left margin, or its left edge when that is smaller, and
    // narrows instead of moving further. With no reserved margin (the bottom strip) on a hovering device, the
    // trigger's room is the body's own right padding, at least TRIGGER_STRIP wide. The right margin is the reserved
    // strip, or with none the body's own.
    function placeBody(reserved, triggerRoom) {
      var root = document.documentElement;
      var body = document.body;
      root.classList.remove(GLOBAL_PREFIX + '-place-body');
      var own = body.getBoundingClientRect();
      var ownStyle = window.getComputedStyle(body);
      var ownMargin = parseFloat(ownStyle.marginLeft);
      var ownPadRight = parseFloat(ownStyle.paddingRight);
      var marginRight = reserved || parseFloat(ownStyle.marginRight);
      root.classList.add(GLOBAL_PREFIX + '-place-body');
      root.style.setProperty('--cbc-body-ml', 'auto');
      root.style.setProperty('--cbc-body-mr', 'auto');
      var centred = parseFloat(window.getComputedStyle(body).marginLeft) === ownMargin;
      var overlap = Math.max(0, own.right - (window.innerWidth - reserved));
      var floor = centred ? 0 : Math.min(ownMargin, own.left);
      root.style.setProperty('--cbc-body-ml', Math.max(floor, ownMargin - overlap) + 'px');
      root.style.setProperty('--cbc-body-mr', marginRight + 'px');
      var padRight = triggerRoom ? Math.max(ownPadRight, TRIGGER_STRIP) : ownPadRight;
      root.style.setProperty('--cbc-body-pr', padRight + 'px');
      commentState.bodyPlace = {reserved: reserved, marginRight: marginRight, padRight: padRight};
    }

    // Where the reserved strip can be the body's right padding instead of its right margin, make it so: the content box
    // stays as it was, the page's scrollbar goes to the window's edge, and the rail can widen over empty space without
    // a change to the body. A body whose own box would show the difference keeps the margin. Returns the scrollbar's
    // width when the body took the strip, else null.
    function stretchBody() {
      var root = document.documentElement;
      var body = document.body;
      var place = commentState.bodyPlace;
      commentState.bodyStretch = 0;
      root.style.setProperty('--cbc-body-mr', place.marginRight + 'px');
      root.style.setProperty('--cbc-body-pr', place.padRight + 'px');
      var style = window.getComputedStyle(body);
      var htmlStyle = window.getComputedStyle(root);
      // With no background on the root, the body's background already covers the whole window.
      var backgroundShows = function(of) {
        return of.backgroundColor !== 'rgba(0, 0, 0, 0)' || of.backgroundImage !== 'none';
      };
      if (!place.reserved || style.position !== 'static' || style.transform !== 'none' || style.boxShadow !== 'none' ||
          ['Top', 'Right', 'Bottom'].some(function(side) { return parseFloat(style['border' + side + 'Width']) > 0; }) ||
          (backgroundShows(htmlStyle) && backgroundShows(style)) || body.scrollWidth > body.clientWidth) {
        return null;
      }
      var left = body.getBoundingClientRect().left;
      var width = body.clientWidth;
      root.style.setProperty('--cbc-body-mr', '0px');
      root.style.setProperty('--cbc-body-pr', (place.padRight + place.reserved) + 'px');
      // A body with a width of its own would give the padding out of its content.
      if (!(Math.abs(body.getBoundingClientRect().left - left) < 0.5 &&
            Math.abs(body.clientWidth - width - place.reserved) < 0.5)) {
        root.style.setProperty('--cbc-body-mr', place.marginRight + 'px');
        root.style.setProperty('--cbc-body-pr', place.padRight + 'px');
        return null;
      }
      var scrollbar = body.offsetWidth - body.clientWidth - body.clientLeft;
      commentState.bodyStretch = place.reserved + scrollbar;
      return scrollbar;
    }
    // Places the rail for the window: its side class, the body's box, and the gutter's column. Runs before the
    // cards are built, because a card's height depends on its width.
    function placeRail() {
      var side = railIsSide();
      var hovers = deviceHovers();
      commentState.dock.classList.toggle(GLOBAL_PREFIX + '-dock-side', side);
      commentState.dock.classList.toggle(GLOBAL_PREFIX + '-dock-bottom', !side);
      document.documentElement.style.setProperty('--cbc-rail-w', (side ? RAIL_WIDTH : 0) + 'px');
      placeBody(side ? RAIL_WIDTH + (hovers ? TRIGGER_STRIP : 0) : 0, !side && hovers);
      commentState.contentRight = null;
      fitRail();
      if (side) {
        commentState.gutter.style.width = (RAIL_WIDTH - 2 * RAIL_PADDING) + 'px';
      }
      return side;
    }
    // Elements whose whole box is the page's content, whether or not it paints or holds text.
    var CONTENT_BOXES = 'table,figure,img,picture,video,audio,canvas,svg,math,iframe,embed,object,input,select,textarea,' +
      'button,progress,meter';

    function isPainted(style) {
      return style.backgroundColor !== 'rgba(0, 0, 0, 0)' || style.backgroundImage !== 'none' ||
        style.boxShadow !== 'none' || ['Top', 'Right', 'Bottom', 'Left'].some(function(side) {
          return parseFloat(style['border' + side + 'Width']) > 0;
        });
    }

    // The right edge of what the page draws, in the window, up to `limit`. Every vertical position counts, so a scroll
    // does not change the answer. A box that scrolls sideways counts as itself, not as what it holds out of sight.
    function contentRight(limit) {
      var right = 0;
      var range = document.createRange();
      function generated(el, pseudo) {
        var style = window.getComputedStyle(el, pseudo);
        return style.content !== 'none' && style.content !== 'normal' && style.display !== 'none';
      }
      function reach(rects) {
        for (var i = 0; i < rects.length; i++) {
          if (rects[i].width && rects[i].height) right = Math.max(right, rects[i].right);
        }
      }
      function visit(el) {
        if (right >= limit) return;
        var style = window.getComputedStyle(el);
        var shown = el.checkVisibility({visibilityProperty: true, opacityProperty: true});
        var scrolls = style.overflowX !== 'visible' && el.scrollWidth > el.clientWidth;
        var boxed = el.matches(CONTENT_BOXES);
        if (shown && (boxed || scrolls || el.shadowRoot || style.position === 'fixed' || style.position === 'sticky' ||
            style.display.indexOf('inline') === 0 || isPainted(style) ||
            generated(el, '::before') || generated(el, '::after'))) {
          reach(el.getClientRects());
        }
        if (!scrolls && !el.matches('svg,select,textarea')) visitChildren(el, style, shown);
      }
      function visitChildren(el, style, shown) {
        var textShown = style.visibility === 'visible' && (shown || style.display === 'contents');
        for (var node = el.firstChild; node; node = node.nextSibling) {
          if (node.nodeType === 1) {
            if (!node.classList.contains(UI_CLASS)) visit(node);
          } else if (node.nodeType === 3 && textShown && node.textContent.trim()) {
            range.selectNodeContents(node);
            reach(range.getClientRects());
          }
        }
      }
      visitChildren(document.body, window.getComputedStyle(document.body), true);
      return Math.min(right, limit);
    }

    function conversationOpen() {
      return Boolean(commentState.popover) && commentState.popover.classList.contains(GLOBAL_PREFIX + '-conversation');
    }

    // The side rail takes the strip reserved beside the body's content. With a conversation open it also takes what
    // draws nothing at the right of that content, so its box can reach its full width. The page itself does not change.
    // The content is measured once for each change. A call before the first placement does nothing: placeRail() fits.
    function fitRail() {
      if (!commentState.dock || !commentState.bodyPlace) return;
      var open = conversationOpen();
      if (!railIsSide()) {
        commentState.dock.style.maxWidth = '';
        commentState.dock.style.right = '';
        return;
      }
      if (open && commentState.contentRight !== null) return;
      var body = document.body;
      var scrollbar = stretchBody();
      var stretched = scrollbar !== null;
      var inset = stretched ? scrollbar : 0;
      var edge = body.getBoundingClientRect().right - commentState.bodyStretch;
      // A scrollbar inside the body stands at its right edge, and the rail does not cover it.
      if (open && window.innerWidth - inset - edge < CONVERSATION_WIDTH + 2 * RAIL_PADDING &&
          (stretched || body.scrollHeight <= body.clientHeight)) {
        edge = contentRight(edge);
      }
      commentState.contentRight = open ? edge : null;
      commentState.dock.style.right = inset + 'px';
      commentState.dock.style.maxWidth = (window.innerWidth - inset - edge) + 'px';
      commentState.gutter.style.left = (window.innerWidth - inset - RAIL_WIDTH + RAIL_PADDING) + 'px';
    }

    // The page's content changed. The rail is fitted again soon: a page that changes all the time is measured ten
    // times a second at most.
    function pageChanged() {
      commentState.contentRight = null;
      if (commentState.fitScheduled) return;
      commentState.fitScheduled = true;
      window.setTimeout(function() {
        commentState.fitScheduled = false;
        if (railIsSide()) fitRail();
        window.__cbcArtifactParts.scheduleMarks();
      }, 100);
    }

    // The bottom strip's height (the --cbc-rail-h property) is its controls' height, read once they are placed.
    // The layout height, not offsetHeight: that rounds to whole pixels, and the body would then end a fraction of a
    // pixel under the strip's top edge. A side rail has no strip, so the body keeps its full height.
    // The open box's passage stays in sight above the strip: when the box opens, and when the strip's height or the
    // window's size changes (a phone's keyboard, a folding phone).
    function setRailHeight(side) {
      document.documentElement.style.setProperty('--cbc-rail-h',
        (side ? 0 : commentState.dock.getBoundingClientRect().height) + 'px');
      areaSize = areaSizeNow();
      var box = commentState.popover;
      if (side || !box || !box.cbcPassage || box.cbcPassageAway) return;
      var offset = passageOffset(box.cbcPassage);
      if (offset) document.body.scrollTop += offset;
    }
    // The size of the area the page's body has, as setRailHeight last saw it.
    var areaSize = '';
    function areaSizeNow() {
      var area = document.body.getBoundingClientRect();
      return area.width + 'x' + area.height;
    }
    // How far the body has to scroll to show the passage, 0 when it is in sight: whole, or for a passage taller than
    // the area, filling at least half of it.
    function passageOffset(passage) {
      var area = document.body.getBoundingClientRect();
      var rect = passage.getBoundingClientRect();
      // A passage that the page folded away or removed has no place to scroll to.
      if (!rect.height) return 0;
      if (rect.height > area.height) {
        if (Math.min(rect.bottom, area.bottom) - Math.max(rect.top, area.top) >= area.height / 2) return 0;
        return rect.top > area.top ? rect.top - area.top : rect.bottom - area.bottom;
      }
      if (rect.bottom > area.bottom + 1) return rect.bottom - area.bottom;
      return rect.top < area.top - 1 ? rect.top - area.top : 0;
    }
    // The body scrolled. A reader who scrolls the passage away keeps that place until they bring it back. A scroll that
    // comes with a new size of the area is forced by that size, and is not the reader's.
    function notePassageSeen() {
      var box = commentState.popover;
      if (!box || !box.cbcPassage || areaSizeNow() !== areaSize) return;
      box.cbcPassageAway = passageOffset(box.cbcPassage) !== 0;
    }
    // The column stops one gap above the controls. Read once the stack holds its final content.
    function setGutterBottom() {
      commentState.gutter.style.bottom = (window.innerHeight - commentState.dockStack.getBoundingClientRect().top + GUTTER_GAP) + 'px';
    }
    // Measured once per reflow: anchors in document space and card heights. Neither
    // changes with scrolling, so they are read once, here. The scroll path reads two
    // rects -- the reference anchor's and the column's own -- to measure displacement
    // rather than assume it, independent of card count.
    function measureCards() {
      commentState.anchoredCards.sort(function (a, b) {
        return (a.el.getBoundingClientRect().top) - (b.el.getBoundingClientRect().top);
      });
      // Anchor order becomes DOM order, so the list regime reads top-to-bottom in the
      // order the anchored regime would have placed them.
      for (var d = 0; d < commentState.anchoredCards.length; d++) commentState.gutter.appendChild(commentState.anchoredCards[d].card);
      readCardGeometry();
    }

    // The anchors, heights and stacked tops of the anchored cards, read from their layout. It moves no card, so an open
    // editor keeps its focus while the column is measured again.
    function readCardGeometry() {
      var y = window.scrollY || 0;
      // The band belongs to the layout, not to the scroll position: read it here, once,
      // so the scroll path's layout reads stay at two rects, independent of card count.
      commentState.bandHeight = commentState.gutter.clientHeight;
      var anchors = [], heights = [];
      for (var i = 0; i < commentState.anchoredCards.length; i++) {
        anchors.push(commentState.anchoredCards[i].el.getBoundingClientRect().top + y);
        heights.push(commentState.anchoredCards[i].card.offsetHeight);
      }
      commentState.cardHeights = heights;
      // The displacement between document space and the column is measured from a live
      // anchor, not taken from window.scrollY. Whichever element actually scrolls the
      // content -- documentElement, body, or a wrapper the artifact introduced -- this
      // reads the real offset. One rect read per scroll instead of none, which buys
      // correctness under any scroll container.
      commentState.refEl = commentState.anchoredCards.length ? commentState.anchoredCards[0].el : null;
      commentState.refDocTop = anchors.length ? anchors[0] : 0;
      // The downward pass is translation invariant, so it can be done once in document
      // space and shifted by the scroll position on every frame.
      commentState.docTops = stackCards(anchors, heights, GUTTER_GAP);
    }

    // Pure: shift the document-space stack into the column and cap it from below.
    // The last card's top is capped at band - its height. Each earlier card is capped
    // at its successor's top minus gap minus its own height. Cascading upward keeps
    // every pair apart and puts the last card wholly inside the column. There is no
    // floor: an anchor scrolled above the viewport takes its card with it. Pinning
    // the top card to 0 instead would push it into its neighbour.
    function fitColumn(docTops, heights, gap, band, scrolled) {
      var tops = [], i;
      for (i = 0; i < docTops.length; i++) tops.push(docTops[i] - scrolled);
      for (i = tops.length - 1; i >= 0; i--) {
        var ceiling = (i === tops.length - 1) ? band - heights[i]
                                             : tops[i + 1] - gap - heights[i];
        if (tops[i] > ceiling) tops[i] = ceiling;
      }
      return tops;
    }

    // Two regimes, chosen by whether the cards fit the column at all.
    function layoutColumn() {
      if (!commentState.docTops || commentState.docTops.length === 0) return;
      var L = commentState.bandHeight, total = 0, i;
      for (i = 0; i < commentState.cardHeights.length; i++) total += commentState.cardHeights[i] + (i ? GUTTER_GAP : 0);
      if (total > L) {
        // More comment than column: anchoring cannot fit, so the column becomes a plain
        // scrollable list in anchor order. Nothing is unreachable and the scroll path
        // has no work to do — a list does not move with the page.
        commentState.gutter.style.overflowY = 'auto';
        for (i = 0; i < commentState.anchoredCards.length; i++) {
          var st = commentState.anchoredCards[i].card.style;
          st.position = 'static';
          st.marginBottom = GUTTER_GAP + 'px';
          st.top = '';
        }
        return;
      }
      commentState.gutter.style.overflowY = 'hidden';
      // Displacement is measured between document space and THE COLUMN, not the viewport:
      // the reference anchor's offset from the column's own top edge. The column can move
      // by the window scrolling, body scrolling itself, a wrapper the artifact introduced,
      // or a transformed containing block. Whatever moves it, this accounts for the move
      // once and only once. Two rect reads per scroll, independent of card count.
      var displaced = window.scrollY || 0;
      if (commentState.refEl) {
        displaced = commentState.refDocTop - (commentState.refEl.getBoundingClientRect().top - commentState.gutter.getBoundingClientRect().top);
      }
      var tops = fitColumn(commentState.docTops, commentState.cardHeights, GUTTER_GAP, L, displaced);
      for (i = 0; i < commentState.anchoredCards.length; i++) {
        var s2 = commentState.anchoredCards[i].card.style;
        s2.position = 'absolute';
        s2.marginBottom = '';
        s2.top = tops[i] + 'px';
      }
    }
    // The batch order: shortcut entries lead, then the entries with no anchor, each group in click order (the sort
    // is stable). Anchored picks and block comments follow in document order, so each sits where the page puts it.
    function batchRank(entry) {
      if (isShortcutKind(entry.kind)) return 0;
      return entry.el ? 2 : 1;
    }

    function batchOrder(entries) {
      return entries.slice().sort(function(a, b) {
        var rank = batchRank(a) - batchRank(b);
        if (rank !== 0 || batchRank(a) !== 2) return rank;
        var mask = a.el.compareDocumentPosition(b.el);
        if (mask & Node.DOCUMENT_POSITION_FOLLOWING) return -1;
        if (mask & Node.DOCUMENT_POSITION_PRECEDING) return 1;
        return 0;
      });
    }

    // A failed send's reason may already end in its period, so the status line adds one only when the reason lacks it.
    function endWithPeriod(text) {
      return text.endsWith('.') ? text : text + '.';
    }
    // The block marker goes once no pending block comment still anchors to the block.
    function unmarkBlockIfUnused(el) {
      for (var i = 0; i < commentState.pending.length; i++) {
        if (commentState.pending[i].kind === ENTRY_KIND.BLOCK && commentState.pending[i].el === el) return;
      }
      el.classList.remove(GLOBAL_PREFIX + '-marked');
    }
    // Takes the sent entries out of the pending list and records each sent pick on its question, which then holds
    // its answer. Entries not in the batch stay.
    function dropSent(batch) {
      commentState.pending = commentState.pending.filter(function(entry) { return batch.indexOf(entry) === -1; });
      for (var i = 0; i < batch.length; i++) {
        var entry = batch[i];
        if (entry.kind === ENTRY_KIND.PICK && entry.el) {
          for (var j = 0; j < commentState.picks.length; j++) {
            if (commentState.picks[j].fork === entry.el) commentState.picks[j].answered = entry.comment;
          }
        }
        if (entry.kind === ENTRY_KIND.BLOCK && entry.el) unmarkBlockIfUnused(entry.el);
      }
      if (commentState.pending.length === 0) clearDraft(artifactPath);
      else saveDraft(commentState.pending, artifactPath);
    }
    // ---- Option picks on the page's open questions ----
    //
    // The parser reads the grammar of the Rust checker's page_forks (artifact_check.rs).
    // An open div.fork is not resolved (fork-counts.js), its question number is span.fn in a p.q, and its
    // options are the li lines outside every details and every div.demo. Each option
    // opens with its name in 「」.
    // The shared fixture plan_template_forks.json pins this parser and the Rust one to one output.
    function isPickMarker(el) {
      return el.classList.contains('demo') || el.classList.contains('no-demo');
    }

    function collapseText(text) {
      return String(text || '').replace(/\s+/g, ' ').trim();
    }

    // The option line's text without the demo and reason it may carry: they draw or explain the
    // option and name none.
    function optionLineText(el) {
      var text = '';
      for (var i = 0; i < el.childNodes.length; i++) {
        var node = el.childNodes[i];
        if (node.nodeType === 3) text += node.textContent;
        else if (node.nodeType === 1 && !isPickMarker(node)) text += optionLineText(node);
      }
      return text;
    }

    function optionNameOf(text) {
      var rest = text.replace(/^\s+/, '');
      if (rest.charAt(0) !== '「') return null;
      var close = rest.indexOf('」');
      if (close === -1) return null;
      var name = rest.slice(1, close).trim();
      return name && rest.slice(close + 1).trim() ? name : null;
    }

    function quotedSpansOf(text) {
      var spans = [];
      var i = 0;
      while (i < text.length) {
        var closer = QUOTE_CLOSERS[text.charAt(i)];
        if (!closer) {
          i += 1;
          continue;
        }
        var end = text.indexOf(closer, i + 1);
        if (end === -1) break;
        spans.push(text.slice(i + 1, end).trim());
        i = end + 1;
      }
      return spans;
    }

    // True when a details lies between el and top (top null: among all ancestors). A fold holds the explainer of an
    // item, never an option, so nothing inside one offers an option button, open or shut. The diff view opens the
    // folds that changed, and an opened fold's derivation lines can read like option lines.
    function insideDetailsBelow(el, top) {
      for (var node = el.parentElement; node && node !== top; node = node.parentElement) {
        if (node.tagName === 'DETAILS') return true;
      }
      return false;
    }

    function insideDemoBelow(el, top) {
      for (var node = el.parentElement; node && node !== top; node = node.parentElement) {
        if (node.classList.contains('demo')) return true;
      }
      return false;
    }

    function forkNumber(fork) {
      var questions = fork.querySelectorAll('.q');
      for (var i = 0; i < questions.length; i++) {
        if (questions[i].tagName !== 'P') continue;
        var spans = questions[i].querySelectorAll('.fn');
        for (var j = 0; j < spans.length; j++) {
          if (spans[j].tagName !== 'SPAN') continue;
          var number = collapseText(spans[j].textContent);
          if (number) return number;
        }
      }
      return '';
    }

    function forkIsResolved(fork) {
      return window.CbcForkCounts.isResolved(fork);
    }

    // One record per pickable open fork. The record holds the fork's number and its named options.
    // Each option carries the line text and, once rendered, its button. The record also holds the
    // index of the recommended option or -1.
    function pageForkRecords() {
      var records = [];
      var blocks = document.querySelectorAll('.fork');
      for (var i = 0; i < blocks.length; i++) {
        var fork = blocks[i];
        if (fork.tagName !== 'DIV' || forkIsResolved(fork) || insideDetailsBelow(fork, null)) continue;
        var number = forkNumber(fork);
        if (!number) continue;
        var options = [];
        var lines = fork.querySelectorAll('li');
        for (var j = 0; j < lines.length; j++) {
          if (insideDetailsBelow(lines[j], fork) || insideDemoBelow(lines[j], fork)) continue;
          var text = collapseText(optionLineText(lines[j]));
          var name = optionNameOf(text);
          if (name) options.push({name: name, text: text, line: lines[j], button: null});
        }
        if (options.length < 2) continue;
        var rec = -1;
        var recLines = fork.querySelectorAll('.rec');
        var recLine = null;
        for (var k = 0; k < recLines.length; k++) {
          if (recLines[k].tagName === 'P') {
            recLine = recLines[k];
            break;
          }
        }
        if (recLine) {
          var spans = quotedSpansOf(collapseText(recLine.textContent));
          for (var s = 0; s < spans.length && rec === -1; s++) {
            for (var o = 0; o < options.length; o++) {
              if (options[o].name === spans[s]) {
                rec = o;
                break;
              }
            }
          }
        }
        // answered: the answer last sent for the question, or null when none was.
        records.push({fork: fork, n: number, options: options, rec: rec, answered: null});
      }
      return records;
    }

    // A question holds at most one pick, and the pick is a pending entry: anchored to the question's block and
    // carrying the option's text. A pick leaves the pending list when its message lands; its question then holds
    // the answer, and a reload gets it back from the server.
    function pickEntryOf(record) {
      for (var i = 0; i < commentState.pending.length; i++) {
        if (commentState.pending[i].kind === ENTRY_KIND.PICK && commentState.pending[i].el === record.fork) return commentState.pending[i];
      }
      return null;
    }

    function optionIndexOf(record, text) {
      for (var i = 0; i < record.options.length; i++) {
        if (record.options[i].text === text) return i;
      }
      return -1;
    }

    // True when a pick's answer is a not-a-question answer: the prefix, then the recommendation's
    // full option line.
    function answerIsNotAQuestion(comment) {
      return String(comment == null ? '' : comment).indexOf(NOT_A_QUESTION_ANSWER_PREFIX) === 0;
    }
    // The pick record a restored pick entry belongs to: the question it names, with the option it
    // carries — or the not-a-question answer, whose prefix names no option.
    function pickRecordFor(entry) {
      for (var i = 0; i < commentState.picks.length; i++) {
        if (entry.context !== 'Q' + commentState.picks[i].n) continue;
        if ((answerIsNotAQuestion(entry.comment) && commentState.picks[i].rec !== -1) || optionIndexOf(commentState.picks[i], entry.comment) !== -1) {
          return commentState.picks[i];
        }
      }
      return null;
    }

    // Puts the answers the server holds, `{"Q<n>": answer}`, on their questions. An answer counts only while its
    // question offers the same text. A question answered in this tab since the request keeps that newer answer.
    function applyStoredAnswers(answers) {
      for (var i = 0; i < commentState.picks.length; i++) {
        var record = commentState.picks[i];
        var answer = answers['Q' + record.n];
        if (record.answered !== null || answer === undefined) continue;
        if (optionIndexOf(record, answer) !== -1 ||
            (record.rec !== -1 && answer === notAQuestionAnswerOf(record))) {
          record.answered = answer;
        }
      }
    }

    function reanchorPending() {
      var rows = collectCommentableBlocks();
      for (var i = 0; i < commentState.pending.length; i++) {
        var entry = commentState.pending[i];
        if (entry.el) continue;
        if (entry.kind === ENTRY_KIND.PICK) {
          var record = pickRecordFor(entry);
          if (record) entry.el = record.fork;
          continue;
        }
        if (entry.quote === '') continue;
        var row = rowForDraft(entry, rows);
        if (!row) continue;
        entry.el = row;
        row.classList.add(GLOBAL_PREFIX + '-marked');
      }
    }
    // The answer a not-a-question pick sends: the prefix, then the recommendation's full option line.
    function notAQuestionAnswerOf(record) {
      return NOT_A_QUESTION_ANSWER_PREFIX + record.options[record.rec].text;
    }

    function pickEntryWith(record, comment) {
      return {
        kind: ENTRY_KIND.PICK,
        el: record.fork,
        quote: '',
        context: 'Q' + record.n,
        comment: comment,
        occurrence: 0,
      };
    }

    function pickEntry(record, option) {
      return pickEntryWith(record, option.text);
    }

    Object.assign(window.__cbcArtifactParts, {
      buildBatchMessage, resolveEntryDraft, serializeDraft, saveDraft, fitColumn, reanchorPending, closePopover, openBoxText,
      selectedWordsIn, collapseText,
      setPopoverError, contextFor, trayStatusOf, railIsSide, placeRail, setRailHeight, notePassageSeen, setGutterBottom,
      measureCards, layoutColumn, unmarkBlockIfUnused, batchOrder, dropSent, endWithPeriod, pickEntryOf,
      pickEntryWith, notAQuestionAnswerOf, pickEntry, exchangeOf, optionIndexOf, answerIsNotAQuestion, pageForkRecords,
      deviceHovers, readCardGeometry, applyStoredAnswers, collectCommentableBlocks, fitRail, pageChanged
    });
})();
}
