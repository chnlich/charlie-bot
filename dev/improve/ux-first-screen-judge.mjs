// The verdict of one first-screen timeline. ux-first-screen.mjs records the timeline in the page; this module reads it
// and applies the first-screen rule. It needs no browser, so its fixtures are plain recorded timelines.
//
// A timeline is { events }. Each event carries `t`, the page's performance.now() in ms, and `kind`:
//   - paint: the first run in which the chat list (#messages) holds a message node. `paint_kind` is 'copy' when the
//     not-current mark shows in that run (the page marks a stored copy with it), otherwise 'network';
//   - list: a run that changed the chat list. `inserted` counts message nodes it added, `inserted_ids` names the
//     data-message-id of each added node that has one (an added node without one counts only in `inserted`),
//     `rewritten` counts existing message nodes it removed, replaced or changed (`rewritten_keys` names up to five),
//     `rewritten_rerender` counts the rewritten nodes that re-render the same data-message-id, text content and box
//     geometry with no round-button group added or removed, and `rewritten_changed` counts the rewritten nodes that
//     change what shows, not counting a node hidden through the run. `rewritten_causes` holds one entry per rewritten
//     node: `event_index`, the smallest event index of a round-button group that the run added or removed in the node
//     (null when none); `message_id`, the node's data-message-id when no such group changed and the node still shows
//     (null when none); and `text_changed`,
//     whether the node's own text changed or the node is gone. `outside` names up to five elements the run changed
//     that are not message nodes: an element added or removed at the list's top level, or a change to such an element.
//     `outside_shown` counts the names in `outside` that show through the run. A run that inserts and rewrites is both
//     an insert and a rewrite;
//   - frame: the rendering update that paints a run which inserted message nodes. The recorder registers a
//     requestAnimationFrame callback in that run, and the callback's event is the frame's marker. The event carries the
//     list's `scroll_top`, `scroll_height` and `client_height` at that update;
//   - scroll: a scroll position of the chat list (`from`, `to`, in px) and its distance from the bottom
//     (`bottom_gap_px`). A scroll a run made carries that run's id; a scroll the page made between runs carries none;
//   - line and mark: #catch-up-line or #freshness-mark shown or hidden (`shown`);
//   - catch_up: the catch-up marker on #messages set (`done` true) or cleared (`done` false). A set ends move counting;
//     it is the completion signal when the line never shows before the first newer frame.
// Every event that a run produced carries that run's `run` id. One run is one MutationObserver callback: the
// mutations of one synchronous script run reach a callback together, so a line that leaves and a list that inserts
// in the same synchronous run share a run id. Events are in the order the page made them, so an event's position in
// the timeline is its order of arrival.
//
// The rule. This module applies ux.md's First screen section:
//   1. The first paint is the first paint of message content. A placeholder before it is not a change.
//   2. After the paint, exactly one insert is allowed. It is an insert of message nodes whose signal is in its run or
//      in the next run. The signal is #catch-up-line leaving, when the line was shown before the first newer
//      message-node change and stayed shown until that run. When the line was not shown before that change, the signal
//      is the catch-up marker being set in that run, or in the next run when the refetch form holds: the insert's run
//      changes only re-renders and hidden nodes (`rewritten_changed` and `outside_shown` are 0), the marker is set in
//      the next run, and no visible change lies between the two runs. Between them the events may be only the insert's
//      frame and the scroll that lands in it. A rewrite in that run is still a finding, except a re-render the refetch
//      form allows.
//   3. That insert must also have exactly one scroll to the list's bottom in its frame, unless the list cannot scroll
//      at that frame: a frame whose recorded scroll height does not exceed its client height is at the bottom without a
//      scroll. The frame is the rendering update that paints the insert, bounded by the frame event of the insert's
//      run. A scroll belongs to the frame when the timeline records it after the insert and before that frame event: a
//      scroll the insert's run made, or a scroll event that the rendering update dispatches before the frame's callbacks
//      run. A scroll recorded after the frame event takes effect in a later frame, so the user sees it as a jump. A run
//      without a frame event has no frame, so no scroll belongs to its insert, and no frame fits. A frame without the
//      geometry fields (a recording from before the recorder kept them) never fits.
//      A second scroll in the frame, a scroll outside it, or a scroll more than one CSS px above the bottom is a
//      finding. One CSS px follows turn-engine.js's existing bottom geometry threshold.
//   4. When a marker event exists, every other change after the paint and through it is a finding, named with its kind:
//      an insert outside that run, a rewrite of an existing message node that counts under rule 6, another list change
//      (including a non-message element added to the list in the insert's run), or a scroll jump. Later list and scroll
//      changes do not count,
//      except an insert after the marker of a message the server held before the warm open (`catchUpIds`). Such an
//      insert is the finding `marker before catch-up end`, and it names its message ids in `held_after_marker`.
//      Without a marker event, the existing count continues. A change while the line is hidden is marked `hidden`. A
//      newer frame with neither the line shown before it nor the catch-up marker set at or before its run is a finding
//      for the missing completion signal.
//   5. Settled: the quiet window of quietMs starts when the last change, the completion signal and the mark's clearing
//      have all happened, and it passes with no change. The mark may clear after the line. A line or mark still shown
//      at boundMs, or a window that ends after boundMs, is a finding.
//   6. A rewrite of an existing message node is a change only when it changes what shows. A run whose
//      `rewritten_changed` is 0 holds only re-renders (the same id, text and box, with no round-button group added or
//      removed) and hidden nodes, so its rewrites do not count, and it is not a newer frame. A list event without
//      `rewritten_changed` (a recording from before the recorder counted it) counts all its rewrites, as its recorder
//      did. A changed rewrite is attributed to the event that caused it, read from the page's ids
//      (`rewritten_causes`). A cause above the open-time last event index (`lastEventIndex`), or a message id the
//      server did not hold before the open (`catchUpIds`), is a live update: the rewrite does not count. A cause the
//      server held before the open counts, except in the run of the allowed insert, where it is part of the catch-up
//      step. A rewrite with no cause counts in any run, and so does a rewrite whose node's text changed. A list event
//      without `rewritten_causes` (a recording from before the recorder named the causes) counts its rewrites as
//      unattributed.
//
// Times in the verdict are ms from the first paint, except paint_ms, which is the page's time of the paint.

