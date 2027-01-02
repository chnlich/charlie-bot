// The first-screen check of an improve-ux side. It opens a session page from a warm profile, the way a returning user
// opens a session, and records what the first screen does from its first paint until the bound that ux.md sets.
//
//   IMPROVE_BROWSER=<pinned Chrome> CHARLIEBOT_ACCESS_KEY=<key> \
//     node dev/improve/ux-first-screen.mjs <base url> <view path> <sender session id> <out file>
//
// The view names the session as `?session=<id>`. The sender session is the one the relayed message comes from.
//
// For each window size of ux-input-profile.mjs, on a fresh profile of its own:
//   1. open the view, so the page's service worker stores a copy of the first screen in the profile;
//   2. relay one message from the sender session into the viewed session through the server's own relay route, and wait
//      for the runs it starts to finish, so the server holds events newer than the copy;
//   3. open the view again on the same profile at the same size, and record the first screen until the bound.
// The round end of the relayed run is written before the open: the open waits for its run_end event, read through the
// events route (readOpenState). The record names catch_up_ids, the ids of the messages the server holds for the viewed
// session, and last_event_index, the index of its newest event, both read right before the open. judge()
// (ux-first-screen-judge.mjs) applies the first-screen rule to each record.
//
// The recorder runs in the page before its first script. Its MutationObserver takes one run per callback. Each run
// records the change it makes to the message nodes of the chat list (`#messages`), with the data-message-id of each
// node it inserts, and for each node it rewrites whether the rewrite re-renders it unchanged (the same data-message-id,
// text content and box, with no round-button group added or removed) or changes what shows, not counting a node hidden
// through the run, and the event that caused it, read from the page: the event index of a round-button group the run
// added or removed in the node, else the node's data-message-id; and to the list's other
// elements, the first paint of message content (the stored copy, or the first rendered messages on a network open),
// each scroll position and its gap to the list's bottom, each show and hide of `#catch-up-line` and of
// `#freshness-mark`, each set and clear of the catch-up marker on the list (CATCH_UP_MARKER), and, for a run that
// inserts message nodes, the rendering update that paints it with the list's scroll position and its scroll and client
// heights. It keeps recording to the bound, so a change after a quiet window still lands in the timeline.
//
// The output is one JSON file with a record per size. Exit 0: every size settles with no finding. Exit 1: a size is a
// finding, a change that shows after the first paint (an insert, a rewrite that changes a node's text, box or
// round-button groups, another list change, or a scroll jump). A re-render that shows the same id, text, box and
// round-button groups is recorded but is not a finding.
// Exit 2: the check could not run (usage, a page that is not the app, a copy that was not stored, a warm open that did
// not paint from the copy, or a relay that added no event).

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { evaluate } from './live-page-facts.mjs';
import { judge } from './ux-first-screen-judge.mjs';
import { applyInputProfile, checkInputProfile, WINDOW_SIZES } from './ux-input-profile.mjs';
import { checkAppPage, launchChromeOnProfile, pinnedBrowser } from './ux-shot.mjs';

// The quiet window and the bound of the First screen section. judge() reads them; the recorder runs to BOUND_MS.
const QUIET_MS = 3000;
const BOUND_MS = 30000;

export { judge };

// Waits beyond the bound for the recorder to finish, for a page that paints late.
const RECORD_GRACE_MS = 60000;
const COPY_WAIT_MS = 30000;
const RUN_WAIT_MS = 600000;
const POLL_MS = 250;
const SESSION_MESSAGE_PATH = '/api/internal/session-message';
// The events route answers the page that ends at its `before` event index, and a `before` past the history's end names
// the newest page. It answers at most EVENTS_PAGE_LIMIT messages.
const EVENTS_PAGE_LIMIT = 200;
const NEWEST_BEFORE = Number.MAX_SAFE_INTEGER;
const RELAY_TEXT = 'ux first-screen check: one newer event for the stored copy';
// The run states that a run in flight holds; a run in any other state has ended.
const IN_FLIGHT = new Set(['queued', 'running']);
// The round's marker is a separator whose kind is not run_end: Everything hangs the round's button group on it, and a
// run_end separator carries none, so a run_end separator is not the marker.
const SEPARATOR_ROLE = 'separator';
const RUN_END_KIND = 'run_end';
// The catch-up marker: the attribute that the page sets on the chat list when catch-up ends, with the value that means
// it ended. The recorder reports each set and clear as a catch_up event, and the judge takes the set as the completion
// signal when #catch-up-line never shows before the first newer frame.
export const CATCH_UP_MARKER = { attribute: 'data-catch-up', value: 'done' };

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function sizeName({ width, height }) {
  return `${width}x${height}`;
}

