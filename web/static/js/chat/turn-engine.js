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

  // Makes a container's children `children`, in order. A node that stays keeps its DOM place: a list that only grows
  // at its end writes only its arrivals, and a list already in order writes nothing.
  function setChildren(container, children) {
    const wanted = new Set(children);
    Array.from(container.childNodes).forEach((node) => { if (!wanted.has(node)) container.removeChild(node); });
    let next = container.firstChild;
    children.forEach((child) => {
      if (child === next) next = next.nextSibling;
      else container.insertBefore(child, next);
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

  // A worker Run's header starts that Run's block. A model switch ahead of it, with anything before the switch, leaves
  // the span as flat rows, so no Run's turn takes the notice as its head and folds it away. Call it with the header as
  // the span's last entry or not at all: it removes and returns the leading entries, and returns none for any other.
  function takeSwitchLead(span) {
    if (span[span.length - 1].msg.kind !== 'run_header') return [];
    return span.splice(0, span.findLastIndex((entry) => entry.msg.role === 'model_fallback_notice') + 1);
  }

  function contentChars(entry) {
    return String(entry.msg.content || '').length;
  }

  // The 9953270 rule over message JSON, computed by the one shared span rule
  // (shared.js). Any separator-terminated span with a non-empty body is a
  // turn. Its own inputs sit before its first assistant message, and later
  // stimuli are carried out to the next span, except the inputs the round
  // received, which stay at their receipt point. The folds hold the work
  // between the first assistant message and the conclusion, cut at each
  // received input. An empty-body bare separator stays flat.
  function describeSpan(span) {
    const stable = span.filter((entry) => isStable(entry.msg));
    const separator = stable[stable.length - 1];
    if (!separator) return null;
    const body = stable.slice(0, -1);
    const split = splitTurnSpan(body, (entry) => entry.msg.role, (entry) => receivedIndexOf(entry.msg) !== null);
    if (!split.head) return null;
    return {
      head: split.head,
      conclusion: split.conclusion,
      separator,
      fold: split.fold,
      folds: split.folds,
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

  // The registries the engine and the page scripts share. Each keeps its state in one object or const array, so every
  // part of the engine reads the same value. The register functions below write them.
  const separatorPanels = [];
  const registered = {forYouRules: null, projectionCheck: null, newSince: null, olderSeek: null};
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
      // store's rows until an older page brings the same message into the store (prependMessages). A head reply
      // carries its round end as a separator row after it, so its round's button group pairs as the store's do.
      this.forYouHead = [];
      // The first For-you row this view paints calls the mount's onForYouFirstRow once; null when no caller asks.
      this.onForYouFirstRow = null;
      this.forYouFirstRowReported = false;
      // The "new since your last visit" marker's inputs, fixed at mount: the
      // stored position the bootstrap delivered (null draws no marker), the
      // server's exact count of new rows after it, the index the open left
      // next (rows at or past it arrived after the open), and whether older
      // pages remain unloaded. The open's own read may advance the stored
      // position mid-visit; the marker keeps drawing against this mount's value.
      this.newSinceSeq = null;
      this.newSinceCount = null;
      this.newSinceOpenEnd = null;
      this.hasMoreOlder = false;
      // The marker's two cached nodes. syncForYouChildren and the Everything
      // projection re-place them on every pass; a spec of 'none' removes them.
      this.newSinceDivider = null;
      this.newSinceMark = null;
      this.newSinceSpecKey = null;
      // The open's scroll-to-divider stays armed until the reader's own scroll
      // takes over: each projection re-applies it so the marker rests at the
      // top edge once the window's real heights land, not the estimates.
      this.newSinceScrollArmed = false;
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
      // into reproject('resize'). The observer runs after layout and before
      // the frame paints, so a size change projects, and writes the bottom
      // pin, in the frame it happens; a deferred frame would paint the gap
      // first. Runtimes without ResizeObserver install nothing and project on
      // scroll alone.
      if (typeof ResizeObserver === 'function') {
        this.resizeObserver = new ResizeObserver(() => {
          if (this.alive) this.handleResize();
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
        const lead = takeSwitchLead(span);
        if (lead.length) segments.push({kind: 'flat', entries: lead, pending: false});
        if (isStable(entry.msg) && entry.msg.role === SEPARATOR_ROLE) {
          const closed = this.closeSpan(span);
          segments.push(closed.segment);
          span = closed.carried.slice();
        }
      });
      this.stats.derivations++;
      return {segments, tailSpan: placeMessageEntries(span)};
    }

    // Closes one separator-terminated span into its segment. Entries a later
    // round will handle (the shared rule's carry) leave the segment here and
    // come back as `carried`. deriveSegments seeds the next span with them,
    // appendMessage drops them into a new pending flat tail, and the
    // pagination merge feeds them to the following settled segment.
    closeSpan(span) {
      const separator = span[span.length - 1];
      // An input whose receipt is logged past this separator was received by a later turn. It leaves this span
      // whatever its list position, as the page load leaves it, and comes back as carried.
      const leaving = new Set(span.slice(0, -1).filter((entry) => receivedAfterSeparator(entry.msg, separator.msg)));
      // The separator closes the span and stays last. The inputs a receipt moved go to their receipt point.
      const ordered = placeMessageEntries(span.slice(0, -1).filter((entry) => !leaving.has(entry))).concat(separator);
      const turn = describeSpan(ordered);
      if (!turn) {
        return {
          segment: {kind: 'flat', entries: ordered.slice(), pending: false},
          carried: span.filter((entry) => leaving.has(entry)),
        };
      }
      const carriedSet = new Set([...turn.carried, ...leaving]);
      const carried = span.filter((entry) => carriedSet.has(entry));
      const entries = ordered.filter((entry) => !carriedSet.has(entry));
      // The folds count and fold this segment's own entries. installTurnFold
      // uses each group's first entry as its insertion reference inside the
      // wrap being built. An entry outside `entries` would point at a node
      // another segment owns and throw only when the turn opens. The shared
      // rule guarantees the folds are disjoint from the carry — a rule change
      // that breaks that fails here, at derivation, not deep in buildTurnWrap.
      for (const entry of turn.fold) {
        if (!entries.includes(entry)) {
          throw new Error(
              'fold entry ' + entry.msg.id + ' is outside segment ' + turnKeyOf(turn));
        }
      }
      const segment = {
        kind: 'turn',
        key: turnKeyOf(turn),
        entries,
        foldGroups: turn.folds,
        separatorEntry: turn.separator,
        rowSpec: rowSpecOf(turn),
      };
      return {segment, carried};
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

    // The echo of a message this page sent rekeys its optimistic entry from the request id to the committed id, as a
    // page load draws the message. A message_move frame names the committed id, so the entry takes it.
    rekeyMessage(previous, current) {
      const entry = this.entries.find((candidate) => candidate.msg.id === previous.id);
      if (entry) entry.msg.id = current.id;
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
      seg.foldGroups.forEach((group) => Chat.installTurnFold(wrap, group.map((entry) => entry.node), seg.key));
      Chat.installTurnCollapseControl(seg.separatorEntry.node);
      if (seg.rowSpec.foldCount > 0 && this.effectiveNStepsExpanded(seg)) {
        wrap.querySelectorAll('.turn-fold-bar').forEach((bar) => Chat.setTurnFoldExpanded(bar, true));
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
    // fragment or an estimated-height placeholder. Never builds HTML here. A
    // mount that builds its first window now (buildWindowNow) renders the
    // open and flat segments' entries here, so no placeholder waits for idle.
    materialize(seg) {
      if (this.buildWindowNow && (seg.kind === 'flat' || this.effectiveOpen(seg))) {
        seg.entries.forEach((entry) => { if (!entry.ready) this.renderAtom(entry, true); });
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
  }

  Chat.turnEngineParts = {
    SCROLL_QUIET_MS, VIEW_FOR_YOU, WINDOW_MARGIN_SCREENS, MAX_WINDOW_TURNS, registered, activeEngines,
    VIEW_EVERYTHING, setChildren, isStable, separatorPanels, supportsTurnEngine, TurnEngine,
    takeSwitchLead
  };
})();