const KIND_LABEL = {
  insert: 'inserts outside the completion run',
  rewrite: 'rewrites of existing message nodes',
  list: 'other list changes',
  scroll: 'scroll jumps',
};

// One CSS px follows turn-engine.js's existing bottom geometry threshold.
const BOTTOM_GAP_PX = 1;

function listAt(changes) {
  return changes.map((change) => change.at_ms).join(', ');
}

// Whether the insert at `index` is the refetch form of the allowed insert: its run changes only re-renders and hidden
// nodes, and the catch-up marker at `markerIndex` is set in the next run with no visible change between the two. The
// events between them may be only frame events and the scrolls that land in the insert's frame.
function refetchMarkerFollows(events, index, markerIndex) {
  const insert = events[index];
  if (markerIndex <= index || events[markerIndex].run !== insert.run + 1) return false;
  if (insert.rewritten_changed !== 0 || insert.outside_shown !== 0) return false;
  const frameIndex = events.findIndex((event) => event.kind === 'frame' && event.run === insert.run);
  for (let between = index + 1; between < markerIndex; between += 1) {
    const event = events[between];
    if (event.kind === 'frame') continue;
    if (event.kind === 'scroll' && between < frameIndex) continue;
    return false;
  }
  return true;
}

// Whether the list cannot scroll at a frame event: its recorded scroll height does not exceed its client height. A frame
// without the geometry fields never fits.
function listFits(frame) {
  return Number.isFinite(frame.scroll_height) && Number.isFinite(frame.client_height)
    && frame.scroll_height <= frame.client_height;
}

// The cause of a rewrite that a recording names no cause for: nothing attributes it, so it counts.
const UNATTRIBUTED = { event_index: null, message_id: null, text_changed: false };