function bootstrapPath(sessionId) {
  return `/api/sessions/${encodeURIComponent(sessionId)}/bootstrap`;
}

// Resolves when CHECK() is true. A check that stays false past TIMEOUT_MS fails with MESSAGE.
async function pollUntil(check, timeoutMs, message) {
  const deadline = Date.now() + timeoutMs;
  while (!(await check())) {
    if (Date.now() > deadline) throw new Error(message);
    await sleep(POLL_MS);
  }
}

// The recorder as the page runs it. It names no module binding, since the page evaluates its source alone.
// globalThis.__firstScreen holds the record: `events`, in the order the page made them, and `done`, which turns true
// once BOUND_MS has passed since the first paint of message content. Times are the page's performance.now() in ms.
//
// Event kinds (see ux-first-screen-judge.mjs for their meaning): paint, list, frame, scroll, line, mark, catch_up.
// A run is one MutationObserver callback, so the events one synchronous script run makes share a `run` id.
function recorder(boundMs, marker) {
  const record = { events: [], done: false };
  globalThis.__firstScreen = record;
  // A message node is an element that carries a message id or an event index, at any depth of the chat list. An
  // element that holds message nodes is a turn row or a segment of the list, so its messages count as the inserts.
  const NODES = '[data-message-id], [data-event-index]';
  const carriesMessage = (el) => el.matches(NODES) || el.querySelector(NODES) !== null;
  // The keys of the rewritten nodes a run event names, for a reader who checks that they are the same nodes.
  const REWRITE_KEYS_KEPT = 5;
  // A round-button group carries the event index of the event it acts on: a reply, or a round end.
  const ROUND_GROUP = '[data-round-event-index]';
  const at = () => Math.round(performance.now() * 10) / 10;
  const list = () => document.getElementById('messages');
  const line = () => document.getElementById('catch-up-line');
  const mark = () => document.getElementById('freshness-mark');
  const isShown = (el) => el !== null && !el.classList.contains('hidden');
  // The not-current mark shows while the page holds a stored copy, so it tells a copy paint from a network paint.
  const isCopyMark = (el) => isShown(el) && el.getAttribute('data-freshness') === 'not-current';
  const keyOf = (el) => (el.dataset.messageId !== undefined
    ? `id:${el.dataset.messageId}`
    : `index:${el.dataset.eventIndex}`);
  // A one-CSS-pixel gap is the existing turn engine's bottom threshold; scroll geometry rounds at CSS-pixel edges.
  const bottomGap = (container, top) => container.scrollHeight - container.clientHeight - top;
  // A short name for an element outside every message node: its tag, id and first class.
  const describe = (el) => `${el.tagName.toLowerCase()}${el.id ? `#${el.id}` : ''}`
    + `${el.classList.length > 0 ? `.${el.classList[0]}` : ''}`;
  // `.hidden` is display: none on the page, so a node inside a hidden element is hidden too.
  const isHidden = (el) => el.closest('.hidden') !== null;
  // A box in the list's content coordinates, so a scroll of the list alone moves no box.
  const boxOf = (el, container) => {
    const box = el.getBoundingClientRect();
    const frame = container.getBoundingClientRect();
    return [
      box.left - frame.left + container.scrollLeft,
      box.top - frame.top + container.scrollTop,
      box.width,
      box.height,
    ];
  };
  // The text a message node shows of its own. A round-button group's labels belong to the group, whose attach is an
  // event of its own, so they are not the node's text.
  const textOf = (el) => {
    if (el.querySelector(ROUND_GROUP) === null) return el.textContent;
    const copy = el.cloneNode(true);
    for (const group of copy.querySelectorAll(ROUND_GROUP)) group.remove();
    return copy.textContent;
  };
  // The round-button groups a message node carries, as serialized HTML, so an identical replacement of a group stays a
  // re-render while adding, removing or changing a group counts as a change even in a fixed-height row.
  const groupsOf = (el) => [...el.querySelectorAll(ROUND_GROUP)].map((group) => group.outerHTML);
  // The state a run keeps of a message node for the next run: the node, its data-message-id, its text, its box, its
  // round-button groups and whether it is hidden.
  const stateOf = (el, container) => ({
    el,
    id: el.dataset.messageId,
    text: textOf(el),
    box: boxOf(el, container),
    groups: groupsOf(el),
    hidden: isHidden(el),
  });
  // The event indexes of the round-button groups that a child-list change adds or removes, each named by its group.
  const groupEvents = (rec) => {
    const indexes = [];
    for (const el of [...rec.addedNodes, ...rec.removedNodes]) {
      if (el.nodeType !== Node.ELEMENT_NODE) continue;
      const groups = el.matches(ROUND_GROUP) ? [el] : el.querySelectorAll(ROUND_GROUP);
      for (const group of groups) indexes.push(Number(group.dataset.roundEventIndex));
    }
    return indexes;
  };
  // A re-render keeps the same data-message-id, text content, box geometry and round-button groups: a group shows or
  // hides its buttons even when the node's box does not grow (a fixed-height row), while replacing a node or group with
  // the same round-button groups keeps it a re-render.
  const isRerender = (before, after) => before.id !== undefined && before.id === after.id
    && before.text === after.text && before.box.every((value, i) => value === after.box[i])
    && before.groups.length === after.groups.length
    && before.groups.every((group, i) => group === after.groups[i]);
  let run = 0;
  // The message nodes the list held after the previous run, by key, each with the state stateOf gives it.
  let known = new Map();
  // The direct children of the list that hold no message node and are hidden, after the previous run.
  let hiddenChildren = new Set();
  let paintAt = null;
  let lineShown = false;
  let markShown = false;
  let catchUpDone = false;
  // The list's scroll position after the last run, so a scroll a run made is not recorded again as a scroll.
  let lastTop = 0;

  new MutationObserver((batch) => {
    run += 1;
    const t = at();
    const container = list();
    if (container !== null) {
      const current = new Map();
      for (const el of container.querySelectorAll(NODES)) {
        const key = keyOf(el);
        if (!current.has(key)) current.set(key, el);
      }
      // A key whose node a record touches (a node or a part of it changed) is a rewrite. A change outside every node
      // is a list change. `outside` maps each name to whether an element of that name shows through the run. An outside
      // element is hidden through the run only when it is a direct child of the list that is hidden now and was hidden
      // after the previous run, or that the run added hidden; any deeper change to an outside element shows.
      const touched = new Set();
      // The round-button events that a run added or removed in each message node, by the node's key.
      const causeEvents = new Map();
      // A list-level replacement can add or remove a whole message subtree. Those mutation records have the list as
      // their target, so find each group under the changed subtree and attribute it to its nearest message node.
      const noteGroupEventsInSubtree = (el) => {
        const groups = el.matches(ROUND_GROUP) ? [el] : el.querySelectorAll(ROUND_GROUP);
        for (const group of groups) {
          const node = group.closest(NODES);
          if (node === null) continue;
          const key = keyOf(node);
          causeEvents.set(key, [...(causeEvents.get(key) ?? []), Number(group.dataset.roundEventIndex)]);
        }
      };
      const outside = new Map();
      const noteOutside = (el, hiddenThrough) => {
        const name = describe(el);
        outside.set(name, outside.get(name) === true || !hiddenThrough);
      };
      for (const rec of batch) {
        if (!container.contains(rec.target)) continue;
        // The catch-up marker changes no visible content of the list, so its change is the catch_up event below.
        if (rec.target === container && rec.type === 'attributes' && rec.attributeName === marker.attribute) continue;
        // A child-list change on the list names it only through the elements that are not message nodes. The message
        // nodes it adds or removes are the inserts and rewrites that the key comparison below counts.
        if (rec.target === container && rec.type === 'childList') {
          for (const el of rec.addedNodes) {
            if (el.nodeType !== Node.ELEMENT_NODE) continue;
            if (!carriesMessage(el)) noteOutside(el, isHidden(el));
            else noteGroupEventsInSubtree(el);
          }
          for (const el of rec.removedNodes) {
            if (el.nodeType !== Node.ELEMENT_NODE) continue;
            if (!carriesMessage(el)) noteOutside(el, hiddenChildren.has(el));
            else noteGroupEventsInSubtree(el);
          }
          continue;
        }
        const host = rec.target.nodeType === Node.ELEMENT_NODE ? rec.target : rec.target.parentElement;
        const node = host === container ? null : host.closest(NODES);
        if (node !== null && container.contains(node)) {
          touched.add(keyOf(node));
          const indexes = rec.type === 'childList' ? groupEvents(rec) : [];
          if (indexes.length > 0) {
            const key = keyOf(node);
            causeEvents.set(key, [...(causeEvents.get(key) ?? []), ...indexes]);
          }
        } else {
          noteOutside(host, false);
        }
      }
      const containerChanged = outside.size > 0;
      let outsideShown = 0;
      for (const shown of outside.values()) {
        if (shown) outsideShown += 1;
      }
      const next = new Map();
      for (const [key, el] of current) next.set(key, stateOf(el, container));
      let inserted = 0;
      let rewritten = 0;
      let rerendered = 0;
      let changed = 0;
      const rewrittenKeys = [];
      const rewrittenCauses = [];
      const insertedIds = [];
      for (const [key, el] of current) {
        if (known.has(key)) continue;
        inserted += 1;
        if (el.dataset.messageId !== undefined) insertedIds.push(el.dataset.messageId);
      }
      // The cause of a rewrite, read from the page: the smallest event index of the round-button groups that the run
      // added or removed in the node, so a node that holds a pre-open event is not taken as live; else the message id
      // of a node that still shows; else none. A node that is gone counts as a change of its text.
      const causeOf = (key, before, after) => {
        const indexes = causeEvents.get(key);
        return {
          event_index: indexes === undefined ? null : Math.min(...indexes),
          message_id: indexes === undefined && after !== undefined && after.id !== undefined ? after.id : null,
          text_changed: after === undefined || before.text !== after.text,
        };
      };
      // A node is rewritten when it is gone, replaced by another element with its key, or touched in this run. It is a
      // re-render when it is still there with the same id, text and box. It changes what shows unless it is hidden
      // through the run: hidden before the run and after it, or gone while hidden.
      for (const [key, before] of known) {
        const after = next.get(key);
        if (after !== undefined && after.el === before.el && !touched.has(key)) continue;
        rewritten += 1;
        if (rewrittenKeys.length < REWRITE_KEYS_KEPT) rewrittenKeys.push(key);
        rewrittenCauses.push(causeOf(key, before, after));
        if (after !== undefined && isRerender(before, after)) rerendered += 1;
        else if (!before.hidden || (after !== undefined && !after.hidden)) changed += 1;
      }
      known = next;
      hiddenChildren = new Set();
      for (const child of container.children) {
        if (!carriesMessage(child) && isHidden(child)) hiddenChildren.add(child);
      }
      if (inserted > 0) {
        // The next rendering update runs the callback before it paints this run. A scroll that reaches the list before
        // the callback runs is in the frame that paints the run; the judge reads that order from the timeline. The frame
        // carries the list's scroll position and its scroll and client heights at that update, which the judge reads
        // for a list that cannot scroll.
        const frameRun = run;
        requestAnimationFrame(() => {
          const shown = list();
          record.events.push({
            t: at(),
            run: frameRun,
            kind: 'frame',
            scroll_top: shown.scrollTop,
            scroll_height: shown.scrollHeight,
            client_height: shown.clientHeight,
          });
        });
      }
      if (inserted > 0 || rewritten > 0 || containerChanged) {
        record.events.push({
          t,
          run,
          kind: 'list',
          inserted,
          inserted_ids: insertedIds,
          rewritten,
          rewritten_keys: rewrittenKeys,
          rewritten_causes: rewrittenCauses,
          rewritten_rerender: rerendered,
          rewritten_changed: changed,
          outside: [...outside.keys()].slice(0, REWRITE_KEYS_KEPT),
          outside_shown: outsideShown,
        });
      }
      if (paintAt === null && current.size > 0) {
        paintAt = t;
        record.events.push({ t, run, kind: 'paint', paint_kind: isCopyMark(mark()) ? 'copy' : 'network' });
      }
      // A position the run left is the run's own scroll, so it belongs to the run's events.
      const top = container.scrollTop;
      if (top !== lastTop) {
        record.events.push({
          t,
          run,
          kind: 'scroll',
          from: lastTop,
          to: top,
          bottom_gap_px: bottomGap(container, top),
        });
        lastTop = top;
      }
    }
    const lineNow = isShown(line());
    if (lineNow !== lineShown) {
      lineShown = lineNow;
      record.events.push({ t, run, kind: 'line', shown: lineNow });
    }
    const markNow = isShown(mark());
    if (markNow !== markShown) {
      markShown = markNow;
      record.events.push({ t, run, kind: 'mark', shown: markNow });
    }
    const markerChanged = container !== null && batch.some((rec) => rec.target === container
      && rec.type === 'attributes' && rec.attributeName === marker.attribute);
    const catchUpNow = container !== null && container.getAttribute(marker.attribute) === marker.value;
    if (markerChanged && catchUpNow !== catchUpDone) {
      catchUpDone = catchUpNow;
      record.events.push({ t, run, kind: 'catch_up', done: catchUpNow });
    }
  }).observe(document, { subtree: true, childList: true, attributes: true, characterData: true });

  // A scroll of the list that no run took: a run already accounts for the position it leaves.
  document.addEventListener('scroll', (event) => {
    const container = list();
    if (container === null || event.target !== container || container.scrollTop === lastTop) return;
    record.events.push({
      t: at(),
      kind: 'scroll',
      from: lastTop,
      to: container.scrollTop,
      bottom_gap_px: bottomGap(container, container.scrollTop),
    });
    lastTop = container.scrollTop;
  }, true);

  // A timer, not a frame callback, so the bound passes even when the page draws no frame.
  const timer = setInterval(() => {
    if (paintAt !== null && performance.now() >= paintAt + boundMs) {
      record.done = true;
      clearInterval(timer);
    }
  }, 25);
}

