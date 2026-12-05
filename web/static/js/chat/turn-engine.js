
(function() {
  const Chat = globalThis.Chat;
  const SEPARATOR_ROLE = Chat.SEPARATOR_ROLE;

  // ---------------------------------------------------------------------------
  // Turn window engine — the #messages DOM is a projection of one contiguous
  // turn window near the viewport, with one height spacer above and below.
  //
  // Fetched messages live in an in-memory store. HTML build / markdown /
  // math / file-link / package / timestamp post-process run in scroll-gated idle slices
  // producing ready fragments. Collapsed turn bodies and out-of-window turns
  // are never in the DOM. Open/override, expanded `N steps` bars and open
  // separator panels live in a registry keyed by turn key (head|conclusion|
  // separator message ids). Spacer heights come from measurements once a turn
  // has materialized, from estimates otherwise, with scroll position corrected
  // whenever a measurement refines an estimate above the viewport. Every
  // height is a layout extent: the row's border-box height plus the row's
  // own margin-top (the container's space-y-3 row gap). Spacer sums then
  // equal the space the rows they stand for occupied.
  //
  // Scroll-path frames (rAF after a scroll event, inside the trailing
  // scroll-activity window) do only window bookkeeping, batched
  // measure-then-mutate DOM work, spacer updates and READY-fragment swaps.
  // The pre-render queue starts no new slice while scroll is active, and it
  // never uses a forcing requestIdleCallback timeout. Unready turns entering
  // the window appear as estimated-height placeholder rows and are replaced
  // when ready. Queue order is nearer-to-viewport first. A manual fold-open jumps
  // the queue and renders that single turn synchronously.
  //
  // The For-you view is a second projection of the same store, chosen per
  // engine. It is a flat list of the shown messages in place, or one
  // empty-state row when none shows, with no window, spacers or measurements.
  // The store and the turn registry carry across a view switch. Only the DOM
  // is rebuilt.
  // ---------------------------------------------------------------------------
  const VIEW_EVERYTHING = 'everything';
  const VIEW_FOR_YOU = 'foryou';
  const WINDOW_MARGIN_SCREENS = 2;
  // Safety bound, not the operative policy. The ±2-screen margins size the
  // window in pixels. The cap only binds when rows are so thin that even the
  // margins hold more turns than this (small viewports, 4k screens). If
  // the cap binds where it shouldn't, its smaller window also collapses the
  // scroll hysteresis runway and forces a migration per wheel impulse.
  const MAX_WINDOW_TURNS = 256;
  const SCROLL_QUIET_MS = 200;
  const FRAME_BUDGET_MS = 16.7;
  const FOLDED_ROW_DEFAULT_EST = 30;
  // Pre-measurement row gap: the margin-top the container's `space-y-3` rule
  // gives every non-first, non-hidden row. The selector is
  // `.space-y-3 > :not([hidden]) ~ :not([hidden]) { margin-top: 0.75rem }` in
  // tailwind.css, and 0.75rem is 12px at the default root font size.
  // measureSegment replaces it with the measured margin-top of the first
  // measured row.
  const ROW_GAP_EST = 12;
  const OPEN_BASE_EST = 64;
  const LINE_HEIGHT_EST = 21;
  const CHARS_PER_LINE_EST = 75;
  const FOLDED_MEASURE_MEMORY = 32;

  // The engines live in chat/shared.js's map, which Chat.activeTurnEngineFor
  // reads.
  function activeEngines() {
    return Chat.turnEngines;
  }

  function supportsTurnEngine(container) {
    return Boolean(
      container
      && typeof document.createTreeWalker === 'function'
      && typeof document.createElement === 'function'
      && typeof container.addEventListener === 'function'
    );
  }

  // Makes a container's children `children`, in order. A node that stays keeps its place in the DOM: the nodes that
  // leave are removed first, and each arriving node goes in before the node that follows it. A list that only grows
  // at its end therefore writes only its arrivals, and a list that is already in order writes nothing.
  function setChildren(container, children) {
    const wanted = new Set(children);
    Array.from(container.childNodes).forEach((node) => {
      if (!wanted.has(node)) container.removeChild(node);
    });
    let next = container.firstChild;
    children.forEach((child) => {
      if (child === next) {
        next = next.nextSibling;
        return;
      }
      container.insertBefore(child, next);
    });
  }

  function isStable(msg) {
    return msg.id != null && msg.id !== '' && Boolean(msg.role);
  }

  // The placement rule for the round buttons: the view placing a node decides
  // whether it carries its round's group. Everything strips the group a
  // For-you placement hung on the shared reply node, so a round keeps the one
  // group its separator hosts. The separator's own group sits on the
  // separator node, never inside a reply's bubble, and is never stripped.
  function stripBubbleRoundButtons(entry) {
    if (entry.msg.role !== 'web_reply' || !entry.node) return;
    const timeRow = entry.node.querySelector('.bubble-time-row');
    const group = timeRow && timeRow.querySelector('.round-buttons');
    if (group) group.remove();
  }

  function contentChars(entry) {
    return String(entry.msg.content || '').length;
  }

  // The 9953270 rule over message JSON, computed by the one shared span rule
  // (shared.js). Any separator-terminated span with a non-empty body is a
  // turn. Its own inputs sit before its first assistant message, and later
  // stimuli are carried out to the next span. The fold holds the work
  // between the first assistant message and the conclusion. An empty-body
  // bare separator stays flat.
  function describeSpan(span) {
    const stable = span.filter((entry) => isStable(entry.msg));
    const separator = stable[stable.length - 1];
    if (!separator) return null;
    const body = stable.slice(0, -1);
    const split = splitTurnSpan(body, (entry) => entry.msg.role);
    if (!split.head) return null;
    return {
      head: split.head,
      conclusion: split.conclusion,
      separator,
      fold: split.fold,
      carried: split.carried,
    };
  }

  function turnKeyOf(turn) {
    return [
      String(turn.head.msg.id),
      turn.conclusion ? String(turn.conclusion.msg.id) : '',
      String(turn.separator.msg.id),
    ].join('|');
  }

  function rowSpecOf(turn) {
    return {
      headRole: turn.head.msg.role,
      headKind: turn.head.msg.kind || null,
      headText: String(turn.head.msg.content || ''),
      headTs: turn.head.msg.timestamp || null,
      conclusionText: turn.conclusion ? String(turn.conclusion.msg.content || '') : null,
      foldCount: turn.fold.length,
    };
  }

  function makeStats() {
    return {
      prerenderAtoms: [],
      prerenderAtomMaxMs: 0,
      prerenderAtomsOverBudget: [],
      slicesDeferredForScroll: 0,
      slicesStartedDuringScrollWindow: 0,
      placeholderAppearances: 0,
      windowMigrations: 0,
      derivations: 0,
      segmentMaterializations: 0,
      rederivesOfSettledTurns: 0,
      measuredTurnCount: 0,
      scrollFramesConsidered: 0,
      scrollFramesSkipped: 0,
      scrollFramesMigrated: 0,
    };
  }

  class TurnEngine {
    constructor(container, sessionId, view) {
      this.container = container;
      this.sessionId = sessionId;
      this.alive = true;
      // The projection the container shows: VIEW_EVERYTHING or VIEW_FOR_YOU.
      this.view = view;
      // The reader's place in Everything, kept while For you is shown, so a
      // switch back restores it. For you keeps its own the same way.
      this.everythingPlace = null;
      this.forYouPlace = null;
      // For-you state: the empty-state row, and the stream holder that keeps the
      // streaming output off the list.
      this.forYouEmpty = null;
      this.forYouHolder = null;
      // The For-you panel slots (one block container per round, holding an
      // open separator panel below the round's last reply), keyed by the
      // round id. A slot exists while its panel is open. The cache is what
      // keeps the panel across a view switch.
      this.forYouPanelSlots = new Map();
      // The For-you rows before the first screen (the bootstrap's older_for_you), oldest first. They sit outside
      // `entries`: Everything projects the store alone, so these rows never show there. For you shows them above the
      // store's rows until an older page brings the same message into the store (prependMessages).
      this.forYouHead = [];
      // The first For-you row this view paints calls the mount's onForYouFirstRow once; null when no caller asks.
      this.onForYouFirstRow = null;
      this.forYouFirstRowReported = false;
      // True only inside the mount that builds its first window before the paint (mount, useSyncFirstWindow).
      this.buildWindowNow = false;
      // A worker page's pagination sentinel (holdWorkerSentinel), or null.
      this.workerSentinel = null;
      // Every message entry in server (time) order: a prepended page lands at
      // the front, a live message at the back. attach derives the segments from
      // it. Everything projects their order, while For you projects this store
      // directly. Its rows therefore stay in server order, where the shared
      // span rule carries an input out of the turn that shows it.
      this.entries = [];
      // Event ids can identify distinct message rows, so records include the display fields.
      this.messageRecords = new Set();
      this.segments = [];
      this.registry = new Map();
      this.measuredFolded = new Map();
      this.measuredOpen = new Map();
      this.measuredFlat = new WeakMap();
      this.foldedRowMeasures = [];
      // The measured row gap (one row's margin-top), from the first
      // measurement on. Null until then, so rowGap() serves ROW_GAP_EST.
      this.measuredRowGap = null;
      this.domBySeg = new Map();
      this.window = null;
      this.offsets = [];
      this.offsetsDirty = true;
      this.totalHeight = 0;
      this.lastScrollTs = -Infinity;
      // Mount intent is bottom-pinned. A genuine upward user scroll clears it
      // and a genuine scroll landing at the bottom re-arms it. It is the pin
      // source for every follow decision — never live geometry, which still
      // reads "pinned" inside the 150px band a reader paused in.
      this.pinnedIntent = true;
      // "Follow the next turn": the engine sets this at the end of every
      // anchor restore that leaves the view at the bottom. A reply that fits
      // the view lands there without the pin. The next append then re-arms
      // the follow pin, while late layout changes leave the restored position
      // alone. Cleared by mount, by jumpToBottom, and by any genuine reader
      // scroll. Engine write echoes and the browser's clamp over shrunk
      // content keep it.
      this.followNextTurn = false;
      // Set by a projection that found the list at zero height (a hidden Chat column). The first
      // projection at a real height reads and clears it. A restore that lands at the bottom on
      // that return does not arm the follow, so the next message leaves a history reader where
      // they are.
      this.returnedFromHidden = false;
      // scrollTop at the last genuine (non-echo) scroll event. The direction
      // of each new genuine event is read against it.
      this.lastUserScrollTop = null;
      // The reading position: one content node's identity plus its offset
      // from the container's visible top. `readingAnchor` is maintained on
      // every frame, the recovery input when a hidden container loses its
      // scrollTop. `pendingAnchor` is a restore target that outlives single
      // reprojections until the anchored node is back in the DOM.
      this.readingAnchor = null;
      this.pendingAnchor = null;
      // The last reading-position restore the browser overran: the requested
      // write and the position the scroll range actually allowed, with the
      // anchor identity. Evidence for "held as well as the document permits",
      // never state anything reads back.
      this.lastRestoreClamp = null;
      this.rafScheduled = false;
      this.rafHandle = null;
      // scrollHeight and scroll range at the last write or scroll event. An
      // upward event that arrives with a shrunk container or scroll range is
      // the browser's clamp of an out-of-range position, not the user's wheel.
      this.lastSeenScrollHeight = null;
      this.lastSeenMaxScrollTop = null;
      this.resizeObserver = null;
      this.resizeRafScheduled = false;
      this.resizeRafHandle = null;
      this.idleScheduled = false;
      this.idleHandle = null;
      this.cancelIdle = null;
      this.quietTimer = null;
      this.stats = makeStats();
      this.liveMessageSequence = 0;
      this.onScroll = () => this.handleScroll();
      container.addEventListener('scroll', this.onScroll, {passive: true});
      // Container size is a projection input, so the engine observes it
      // itself. Tab visibility flips and window/sidebar resizes all funnel
      // into reproject('resize'), coalesced to one frame per burst on its own
      // scheduling flag (never the scroll flag). Runtimes without
      // ResizeObserver install nothing and project on scroll alone.
      if (typeof ResizeObserver === 'function') {
        this.resizeObserver = new ResizeObserver(() => {
          if (this.resizeRafScheduled || !this.alive) return;
          this.resizeRafScheduled = true;
          const fire = () => {
            this.resizeRafHandle = null;
            this.resizeRafScheduled = false;
            this.handleResize();
          };
          if (typeof requestAnimationFrame === 'function') {
            this.resizeRafHandle = requestAnimationFrame(fire);
          } else {
            this.resizeRafHandle = setTimeout(fire, 0);
          }
        });
        this.resizeObserver.observe(container);
      }
    }

    // ---- registry -----------------------------------------------------------
    state(key) {
      let state = this.registry.get(key);
      if (!state) {
        state = {override: null, nStepsExpanded: false, openPanels: new Set()};
        this.registry.set(key, state);
      }
      return state;
    }

    newestFinishedTurnKey() {
      for (let i = this.segments.length - 1; i >= 0; i--) {
        const seg = this.segments[i];
        if (seg.kind === 'turn') return seg.key;
      }
      return null;
    }

    effectiveOpen(seg) {
      const state = this.registry.get(seg.key);
      if (state && state.override) return state.override === 'open';
      return this.newestFinishedTurnKey() === seg.key;
    }

    effectiveNStepsExpanded(seg) {
      const state = this.registry.get(seg.key);
      return Boolean(state && state.nStepsExpanded);
    }

    // ---- derivation ---------------------------------------------------------
    // One pass over a message-entry run. A span closes at a stable separator.
    // The tail of a run that never closes stays pending. Settled segments are
    // immutable: their span can no longer change, so pagination only ever
    // re-derives the boundary span.
    deriveSegments(entries) {
      const segments = [];
      let span = [];
      entries.forEach((entry) => {
        span.push(entry);
        if (isStable(entry.msg) && entry.msg.role === SEPARATOR_ROLE) {
          const closed = this.closeSpan(span);
          segments.push(closed.segment);
          span = closed.carried.slice();
        }
      });
      this.stats.derivations++;
      return {segments, tailSpan: span};
    }

    // Closes one separator-terminated span into its segment. Entries a later
    // round will handle (the shared rule's carry) leave the segment here and
    // come back as `carried`. deriveSegments seeds the next span with them,
    // appendMessage drops them into a new pending flat tail, and the
    // pagination merge feeds them to the following settled segment.
    closeSpan(span) {
      const turn = describeSpan(span);
      if (!turn) {
        return {segment: {kind: 'flat', entries: span.slice(), pending: false}, carried: []};
      }
      const carriedSet = new Set(turn.carried);
      const entries = span.filter((entry) => !carriedSet.has(entry));
      const foldEntries = turn.fold.slice();
      // The fold counts and folds this segment's own entries. installTurnFold
      // uses the first fold entry as its insertion reference inside the wrap
      // being built. An entry outside `entries` would point at a node another
      // segment owns and throw only when the turn opens. The shared
      // rule guarantees the fold is disjoint from the carry — a rule change
      // that breaks that fails here, at derivation, not deep in buildTurnWrap.
      for (const entry of foldEntries) {
        if (!entries.includes(entry)) {
          throw new Error(
              'fold entry ' + entry.msg.id + ' is outside segment ' + turnKeyOf(turn));
        }
      }
      const segment = {
        kind: 'turn',
        key: turnKeyOf(turn),
        entries,
        foldEntries,
        separatorEntry: turn.separator,
        rowSpec: rowSpecOf(turn),
      };
      return {segment, carried: turn.carried.slice()};
    }

    // A new entry for one message. The caller places it in `this.entries`.
    makeEntry(msg) {
      const entry = {msg, node: null, ready: false};
      const key = this.messageKey(msg);
      if (key !== null) this.messageRecords.add(key);
      return entry;
    }

    messageKey(msg) {
      if (msg.id == null || msg.id === '') return null;
      return JSON.stringify([msg.role, msg.id, typeof msg.content, msg.content]);
    }

    hasMessage(msg) {
      const key = this.messageKey(msg);
      return key !== null && this.messageRecords.has(key);
    }

    rekeyMessage(previous, current) {
      const previousKey = this.messageKey(previous);
      const currentKey = this.messageKey(current);
      if (previousKey === null || currentKey === null || !this.messageRecords.delete(previousKey)) return;
      this.messageRecords.add(currentKey);
    }

    // ---- height model -------------------------------------------------------
    // The unit is the row's layout extent: the row's border-box height plus
    // the row's own margin-top. Spacer heights are plain sums in this unit,
    // so a spacer takes exactly the space its out-of-window rows took.

    // The one row-gap source: the measured margin-top once a row is
    // measured, ROW_GAP_EST before that.
    rowGap() {
      return this.measuredRowGap != null ? this.measuredRowGap : ROW_GAP_EST;
    }

    foldedRowEstimate() {
      // The measured average already carries the gap. The default adds it.
      if (!this.foldedRowMeasures.length) return FOLDED_ROW_DEFAULT_EST + this.rowGap();
      const sum = this.foldedRowMeasures.reduce((acc, value) => acc + value, 0);
      return sum / this.foldedRowMeasures.length;
    }

    noteFoldedMeasure(height) {
      this.foldedRowMeasures.push(height);
      if (this.foldedRowMeasures.length > FOLDED_MEASURE_MEMORY) this.foldedRowMeasures.shift();
    }

    openEstimate(seg) {
      let chars = 0;
      seg.entries.forEach((entry) => { chars += contentChars(entry); });
      return OPEN_BASE_EST
        + Math.max(1, Math.ceil(chars / CHARS_PER_LINE_EST)) * LINE_HEIGHT_EST
        + seg.rowSpec.foldCount * 36
        + this.rowGap();
    }

    flatEstimate(seg) {
      // One gap per row: the segment's own gap from the list (space-y-3), then
      // the 0.75rem between each later row (styles.css `.turn-flat > * + *`).
      // Both are 0.75rem, so the row count times the one gap source is the sum.
      let height = 0;
      seg.entries.forEach((entry) => {
        height += OPEN_BASE_EST
          + Math.max(1, Math.ceil(contentChars(entry) / CHARS_PER_LINE_EST)) * LINE_HEIGHT_EST;
      });
      return height + seg.entries.length * this.rowGap();
    }

    heightOf(seg) {
      if (seg.kind === 'flat') {
        const measured = this.measuredFlat.get(seg);
        return measured != null ? measured : this.flatEstimate(seg);
      }
      if (!this.effectiveOpen(seg)) {
        const measured = this.measuredFolded.get(seg.key);
        return measured != null ? measured : this.foldedRowEstimate();
      }
      const sig = this.effectiveNStepsExpanded(seg) ? 'open-x' : 'open-c';
      const measured = this.measuredOpen.get(seg.key + '|' + sig);
      return measured != null ? measured : this.openEstimate(seg);
    }

    ensureOffsets() {
      if (!this.offsetsDirty) return;
      const offsets = new Array(this.segments.length);
      let total = 0;
      this.segments.forEach((seg, i) => {
        offsets[i] = total;
        total += this.heightOf(seg);
      });
      this.offsets = offsets;
      this.totalHeight = total;
      this.offsetsDirty = false;
    }

    // ---- fragments and wraps -------------------------------------------------
    buildNode(entry) {
      if (typeof Chat.buildTurnEngineMessageNode === 'function') {
        return Chat.buildTurnEngineMessageNode(entry.msg, this.sessionId);
      }
      const tmp = document.createElement('div');
      tmp.innerHTML = globalThis.renderMessage(entry.msg, this.sessionId);
      const fragmentRoot = tmp.firstElementChild || tmp;
      fragmentRoot.__turnEngineReadyFragment = true;
      Chat.postProcessRenderedMessages(tmp);
      return fragmentRoot;
    }

    renderAtom(entry, sync) {
      const t0 = performance.now();
      const node = this.buildNode(entry);
      const ms = performance.now() - t0;
      const record = {
        ms,
        id: entry.msg.id != null ? String(entry.msg.id) : null,
        role: entry.msg.role,
        chars: contentChars(entry),
        sync: Boolean(sync),
      };
      this.stats.prerenderAtoms.push(record);
      if (ms > this.stats.prerenderAtomMaxMs) this.stats.prerenderAtomMaxMs = ms;
      if (ms > FRAME_BUDGET_MS) this.stats.prerenderAtomsOverBudget.push(record);
      entry.node = node;
      entry.ready = true;
    }

    segmentReady(seg) {
      return seg.entries.every((entry) => entry.ready);
    }

    buildTurnWrap(seg, open) {
      const wrap = document.createElement('div');
      wrap.className = 'turn-wrap';
      wrap.dataset.turnKey = seg.key;
      wrap.dataset.turnOpen = String(open);
      wrap.appendChild(Chat.buildTurnRowFromSpec(seg.rowSpec));
      if (!open) return wrap;

      seg.entries.forEach((entry) => {
        stripBubbleRoundButtons(entry);
        wrap.appendChild(entry.node);
      });
      Chat.installTurnFold(wrap, seg.foldEntries.map((entry) => entry.node), seg.key);
      Chat.installTurnCollapseControl(seg.separatorEntry.node);
      if (seg.rowSpec.foldCount > 0 && this.effectiveNStepsExpanded(seg)) {
        const bar = wrap.querySelector('.turn-fold-bar');
        if (bar) Chat.setTurnFoldExpanded(bar, true);
      }
      this.restoreSeparatorPanels(seg);
      this.stats.segmentMaterializations++;
      return wrap;
    }

    restoreSeparatorPanels(seg) {
      const state = this.registry.get(seg.key);
      if (!state || !state.openPanels.size) return;
      const eventIndex = seg.separatorEntry.msg.event_index;
      if (eventIndex == null) throw new Error('panel-open turn without separator event_index');
      separatorPanels.forEach((kind) => {
        if (!state.openPanels.has(kind.panelClass)) return;
        const btn = seg.separatorEntry.node.querySelector(kind.toggleSelector);
        if (!btn) throw new Error(kind.toggleSelector + ' button missing on separator');
        kind.toggle(btn, this.sessionId, eventIndex);
      });
    }

    buildPlaceholder(seg) {
      const el = document.createElement('div');
      el.className = 'turn-placeholder';
      // The style height is the border box: the model height minus the row
      // gap the placeholder's own margin-top adds back.
      el.style.height = Math.round(this.heightOf(seg) - this.rowGap()) + 'px';
      if (seg.kind === 'turn') el.dataset.turnKey = seg.key;
      // The mark is its own span, not the box's text. A placeholder standing
      // for more than one window of height draws its text at the box's centre,
      // which is off-screen. The span sticks to the window's middle instead.
      const label = document.createElement('span');
      label.className = 'turn-placeholder-label';
      label.innerHTML = cbIcon('loading', 14);
      el.appendChild(label);
      return el;
    }

    buildFlatNode(seg) {
      const frag = document.createElement('div');
      frag.className = 'turn-flat';
      seg.entries.forEach((entry) => {
        stripBubbleRoundButtons(entry);
        frag.appendChild(entry.node);
      });
      return frag;
    }

    // DOM signature of the materialization a segment currently needs.
    materializationSig(seg) {
      if (seg.kind === 'flat') return 'flat:' + seg.entries.length + ':' + this.segmentReady(seg);
      return [
        this.effectiveOpen(seg) ? 'open' : 'folded',
        seg.rowSpec.foldCount,
        this.effectiveNStepsExpanded(seg),
        this.segmentReady(seg),
      ].join(':');
    }

    // Returns the DOM node for one segment under the current policy — a READY
    // fragment or an estimated-height placeholder. Never builds HTML here, and
    // only a mount that builds its first window now (buildWindowNow) renders
    // entries here: its open and flat segments then paint with their nodes, so
    // no placeholder waits for the idle pass to replace it.
    materialize(seg) {
      if (this.buildWindowNow && (seg.kind === 'flat' || this.effectiveOpen(seg))) {
        seg.entries.forEach((entry) => {
          if (!entry.ready) this.renderAtom(entry, true);
        });
      }
      let node;
      if (seg.kind === 'turn') {
        const open = this.effectiveOpen(seg);
        if (!open) node = this.buildTurnWrap(seg, false);
        else if (!this.segmentReady(seg)) {
          this.stats.placeholderAppearances++;
          return this.buildPlaceholder(seg);
        } else {
          node = this.buildTurnWrap(seg, true);
        }
      } else if (!this.segmentReady(seg)) {
        this.stats.placeholderAppearances++;
        return this.buildPlaceholder(seg);
      } else {
        this.stats.segmentMaterializations++;
        node = this.buildFlatNode(seg);
      }
      Chat.repaintRoundButtons(node);
      return node;
    }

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
    }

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
    }

    scrollRecentlyActive() {
      return performance.now() - this.lastScrollTs < SCROLL_QUIET_MS;
    }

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
    }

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
    }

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
    }

    anchorFor(scrollTop) {
      this.ensureOffsets();
      for (let i = 0; i < this.segments.length; i++) {
        if (this.offsets[i] + this.heightOf(this.segments[i]) > scrollTop) return i;
      }
      return this.segments.length - 1;
    }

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
    }

    isPinned() {
      // The height model counts every row's layout extent. The browser's real
      // scroll range therefore exceeds it only by the tail no segment owns: the
      // container's padding and the streaming fixture. Pinning to the model
      // would still leave that tail unreachable, so the pin reads geometry.
      const el = this.container;
      return el.scrollHeight - el.scrollTop - el.clientHeight < 150;
    }

    // The follow decision for incoming content: the reader's pin intent, or
    // the deferred follow the engine recorded when an anchor restore left
    // the view at the bottom. appendMessage and the stream paint read this
    // one method. Live geometry never feeds it.
    shouldFollow() {
      return this.pinnedIntent || this.followNextTurn;
    }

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
      this.runProjectionCheck();
    }

    // Hands the container to the page's check (registerProjectionCheck) once a
    // projection ran: the list can now be taller or shorter than before. The
    // zero-height return, For-you's scroll-only anchor capture and a scroll
    // frame the hysteresis band skips project nothing, so they never reach
    // this call.
    runProjectionCheck() {
      if (projectionCheck) projectionCheck(this.container);
    }

    nextInWindow(fromIndex, endIndex) {
      for (let i = fromIndex; i <= endIndex; i++) {
        const el = this.domBySeg.get(this.segments[i]);
        if (el) return el;
      }
      return null;
    }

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
    }

    handleScroll() {
      if (this.container.scrollTop === this.lastProgrammaticScrollTop) return;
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
      // The deferred follow yields to the reader: any genuine scroll event
      // clears it. The browser clamping an out-of-range position over shrunk
      // content is not the reader's motion and keeps it — the same ruling the
      // pin intent below applies.
      if (!((shrank || rangeClamp) && prev != null && top < prev - 0.5)) this.followNextTurn = false;
      // Pin intent follows the user's motion, not the 150px geometry band.
      // Any upward scroll stops the follow (a 100px wheel-up from the bottom
      // sits inside the band but is still reading). Only a downward scroll
      // that reaches the band re-arms it. An upward event over shrunk content
      // is the browser clamping an out-of-range position after an update —
      // the reported mount-time unpin — and says nothing about the user's wheel.
      if (prev != null && top < prev - 0.5 && !(shrank || rangeClamp)) {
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
    }

    // The ResizeObserver funnel: size recovery (tab shown, window or sidebar
    // drag) re-projects. Zero height is already the reproject invariant's
    // business and the 'resize' pin source is pinnedIntent, so there is no
    // scrollTop pre-write here.
    handleResize() {
      if (!this.alive) return;
      this.reproject('resize');
    }

    // ---- lifecycle -----------------------------------------------------------
    // `options.pinned: false` mounts a reader who is mid-history. The window
    // projects around `options.readingAnchor` (a captureReadingAnchor() value
    // taken from the view this mount replaces), and the anchor's viewport
    // offset is restored once its segment is real. Default mount stays
    // bottom-pinned.
    mount(messages, options = {}) {
      this.entries.push(...messages.map((msg) => this.makeEntry(msg)));
      this.forYouHead = (options.forYouHead || []).map((msg) => this.makeEntry(msg));
      this.onForYouFirstRow = options.onForYouFirstRow || null;
      this.buildWindowNow = options.useSyncFirstWindow === true;
      this.attach(options);
      this.buildWindowNow = false;
    }

    // Projects the store into the container under the current view. Mount and
    // a view switch both land here: the store, the registry and the reader's
    // place carry over, and every projection node is built again.
    // `options.sentinel` is the page's pagination sentinel, which stays first.
    attach(options = {}) {
      const streamEl = document.getElementById('streaming-msg');
      while (this.container.firstChild) this.container.removeChild(this.container.firstChild);
      if (options.sentinel) this.container.appendChild(options.sentinel);
      this.domBySeg.clear();
      this.window = null;

      const derived = this.deriveSegments(this.entries);
      this.segments = derived.segments;
      if (derived.tailSpan.length) {
        this.segments.push({kind: 'flat', entries: derived.tailSpan.slice(), pending: true});
      }
      this.offsetsDirty = true;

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
      // The window of a first screen built now was sized from estimated heights, which its own nodes replace. Project
      // once more so the window matches the heights it has, and a later append does not move the window.
      if (this.buildWindowNow) this.reproject('mount');
      if (pinned && this.container.clientHeight !== 0) this.writeScrollTop(this.container.scrollHeight);
      if (!pinned && anchor) this.renderAnchorSegmentSync(anchor);
      this.scheduleIdle();
    }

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
    }

    dispose() {
      this.alive = false;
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
      if (this.resizeRafHandle != null) {
        if (typeof cancelAnimationFrame === 'function') cancelAnimationFrame(this.resizeRafHandle);
        else clearTimeout(this.resizeRafHandle);
      }
      this.resizeRafHandle = null;
      this.resizeRafScheduled = false;
      this.entries = [];
      this.forYouPanelSlots.clear();
      this.messageRecords.clear();
      this.segments = [];
      this.readingAnchor = null;
      this.pendingAnchor = null;
      this.lastUserScrollTop = null;
      this.registry.clear();
      this.everythingPlace = null;
      this.forYouPlace = null;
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
    }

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
      const sentinel = forYouRules.isWorker() ? null : document.getElementById('load-more-sentinel');
      const place = view === VIEW_FOR_YOU ? (this.forYouPlace || {pinned: true}) : this.everythingPlace;
      this.attach(Object.assign({sentinel}, place));
    }

    // The reader's place for a view switch to save: the pin intent when the
    // reader follows the newest message, otherwise the reading anchor. setView
    // saves each view's place, and attach writes it back on the return.
    readingPlace() {
      return {
        pinned: this.pinnedIntent,
        readingAnchor: this.pinnedIntent ? null : this.captureReadingAnchor(),
      };
    }

    // A worker's For you holds only its summary card, so a worker page's
    // pagination sentinel shows at the head of Everything alone. The engine
    // keeps it across view switches: session-view.js, which knows whether
    // older messages remain, hands it over (a sentinel) and takes it back
    // (null) once none do.
    holdWorkerSentinel(sentinel) {
      if (this.workerSentinel && this.workerSentinel !== sentinel) this.workerSentinel.remove();
      this.workerSentinel = sentinel;
      if (!sentinel) return;
      if (this.view === VIEW_EVERYTHING) this.container.prepend(sentinel);
      else sentinel.remove();
    }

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
      if (pinned) this.writeScrollTop(this.container.scrollHeight);
      else if (anchor) {
        this.restoreReadingAnchor(anchor);
        if (returning) this.followNextTurn = false;
      }
    }

    // The list's children, in order: the pagination sentinel, the shown rows or
    // the empty-state row, and the stream holder (hidden: the streaming output
    // sits in it, off the list). A worker session's For you holds its one
    // summary card instead of the empty-state row — item rows never show there.
    // A finished round's last reply carries the round's button group in its
    // bubble's time row, and an open panel's slot follows the reply.
    syncForYouChildren() {
      const children = [];
      const sentinel = forYouRules.isWorker() ? null : document.getElementById('load-more-sentinel');
      if (sentinel) children.push(sentinel);
      const shown = forYouRules.items(this.forYouHead.concat(this.entries));
      if (!shown.length) {
        if (forYouRules.isWorker()) children.push(forYouRules.summaryCard());
        else children.push(this.forYouEmptyNode());
      }
      const roundEnds = forYouRules.roundButtonRows(this.entries);
      for (const entry of shown) {
        children.push(this.forYouEntryNode(entry));
        const roundEnd = roundEnds.get(entry);
        if (!roundEnd) continue;
        this.attachRoundButtons(entry, roundEnd);
        const slot = this.forYouPanelSlots.get(String(roundEnd.id));
        if (slot) children.push(slot);
      }
      children.push(this.forYouHolderNode());
      setChildren(this.container, children);
      if (shown.length && !this.forYouFirstRowReported) {
        this.forYouFirstRowReported = true;
        if (this.onForYouFirstRow) this.onForYouFirstRow();
      }
    }

    // Hangs the round's button group on the reply bubble's time row. The
    // attach recomputes from the reply and the round-end event on every
    // projection. The group is built and repainted from the current rating and
    // Explain state, off the page. The page's group stays when its markup is the
    // same, so a projection that changes no round writes no node of the reply.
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
    }

    forYouEntryNode(entry) {
      if (!entry.ready) this.renderAtom(entry, true);
      return entry.node;
    }

    forYouEmptyNode() {
      if (!this.forYouEmpty) this.forYouEmpty = forYouRules.buildEmptyLine();
      return this.forYouEmpty;
    }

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
    }

    dropForYouPanelSlot(roundId) {
      const key = String(roundId);
      const slot = this.forYouPanelSlots.get(key);
      if (!slot) return;
      slot.remove();
      this.forYouPanelSlots.delete(key);
    }

    forYouHolderNode() {
      if (!this.forYouHolder) {
        this.forYouHolder = document.createElement('div');
        this.forYouHolder.className = 'hidden';
      }
      return this.forYouHolder;
    }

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
    }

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
    }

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
    }

    segmentIndexOfAnchor(target) {
      if (!target) return -1;
      if (target.kind === 'message') {
        return this.segments.findIndex((seg) => seg.entries.some(
          (entry) => String(entry.msg.id) === String(target.id)));
      }
      return this.segments.findIndex((seg) => seg.kind === 'turn' && seg.key === target.key);
    }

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
    }

    restoreReadingAnchor(target) {
      const el = this.container.querySelector(this.anchorSelector(target));
      const top = el ? el.getBoundingClientRect().top : this.foldRowTopForAnchor(target);
      if (top == null) return false;
      return this.writeRestoreDelta(target, top);
    }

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
    }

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
    }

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
    }

    jumpToBottom() {
      this.pinnedIntent = true;
      this.followNextTurn = false;
      this.pendingAnchor = null;
      // Project as a pinned frame: the pinned range brings the trailing
      // segments into the DOM. The pin branch then snaps the scroll position
      // to the bottom through writeScrollTop, whose echo stays an echo.
      this.reproject('jump');
    }

    // ---- ingest: pagination ---------------------------------------------------
    // Incremental per-page derivation: the new page plus, when its trailing
    // span does not close, as many leading settled segments as that span
    // swallows. Everything further down the store is never touched — settled
    // turn wrappers are not re-derived, and the return value is the pixel
    // shift the existing content moved down by.
    prependMessages(messages) {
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
    }

    // ---- ingest: live stream --------------------------------------------------
    appendMessage(msg, forceScroll) {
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
          this.segments.push({kind: 'flat', entries: result.carried.slice(), pending: true});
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
    }

    // ---- ingest: a committed message again -------------------------------------
    // A message_update frame names a committed message by id, as the store's
    // projection does. The last entry with that id takes the new message where
    // it stands. Its segment is invalidated, so the projection rebuilds that
    // segment's DOM and the message stays under its turn.
    replaceMessage(msg) {
      const entry = this.entries.findLast((candidate) => candidate.msg.id === msg.id);
      if (!entry) throw new Error('message_update names no message in this list: ' + msg.id);
      const seg = this.segments.find((candidate) => candidate.entries.includes(entry));
      this.rekeyMessage(entry.msg, msg);
      entry.msg = msg;
      // An entry the pre-render queue has not reached yet has no node to carry the reader's open blocks from.
      const previous = entry.node;
      this.renderAtom(entry, true);
      if (previous) Chat.carryOpenBlocks(previous, entry.node);
      seg.cachedSig = null;
      if (seg.kind === 'turn') {
        this.measuredFolded.delete(seg.key);
        this.measuredOpen.delete(seg.key + '|open-c');
        this.measuredOpen.delete(seg.key + '|open-x');
      } else {
        this.measuredFlat.delete(seg);
      }
      this.offsetsDirty = true;
      // For you lists no tool rows, so its projection has nothing to redraw. A switch back to Everything
      // projects the replaced entry.
      if (this.view === VIEW_EVERYTHING) this.reproject('replace');
    }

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
    }

    toggleNSteps(btn) {
      const key = btn.dataset.turnFoldKey;
      if (!key) throw new Error('turn fold bar without a key');
      const content = btn.nextElementSibling;
      const expanded = Boolean(content && content.classList.contains('hidden'));
      this.state(key).nStepsExpanded = expanded;
      Chat.setTurnFoldExpanded(btn, expanded);
      const seg = this.segments.find((s) => s.kind === 'turn' && s.key === key);
      if (seg) {
        seg.cachedSig = null;
        this.measuredOpen.delete(seg.key + '|open-c');
        this.measuredOpen.delete(seg.key + '|open-x');
        this.offsetsDirty = true;
        this.reproject('nsteps');
      }
    }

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
    }

  }

  // ---------------------------------------------------------------------------
  // Separator panels: a package's panel that opens right after a turn's
  // separator line. A package registers its kind ({panelClass, toggleSelector,
  // toggle(btn, sessionId, eventIndex)}) when its script loads. It opens and
  // closes the panel through the tracked toggle it gets back. After the toggle
  // runs, the active engine records the panel's open state, and it reopens the
  // panel when the turn re-materializes.
  // ---------------------------------------------------------------------------
  const separatorPanels = [];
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
  let forYouRules = null;
  function registerForYouRules(rules) {
    if (forYouRules) throw new Error('For-you rules are already registered');
    forYouRules = rules;
  }
  Chat.registerForYouRules = registerForYouRules;

  // The page's projection check (sidebar/session-view.js) registers once when
  // that script loads. The engine calls it with the container at the end of
  // every projection that ran, so the page learns each moment the list's height
  // can have changed. Such a moment is a mount, a view switch, a resize or a
  // landed page. A page that registers no check projects as before.
  let projectionCheck = null;
  function registerProjectionCheck(check) {
    if (projectionCheck) throw new Error('A projection check is already registered');
    projectionCheck = check;
  }
  Chat.registerProjectionCheck = registerProjectionCheck;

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
