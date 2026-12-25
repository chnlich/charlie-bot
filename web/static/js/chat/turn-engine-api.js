(function() {
  const Chat = globalThis.Chat;
  const SEPARATOR_ROLE = Chat.SEPARATOR_ROLE;
  const {
    VIEW_EVERYTHING, VIEW_FOR_YOU, registered, setChildren, isStable, separatorPanels, activeEngines,
    supportsTurnEngine, TurnEngine, MAX_WINDOW_TURNS
  } = Chat.turnEngineParts;
  // Re-orders a pending tail's entries in place, where its received inputs' receipts put them.
  function placeTailInPlace(entries) {
    const placed = placeMessageEntries(entries);
    if (placed !== entries) entries.splice(0, entries.length, ...placed);
  }

  const methods = Object.getOwnPropertyDescriptors({
    // ---- For-you view -------------------------------------------------------
    // The list reads the store flat: each shown message's own node in place, or
    // one empty-state row when no message shows. A node the store already built
    // is the node the list shows. The list's children are compared before the
    // container changes, so a stream paint that moves nothing writes nothing.

    // Leaving Everything keeps the reader's place. Entering For you pins the
    // bottom, where the newest message is, on the first entry only. Each view's
    // place saves when the reader leaves it and restores on the return.
    setView(view) {
      if (view !== VIEW_EVERYTHING && view !== VIEW_FOR_YOU) {
        throw new Error('Unknown chat view: ' + view);
      }
      if (view === this.view) return;
      if (this.view === VIEW_EVERYTHING) this.everythingPlace = this.readingPlace();
      else this.forYouPlace = this.readingPlace();
      this.view = view;
      // The pagination sentinel is a page fixture the attach wipe drops. A
      // same-session switch hands it to attach, which puts it back first,
      // before the projection that runs the page's check. That check looks the
      // sentinel up by id and would create a second one. Each projection then
      // keeps it first (the For-you list leads with it). A worker page's
      // sentinel is the engine's own (holdWorkerSentinel), which attach places.
      const sentinel = registered.forYouRules.isWorker() ? null : document.getElementById('load-more-sentinel');
      const place = view === VIEW_FOR_YOU ? (this.forYouPlace || {pinned: true}) : this.everythingPlace;
      this.attach(Object.assign({sentinel}, place));
    },
    // The reader's place for a view switch to save: the pin intent when the
    // reader follows the newest message, otherwise the reading anchor. setView
    // saves each view's place, and attach writes it back on the return.
    readingPlace() {
      return {
        pinned: this.pinnedIntent,
        readingAnchor: this.pinnedIntent ? null : this.captureReadingAnchor(),
      };
    },
    // A worker's For you holds its summary card, the messages Chao sent to it and its refused sends' rows, so a
    // worker page's pagination sentinel shows at the head of Everything alone. The engine
    // keeps it across view switches: session-view.js, which knows whether
    // older messages remain, hands it over (a sentinel) and takes it back
    // (null) once none do.
    holdWorkerSentinel(sentinel) {
      if (this.workerSentinel && this.workerSentinel !== sentinel) this.workerSentinel.remove();
      this.workerSentinel = sentinel;
      if (!sentinel) return;
      if (this.view === VIEW_EVERYTHING) this.container.prepend(sentinel);
      else sentinel.remove();
    },
    // reproject for the For-you view. A scroll only records the reader's
    // place. Every other reason rebuilds the list and holds the place, or
    // keeps the bottom when the reader is pinned. A prepend never pins.
    reprojectForYou(reason, returning) {
      if (reason === 'scroll') {
        this.readingAnchor = this.captureForYouAnchor();
        return;
      }
      const pinned = reason === 'jump' || (reason !== 'prepend' && this.pinnedIntent);
      let anchor = null;
      if (!pinned) {
        // A hidden container's scroll position was reset by the browser, so a
        // resize holds the place the last scroll recorded.
        if (this.pendingAnchor) anchor = this.pendingAnchor;
        else if (reason === 'resize') anchor = this.readingAnchor;
        else anchor = this.captureForYouAnchor();
      }
      this.pendingAnchor = null;
      this.syncForYouChildren();
      // A fold verdict adds its control's box to the row's height, so the verdicts come before the pin reads the
      // list's scroll range. The list's observer decides them only after this script returns.
      Chat.decideUserTextFolds(this.container);
      if (pinned) this.writeScrollTop(this.container.scrollHeight);
      else if (anchor) {
        this.restoreReadingAnchor(anchor);
        if (returning) this.followNextTurn = false;
      }
      if (this.newSinceScrollArmed) this.applyNewSinceScroll();
    },
    // The list's children, in order: the pagination sentinel, the summary card
    // or the empty-state row, the shown rows, and the stream holder (hidden: the
    // streaming output sits in it, off the list). A worker session's For you
    // holds its one summary card and no empty-state row; the rows the rules show
    // there follow it (the refused sends' rows, for-you.js). A finished round's
    // last reply carries the round's button group in its bubble's time row, and
    // an open panel's slot follows the reply.
    syncForYouChildren() {
      const children = [];
      const worker = registered.forYouRules.isWorker();
      const sentinel = worker ? null : document.getElementById('load-more-sentinel');
      if (sentinel) children.push(sentinel);
      const shown = registered.forYouRules.items(this.forYouHead.concat(this.entries));
      // A worker's For you shows none of the counted rows — its replies and
      // errors live in Everything — and the view cannot page older history
      // (session-older.js refuses it). Its spec reads the whole loaded
      // transcript, so the count stays the server's exact one, no seek arms,
      // and the divider holds the top of the list: no shown row can anchor it.
      const newSince = this.computeNewSince(worker ? this.entries : shown);
      if (!worker) this.syncNewSinceSeek(newSince);
      const dividerAbove = worker ? null : this.newSinceDividerAnchor(newSince, shown);
      if (worker && newSince && (newSince.kind === 'divider' || newSince.kind === 'seek')) {
        children.push(this.newSinceDividerNode(newSince));
      }
      // The summary card's renderer answers null while no summary is showing;
      // a null child would throw inside setChildren's insertBefore.
      if (worker) {
        const card = registered.forYouRules.summaryCard();
        if (card) children.push(card);
      }
      else if (!shown.length) children.push(this.forYouEmptyNode());
      const roundEnds = registered.forYouRules.roundButtonRows(this.forYouHead.concat(this.entries));
      for (const entry of shown) {
        if (dividerAbove && entry === dividerAbove) children.push(this.newSinceDividerNode(newSince));
        children.push(this.forYouEntryNode(entry));
        const roundEnd = roundEnds.get(entry);
        if (!roundEnd) continue;
        this.attachRoundButtons(entry, roundEnd);
        const slot = this.forYouPanelSlots.get(String(roundEnd.id));
        if (slot) children.push(slot);
      }
      if (newSince && newSince.kind === 'icon') children.push(this.newSinceMarkNode());
      children.push(this.forYouHolderNode());
      setChildren(this.container, children);
      if (shown.length && !this.forYouFirstRowReported) {
        this.forYouFirstRowReported = true;
        if (this.onForYouFirstRow) this.onForYouFirstRow();
      }
    },
    // Hangs the round's button group on the reply bubble's time row. The
    // attach recomputes from the reply and the round-end event on every
    // projection. The group is rebuilt from the current rating and Explain state;
    // the page's group stays when its markup is the same.
    attachRoundButtons(entry, roundEnd) {
      if (!entry.node) return;
      const timeRow = entry.node.querySelector('.bubble-time-row');
      if (!timeRow) return;
      const group = Chat.buildRoundButtonGroup(this.sessionId, roundEnd);
      Chat.repaintRoundButtons(group);
      const stale = timeRow.querySelector('.round-buttons');
      if (stale && stale.dataset.roundId === group.dataset.roundId && stale.innerHTML === group.innerHTML) return;
      if (stale) stale.remove();
      timeRow.appendChild(group);
    },
    forYouEntryNode(entry) {
      if (!entry.ready) this.renderAtom(entry, true);
      return entry.node;
    },
    forYouEmptyNode() {
      if (!this.forYouEmpty) this.forYouEmpty = registered.forYouRules.buildEmptyLine();
      return this.forYouEmpty;
    },
    // The panel slot of one round: the block container after the round's last
    // reply that holds an open separator panel below the bubble, at the list's
    // full column width. The cache keeps the slot (panel included) while the
    // panel is open. A view switch wipes the container, and the projections
    // that follow find the slot again. Closing the panel drops the slot.
    forYouPanelSlot(replyNode, roundId) {
      const key = String(roundId);
      let slot = this.forYouPanelSlots.get(key);
      if (!slot) {
        slot = document.createElement('div');
        slot.className = 'for-you-panel-slot';
        slot.dataset.roundId = key;
        this.forYouPanelSlots.set(key, slot);
      }
      if (slot.previousElementSibling !== replyNode) {
        replyNode.parentNode.insertBefore(slot, replyNode.nextSibling);
      }
      return slot;
    },
    dropForYouPanelSlot(roundId) {
      const key = String(roundId);
      const slot = this.forYouPanelSlots.get(key);
      if (!slot) return;
      slot.remove();
      this.forYouPanelSlots.delete(key);
    },
    forYouHolderNode() {
      if (!this.forYouHolder) {
        this.forYouHolder = document.createElement('div');
        this.forYouHolder.className = 'hidden';
      }
      return this.forYouHolder;
    },
    // ---- "new since your last visit" marker ----------------------------------
    // chat/new-since.js owns the rule (what counts as new, the stored position,
    // the server's count). The engine owns placement: For you lists it inside
    // the flat children, Everything places it against the window's segments. A
    // session with no stored position computes a 'none' spec and draws nothing.
    computeNewSince(items) {
      if (!registered.newSince || this.newSinceSeq == null) return null;
      return registered.newSince.specOrReport(items, {
        lastSeenSeq: this.newSinceSeq,
        seenCount: this.newSinceCount,
        hasMoreOlder: this.hasMoreOlder,
        openEnd: this.newSinceOpenEnd,
      }, this.sessionId);
    },
    // The item the divider sits above: a covered divider's anchor, or — while
    // older pages load — the top of the loaded rows, so the count shows at once.
    newSinceDividerAnchor(ns, items) {
      if (!ns) return null;
      if (ns.kind === 'divider') return ns.anchor;
      if (ns.kind === 'seek') return items[0] || null;
      return null;
    },
    // The item list the view's spec reads: For you shows the head rows and the
    // rules' pick of the store, Everything the store alone. The seek's covered
    // check rebuilds it, so a landed page counts the rows it brought.
    newSinceItems() {
      return this.view === VIEW_FOR_YOU
        ? registered.forYouRules.items(this.forYouHead.concat(this.entries))
        : this.entries;
    },
    // The server's count says new rows sit below the loaded window: the page's
    // older-page seek lands pages until the spec's coverage holds or the
    // history ends. The seek is sidebar/session-older.js's (registered.olderSeek);
    // a draft link's seek owns the slot while it runs, and this one re-arms on
    // the next projection after it clears. Each request asks for the gap the
    // count still hides, so a deep open lands in a request or two.
    syncNewSinceSeek(ns) {
      if (!ns || ns.kind !== 'seek' || !registered.olderSeek || registered.olderSeek.pending()) return;
      registered.olderSeek.seek(this.container, () => {
        const cur = this.computeNewSince(this.newSinceItems());
        return !cur || cur.kind !== 'seek';
      }, () => this.reproject('new-since'), (cursor) => this.newSinceSeekLimit(cursor));
    },
    // The page size the older-page seek asks for at `cursor`. A manager's cursor
    // and stored position share the event index space, so the ask is the gap
    // between them (session-older.js clamps it to one page). A worker's cursor
    // counts transcript messages while the position counts transcript events,
    // so the gap cannot be measured — the ask is the whole transcript, whose
    // message count the open's event_count bounds.
    newSinceSeekLimit(cursor) {
      if (registered.forYouRules && typeof registered.forYouRules.isWorker === 'function'
          && registered.forYouRules.isWorker()) {
        return this.newSinceOpenEnd || Number.MAX_SAFE_INTEGER;
      }
      return cursor - this.newSinceSeq;
    },
    // The divider node, rebuilt only when its count changes.
    newSinceDividerNode(ns) {
      const key = String(ns.count);
      if (!this.newSinceDivider || this.newSinceSpecKey !== key) {
        if (this.newSinceDivider) this.newSinceDivider.remove();
        this.newSinceDivider = registered.newSince.buildDividerNode(ns);
        this.newSinceSpecKey = key;
      }
      return this.newSinceDivider;
    },
    newSinceMarkNode() {
      if (!this.newSinceMark) this.newSinceMark = registered.newSince.buildMarkNode();
      return this.newSinceMark;
    },
    // Everything's marker pass, run at the end of every Everything projection.
    // The anchor entry's segment decides the place: inside an open turn or a
    // flat segment the marker sits on the message itself; a folded turn shows
    // its one row, so the marker rides above it. A segment the window evicted
    // still leaves the marker at the window's edge on the anchor's side, so a
    // reader scrolling through history meets it where the new content begins.
    syncNewSinceEverything() {
      const ns = this.computeNewSince(this.entries);
      this.syncNewSinceSeek(ns);
      if (!ns || ns.kind === 'none') {
        if (this.newSinceDivider) this.newSinceDivider.remove();
        if (this.newSinceMark) this.newSinceMark.remove();
        return;
      }
      if (ns.kind === 'icon') {
        if (this.newSinceDivider) this.newSinceDivider.remove();
        this.placeNewSinceMark();
        return;
      }
      if (this.newSinceMark) this.newSinceMark.remove();
      this.placeNewSinceDivider(ns);
    },
    placeNewSinceDivider(ns) {
      const node = this.newSinceDividerNode(ns);
      let before = null;
      if (this.window && ns.kind === 'seek') {
        // Older pages are still loading: the count waits at the top of the loaded rows.
        before = this.domBySeg.get(this.segments[this.window.start]) || null;
      } else if (this.window) {
        const hit = this.newSinceWindowAnchor();
        if (hit) {
          const seg = this.segments[hit.segIndex];
          const segEl = this.domBySeg.get(seg);
          if (segEl) {
            before = seg.kind === 'turn' && !this.effectiveOpen(seg)
              ? segEl
              : (this.visibleAnchorNode(hit.entry, segEl) || segEl);
          }
        } else {
          // No new row inside the window: the marker waits at the edge on the
          // side the new content lies — above the window when the first new
          // row is older than it, below when newer.
          const anchorIndex = this.segments.findIndex((seg) => seg.entries.includes(ns.anchor));
          before = anchorIndex >= 0 && anchorIndex < this.window.start
            ? (this.domBySeg.get(this.segments[this.window.start]) || null)
            : this.bottomSpacer;
        }
      }
      if (!before || !before.parentNode) {
        node.remove();
        return;
      }
      before.parentNode.insertBefore(node, before);
    },
    // The earliest counted row the window actually shows: the spec's anchor can
    // sit above the window when the new content outgrows it, and the marker
    // belongs on the first row the reader can reach, not on an evicted one. Only
    // rows the open counted qualify: a reply that arrived during the visit never
    // takes the marker from its open place.
    newSinceWindowAnchor() {
      for (let i = this.window.start; i <= this.window.end; i++) {
        const seg = this.segments[i];
        const hit = seg.entries.find((entry) => registered.newSince.isOpenNewRow(
            entry.msg, this.newSinceSeq, this.newSinceOpenEnd));
        if (hit) return {entry: hit, segIndex: i};
      }
      return null;
    },
    // The node the marker inserts before when the anchor message is on the
    // page inside its segment: the message's own node, or — when a collapsed
    // "N steps" band hides it — the band's bar, the band's visible edge.
    // Anything else answers null and the caller places the marker on the
    // segment's row instead. The walks are manual so a harness without
    // Element.closest still places the marker.
    visibleAnchorNode(entry, segEl) {
      const node = entry.node;
      if (!node || !node.parentNode) return null;
      let inside = false;
      let fold = null;
      for (let n = node.parentNode; n; n = n.parentNode) {
        if (n === segEl) { inside = true; break; }
        if (n === this.container) break;
        if (!fold && n.classList && n.classList.contains('turn-fold-content')) fold = n;
      }
      if (!inside) return null;
      if (fold && fold.classList.contains('hidden')) {
        const bar = fold.previousElementSibling;
        return bar && bar.classList && bar.classList.contains('turn-fold-bar') ? bar : null;
      }
      return node;
    },
    // The nothing-new sign ends the list. It shows only while the window
    // reaches the last segment: deeper in history the list's end is not on the
    // page, and a mark parked at the window's edge would lie about where it sits.
    placeNewSinceMark() {
      const node = this.newSinceMarkNode();
      const lastSeg = this.segments[this.segments.length - 1];
      const atEnd = this.window && lastSeg && this.window.end === this.segments.length - 1
        && this.domBySeg.get(lastSeg);
      if (!atEnd || !this.bottomSpacer || !this.bottomSpacer.parentNode) {
        node.remove();
        return;
      }
      this.bottomSpacer.parentNode.insertBefore(node, this.bottomSpacer);
    },
    // An older page landed: the window reached further back, so the marker's
    // coverage may settle. session-older.js calls this before prependMessages.
    setHasMoreOlder(hasMore) {
      this.hasMoreOlder = hasMore === true;
      if (registered.newSince) registered.newSince.noteHasMore(this.sessionId, this.hasMoreOlder);
    },
    // The event index of the newest message the engine holds: the seen_seq the
    // read POST reports. Messages only — an event that rendered no row has no
    // index the page could have shown.
    maxEventIndex() {
      let max = null;
      for (const entry of this.entries) {
        const index = entry.msg.event_index;
        if (index != null && (max === null || index > max)) max = index;
      }
      return max;
    },
    // Whether a node carries a layout box. A display:none row (a collapsed
    // N-steps band's messages, the hidden stream holder) has none: its rect
    // reads (0, 0). A rect scan would therefore take it for a node pinned to
    // the viewport's top edge, and anchor an offset that tracks the
    // container's top instead of the content. Only a laid-out node holds a
    // reading position.
    hasLayoutBox(el) {
      for (let n = el; n; n = n.parentElement) {
        if (n.classList && n.classList.contains('hidden')) return false;
        if (n.hasAttribute && n.hasAttribute('hidden')) return false;
      }
      return true;
    },
    // The reader's place in the For-you list: the message straddling the top
    // edge, or the first message when the list starts below the edge.
    captureForYouAnchor() {
      const cTop = this.container.getBoundingClientRect().top;
      const nodes = [...this.container.querySelectorAll('[data-message-id]')]
        .filter((node) => this.hasLayoutBox(node));
      let pick = nodes[0] || null;
      for (const node of nodes) {
        if (node.getBoundingClientRect().top <= cTop + 1) pick = node;
        else break;
      }
      if (!pick) return null;
      return {
        kind: 'message',
        id: pick.dataset.messageId,
        offset: pick.getBoundingClientRect().top - cTop,
      };
    },
    // ---- reading position -----------------------------------------------------
    // The reader's place is one content node's identity plus its offset from
    // the container's visible top. Message nodes are the precise anchor. A
    // turn wrap is the fallback when the top edge sits on a fold row or a
    // placeholder (identities survive re-materialization through their
    // data attributes). All measurements are live-rect deltas, so container
    // margins and the pagination sentinel cancel out of every correction.
    anchorSelector(target) {
      const value = target.kind === 'message' ? target.id : target.key;
      const attr = target.kind === 'message' ? 'data-message-id' : 'data-turn-key';
      return '[' + attr + '="' + CSS.escape(String(value)) + '"]';
    },
    segmentIndexOfAnchor(target) {
      if (!target) return -1;
      if (target.kind === 'message') {
        return this.segments.findIndex((seg) => seg.entries.some(
          (entry) => String(entry.msg.id) === String(target.id)));
      }
      return this.segments.findIndex((seg) => seg.kind === 'turn' && seg.key === target.key);
    },
    captureReadingAnchor() {
      if (this.view === VIEW_FOR_YOU) return this.captureForYouAnchor();
      if (!this.segments.length) return null;
      const cTop = this.container.getBoundingClientRect().top;
      // The top-edge segment is read off the real boxes, in segment order.
      // The height model carries estimates for never-materialized turns, so
      // the model segment at scrollTop can sit screens away from the content
      // the reader actually sees at the top edge.
      const rendered = [];
      this.segments.forEach((seg) => {
        const el = this.domBySeg.get(seg);
        if (el) rendered.push({seg, el});
      });
      if (!rendered.length) return null;
      let pick = rendered[0];
      for (const cand of rendered) {
        if (cand.el.getBoundingClientRect().top - cTop <= 1) pick = cand;
        else break;
      }
      const seg = pick.seg;
      const segEl = pick.el;
      const segTop = segEl.getBoundingClientRect().top;
      const anchorOf = (el) => ({
        kind: 'message',
        id: el.dataset.messageId,
        offset: el.getBoundingClientRect().top - cTop,
      });
      const turnAnchor = () => (segEl.dataset.turnKey != null
        ? {kind: 'turn', key: segEl.dataset.turnKey, offset: segTop - cTop}
        : null);
      const nodes = [...segEl.querySelectorAll('[data-message-id]')]
        .filter((node) => this.hasLayoutBox(node));
      if (segTop > cTop + 1) {
        // The top edge sits in the spacer or margin above this segment's real
        // box: anchor its first message, wherever it lands below the edge.
        const first = nodes[0];
        if (first) return anchorOf(first);
        return turnAnchor();
      }
      if (seg.kind === 'turn' && segEl.dataset.turnKey != null && !nodes.length) {
        // A fold row or placeholder fills the segment: the wrap identity is
        // the only stable anchor.
        return turnAnchor();
      }
      let straddling = null;
      for (const node of nodes) {
        if (node.getBoundingClientRect().top <= cTop + 1) straddling = node;
        else break;
      }
      if (straddling) return anchorOf(straddling);
      const first = nodes[0];
      if (first) return anchorOf(first);
      return segEl.dataset.turnKey != null
        ? {kind: 'turn', key: segEl.dataset.turnKey, offset: segTop - cTop}
        : null;
    },
    restoreReadingAnchor(target) {
      const el = this.container.querySelector(this.anchorSelector(target));
      const top = el ? el.getBoundingClientRect().top : this.foldRowTopForAnchor(target);
      if (top == null) return false;
      return this.writeRestoreDelta(target, top);
    },
    // Viewport-relative top of the fold row standing in for a hidden message.
    // A manual collapse replaced the message's turn body with the row, so the
    // row is the position that carries the reader's place. That position lasts
    // until the turn reopens and the message returns to it. Null when
    // no row stands in (placeholder period, segment out of the window) — the
    // restore keeps waiting instead.
    foldRowTopForAnchor(target) {
      if (target.kind !== 'message') return null;
      const segIndex = this.segmentIndexOfAnchor(target);
      if (segIndex < 0) return null;
      const segEl = this.domBySeg.get(this.segments[segIndex]);
      if (!segEl || segEl.classList.contains('turn-placeholder')
          || segEl.dataset.turnKey == null) return null;
      return segEl.getBoundingClientRect().top;
    },
    // One restore write: move the positioned element back to the anchor's
    // viewport offset. Record the browser's clamp whenever the scroll range
    // cannot deliver that offset (a fold collapsed the document the offset
    // was measured against). The record is evidence, not state.
    writeRestoreDelta(target, top) {
      const delta = top - this.container.getBoundingClientRect().top - target.offset;
      if (delta) {
        const requested = this.container.scrollTop + delta;
        this.writeScrollTop(requested);
        const limited = this.container.scrollTop;
        if (Math.abs(limited - requested) > 0.5) {
          this.lastRestoreClamp = {
            kind: target.kind,
            id: target.id || null,
            key: target.key || null,
            offset: target.offset,
            requestedScrollTop: requested,
            limitedScrollTop: limited,
          };
        }
      }
      // Every restore checks, delta or not: a restore that leaves the view
      // at the bottom earns the follow-the-next-turn record.
      const el = this.container;
      if (el.scrollHeight - el.scrollTop - el.clientHeight <= 1) this.followNextTurn = true;
      return true;
    },
    // True when the anchored node is merely out of the DOM for now. Its
    // segment is projected as a placeholder (or not yet projected) and will
    // carry the node again. False when the update removed the content. A
    // folded segment is neither: its fold row carries the reader's place and
    // the restore positions it directly, so this wait is not involved.
    anchorAwaitingRematerialization(target) {
      const segIndex = this.segmentIndexOfAnchor(target);
      if (segIndex < 0) return false;
      const el = this.domBySeg.get(this.segments[segIndex]);
      return !el || el.classList.contains('turn-placeholder');
    },
    jumpToBottom() {
      this.pinnedIntent = true;
      this.followNextTurn = false;
      this.pendingAnchor = null;
      // Project as a pinned frame: the pinned range brings the trailing
      // segments into the DOM. The pin branch then snaps the scroll position
      // to the bottom through writeScrollTop, whose echo stays an echo.
      this.reproject('jump');
    },
    // A card the reader just expanded: it keeps its place, or moves up until it shows whole or its top edge reaches
    // the list's top, so the pin's follow never pushes the pressed control off screen.
    showExpanded(el) {
      this.pinnedIntent = false;
      this.followNextTurn = false;
      this.pendingAnchor = null;
      const list = this.container.getBoundingClientRect();
      const box = el.getBoundingClientRect();
      const by = Math.min(Math.max(0, box.bottom - list.bottom), box.top - list.top);
      if (by !== 0) this.writeScrollTop(this.container.scrollTop + by);
      this.readingAnchor = this.captureReadingAnchor();
      const below = this.container.scrollHeight - this.container.scrollTop - this.container.clientHeight;
      if (below > 1 && typeof showScrollToBottom === 'function') showScrollToBottom();
    },
    // A reader's jump to one loaded message: the message's bottom edge lands on the viewport's bottom edge, so a
    // card's send button is in view. The jump unpins and records no follow, so a later append leaves the reader where
    // the jump put them. Returns the message's node, or null when a fold row stands in for it.
    revealMessage(messageId) {
      const target = {kind: 'message', id: String(messageId), offset: 0};
      this.pinnedIntent = false;
      this.followNextTurn = false;
      this.pendingAnchor = target;
      this.readingAnchor = target;
      this.reproject('reveal');
      // The reproject leaves a folded turn and an unrendered segment as they are. A folded turn opens through the
      // reader's fold-open path (setOverride), and an unrendered segment renders its entries now, as an anchor mount
      // does. The For you view shows the rows its rules pick, so a loaded card can have no row there: it returns null.
      if (this.view === VIEW_EVERYTHING && !this.container.querySelector(this.anchorSelector(target))) {
        const index = this.segmentIndexOfAnchor(target);
        const seg = index >= 0 ? this.segments[index] : null;
        if (seg && seg.kind === 'turn' && !this.effectiveOpen(seg)) this.setOverride(seg.key, true);
        else if (seg) this.renderAnchorSegmentSync(target);
      }
      const el = this.container.querySelector(this.anchorSelector(target));
      if (!el) return null;
      target.offset = this.container.clientHeight - el.getBoundingClientRect().height;
      this.restoreReadingAnchor(target);
      this.followNextTurn = false;
      return el;
    },
    // ---- ingest: pagination ---------------------------------------------------
    // Incremental per-page derivation: the new page plus, when its trailing
    // span does not close, as many leading settled segments as that span
    // swallows. Everything further down the store is never touched — settled
    // turn wrappers are not re-derived, and the return value is the pixel
    // shift the existing content moved down by.
    prependMessages(messages) {
      messages = messages.filter((msg) => !Chat.isModelSwitchNotice(msg));
      const pageRecords = new Set();
      const headByKey = new Map();
      for (const entry of this.forYouHead) {
        const key = this.messageKey(entry.msg);
        if (key !== null) headByKey.set(key, entry);
      }
      const movedHead = new Set();
      const fresh = [];
      for (const msg of messages) {
        const key = this.messageKey(msg);
        if (key === null) {
          fresh.push(this.makeEntry(msg));
          continue;
        }
        if (pageRecords.has(key)) continue;
        pageRecords.add(key);
        // A For-you row the page now carries moves into the store with its node, so it shows once.
        const head = headByKey.get(key);
        if (head) {
          movedHead.add(head);
          fresh.push(head);
          continue;
        }
        if (this.messageRecords.has(key)) continue;
        fresh.push(this.makeEntry(msg));
      }
      if (movedHead.size) this.forYouHead = this.forYouHead.filter((entry) => !movedHead.has(entry));
      if (!fresh.length) return 0;
      // The older page sits in front of every stored message.
      this.entries.unshift(...fresh);

      // The reading anchor must be captured before the store moves: after the
      // prepend, the model offsets no longer describe the live DOM the reader
      // is looking at. A message-kind sticky anchor wins over a weaker
      // turn-kind one still pending from an earlier page.
      const captured = this.captureReadingAnchor();
      this.pendingAnchor = captured && captured.kind === 'message'
        ? captured
        : (this.pendingAnchor && this.pendingAnchor.kind === 'message' ? this.pendingAnchor : captured);
      // Pagination never flips the follow pin by itself. A pinned reader is at
      // the bottom and stays there while older content lands above (the
      // mount-time fill). A reader inside history already unpinned
      // themselves with their wheel.

      this.ensureOffsets();
      const scrollTopBefore = this.container.scrollTop;

      const firstPage = this.deriveSegments(fresh);
      // Insert the page's settled prefix first. The page tail must then be
      // merged with the existing leading segment after that prefix. Using
      // index 0 here would merge it back into the page's newest turn, and
      // lose the tail when an archived page contains both complete and
      // partial spans.
      this.segments.splice(0, 0, ...firstPage.segments);
      let boundaryIndex = firstPage.segments.length;
      let region = firstPage.tailSpan.slice();
      while (region.length) {
        if (boundaryIndex >= this.segments.length) {
          this.segments.splice(boundaryIndex, 0, {
            kind: 'flat', entries: region.slice(), pending: true,
          });
          break;
        }
        const settled = this.segments[boundaryIndex];
        const boundary = this.deriveSegments(region.concat(settled.entries));
        this.segments.splice(boundaryIndex, 1, ...boundary.segments);
        this.stats.rederivesOfSettledTurns++;
        if (!boundary.tailSpan.length) break;
        region = boundary.tailSpan.slice();
        boundaryIndex += boundary.segments.length;
      }
      this.domBySeg.forEach((el, seg) => {
        if (!this.segments.includes(seg)) {
          el.remove();
          this.domBySeg.delete(seg);
        }
      });
      this.offsetsDirty = true;
      this.scheduleIdle();
      this.ensureOffsets();

      this.reproject('prepend');
      return this.container.scrollTop - scrollTopBefore;
    },
    // ---- ingest: live stream --------------------------------------------------
    appendMessage(msg, forceScroll) {
      if (Chat.isModelSwitchNotice(msg)) return;
      // A replayed frame of a message the engine already holds (the copy's first screen, then the socket's catch-up)
      // is dropped, so the message renders once.
      if (msg.id != null && msg.id !== '' && this.entries.some((entry) => entry.msg.id === msg.id)) return;
      if (msg.id == null || msg.id === '') {
        msg = Object.assign({}, msg, {
          id: 'client:' + String(this.sessionId) + ':' + (++this.liveMessageSequence),
        });
      }
      const wasPinned = this.shouldFollow();
      const entry = this.makeEntry(msg);
      this.renderAtom(entry, true);
      this.entries.push(entry);

      const tail = this.segments[this.segments.length - 1];
      if (!tail || !(tail.kind === 'flat' && tail.pending)) {
        this.segments.push({kind: 'flat', entries: [], pending: true});
      }
      const pending = this.segments[this.segments.length - 1];
      pending.entries.push(entry);
      if (receivedIndexOf(msg) !== null) placeTailInPlace(pending.entries);
      pending.cachedSig = null;

      let closed = null;
      if (isStable(msg) && msg.role === SEPARATOR_ROLE) {
        const result = this.closeSpan(pending.entries);
        closed = result.segment;
        this.segments[this.segments.length - 1] = closed;
        const stale = this.domBySeg.get(pending);
        if (stale) {
          stale.remove();
          this.domBySeg.delete(pending);
        }
        // Inputs the closed round queued for a later one stay visible at the
        // bottom: they open the next pending flat tail until the handling
        // round's separator arrives.
        if (result.carried.length) {
          this.segments.push({kind: 'flat', entries: placeMessageEntries(result.carried.slice()), pending: true});
        }
        this.stats.derivations++;
      }
      this.offsetsDirty = true;
      this.reproject('append');
      if (forceScroll || wasPinned) {
        // A follow-append re-arms the pin intent. It never clears it here —
        // only a genuine user scroll may do that (handleScroll).
        this.jumpToBottom();
      } else if (this.container.clientHeight > 0 && typeof showScrollToBottom === 'function') {
        // A non-follow append invites the reader down only when the reader can
        // see the list. A hidden container (the Status view, a covered tab)
        // holds no viewport to jump from, and the return applies the pin state.
        showScrollToBottom();
      }
      this.scheduleIdle();
      return closed;
    },
    // Derives every segment from the entries, as a page load does. The DOM of each segment the derivation replaced
    // is removed; the window projects the new segments on its next pass.
    rederiveSegments() {
      const derived = this.deriveSegments(this.entries);
      this.segments = derived.segments;
      if (derived.tailSpan.length) {
        this.segments.push({kind: 'flat', entries: derived.tailSpan.slice(), pending: true});
      }
      this.domBySeg.forEach((el, seg) => {
        if (!this.segments.includes(seg)) {
          el.remove();
          this.domBySeg.delete(seg);
        }
      });
      this.offsetsDirty = true;
    },
    // ---- ingest: a committed message again -------------------------------------
    // A message_update frame names a committed message by id, as the store's
    // projection does. The last entry with that id takes the new message where
    // it stands. Its segment is invalidated, so the projection rebuilds that
    // segment's DOM and the message stays under its turn.
    replaceMessage(msg) {
      const entry = this.entries.findLast((candidate) => candidate.msg.id === msg.id);
      // A receipt for a message the list does not hold has no place to move. The live feed keeps the events after it.
      if (!entry) {
        console.error('message_update names no message in this list: ' + msg.id);
        return;
      }
      const seg = this.segments.find((candidate) => candidate.entries.includes(entry));
      const receiptChanged = receivedIndexOf(entry.msg) !== receivedIndexOf(msg);
      // A receipt moves the message inside the pending tail. Past a closed turn's separator it moves the message into
      // a later turn, so every segment derives again, as the page load derives it.
      const closedMove = receiptChanged && !(seg.kind === 'flat' && seg.pending);
      this.rekeyMessage(entry.msg, msg);
      entry.msg = msg;
      if (receiptChanged && !closedMove) placeTailInPlace(seg.entries);
      // An entry the pre-render queue has not reached yet has no node to carry the reader's open blocks from.
      const previous = entry.node;
      this.renderAtom(entry, true);
      if (previous) Chat.carryOpenBlocks(previous, entry.node);
      if (closedMove) {
        // The turns the receipt moved change their members, so their measured heights are stale.
        this.measuredFolded.clear();
        this.measuredOpen.clear();
        this.rederiveSegments();
      } else {
        seg.cachedSig = null;
        if (seg.kind === 'turn') {
          this.measuredFolded.delete(seg.key);
          this.measuredOpen.delete(seg.key + '|open-c');
          this.measuredOpen.delete(seg.key + '|open-x');
        } else {
          this.measuredFlat.delete(seg);
        }
      }
      this.offsetsDirty = true;
      // For you lists no tool rows, so its projection has nothing to redraw. A switch back to Everything
      // projects the replaced entry.
      if (this.view === VIEW_EVERYTHING) this.reproject('replace');
    },
    // Older For-you rows have cached nodes but no segment to invalidate.
    replaceForYouHeadMessage(msg) {
      const entry = this.forYouHead.findLast((candidate) => candidate.msg.id === msg.id);
      if (!entry) return false;
      entry.msg = msg;
      this.renderAtom(entry, true);
      this.reproject('replace');
      return true;
    },
    // ---- ingest: a message the page load draws after its turn -----------------
    // A message_move frame names a user message by id. The attached run that
    // the message arrived in ended without a delivery row for it, so the page
    // load draws it after that turn. The last entry with that id moves to the
    // end of the list, and every segment derives again, as the page load
    // derives them. For you orders its rows by the same list, so it projects
    // again in both views.
    moveMessage(id) {
      const index = this.entries.findLastIndex((candidate) => candidate.msg.id === id);
      if (index === -1) {
        console.error('message_move names no message in this list: ' + id);
        return;
      }
      const [entry] = this.entries.splice(index, 1);
      this.entries.push(entry);
      // The turns whose members the move changes have stale measured heights.
      this.measuredFolded.clear();
      this.measuredOpen.clear();
      this.rederiveSegments();
      this.reproject('replace');
    },
    // The delivery status the send path sets on the message with this request id. The entry's node is cached and
    // a view switch re-attaches it, so the status goes into the node's marker too. A node For you kept off the page
    // would otherwise keep the text it was first rendered with. An entry not rendered yet takes the status at render.
    setDeliveryStatus(requestId, status) {
      const entry = this.entries.find((candidate) => candidate.msg.request_id === requestId);
      if (!entry) return;
      entry.msg.delivery_status = status;
      const marker = entry.node ? entry.node.querySelector('[id="message-delivery-' + requestId + '"]') : null;
      if (marker) marker.textContent = status;
    },
    // ---- user-driven state -----------------------------------------------------
    // Manual fold-open jumps the pre-render queue: this single turn renders
    // synchronously, then the projection replaces it in place.
    setOverride(key, open) {
      const index = this.segments.findIndex((seg) => seg.kind === 'turn' && seg.key === key);
      if (index === -1) throw new Error('setOverride for unknown turn ' + key);
      this.state(key).override = open ? 'open' : 'folded';
      const seg = this.segments[index];
      seg.cachedSig = null;
      if (open) {
        seg.entries.forEach((entry) => {
          if (!entry.ready) this.renderAtom(entry, true);
        });
      }
      this.measuredFolded.delete(seg.key);
      this.measuredOpen.delete(seg.key + '|open-c');
      this.measuredOpen.delete(seg.key + '|open-x');
      this.offsetsDirty = true;
      this.reproject('override');
      this.scheduleIdle();
    },
    toggleNSteps(btn) {
      const key = btn.dataset.turnFoldKey;
      if (!key) throw new Error('turn fold bar without a key');
      const content = btn.nextElementSibling;
      const expanded = Boolean(content && content.classList.contains('hidden'));
      this.state(key).nStepsExpanded = expanded;
      // Every bar of the turn shares its key and its state, so each bar takes the state.
      btn.closest('.turn-wrap').querySelectorAll('.turn-fold-bar')
          .forEach((bar) => Chat.setTurnFoldExpanded(bar, expanded));
      const seg = this.segments.find((s) => s.kind === 'turn' && s.key === key);
      if (seg) {
        seg.cachedSig = null;
        this.measuredOpen.delete(seg.key + '|open-c');
        this.measuredOpen.delete(seg.key + '|open-x');
        this.offsetsDirty = true;
        this.reproject('nsteps');
      }
    },
    notePanelToggle(kind, btn) {
      if (!this.alive || !btn.closest) return;
      const wrap = btn.closest('.turn-wrap');
      if (!wrap || !wrap.dataset.turnKey) return;
      const sep = btn.closest('.separator-line');
      const open = Boolean(
        sep && sep.nextElementSibling && sep.nextElementSibling.classList.contains(kind.panelClass));
      const openPanels = this.state(wrap.dataset.turnKey).openPanels;
      if (open) openPanels.add(kind.panelClass);
      else openPanels.delete(kind.panelClass);
    },
  });
  for (const d of Object.values(methods)) d.enumerable = false;
  Object.defineProperties(TurnEngine.prototype, methods);
  // ---------------------------------------------------------------------------
  // Separator panels: a package's panel that opens right after a turn's
  // separator line. A package registers its kind ({panelClass, toggleSelector,
  // toggle(btn, sessionId, eventIndex)}) when its script loads. It opens and
  // closes the panel through the tracked toggle it gets back. After the toggle
  // runs, the active engine records the panel's open state, and it reopens the
  // panel when the turn re-materializes.
  // ---------------------------------------------------------------------------
  function registerSeparatorPanel(kind) {
    if (!kind || !kind.panelClass || !kind.toggleSelector || typeof kind.toggle !== 'function') {
      throw new Error('Invalid separator panel registration');
    }
    if (separatorPanels.some((known) => known.panelClass === kind.panelClass)) {
      throw new Error('Duplicate separator panel: ' + kind.panelClass);
    }
    separatorPanels.push(kind);
    return function togglePanelTracked(btn, sessionId, eventIndex) {
      const result = kind.toggle.apply(this, arguments);
      const container = document.getElementById('messages');
      const engine = activeEngines().get(container);
      if (engine) engine.notePanelToggle(kind, btn);
      return result;
    };
  }
  Chat.registerSeparatorPanel = registerSeparatorPanel;

  // The For-you panel slot (TurnEngine.forYouPanelSlot): a package's panel
  // toggle reaches the active engine's slot cache through these two calls. No
  // mounted engine means no list to place a slot in, so the slot is null.
  Chat.forYouPanelSlot = function(replyNode, roundId) {
    const engine = activeEngines().get(document.getElementById('messages'));
    return engine ? engine.forYouPanelSlot(replyNode, roundId) : null;
  };
  Chat.dropForYouPanelSlot = function(roundId) {
    const engine = activeEngines().get(document.getElementById('messages'));
    if (engine) engine.dropForYouPanelSlot(roundId);
  };

  // The For-you rules (chat/for-you.js) register once when that script loads.
  // The projection reads them from here, so this file names no later file.
  function registerForYouRules(rules) {
    if (registered.forYouRules) throw new Error('For-you rules are already registered');
    registered.forYouRules = rules;
  }
  Chat.registerForYouRules = registerForYouRules;

  // The page's projection check (sidebar/session-view.js) registers once when
  // that script loads. The engine calls it with the container at the end of
  // every projection that ran, so the page learns each moment the list's height
  // can have changed. Such a moment is a mount, a view switch, a resize or a
  // landed page. A page that registers no check projects as before.
  function registerProjectionCheck(check) {
    if (registered.projectionCheck) throw new Error('A projection check is already registered');
    registered.projectionCheck = check;
  }
  Chat.registerProjectionCheck = registerProjectionCheck;

  // The "new since your last visit" marker's module (chat/new-since.js)
  // registers once when that script loads, the same hand-off as the For-you
  // rules: this file names no later file.
  function registerNewSince(module) {
    if (registered.newSince) throw new Error('New-since module is already registered');
    registered.newSince = module;
  }
  Chat.registerNewSince = registerNewSince;

  // The older-page seek (sidebar/session-older.js) registers once when that
  // script loads. The engine asks it to land pages while the marker's spec is
  // 'seek'; the module answers pending() while its own page load or a draft
  // link's seek owns the history, so the two never race.
  function registerOlderSeek(seek) {
    if (registered.olderSeek) throw new Error('Older-page seek is already registered');
    registered.olderSeek = seek;
  }
  Chat.registerOlderSeek = registerOlderSeek;

  // options.view picks the first projection (Everything when omitted, the page's
  // unchanged view). Pinned and readingAnchor place the reader as mount does.
  function mountIfAvailable(container, messages, sessionId, options = {}) {
    if (!supportsTurnEngine(container)) return null;
    const prev = activeEngines().get(container);
    if (prev) prev.dispose();
    const engine = new TurnEngine(container, sessionId, options.view || VIEW_EVERYTHING);
    activeEngines().set(container, engine);
    engine.mount(messages || [], options);
    return engine;
  }

  Chat.TurnEngine = {
    MAX_WINDOW_TURNS,
    mountIfAvailable,
    debug(container) {
      const engine = Chat.activeTurnEngineFor(container);
      if (!engine) return null;
      engine.ensureOffsets();
      return {
        view: engine.view,
        entries: engine.entries.length,
        segments: engine.segments.length,
        window: engine.window,
        totalHeight: engine.totalHeight,
        offsets: engine.offsets.slice(),
        heights: engine.segments.map((seg) => engine.heightOf(seg)),
        keys: engine.segments.map((seg) => (seg.kind === 'turn' ? seg.key : null)),
        pending: engine.segments.map((seg) => Boolean(seg.pending)),
        inDom: engine.domBySeg.size,
        stats: engine.stats,
        queueLength: engine.queueEntries().length,
        lastScrollAgeMs: performance.now() - engine.lastScrollTs,
        lastRestoreClamp: engine.lastRestoreClamp,
      };
    },
  };
})();