// Installs the recorder on the page of `send`, to run before the page's first navigation.
export function installRecorder(send, boundMs) {
  return send('Page.addScriptToEvaluateOnNewDocument', {
    source: `(${recorder})(${boundMs}, ${JSON.stringify(CATCH_UP_MARKER)});`,
  });
}

// Resolves to the record once the recorder reports it done. A page that paints no message content fails after
// TIMEOUT_MS.
export async function readRecord(send, timeoutMs) {
  await pollUntil(
    () => evaluate(send, 'globalThis.__firstScreen?.done === true'),
    timeoutMs,
    `the page painted no first message content, or its bound did not pass, within ${timeoutMs} ms`,
  );
  return evaluate(send, 'globalThis.__firstScreen');
}

// Whether the page's caches hold an entry for PATHNAME, which is the page's stored copy of that answer.
export function cacheHoldsPath(send, pathname) {
  return evaluate(send, `(async () => {
    for (const name of await caches.keys()) {
      const cache = await caches.open(name);
      for (const request of await cache.keys()) {
        if (new URL(request.url).pathname === ${JSON.stringify(pathname)}) return true;
      }
    }
    return false;
  })()`, true);
}

async function getJson(ctx, pathname) {
  const response = await fetch(new URL(pathname, ctx.baseUrl), { headers: { authorization: `Bearer ${ctx.key}` } });
  if (!response.ok) throw new Error(`GET ${pathname} answered ${response.status}`);
  return response.json();
}