// The rewritten nodes of a list event that change what shows (rule 6). A recording without `rewritten_changed` counts
// every rewrite, as its recorder did.
const changedRewrites = (event) => event.rewritten_changed ?? event.rewritten;

// How many rewrites of a run count (rule 6). A rewrite counts when its text changed or it has no cause. A cause is a
// live update when its event index is above lastEventIndex, or when its message is one the server did not hold before
// the open. A live update never counts. A pre-open cause counts unless the run is the allowed insert's run.
function countedRewrites(event, { allowedRun, lastEventIndex, heldIds }) {
  const causes = event.rewritten_causes ?? Array.from({ length: event.rewritten }, () => UNATTRIBUTED);
  if (causes.length !== event.rewritten) {
    throw new Error(`a run names ${causes.length} rewrite causes for ${event.rewritten} rewritten nodes`);
  }
  let counted = 0;
  for (const cause of causes) {
    if (cause.text_changed || (cause.event_index === null && cause.message_id === null)) {
      counted += 1;
      continue;
    }
    const preOpen = cause.event_index !== null
      ? cause.event_index <= lastEventIndex
      : heldIds.has(cause.message_id);
    if (preOpen && !allowedRun) counted += 1;
  }
  return counted;
}

function summarize(changes) {
  const parts = [];
  for (const kind of Object.keys(KIND_LABEL)) {
    const named = changes.filter((change) => change.kind === kind);
    if (named.length > 0) parts.push(`${named.length} ${KIND_LABEL[kind]} (at ${listAt(named)} ms)`);
  }
  return parts.join('; ');
}

