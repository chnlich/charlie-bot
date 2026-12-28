(function() {
  const Chat = globalThis.Chat;
  const SEPARATOR_ROLE = Chat.SEPARATOR_ROLE;
  const {
    SCROLL_QUIET_MS, VIEW_FOR_YOU, WINDOW_MARGIN_SCREENS, MAX_WINDOW_TURNS, registered, activeEngines,
    TurnEngine
  } = Chat.turnEngineParts;
  // The gap the open's scroll-to-divider leaves above the marker: the list's
  // own top padding's worth, so the line does not touch the clip edge.
  const NEW_SINCE_TOP_MARGIN_PX = 12;
  // True when the node sits under the container, directly or through a holder that the container holds.
  function isUnder(node, container) {
    for (let n = node; n; n = n.parentNode) {
      if (n === container) return true;
    }
    return false;
  }
  const methods = Object.getOwnPropertyDescriptors({
    measureSegment(seg, el) {
      // The measured height is the layout extent: the border box plus the
      // row's own margin-top. The margin reads as the gap between the row's
      // box and its predecessor's bottom edge. Every row and spacer has
      // margin-bottom 0, so the gap is the row's margin-top. A first child
      // carries no space-y-3 margin and has no predecessor to measure the gap
      // against, so it keeps the gap measured for the list.
      const rect = el.getBoundingClientRect();
      const prev = el.previousElementSibling;
      let marginTop = 0;
      if (prev) {
        const prevRect = prev.getBoundingClientRect();
        marginTop = rect.top - (prevRect.top + prevRect.height);
        this.measuredRowGap = marginTop;
      }
      const height = rect.height + marginTop;
      this.stats.measuredTurnCount++;
      if (el.classList.contains('turn-placeholder')) return height;
      // The measurement belongs to the materialization the node was built
      // for, not to the current open state. A manual collapse swaps an open
      // wrap for a folded row, and recording the outgoing open wrap's 400px
      // into the folded table would poison every folded-row height with it.
      const parts = (seg.cachedSig || '').split(':');
      if (seg.kind === 'flat') {
        this.measuredFlat.set(seg, height);
      } else if (parts[0] === 'folded') {
        this.measuredFolded.set(seg.key, height);
        this.noteFoldedMeasure(height);
      } else if (parts[0] === 'open') {
        const sig = parts[2] === 'true' ? 'open-x' : 'open-c';
        this.measuredOpen.set(seg.key + '|' + sig, height);
      } else if (el.dataset.turnOpen === 'false') {
        this.measuredFolded.set(seg.key, height);
        this.noteFoldedMeasure(height);
      } else {
        const sig = this.effectiveNStepsExpanded(seg) ? 'open-x' : 'open-c';
        this.measuredOpen.set(seg.key + '|' + sig, height);
      }
      return height;
    },
    // ---- pre-render queue ---------------------------------------------------
    queueEntries() {
      this.ensureOffsets();
      const out = [];
      this.segments.forEach((seg, segIndex) => {
        if (seg.kind === 'turn' && !this.effectiveOpen(seg)) return;
        seg.entries.forEach((entry) => {
          if (!entry.ready) out.push({entry, segIndex});
        });
      });
      if (out.length < 2) return out;
      const viewportCenter = this.container.scrollTop + this.container.clientHeight / 2;
      const distance = (item) => {
        const seg = this.segments[item.segIndex];
        const segmentCenter = this.offsets[item.segIndex] + this.heightOf(seg) / 2;
        return Math.abs(segmentCenter - viewportCenter);
      };
      return out.sort((a, b) => distance(a) - distance(b));
    },
    scrollRecentlyActive() {
      return performance.now() - this.lastScrollTs < SCROLL_QUIET_MS;
    },
    scheduleIdle() {
      // The For-you list builds only the nodes it shows, so there is nothing
      // to pre-render. A switch back to Everything schedules the queue again.
      if (!this.alive || this.idleScheduled || this.quietTimer || this.view === VIEW_FOR_YOU) return;
      this.idleScheduled = true;
      const arm = () => {
        this.idleHandle = null;
        this.cancelIdle = null;
        this.idleScheduled = false;
        this.runSlice();
      };
      // No forcing timeout: the queue only runs while the browser is idle.
      if (typeof requestIdleCallback === 'function') {
        const handle = requestIdleCallback(arm);
        this.idleHandle = handle;
        if (typeof cancelIdleCallback === 'function') {
          this.cancelIdle = () => cancelIdleCallback(handle);
        }
      } else {
        const handle = setTimeout(arm, 0);
        this.idleHandle = handle;
        this.cancelIdle = () => clearTimeout(handle);
      }
    },
    runSlice() {
      if (!this.alive || this.view === VIEW_FOR_YOU) return;
      if (this.scrollRecentlyActive()) {
        this.stats.slicesDeferredForScroll++;
        if (!this.quietTimer) {
          this.quietTimer = setTimeout(() => {
            this.quietTimer = null;
            this.runSlice();
          }, SCROLL_QUIET_MS);
        }
        return;
      }
      const queue = this.queueEntries();
      if (!queue.length) return;
      this.renderAtom(queue[0].entry, false);
      if (this.window
          && queue[0].segIndex >= this.window.start
          && queue[0].segIndex <= this.window.end) {
        this.reproject('prerender-ready');
      }
      this.scheduleIdle();
    },
    // ---- window --------------------------------------------------------------
    computeTargetRange() {
      this.ensureOffsets();
      const count = this.segments.length;
      if (count === 0) return {start: 0, end: -1};
      const scrollTop = this.container.scrollTop;
      const viewport = this.container.clientHeight;
      const lowBound = Math.max(0, scrollTop - WINDOW_MARGIN_SCREENS * viewport);
      const highBound = scrollTop + viewport + WINDOW_MARGIN_SCREENS * viewport;

      let first = 0;
      while (first < count
          && this.offsets[first] + this.heightOf(this.segments[first]) < lowBound) first++;
      if (first >= count) first = count - 1;

      let end = first;
      while (end + 1 < count && this.offsets[end + 1] < highBound) end++;

      while (end - first + 1 > MAX_WINDOW_TURNS) {
        const lowSlack = lowBound - (this.offsets[first] + this.heightOf(this.segments[first]));
        const highSlack = this.offsets[end] + this.heightOf(this.segments[end]) - highBound;
        if (lowSlack > highSlack) first++;
        else end--;
      }
      return {start: first, end};
    },
    anchorFor(scrollTop) {
      this.ensureOffsets();
      for (let i = 0; i < this.segments.length; i++) {
        if (this.offsets[i] + this.heightOf(this.segments[i]) > scrollTop) return i;
      }
      return this.segments.length - 1;
    },
    // Bottom-pinned target window: the trailing segments covering the viewport
    // plus the margins, walked back through the height model.
    pinnedRange() {
      this.ensureOffsets();
      const count = this.segments.length;
      if (count === 0) return {start: 0, end: -1};
      const need = (WINDOW_MARGIN_SCREENS + 1) * this.container.clientHeight;
      let total = 0;
      let start = count - 1;
      while (start > 0 && total < need) {
        total += this.heightOf(this.segments[start]);
        start--;
      }
      while (count - start > MAX_WINDOW_TURNS) start++;
      return {start, end: count - 1};
    },
    isPinned() {
      // The height model counts every row's layout extent. The browser's real
      // scroll range therefore exceeds it only by the tail no segment owns: the
      // container's padding and the streaming fixture. Pinning to the model
      // would still leave that tail unreachable, so the pin reads geometry.
      const el = this.container;
      return el.scrollHeight - el.scrollTop - el.clientHeight < 150;
    },
    // The follow decision for incoming content: the reader's pin intent, or
    // the deferred follow the engine recorded when an anchor restore left
    // the view at the bottom. appendMessage and the stream paint read this
    // one method. Live geometry never feeds it.
    shouldFollow() {
      return this.pinnedIntent || this.followNextTurn;
    },
    // Window bookkeeping + DOM projection. One reproject covers everything:
    // scroll migrations, ingest reshapes, estimate refinements and policy
    // changes. Reads batched first (viewport + anchor offsets), mutations
    // second, one measurement batch after the swap, scroll correction last.
    reproject(reason) {
      if (!this.alive) return;
      // Zero-height invariant: a hidden container cannot size a window, so
      // for every reason there is no projection at all — no nodes, no spacer
      // writes, no scrollTop writes. The first non-zero 'resize' projects
      // from scratch instead of repairing a degenerate window.
      if (this.container.clientHeight === 0) {
        this.returnedFromHidden = true;
        return;
      }
      const returning = this.returnedFromHidden;
      this.returnedFromHidden = false;
      if (this.view === VIEW_FOR_YOU) {
        this.reprojectForYou(reason, returning);
        if (reason !== 'scroll') this.runProjectionCheck();
        return;
      }
      this.ensureOffsets();
      // A resize that finds the viewport away from the reading position has
      // lost its scroll state (the browser resets scrollTop across
      // display:none). Re-enter at the reading anchor's segment before
      // projecting, and make its exact viewport offset the restore target.
      // This runs before the fresh capture below, which would otherwise
      // anchor whatever sits at the reset scrollTop.
      if (reason === 'resize' && !this.pinnedIntent && this.readingAnchor
          && this.anchorFor(this.container.scrollTop)
              !== this.segmentIndexOfAnchor(this.readingAnchor)) {
        this.pendingAnchor = this.readingAnchor;
        const segIndex = this.segmentIndexOfAnchor(this.readingAnchor);
        const maxScroll = Math.max(0, this.container.scrollHeight - this.container.clientHeight);
        const seed = segIndex >= 0 ? Math.max(0, this.offsets[segIndex]) : 0;
        this.writeScrollTop(Math.min(seed, maxScroll));
      }
      // The reading position is re-read only when the reader themselves moved
      // (a scroll frame). Every other frame mutates the DOM around the
      // reader. Prerender materialization shifts content by the estimate
      // error, a reset re-derives the whole store, and a manual collapse
      // swaps an open wrap for a fold row. A capture here would bake the
      // mid-mutation viewport into the anchor, abandoning the message the
      // reader was actually holding. A collapse that re-captured would be
      // worse: it would re-anchor whatever row the previous collapse's clamp
      // left at the top edge. Repeated collapse-and-reopen then drifts the
      // place one turn per fold, and the reader's message ends screens away.
      // Those frames restore the existing anchor instead (the branch below).
      // The recovery path after a hidden container reads the same preserved
      // anchor. While the anchor's turn hides its message, its fold row
      // carries the place (restoreReadingAnchor), so the identity survives
      // the collapse.
      const freshAnchor = reason === 'scroll' ? this.captureReadingAnchor() : null;
      if (freshAnchor) this.readingAnchor = freshAnchor;
      // Hysteresis: while the viewport stays comfortably inside the current
      // window, a scroll frame is pure bookkeeping — no DOM work at all.
      if (reason === 'scroll' && this.window) {
        this.stats.scrollFramesConsidered++;
        const ws = this.window;
        const vh = this.container.clientHeight;
        const winTop = this.offsets[ws.start] || 0;
        const winBottom = ws.end >= ws.start
          ? this.offsets[ws.end] + this.heightOf(this.segments[ws.end])
          : winTop;
        const viewTop = this.container.scrollTop;
        if (viewTop >= winTop + 0.5 * vh && viewTop + vh <= winBottom - 0.5 * vh) {
          this.stats.scrollFramesSkipped++;
          return;
        }
      }
      // Every follow decision reads the user's intent, never live geometry.
      // Geometry still reports "pinned" inside the 150px band a reader paused
      // in, which is what let appends, stream growth and resizes yank a
      // reader back down. 'scroll' keeps geometry for its range choice only —
      // the user is mid-gesture, and their motion already set the intent.
      // Prepend never pins: pagination moves the reading position into
      // history by definition.
      const wasPinned = reason === 'prepend' ? false
        : reason === 'scroll' ? this.isPinned()
        : this.pinnedIntent;
      const snapToBottom = wasPinned && reason !== 'scroll';
      // At the pinned bottom the browser's scrollTop still sits outside the
      // height model by the tail no segment owns (container padding,
      // streaming fixture). The pinned range is derived from the model's
      // own offsets, which is stable by construction.
      const range = wasPinned ? this.pinnedRange() : this.computeTargetRange();
      // The restore target's segment stays projected even when the update
      // shrank the content above the reader (a manual collapse). Without it
      // the anchor node cannot come back, and the position is lost until the
      // reader scrolls blind through collapsed rows.
      const restoreTarget = snapToBottom
        ? null
        : (this.pendingAnchor || (reason === 'prepend' ? null : this.readingAnchor));
      if (restoreTarget) {
        const anchorSeg = this.segmentIndexOfAnchor(restoreTarget);
        if (anchorSeg >= 0 && (anchorSeg < range.start || anchorSeg > range.end)) {
          range.start = Math.min(range.start, anchorSeg);
          range.end = Math.max(range.end, anchorSeg);
          while (range.end - range.start + 1 > MAX_WINDOW_TURNS) {
            if (anchorSeg - range.start > range.end - anchorSeg) range.start++;
            else range.end--;
          }
        }
      }
      const scrollTop = this.container.scrollTop;

      // Classify the work first: evicted segments, changed segments replaced
      // in place (materialization sig moved — policy flip, placeholder
      // resolved, pending tail growth), brand-new window members.
      const evicted = [];
      this.domBySeg.forEach((el, seg) => {
        const index = this.segments.indexOf(seg);
        if (index < range.start || index > range.end) evicted.push(seg);
      });
      const replaced = [];
      const inserted = [];
      for (let i = range.start; i <= range.end; i++) {
        const seg = this.segments[i];
        const sig = this.materializationSig(seg);
        const current = this.domBySeg.get(seg);
        if (current && seg.cachedSig === sig) continue;
        if (current) replaced.push({seg, current, sig});
        else inserted.push({seg, sig, index: i});
      }

      // Phase 1 (reads): measure every outgoing node in one layout pass.
      evicted.forEach((seg) => this.measureSegment(seg, this.domBySeg.get(seg)));
      replaced.forEach(({seg, current}) => this.measureSegment(seg, current));

      // Phase 2 (writes): the whole mutation batch — removals, replacements,
      // insertions — with no reads in between.
      evicted.forEach((seg) => {
        this.domBySeg.get(seg).remove();
        this.domBySeg.delete(seg);
      });
      const freshNodes = [];
      replaced.forEach(({seg, current, sig}) => {
        const node = this.materialize(seg);
        current.replaceWith(node);
        this.domBySeg.set(seg, node);
        seg.cachedSig = sig;
        freshNodes.push({seg, node});
      });
      inserted.forEach(({seg, sig, index}) => {
        const node = this.materialize(seg);
        const next = this.nextInWindow(index + 1, range.end);
        this.container.insertBefore(node, next || this.bottomSpacer);
        this.domBySeg.set(seg, node);
        seg.cachedSig = sig;
        freshNodes.push({seg, node});
      });

      // The fold verdicts of the nodes just written come before any measure or scroll read: a verdict adds its
      // control's box to the node's height, and the list's observer decides it only after the calling script returns.
      Chat.decideUserTextFolds(this.container);
      // Phase 3 (reads): measure the fresh nodes in one more layout pass.
      freshNodes.forEach(({seg, node}) => this.measureSegment(seg, node));

      if (evicted.length || replaced.length || inserted.length) {
        this.stats.windowMigrations++;
        if (reason === 'scroll') this.stats.scrollFramesMigrated++;
        this.offsetsDirty = true;
      }
      this.window = range;

      // 3. Heights moved: refresh offsets and rewrite both spacers.
      this.offsetsDirty = true;
      this.ensureOffsets();
      this.topSpacer.style.height = Math.round(range.start < this.offsets.length ? this.offsets[range.start] : 0) + 'px';
      const covered = range.end >= range.start
        ? this.totalHeight - (this.offsets[range.end] + this.heightOf(this.segments[range.end]))
        : this.totalHeight;
      this.bottomSpacer.style.height = Math.round(Math.max(0, covered)) + 'px';

      // 4. Scroll correction: anchor keeps its visual position, or stay pinned.
      // User scroll and quiet-phase pre-rendering are new engine reasons. They
      // must not turn a near-bottom viewport back into a pinned one. The
      // positional snap remains for the legacy-equivalent reasons.
      if (snapToBottom) {
        this.writeScrollTop(this.container.scrollHeight);
        this.pendingAnchor = null;
      } else if (reason !== 'scroll') {
        // Reading-position correction: put the anchored node back at the
        // viewport offset it held before the update. The sticky pending
        // anchor wins — it still describes where the reader was, across the
        // placeholder period where the node is temporarily out of the DOM.
        const target = restoreTarget;
        if (target) {
          if (this.restoreReadingAnchor(target)) {
            this.readingAnchor = target;
            this.pendingAnchor = null;
            if (returning) this.followNextTurn = false;
          } else if (this.anchorAwaitingRematerialization(target)) {
            this.pendingAnchor = target;
          } else {
            this.pendingAnchor = null;
          }
        }
      }
      if (reason === 'scroll' && !freshAnchor) {
        const settled = this.captureReadingAnchor();
        if (settled) this.readingAnchor = settled;
      }
      this.syncNewSinceEverything();
      if (this.newSinceScrollArmed) this.applyNewSinceScroll();
      this.runProjectionCheck();
    },
    // Hands the container to the page's check (registerProjectionCheck) once a
    // projection ran: the list can now be taller or shorter than before. The
    // zero-height return, For-you's scroll-only anchor capture and a scroll
    // frame the hysteresis band skips project nothing, so they never reach
    // this call.
    runProjectionCheck() {
      if (registered.projectionCheck) registered.projectionCheck(this.container);
    },
    nextInWindow(fromIndex, endIndex) {
      for (let i = fromIndex; i <= endIndex; i++) {
        const el = this.domBySeg.get(this.segments[i]);
        if (el) return el;
      }
      return null;
    },
    // Browser scroll events arrive asynchronously, so the engine's own
    // corrections mark their value target. An event whose scrollTop equals
    // the last programmatic write is the echo of that write, not user
    // activity. It must not pause the pre-render queue nor kick a redundant
    // reproject.
    writeScrollTop(value) {
      this.container.scrollTop = value;
      this.lastProgrammaticScrollTop = this.container.scrollTop;
      this.lastUserScrollTop = this.lastProgrammaticScrollTop;
      this.lastSeenScrollHeight = this.container.scrollHeight;
      this.lastSeenMaxScrollTop = this.container.scrollHeight - this.container.clientHeight;
    },
    handleScroll() {
      if (this.container.scrollTop === this.lastProgrammaticScrollTop) return;
      // A genuine scroll is the reader taking over: the open's scroll-to-
      // divider never fights it again.
      this.newSinceScrollArmed = false;
      this.lastScrollTs = performance.now();
      this.lastProgrammaticScrollTop = null;
      const top = this.container.scrollTop;
      const prev = this.lastUserScrollTop;
      const height = this.container.scrollHeight;
      const shrank = this.lastSeenScrollHeight != null
        && height < this.lastSeenScrollHeight - 0.5;
      // The scroll range itself can shrink under a stationary bottom reader.
      // The viewport growing (the status strip hiding, a window resize) pulls
      // maxScroll down and the browser clamps the pinned position up to it.
      // That event reads upward with the content unshrunk: the same browser
      // clamp, not the reader's wheel. It happens when the old position sat
      // at the old range and the reported one at the new.
      const max = height - this.container.clientHeight;
      const rangeShrank = this.lastSeenMaxScrollTop != null
        && max < this.lastSeenMaxScrollTop - 0.5;
      const rangeClamp = rangeShrank && prev != null
        && prev >= this.lastSeenMaxScrollTop - 0.5 && top >= max - 0.5;
      this.lastSeenMaxScrollTop = max;
      this.lastSeenScrollHeight = height;
      this.lastUserScrollTop = top;
      // A genuine scroll re-declares the reading position by itself. A sticky
      // restore target from an earlier update must not fight it.
      this.pendingAnchor = null;
      // A clamp moves the position up only as far as the new bottom. An upward move that ends above it is the
      // reader's, even when the content also shrank since the engine last looked: the height recorded then can
      // be a few pixels stale by the time the reader's scroll arrives.
      const movedUp = prev != null && top < prev - 0.5;
      const clamped = movedUp && (shrank || rangeClamp) && top >= max - 1;
      // The deferred follow yields to the reader: any genuine scroll event
      // clears it. The browser clamping an out-of-range position over shrunk
      // content is not the reader's motion and keeps it — the same ruling the
      // pin intent below applies.
      if (!clamped) this.followNextTurn = false;
      // Pin intent follows the user's motion, not the 150px geometry band.
      // Any upward scroll stops the follow (a 100px wheel-up from the bottom
      // sits inside the band but is still reading). Only a downward scroll
      // that reaches the band re-arms it. A clamp after an update — the reported
      // mount-time unpin — says nothing about the user's wheel.
      if (movedUp && !clamped) {
        this.pinnedIntent = false;
        if (typeof showScrollToBottom === 'function') showScrollToBottom();
      } else if (prev != null && top > prev + 0.5 && this.isPinned()) {
        this.pinnedIntent = true;
        if (Chat && typeof Chat.hideScrollToBottom === 'function') Chat.hideScrollToBottom();
      }
      if (this.rafScheduled || !this.alive) return;
      this.rafScheduled = true;
      const fire = () => {
        this.rafHandle = null;
        this.rafScheduled = false;
        this.reproject('scroll');
      };
      if (typeof requestAnimationFrame === 'function') {
        this.rafHandle = requestAnimationFrame(fire);
      } else {
        this.rafHandle = setTimeout(fire, 0);
      }
    },
    // The ResizeObserver funnel: size recovery (tab shown, window or sidebar
    // drag) re-projects. Zero height is already the reproject invariant's
    // business and the 'resize' pin source is pinnedIntent, so there is no
    // scrollTop pre-write here.
    handleResize() {
      if (!this.alive) return;
      this.reproject('resize');
    },
    // ---- lifecycle -----------------------------------------------------------
    // `options.pinned: false` mounts a reader who is mid-history. The window
    // projects around `options.readingAnchor` (a captureReadingAnchor() value
    // taken from the view this mount replaces), and the anchor's viewport
    // offset is restored once its segment is real. Default mount stays
    // bottom-pinned.
    mount(messages, options = {}) {
      const rows = (list) => list.filter((msg) => !Chat.isModelSwitchNotice(msg)).map((msg) => this.makeEntry(msg));
      this.entries.push(...rows(messages));
      this.forYouHead = rows(options.forYouHead || []);
      this.onForYouFirstRow = options.onForYouFirstRow || null;
      this.buildWindowNow = options.useSyncFirstWindow === true;
      // The marker's inputs: the open's recorded state wins; mount options are
      // the harness's way to set them without a session open.
      const newSince = registered.newSince ? registered.newSince.stateFor(this.sessionId) : null;
      this.newSinceSeq = newSince ? newSince.lastSeenSeq : (options.newSinceSeq ?? null);
      this.newSinceCount = newSince ? (newSince.seenCount ?? null) : (options.newSinceCount ?? null);
      this.newSinceOpenEnd = newSince ? (newSince.openEnd ?? null) : (options.newSinceOpenEnd ?? null);
      this.newSinceVisitFrom = newSince ? newSince.visitFrom : null;
      this.hasMoreOlder = newSince ? newSince.hasMoreOlder === true : options.hasMoreOlder === true;
      this.attach(options);
      this.buildWindowNow = false;
      // The scroll holds until the reader moves: projections keep re-applying
      // it while the window's estimated heights refine into measured ones.
      this.newSinceScrollArmed = options.scrollToNewSince !== false
        && this.pinnedIntent === true
        && Boolean(this.newSinceDivider && this.newSinceDivider.parentNode);
      this.scrollToNewSinceDivider(options);
    },
    // The open's one scroll decision for the marker. A pinned mount whose new
    // content outgrows the viewport brings the divider to the top edge; content
    // that fits keeps the bottom pin, where the divider is already in view.
    // Anchored mounts keep their anchor — the marker still draws, the reader's
    // place wins. The scroll itself drops the pin intent: the reader now sits
    // at the marker reading down, not at the live bottom, so the next
    // projection must not snap them back. The armed flag re-runs the check on
    // each projection until a genuine scroll disarms it.
    scrollToNewSinceDivider(options) {
      if (options.scrollToNewSince === false || this.pinnedIntent !== true) return;
      this.applyNewSinceScroll();
    },
    // Puts the divider NEW_SINCE_TOP_MARGIN_PX under the viewport's top edge
    // when the content below it outgrows the viewport; a fitting list keeps
    // the bottom pin and disarms. Answers whether the scroll armed state
    // still has work: false once the list fits or no divider is placed.
    applyNewSinceScroll() {
      const node = this.newSinceDivider;
      if (!node || !node.parentNode || this.container.clientHeight === 0) {
        this.newSinceScrollArmed = false;
        return false;
      }
      const cRect = this.container.getBoundingClientRect();
      const nRect = node.getBoundingClientRect();
      const docTop = this.container.scrollTop + (nRect.top - cRect.top);
      const below = this.container.scrollHeight - docTop;
      if (below <= this.container.clientHeight) {
        this.newSinceScrollArmed = false;
        return false;
      }
      this.writeScrollTop(Math.max(0, docTop - NEW_SINCE_TOP_MARGIN_PX));
      this.pinnedIntent = false;
      if (typeof showScrollToBottom === 'function') showScrollToBottom();
      return true;
    },
    // Ends the open's divider scroll: no later projection puts the list back at the divider.
    releaseNewSinceScroll() {
      this.newSinceScrollArmed = false;
    },
    // True while the open's divider scroll still holds and the divider sits where it put it: the reader has neither
    // scrolled nor been moved elsewhere. A change above the list then re-places the divider (applyNewSinceScroll),
    // whose write is an engine write, so it does not read as the reader's scroll.
    holdsNewSinceScroll() {
      const node = this.newSinceDivider;
      if (!this.newSinceScrollArmed || !node || !node.parentNode || this.container.clientHeight === 0) return false;
      const under = node.getBoundingClientRect().top - this.container.getBoundingClientRect().top;
      return Math.abs(under - NEW_SINCE_TOP_MARGIN_PX) <= 1;
    },
    // Projects the store into the container under the current view. Mount and
    // a view switch both land here: the store, the registry and the reader's
    // place carry over, and every projection node is built again.
    // `options.sentinel` is the page's pagination sentinel, which stays first.
    attach(options = {}) {
      const streamEl = document.getElementById('streaming-msg');
      this.streamEl = streamEl;
      while (this.container.firstChild) this.container.removeChild(this.container.firstChild);
      if (options.sentinel) this.container.appendChild(options.sentinel);
      this.domBySeg.clear();
      this.window = null;

      this.rederiveSegments();

      const pinned = options.pinned !== false;
      const anchor = pinned ? null : (options.readingAnchor || null);
      this.pinnedIntent = pinned;
      this.followNextTurn = false;
      this.readingAnchor = anchor;
      this.pendingAnchor = anchor;

      if (this.view === VIEW_FOR_YOU) {
        // The stream output lives in the hidden holder, where hideStreaming and
        // the stream paint find it by id. The wipe above detached it, so the
        // element captured before the wipe is re-homed here.
        if (streamEl) this.forYouHolderNode().appendChild(streamEl);
        this.syncForYouChildren();
        this.reproject('mount');
        return;
      }

      this.topSpacer = document.createElement('div');
      this.topSpacer.className = 'turn-spacer turn-spacer-top';
      this.bottomSpacer = document.createElement('div');
      this.bottomSpacer.className = 'turn-spacer turn-spacer-bottom';
      this.container.appendChild(this.topSpacer);
      this.container.appendChild(this.bottomSpacer);
      if (streamEl) this.container.appendChild(streamEl);
      if (this.workerSentinel) this.container.prepend(this.workerSentinel);

      this.ensureOffsets();
      // Seed the spacers so the browser exposes its full range, then pin
      // against the real scrollHeight (margins included), then project. A
      // hidden (zero-height) container skips the bottom-spacer seed and both
      // pin writes: reproject guards itself, so a hidden mount projects
      // nothing and the first 'resize' builds the window instead. An anchor
      // mount seeds the scroll position at the anchor's segment so the
      // projected window covers it.
      this.topSpacer.style.height = '0px';
      if (this.container.clientHeight !== 0) {
        this.bottomSpacer.style.height = Math.round(this.totalHeight) + 'px';
        if (pinned) {
          this.writeScrollTop(this.container.scrollHeight);
        } else if (anchor) {
          const segIndex = this.segmentIndexOfAnchor(anchor);
          const maxScroll = Math.max(0, this.container.scrollHeight - this.container.clientHeight);
          const seed = segIndex >= 0 ? Math.max(0, this.offsets[segIndex]) : 0;
          this.writeScrollTop(Math.min(seed, maxScroll));
        }
      }
      this.reproject('mount');
      // A first screen built now was sized from estimated heights: project again so the window matches its nodes.
      if (this.buildWindowNow) this.reproject('mount');
      if (pinned && this.container.clientHeight !== 0) this.writeScrollTop(this.container.scrollHeight);
      if (!pinned && anchor) this.renderAnchorSegmentSync(anchor);
      this.scheduleIdle();
    },
    // The fold-open rule applied to mounts: one synchronously rendered turn
    // puts the anchored node in the DOM immediately. The reader's exact
    // position then restores at mount instead of waiting for idle slices.
    renderAnchorSegmentSync(anchor) {
      const segIndex = this.segmentIndexOfAnchor(anchor);
      if (segIndex < 0) return;
      const seg = this.segments[segIndex];
      if (seg.kind === 'turn' && !this.effectiveOpen(seg)) return;
      if (this.segmentReady(seg)) return;
      seg.entries.forEach((entry) => {
        if (!entry.ready) this.renderAtom(entry, true);
      });
      seg.cachedSig = null;
      this.reproject('prerender-ready');
    },
    dispose() {
      this.alive = false;
      // The mount re-homes the stream holder before it projects, into a holder the page holds only once the projection
      // has placed it. A mount that throws before that leaves the holder out of the page, so dispose puts it back.
      if (this.streamEl && !isUnder(this.streamEl, this.container)) this.container.appendChild(this.streamEl);
      this.streamEl = null;
      this.container.removeEventListener('scroll', this.onScroll);
      if (this.cancelIdle) this.cancelIdle();
      this.idleHandle = null;
      this.cancelIdle = null;
      this.idleScheduled = false;
      if (this.quietTimer) clearTimeout(this.quietTimer);
      this.quietTimer = null;
      if (this.rafHandle != null) {
        if (typeof cancelAnimationFrame === 'function') cancelAnimationFrame(this.rafHandle);
        else clearTimeout(this.rafHandle);
      }
      this.rafHandle = null;
      this.rafScheduled = false;
      if (this.resizeObserver) {
        this.resizeObserver.disconnect();
        this.resizeObserver = null;
      }
      this.entries = [];
      this.messageRecords.clear();
      this.segments = [];
      this.readingAnchor = null;
      this.pendingAnchor = null;
      this.lastUserScrollTop = null;
      this.registry.clear();
      this.everythingPlace = null;
      this.forYouPlace = null;
      this.newSinceDivider = null;
      this.newSinceLine = null;
      this.newSinceSpecKey = null;
      this.newSinceScrollArmed = false;
      this.measuredFolded.clear();
      this.measuredOpen.clear();
      this.measuredFlat = new WeakMap();
      this.foldedRowMeasures = [];
      this.measuredRowGap = null;
      this.domBySeg.clear();
      this.offsets = [];
      this.offsetsDirty = false;
      this.totalHeight = 0;
      activeEngines().delete(this.container);
    },
  });
  for (const d of Object.values(methods)) d.enumerable = false;
  Object.defineProperties(TurnEngine.prototype, methods);
})();