async function eventCount(ctx) {
  const boot = await getJson(ctx, bootstrapPath(ctx.sessionId));
  if (!Number.isInteger(boot.event_count)) throw new Error('the session bootstrap names no event_count');
  return boot.event_count;
}

// The ids of the messages that the viewed session holds, read page by page through its events route, newest first. A
// message with no id renders no data-message-id, so no page element can match it, and it is left out.
export async function catchUpIdsOf(ctx) {
  const ids = [];
  let before = NEWEST_BEFORE;
  for (;;) {
    const page = await getJson(
      ctx,
      `/api/sessions/${encodeURIComponent(ctx.sessionId)}/events?before=${before}&limit=${EVENTS_PAGE_LIMIT}`,
    );
    if (!Array.isArray(page.messages) || typeof page.has_more !== 'boolean') {
      throw new Error('the session events page names no messages or has_more');
    }
    for (const message of page.messages) {
      if (typeof message.id === 'string' && message.id !== '') ids.push(message.id);
    }
    if (!page.has_more) return ids;
    if (!Number.isInteger(page.next_before)) throw new Error('the session events page names no next_before');
    before = page.next_before;
  }
}

// Every run of the viewed session, read through each page. The newest-first order puts a run with no start time (a
// queued run that never launched) after every started run, so a page of the newest runs can leave it out.
async function runsOf(ctx) {
  const runs = [];
  let cursor = null;
  for (;;) {
    const cursorParam = cursor === null ? '' : `&cursor=${encodeURIComponent(cursor)}`;
    const page = await getJson(
      ctx,
      `/api/sessions/${encodeURIComponent(ctx.sessionId)}/runs?order=desc&limit=500${cursorParam}`,
    );
    runs.push(...page.items);
    if (page.next_cursor === null) return runs;
    cursor = page.next_cursor;
  }
}