// judge(record, { quietMs, boundMs, catchUpIds, lastEventIndex }) returns the verdict. `catchUpIds` lists the message
// ids the server held for the viewed session right before the warm open, and `lastEventIndex` is the index of its
// newest event then. It throws when the timeline has no paint of content.
export function judge(record, { quietMs, boundMs, catchUpIds, lastEventIndex }) {
  const { events } = record;
  const paintIndex = events.findIndex((event) => event.kind === 'paint');
  if (paintIndex === -1) throw new Error('the page painted no first message content');
  if (!Array.isArray(catchUpIds)) {
    throw new Error('judge needs catchUpIds, the message ids the server held before the warm open');
  }
  if (!Number.isInteger(lastEventIndex)) {
    throw new Error('judge needs lastEventIndex, the index of the newest event the server held before the warm open');
  }
  const heldBeforeOpen = new Set(catchUpIds);
  const paint = events[paintIndex];
  const rel = (t) => Math.round((t - paint.t) * 10) / 10;

  // The runs that hide the line. An insert in one of them is the allowed insert, if the line showed before it.
  const hideRuns = new Set(events.filter((event) => event.kind === 'line' && !event.shown).map((event) => event.run));
  // The runs that set the catch-up marker. When the line never showed before the first newer frame, an insert in one of
  // them is the allowed insert.
  const markerEvents = events.filter((event) => event.kind === 'catch_up' && event.done);
  const markerRuns = new Set(markerEvents.map((event) => event.run));
  const markerIndex = events.findIndex((event) => event.kind === 'catch_up' && event.done);

  let lineShown = false;
  let lineSeen = false;
  let firstNewerFrameSeen = false;
  let lineShownBeforeFirstNewerFrame = false;
  let lineEverShownBeforeFirstNewerFrame = false;
  let lineLeftBeforeAllowedInsert = false;
  let lineLeftAt = null;
  let markerShown = false;
  let markerSetByFirstNewerFrame = false;
  let markerSetBeforeAllowedInsert = false;
  let markerSetAt = null;
  let markShown = false;
  let markSeen = false;
  let markClearedAt = null;
  let allowedInsertAt = null;
  let allowedInsertEvent = null;
  let allowedInsertIndex = -1;
  // Whether the allowed insert completes in the next run, the refetch form.
  let refetchCompletes = false;
  const scrolls = [];
  const changes = [];
  // The post-marker inserts that hold a message the server held before the warm open.
  const heldAfterMarker = [];

  events.forEach((event, index) => {
    if (event.kind === 'line') {
      if (event.shown) {
        lineSeen = true;
        if (!firstNewerFrameSeen) lineEverShownBeforeFirstNewerFrame = true;
      } else {
        lineLeftAt = rel(event.t);
        if (firstNewerFrameSeen && allowedInsertAt === null && lineShownBeforeFirstNewerFrame) {
          lineLeftBeforeAllowedInsert = true;
        }
      }
      lineShown = event.shown;
      return;
    }
    if (event.kind === 'catch_up') {
      markerShown = event.done;
      if (event.done) {
        markerSetAt = rel(event.t);
        if (firstNewerFrameSeen && allowedInsertAt === null && !lineShownBeforeFirstNewerFrame) {
          markerSetBeforeAllowedInsert = true;
        }
      }
      return;
    }
    if (event.kind === 'mark') {
      if (event.shown) markSeen = true;
      else markClearedAt = rel(event.t);
      markShown = event.shown;
      return;
    }
    if (markerIndex !== -1 && index > markerIndex) {
      if (event.kind === 'list' && index > paintIndex) {
        const heldIds = event.inserted_ids.filter((id) => heldBeforeOpen.has(id));
        if (heldIds.length > 0) heldAfterMarker.push({ at_ms: rel(event.t), message_ids: heldIds });
      }
      return;
    }
    if (index <= paintIndex) return;
    if (event.kind === 'list') {
      // The line's state before this run: its own line transition comes after this event in the timeline.
      const shownBeforeRun = lineShown;
      const hiddenNow = !shownBeforeRun;
      const atMs = rel(event.t);
      if ((event.inserted > 0 || changedRewrites(event) > 0) && !firstNewerFrameSeen) {
        firstNewerFrameSeen = true;
        lineShownBeforeFirstNewerFrame = shownBeforeRun;
        markerSetByFirstNewerFrame = !lineEverShownBeforeFirstNewerFrame
          && (markerShown || markerRuns.has(event.run));
      }
      // Whether this run is the refetch form of the allowed insert, whose re-renders and hidden nodes are not changes.
      let refetchRun = false;
      if (event.inserted > 0) {
        const lineCompletes = lineShownBeforeFirstNewerFrame && !lineLeftBeforeAllowedInsert && shownBeforeRun
          && hideRuns.has(event.run);
        const markerCompletes = !lineEverShownBeforeFirstNewerFrame && !markerSetBeforeAllowedInsert
          && markerRuns.has(event.run);
        const nextRunCompletes = !lineEverShownBeforeFirstNewerFrame && !lineCompletes && !markerCompletes
          && allowedInsertAt === null && refetchMarkerFollows(events, index, markerIndex);
        if ((lineCompletes || markerCompletes || nextRunCompletes) && allowedInsertAt === null) {
          allowedInsertAt = atMs;
          allowedInsertEvent = event;
          allowedInsertIndex = index;
          refetchRun = nextRunCompletes;
          refetchCompletes = nextRunCompletes;
        } else {
          changes.push({ at_ms: atMs, kind: 'insert', hidden: hiddenNow, inserted: event.inserted });
        }
      }
      // A run of re-renders alone changes nothing shown, so its rewrites do not count (rule 6).
      if (changedRewrites(event) > 0 && !refetchRun) {
        const counted = countedRewrites(event, {
          allowedRun: allowedInsertEvent === event,
          lastEventIndex,
          heldIds: heldBeforeOpen,
        });
        if (counted > 0) changes.push({ at_ms: atMs, kind: 'rewrite', hidden: hiddenNow, keys: event.rewritten_keys });
      }
      if (event.outside.length > 0 && !refetchRun) {
        changes.push({ at_ms: atMs, kind: 'list', hidden: hiddenNow, targets: event.outside });
      }
      return;
    }
    if (event.kind === 'scroll') {
      // The paint run establishes the first screen's position; a later scroll may be the insert's bottom jump.
      if (event.run !== undefined && event.run === paint.run) return;
      scrolls.push({
        index,
        event,
        at_ms: rel(event.t),
        hidden: !lineShown,
        from: event.from,
        to: event.to,
      });
    }
  });

  // The insert's frame lies between the insert and the frame event of its run. A run with no frame event never
  // painted, so no scroll belongs to its frame, and its frame does not fit.
  let allowedScroll = null;
  let frameFits = false;
  if (allowedInsertEvent !== null) {
    const frameIndex = events.findIndex((event) => event.kind === 'frame' && event.run === allowedInsertEvent.run);
    const inFrame = frameIndex === -1
      ? []
      : scrolls.filter(({ index }) => index > allowedInsertIndex && index < frameIndex);
    allowedScroll = inFrame.find(({ event }) => Math.abs(event.bottom_gap_px) <= BOTTOM_GAP_PX) ?? null;
    frameFits = frameIndex !== -1 && listFits(events[frameIndex]);
  }
  for (const scroll of scrolls) {
    if (scroll === allowedScroll) continue;
    const { index, event, ...change } = scroll;
    changes.push({ ...change, kind: 'scroll' });
  }
  changes.sort((left, right) => left.at_ms - right.at_ms);

  const lastChangeAt = changes.length > 0 ? changes[changes.length - 1].at_ms : 0;
  const quietFrom = Math.max(
    lastChangeAt, allowedScroll?.at_ms ?? 0, lineLeftAt ?? 0, markClearedAt ?? 0, markerSetAt ?? 0,
  );
  const settledAt = lineShown || markShown ? null : quietFrom + quietMs;
  const settledWithinBound = settledAt !== null && settledAt <= boundMs ? settledAt : null;

  const reasons = [];
  if (changes.length > 0) {
    reasons.push(`the first screen changed ${changes.length} times after its first paint: ${summarize(changes)}`);
  }
  if (firstNewerFrameSeen && !lineShownBeforeFirstNewerFrame && !markerSetByFirstNewerFrame && !refetchCompletes) {
    reasons.push('missing completion signal: neither #catch-up-line was shown before the first newer frame nor the '
      + 'catch-up marker was set at or before it');
  }
  if (lineLeftBeforeAllowedInsert) {
    reasons.push('the completion line left before the one-step insert in its render run');
  }
  if (markerSetBeforeAllowedInsert) {
    reasons.push('the catch-up marker was set before the one-step insert in its render run');
  }
  if (heldAfterMarker.length > 0) {
    reasons.push(`marker before catch-up end: ${heldAfterMarker.length} inserts after the catch-up marker held `
      + `messages that the server had before the warm open (at ${listAt(heldAfterMarker)} ms)`);
  }
  if (allowedInsertEvent !== null && allowedScroll === null && !frameFits) {
    reasons.push('the one-step insert had no scroll to the bottom in its render frame');
  }
  const hidden = changes.filter((change) => change.hidden);
  if (hidden.length > 0) {
    reasons.push(`${hidden.length} changes while the completion line is hidden (at ${listAt(hidden)} ms)`);
  }
  if (lineShown) reasons.push('the completion line still shows at the bound');
  if (markShown) reasons.push('the completion mark still shows at the bound');
  if (settledWithinBound === null && !lineShown && !markShown) {
    reasons.push(`the screen did not settle within ${boundMs} ms of its first paint: its quiet window would end at `
      + `${settledAt} ms`);
  }

  return {
    paint_ms: paint.t,
    paint_kind: paint.paint_kind,
    settled_at_ms: settledWithinBound,
    changes_after_paint: changes.length,
    allowed_insert_ms: allowedInsertAt,
    allowed_scroll: allowedScroll === null ? null : {
      at_ms: allowedScroll.at_ms,
      association: allowedScroll.event.run === allowedInsertEvent.run ? 'same_run' : 'same_frame',
    },
    completion_line: { seen: lineSeen, shown_at_end: lineShown, left_at_ms: lineLeftAt },
    completion_marker: { set_at_ms: markerSetAt },
    completion_mark: { seen: markSeen, shown_at_end: markShown, cleared_at_ms: markClearedAt },
    held_after_marker: heldAfterMarker,
    changes,
    verdict: reasons.length === 0 ? 'settled' : 'finding',
    reasons,
  };
}