// Relays one message from the sender session into the viewed session, then waits for the runs the relay starts. A run
// still in flight at WAIT_MS fails the check and is named in the error.
export async function relayNewerEvent(ctx, waitMs) {
  const knownRuns = new Set((await runsOf(ctx)).map((run) => run.id));
  const response = await fetch(new URL(SESSION_MESSAGE_PATH, ctx.baseUrl), {
    method: 'POST',
    headers: {
      authorization: `Bearer ${ctx.key}`,
      'content-type': 'application/json',
      'x-charliebot-caller-session': ctx.senderSession,
    },
    body: JSON.stringify({
      target_session_id: ctx.sessionId,
      content: RELAY_TEXT,
    }),
  });
  if (!response.ok) throw new Error(`the relay answered ${response.status}: ${await response.text()}`);
  const deadline = Date.now() + waitMs;
  for (;;) {
    const inFlight = (await runsOf(ctx)).filter((run) => !knownRuns.has(run.id) && IN_FLIGHT.has(run.state));
    if (inFlight.length === 0) return;
    if (Date.now() >= deadline) {
      const named = inFlight.map((run) => `${run.id} (${run.state})`).join(', ');
      throw new Error(`the run that the relay started did not finish within ${waitMs} ms: ${named}`);
    }
    await sleep(POLL_MS);
  }
}

// The index of the round marker that the relayed run writes: the first separator at or above `firstIndex`, the first
// index the relay wrote, whose kind is not run_end. Polled through the events route's newest page, since the server
// writes the round's marker after the run leaves its in-flight states. Fails by name after `waitMs`.
export async function awaitRoundEnd(ctx, firstIndex, waitMs) {
  const deadline = Date.now() + waitMs;
  for (;;) {
    const page = await getJson(
      ctx,
      `/api/sessions/${encodeURIComponent(ctx.sessionId)}/events?before=${NEWEST_BEFORE}&limit=${EVENTS_PAGE_LIMIT}`,
    );
    if (!Array.isArray(page.messages)) throw new Error('the session events page names no messages');
    let roundEnd = null;
    for (const message of page.messages) {
      const atOrAbove = Number.isInteger(message.event_index) && message.event_index >= firstIndex;
      const marker = message.role === SEPARATOR_ROLE && message.kind !== RUN_END_KIND;
      if (marker && atOrAbove && (roundEnd === null || message.event_index < roundEnd)) {
        roundEnd = message.event_index;
      }
    }
    if (roundEnd !== null) return roundEnd;
    if (Date.now() >= deadline) {
      throw new Error(`the relayed run wrote no round marker at or above event ${firstIndex} within ${waitMs} ms`);
    }
    await sleep(POLL_MS);
  }
}

// The server's state right before the warm open: the relayed run's round end, the ids of the messages held, and the
// index of the newest event. The open starts after the round end is written, so the round end is in the open's replay
// and not a live frame after its subscription.
export async function readOpenState(ctx, firstIndex, waitMs) {
  const roundEndIndex = await awaitRoundEnd(ctx, firstIndex, waitMs);
  const catchUpIds = await catchUpIdsOf(ctx);
  const lastEventIndex = (await eventCount(ctx)) - 1;
  return { roundEndIndex, catchUpIds, lastEventIndex };
}

// Opens the view on a fresh profile at SIZE, so the page's service worker stores its copy of the first screen.
async function storeCopy(ctx, size, profile) {
  const browser = await launchChromeOnProfile(ctx.binary, profile);
  try {
    const page = await browser.openUnguardedPage({ origin: ctx.origin, key: ctx.key });
    try {
      await applyInputProfile(page.send, size);
      const status = await page.navigate(ctx.url);
      await checkInputProfile(page.send, size);
      await checkAppPage(page.send, ctx.url, status);
      await pollUntil(
        () => cacheHoldsPath(page.send, bootstrapPath(ctx.sessionId)),
        COPY_WAIT_MS,
        'the page stored no copy of its first screen in the profile',
      );
    } finally {
      await page.close();
    }
  } finally {
    await browser.close();
  }
}

// Opens the view on the profile that storeCopy filled, at SIZE, and returns the record of the first screen.
async function openWarm(ctx, size, profile) {
  const browser = await launchChromeOnProfile(ctx.binary, profile);
  try {
    const page = await browser.openUnguardedPage({ origin: ctx.origin, key: ctx.key });
    try {
      await applyInputProfile(page.send, size);
      await installRecorder(page.send, BOUND_MS);
      const status = await page.navigate(ctx.url);
      await checkInputProfile(page.send, size);
      await checkAppPage(page.send, ctx.url, status);
      return await readRecord(page.send, BOUND_MS + RECORD_GRACE_MS);
    } finally {
      await page.close();
    }
  } finally {
    await browser.close();
  }
}

// Runs the three steps for one size. The profile is a fresh path of this run, removed when the size ends.
async function checkSize(ctx, size) {
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'ux-first-screen-'));
  try {
    await storeCopy(ctx, size, profile);
    const before = await eventCount(ctx);
    await relayNewerEvent(ctx, RUN_WAIT_MS);
    const after = await eventCount(ctx);
    if (after <= before) {
      throw new Error(`the relay left the server at ${after} events, not above the copy's ${before}`);
    }
    // The server's state as the warm open starts. The judge applies the held ids as the catch-up bound, and the
    // newest event index to attribute each rewrite.
    const open = await readOpenState(ctx, before, RUN_WAIT_MS);
    const record = await openWarm(ctx, size, profile);
    const paint = record.events.find((event) => event.kind === 'paint');
    if (paint.paint_kind !== 'copy') {
      throw new Error('the warm open did not paint from the stored copy: its first message came from the network');
    }
    return {
      size: sizeName(size),
      events_before_relay: before,
      events_after_relay: after,
      round_end_event_index: open.roundEndIndex,
      last_event_index: open.lastEventIndex,
      catch_up_ids: open.catchUpIds,
      ...judge(record, {
        quietMs: QUIET_MS,
        boundMs: BOUND_MS,
        catchUpIds: open.catchUpIds,
        lastEventIndex: open.lastEventIndex,
      }),
      events: record.events,
    };
  } finally {
    fs.rmSync(profile, { recursive: true, force: true });
  }
}

// The side's exit status for the sizes' verdicts: 1 when a size is a finding, else 0.
export function exitStatusOf(sizes) {
  return sizes.some((result) => result.verdict === 'finding') ? 1 : 0;
}

// The command: runs the check at each window size and writes the timeline file. Returns the exit status.
export async function main(argv) {
  const [baseUrl, view, senderSession, outFile, ...rest] = argv;
  if (!baseUrl || !view || !senderSession || !outFile || rest.length > 0) {
    console.error('usage: ux-first-screen.mjs <base url> <view path> <sender session id> <out file>');
    return 2;
  }
  try {
    const key = process.env.CHARLIEBOT_ACCESS_KEY;
    if (!key) throw new Error('CHARLIEBOT_ACCESS_KEY is not set');
    const sessionId = new URL(view, baseUrl).searchParams.get('session');
    if (!sessionId) throw new Error('the view path names no session; it needs ?session=<id>');
    const ctx = {
      binary: pinnedBrowser(),
      baseUrl,
      origin: new URL(baseUrl).origin,
      key,
      url: `${baseUrl}${view}`,
      sessionId,
      senderSession,
    };
    const sizes = [];
    for (const size of WINDOW_SIZES) sizes.push(await checkSize(ctx, size));
    fs.mkdirSync(path.dirname(outFile), { recursive: true });
    fs.writeFileSync(outFile, `${JSON.stringify({ view, quiet_ms: QUIET_MS, bound_ms: BOUND_MS, sizes }, null, 2)}\n`);
    for (const result of sizes) {
      const detail = result.reasons.length > 0 ? `: ${result.reasons.join('; ')}` : '';
      console.log(`ux-first-screen: ${view} at ${result.size} is ${result.verdict}${detail}`);
    }
    console.log(`ux-first-screen: wrote ${outFile}`);
    return exitStatusOf(sizes);
  } catch (error) {
    console.error(`ux-first-screen: ${view}: ${error.message}`);
    return 2;
  }
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) {
  process.exitCode = await main(process.argv.slice(2));
}
