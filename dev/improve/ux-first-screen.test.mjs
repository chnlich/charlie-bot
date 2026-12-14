// The first-screen verdict on real recorded timelines. The fixture,
// fixtures/ux-first-screen/timeline-c22eda4de2.json, is the timeline that first-screen-side.sh wrote on host3 at
// origin/main c22eda4de2: the side's output is
// ~/improve/ux/evidence/20261205T0538Z-firstscreen-scroll-amend/side-output-20261205T054535Z-PaSorO. Each case takes
// that timeline's 1536x900 events and edits only what its name says. That timeline predates the frame events, so the
// cases here judge only what it records about inserts, rewrites and the completion line. The insert-and-scroll cases
// record their own pages in the pinned Chrome (ux-shot-browser.test.mjs).

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { catchUpIdsOf, exitStatusOf, readOpenState, relayNewerEvent } from './ux-first-screen.mjs';
import { judge } from './ux-first-screen-judge.mjs';

const QUIET_MS = 3000;
const BOUND_MS = 30000;
const FIXTURE = path.join(
  path.dirname(fileURLToPath(import.meta.url)),
  'fixtures',
  'ux-first-screen',
  'timeline-c22eda4de2.json',
);

const recorded = JSON.parse(fs.readFileSync(FIXTURE, 'utf8'));
const recordedEvents = recorded.sizes.find((size) => size.size === '1536x900').events;
const ROUND4_FIXTURE = path.join(
  path.dirname(fileURLToPath(import.meta.url)),
  'fixtures',
  'ux-first-screen',
  'round4-long-session-699327acea.json',
);
const round4Recording = JSON.parse(fs.readFileSync(ROUND4_FIXTURE, 'utf8'));
const paintIndex = recordedEvents.findIndex((event) => event.kind === 'paint');
const lineLeave = recordedEvents.find((event) => event.kind === 'line' && !event.shown);
const leaveRun = lineLeave.run;

// The newest event the server held right before the warm open in these timelines: the relayed run's round end, 124.
const OPEN_LAST_EVENT_INDEX = 124;
const judgeEvents = (events, catchUpIds = [], lastEventIndex = OPEN_LAST_EVENT_INDEX) => judge(
  { events },
  { quietMs: QUIET_MS, boundMs: BOUND_MS, catchUpIds, lastEventIndex },
);
const countKind = (verdict, kind) => verdict.changes.filter((change) => change.kind === kind).length;
const paint = { t: 0, run: 1, kind: 'paint', paint_kind: 'copy' };
const markerCatchUp = (t = 12, run = 2) => ({ t, run, kind: 'catch_up', done: true });
const allowedCatchUp = () => [
  paint,
  {
    t: 10,
    run: 2,
    kind: 'list',
    inserted: 1,
    rewritten: 0,
    rewritten_keys: [],
    outside: [],
    inserted_ids: ['allowed-insert'],
  },
  { t: 11, run: 2, kind: 'scroll', from: 0, to: 400, bottom_gap_px: 0 },
  markerCatchUp(),
  { t: 13, run: 2, kind: 'frame' },
];

// The message ids the server held for the viewed session right before the warm open. An insert after the catch-up
// marker of one of them is a message the server already had when the open started, so the marker came too early.
const HELD_IDS = ['held-message-1', 'held-message-2'];
const listInsert = (t, run, insertedIds) => ({
  t,
  run,
  kind: 'list',
  inserted: insertedIds.length,
  rewritten: 0,
  rewritten_keys: [],
  outside: [],
  inserted_ids: insertedIds,
});

// The recording predates the recorder's list-level naming: its `outside` entries name #messages for each insert's own
// list record, so its list changes are not counted here. The rewrites, scroll jumps and inserts it names are unchanged.
test('the recorded timeline is a finding that names each change with its kind, and no insert is allowed', () => {
  const verdict = judgeEvents(recordedEvents);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
  assert.equal(countKind(verdict, 'rewrite'), 13);
  assert.equal(countKind(verdict, 'scroll'), 5);
  assert.equal(countKind(verdict, 'insert'), 2);
});

// The real timeline also has inserts that landed while the line was hidden and other list changes, so removing only
// its rewrites and scroll jumps would leave findings. This case removes every change after the paint.
test('the same timeline with no change after its paint settles', () => {
  const events = recordedEvents.filter((event, index) => index <= paintIndex
    || event.kind === 'line' || event.kind === 'mark');
  const verdict = judgeEvents(events);
  assert.equal(verdict.verdict, 'settled');
  assert.equal(verdict.changes_after_paint, 0);
});

test('one insert with no completion line shown is a finding', () => {
  // The real paint, then the timeline's first change after it made into one insert, with no line or mark events.
  const change = recordedEvents.find((event, index) => index > paintIndex && event.kind === 'list');
  const insert = { ...change, inserted: 1, rewritten: 0, rewritten_keys: [] };
  const verdict = judgeEvents([...recordedEvents.slice(0, paintIndex + 1), insert]);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
  assert.deepEqual(verdict.changes.map((change) => change.kind), ['insert']);
  assert.ok(verdict.reasons.some((reason) => reason.startsWith('missing completion signal')));
});

// The completion step alone, as the page makes it: the line shows from the paint, and one run inserts the missed
// message, scrolls to the bottom and hides the line. The frame paints that run. Nothing else changes, so the side
// exits 0. A second scroll after the frame is a jump, and the side exits 1.
const completionStep = (...later) => [
  paint,
  { t: 0, run: 1, kind: 'line', shown: true },
  {
    t: 10,
    run: 2,
    kind: 'list',
    inserted: 1,
    rewritten: 0,
    rewritten_keys: [],
    outside: [],
    inserted_ids: ['allowed-insert'],
  },
  { t: 10, run: 2, kind: 'scroll', from: 0, to: 400, bottom_gap_px: 0 },
  { t: 10, run: 2, kind: 'line', shown: false },
  { t: 12, run: 2, kind: 'frame', scroll_top: 400, scroll_height: 900, client_height: 500 },
  ...later,
];
test('a warm open whose only change is the completion step exits 0, and a scroll jump after it exits 1', () => {
  const settled = judgeEvents(completionStep());
  assert.equal(settled.verdict, 'settled');
  assert.equal(settled.allowed_insert_ms, 10);
  assert.equal(exitStatusOf([settled]), 0);
  const jump = judgeEvents(completionStep({ t: 20, run: 3, kind: 'scroll', from: 400, to: 300, bottom_gap_px: 120 }));
  assert.equal(jump.verdict, 'finding');
  assert.equal(countKind(jump, 'scroll'), 1);
  assert.equal(exitStatusOf([jump]), 1);
});

test('the copy paint at 144.7 ms follows a placeholder at 80 ms', () => {
  const placeholder = recordedEvents.find((event, index) => index < paintIndex && event.kind === 'list');
  const copyPaint = recordedEvents[paintIndex];
  const verdict = judgeEvents([
    { ...placeholder, t: 80 },
    { ...copyPaint, t: 144.7 },
  ]);
  assert.equal(verdict.paint_ms, 144.7);
  assert.equal(verdict.paint_kind, 'copy');
  assert.equal(verdict.changes_after_paint, 0);
});

test('a newer frame with no line shown is missing its completion signal even if the line appears later', () => {
  const firstFrame = recordedEvents.find((event, index) => index > paintIndex
    && event.kind === 'list' && event.inserted > 0);
  const laterLine = recordedEvents.find((event) => event.kind === 'line' && event.shown);
  const verdict = judgeEvents([
    ...recordedEvents.slice(0, paintIndex + 1),
    { ...firstFrame, t: firstFrame.t },
    { ...laterLine, t: firstFrame.t + 1, run: firstFrame.run + 1 },
  ]);
  assert.equal(verdict.verdict, 'finding');
  assert.ok(verdict.reasons.some((reason) => reason.startsWith('missing completion signal')));
});

test('a line that hides after the first newer frame cannot return for a later allowed insert', () => {
  const firstFrame = recordedEvents.find((event, index) => index > paintIndex
    && event.kind === 'list' && event.inserted > 0);
  const showLine = recordedEvents.find((event) => event.kind === 'line' && event.shown);
  const leaveLine = recordedEvents.find((event) => event.kind === 'line' && !event.shown);
  const laterInsert = recordedEvents.find((event) => event.kind === 'list' && event.run === leaveRun);
  const verdict = judgeEvents([
    ...recordedEvents.slice(0, paintIndex + 1),
    { ...showLine, t: firstFrame.t - 1, run: firstFrame.run - 1 },
    { ...firstFrame, t: firstFrame.t },
    { ...leaveLine, t: firstFrame.t + 1, run: firstFrame.run + 1 },
    { ...showLine, t: firstFrame.t + 2, run: firstFrame.run + 2 },
    { ...laterInsert, inserted: 1, rewritten: 0, rewritten_keys: [], t: firstFrame.t + 3, run: firstFrame.run + 3 },
    { ...leaveLine, t: firstFrame.t + 3, run: firstFrame.run + 3 },
  ]);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
  assert.ok(verdict.reasons.some((reason) => reason.includes('left before the one-step insert')));
});

// A fake session server: the runs it holds come back newest first, four to a page, with next_cursor for the rest. The
// relay appends its run, which has no start time, so it sorts after every started run. The page size is below the
// recorder's limit, so a reader must follow next_cursor to see the relayed run.
async function fakeSessionServer(startedRuns, relayedRun) {
  const runs = [...startedRuns];
  const server = http.createServer((request, response) => {
    const send = (status, body) => {
      response.writeHead(status, { 'content-type': 'application/json' });
      response.end(JSON.stringify(body));
    };
    const url = new URL(request.url, 'http://127.0.0.1');
    if (request.method === 'POST' && url.pathname === '/api/internal/session-message') {
      request.resume();
      request.on('end', () => {
        runs.push(relayedRun);
        send(200, { status: 'accepted' });
      });
      return;
    }
    if (request.method === 'GET' && /\/api\/sessions\/[^/]+\/runs$/.test(url.pathname)) {
      const start = Number(url.searchParams.get('cursor') ?? 0);
      const size = Math.min(Number(url.searchParams.get('limit')), 4);
      const next = start + size < runs.length ? String(start + size) : null;
      send(200, { items: runs.slice(start, start + size), next_cursor: next });
      return;
    }
    send(404, { detail: 'not in the fake server' });
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return { server, baseUrl: `http://127.0.0.1:${server.address().port}` };
}

test('the relay wait sees a queued run that never started, on a later page, and names it', async () => {
  const startedRuns = Array.from({ length: 5 }, (_, index) => ({
    id: `started-${index}`,
    state: 'finished',
    started_at: `2026-12-05T00:0${index}:00.000000Z`,
  }));
  const relayedRun = { id: 'relayed-queued-run', state: 'queued', started_at: null };
  const { server, baseUrl } = await fakeSessionServer(startedRuns, relayedRun);
  try {
    const ctx = { baseUrl, key: 'test-key', sessionId: 'viewed-session', senderSession: 'sender-session' };
    await assert.rejects(relayNewerEvent(ctx, 0), (error) => error.message.includes('relayed-queued-run (queued)'));
  } finally {
    server.close();
  }
});

// A fake events route: the session's messages, oldest first, answered as the server answers a page. `before` names the
// index that the page ends at, and a page holds at most four messages here, so a reader must follow next_before.
async function fakeEventsServer(messageIds) {
  const server = http.createServer((request, response) => {
    const url = new URL(request.url, 'http://127.0.0.1');
    if (request.method !== 'GET' || !/\/api\/sessions\/[^/]+\/events$/.test(url.pathname)) {
      response.writeHead(404);
      response.end();
      return;
    }
    const end = Math.min(Number(url.searchParams.get('before')), messageIds.length);
    const start = Math.max(0, end - Math.min(Number(url.searchParams.get('limit')), 4));
    const page = {
      messages: messageIds.slice(start, end).map((id) => ({ id, role: 'user' })),
      has_more: start > 0,
      next_before: start,
    };
    response.writeHead(200, { 'content-type': 'application/json' });
    response.end(JSON.stringify(page));
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return { server, baseUrl: `http://127.0.0.1:${server.address().port}` };
}

test('the catch-up bound reads every page of the events route, including its oldest messages', async () => {
  const messageIds = Array.from({ length: 9 }, (_, index) => `message-${index}`);
  const { server, baseUrl } = await fakeEventsServer(messageIds);
  try {
    const ctx = { baseUrl, key: 'test-key', sessionId: 'viewed-session' };
    const ids = await catchUpIdsOf(ctx);
    assert.deepEqual([...ids].sort(), [...messageIds].sort());
  } finally {
    server.close();
  }
});

// The catch-up marker completes an insert only in the insert's own run. Here it is set one run after the insert, so the
// insert stays a change and the first newer frame has no completion signal.
test('a catch-up marker set in a run after the insert does not complete it', () => {
  const insert = recordedEvents.find((event, index) => index > paintIndex && event.kind === 'list');
  const verdict = judgeEvents([
    ...recordedEvents.slice(0, paintIndex + 1),
    { ...insert, inserted: 1, rewritten: 0, rewritten_keys: [], outside: [], run: 900 },
    { t: insert.t + 1, run: 901, kind: 'catch_up', done: true },
  ]);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
  assert.deepEqual(verdict.changes.map((change) => change.kind), ['insert']);
  assert.ok(verdict.reasons.some((reason) => reason.startsWith('missing completion signal')));
});

test('a catch-up marker cannot replace a line that showed before the first newer frame', () => {
  const paint = recordedEvents[paintIndex];
  const t = paint.t + 10;
  const run = 900;
  const verdict = judgeEvents([
    paint,
    { t: t - 2, run: run - 1, kind: 'line', shown: true },
    { t: t - 1, run: run - 1, kind: 'line', shown: false },
    { t, run, kind: 'list', inserted: 1, rewritten: 0, rewritten_keys: [], outside: [] },
    { t: t + 0.1, run, kind: 'catch_up', done: true },
    { t: t + 0.2, run, kind: 'scroll', from: 0, to: 10, bottom_gap_px: 0 },
    { t: t + 0.3, run, kind: 'frame' },
  ]);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
  assert.deepEqual(verdict.changes.map((change) => change.kind), ['insert']);
  assert.ok(verdict.reasons.some((reason) => reason.startsWith('missing completion signal')));
});

test('a move after the marker does not count when the earlier insert and scroll are allowed', () => {
  const events = [
    ...allowedCatchUp(),
    { t: 20, kind: 'scroll', from: 400, to: 350, bottom_gap_px: 50 },
    listInsert(21, 3, ['written-after-open']),
  ];
  const verdict = judgeEvents(events, HELD_IDS);
  assert.equal(verdict.verdict, 'settled');
  assert.equal(verdict.changes_after_paint, 0);
  assert.equal(verdict.allowed_scroll.association, 'same_run');
});

test('an insert after the marker of a message the server held before the warm open is a finding', () => {
  const verdict = judgeEvents([...allowedCatchUp(), listInsert(30, 4, ['held-message-1'])], HELD_IDS);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.reasons.length, 1);
  assert.ok(verdict.reasons[0].startsWith('marker before catch-up end'));
  assert.deepEqual(verdict.held_after_marker, [{ at_ms: 30, message_ids: ['held-message-1'] }]);
});

test('an insert after the marker of a message written after the warm open started stays ignored', () => {
  const verdict = judgeEvents([...allowedCatchUp(), listInsert(30, 4, ['written-after-open'])], HELD_IDS);
  assert.equal(verdict.verdict, 'settled');
});

test('an insert after the marker names only the messages the server held before the warm open', () => {
  const insert = listInsert(30, 4, ['held-message-2', 'written-after-open']);
  const verdict = judgeEvents([...allowedCatchUp(), insert], HELD_IDS);
  assert.equal(verdict.verdict, 'finding');
  assert.deepEqual(verdict.held_after_marker, [{ at_ms: 30, message_ids: ['held-message-2'] }]);
});

// The real re-record on the 699327acea build. Each size's inserted nodes carry their message ids, every inserted id is
// in that size's bound set, and no insert follows the marker, so every size settles. The one move after the marker is
// a scroll, which the judge ignores.
test('the real round-four recording names each inserted message and settles at every size', () => {
  for (const size of round4Recording.sizes) {
    const held = new Set(size.catch_up_ids);
    const inserts = size.events.filter((event) => event.kind === 'list' && event.inserted > 0);
    for (const insert of inserts) {
      assert.equal(
        insert.inserted_ids.length,
        insert.inserted,
        `${size.size}: an inserted node has no data-message-id`,
      );
      for (const id of insert.inserted_ids) {
        assert.ok(held.has(id), `${size.size}: inserted message ${id} is outside the bound set`);
      }
    }
    const verdict = judgeEvents(size.events, size.catch_up_ids);
    assert.equal(verdict.verdict, 'settled', size.size);
    assert.equal(verdict.changes_after_paint, 0, size.size);
    assert.deepEqual(verdict.held_after_marker, [], size.size);
  }
});

test('an extra scroll before the marker remains a finding', () => {
  const events = allowedCatchUp();
  events.splice(3, 0, { t: 11.5, run: 2, kind: 'scroll', from: 400, to: 100, bottom_gap_px: 300 });
  const verdict = judgeEvents(events);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(countKind(verdict, 'scroll'), 1);
});

test('a newer frame with neither the line nor the marker remains a missing-signal finding', () => {
  const events = [
    paint,
    { t: 10, run: 2, kind: 'list', inserted: 1, rewritten: 0, rewritten_keys: [], outside: [] },
    { t: 11, run: 2, kind: 'scroll', from: 0, to: 400, bottom_gap_px: 0 },
    { t: 12, run: 2, kind: 'frame' },
  ];
  const verdict = judgeEvents(events);
  assert.equal(verdict.verdict, 'finding');
  assert.ok(verdict.reasons.some((reason) => reason.startsWith('missing completion signal')));
});

test('a bad move before the marker remains a finding when a later move is ignored', () => {
  const events = [
    paint,
    { t: 10, run: 2, kind: 'list', inserted: 1, rewritten: 1, rewritten_keys: ['id:changed'], outside: [] },
    { t: 11, run: 2, kind: 'scroll', from: 0, to: 400, bottom_gap_px: 0 },
    markerCatchUp(),
    { t: 13, run: 2, kind: 'frame' },
    { t: 20, kind: 'scroll', from: 400, to: 350, bottom_gap_px: 50 },
  ];
  const verdict = judgeEvents(events);
  assert.equal(verdict.verdict, 'finding');
  assert.deepEqual(verdict.changes.map((change) => change.kind), ['rewrite']);
});

// The refetch form. The insert's run re-renders the copy's two nodes in place, with the same id, text and box, and
// re-creates a hidden holder that stays hidden. The marker follows in the next run, with no visible change between.
const refetchRun = (overrides = {}) => ({
  t: 10,
  run: 2,
  kind: 'list',
  inserted: 2,
  inserted_ids: ['pre-open-1', 'pre-open-2'],
  rewritten: 3,
  rewritten_keys: ['id:copy-1', 'id:copy-2', 'index:7'],
  rewritten_rerender: 2,
  rewritten_changed: 0,
  outside: ['div.hidden'],
  outside_shown: 0,
  ...overrides,
});
const refetchFrame = [
  { t: 11, run: 2, kind: 'scroll', from: 0, to: 400, bottom_gap_px: 0 },
  { t: 13, run: 2, kind: 'frame' },
];
const refetchMarker = (t = 12, run = 3) => ({ t, run, kind: 'catch_up', done: true });

test('a refetch run of re-renders and hidden churn settles when the marker follows in the next run', () => {
  const verdict = judgeEvents([paint, refetchRun(), ...refetchFrame, refetchMarker()]);
  assert.equal(verdict.verdict, 'settled');
  assert.equal(verdict.allowed_insert_ms, 10);
  assert.equal(verdict.changes_after_paint, 0);
});

// One re-render whose text changed, or whose box moved, is a rewrite that the recorder counts as changed.
test('a refetch run with one re-render that changed what shows is a finding', () => {
  const verdict = judgeEvents([
    paint,
    refetchRun({ rewritten_rerender: 1, rewritten_changed: 1 }),
    ...refetchFrame,
    refetchMarker(),
  ]);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
  const kinds = verdict.changes.map((change) => change.kind);
  assert.ok(kinds.includes('insert'));
  assert.ok(kinds.includes('rewrite'));
});

test('a refetch run that shows an element outside the messages is a finding', () => {
  const verdict = judgeEvents([
    paint,
    refetchRun({ outside: ['div#load-more-sentinel.flex'], outside_shown: 1 }),
    ...refetchFrame,
    refetchMarker(),
  ]);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
  assert.ok(verdict.changes.some((change) => change.kind === 'list'));
});

test('a visible scroll between the refetch run and its marker is a finding', () => {
  const verdict = judgeEvents([
    paint,
    refetchRun(),
    ...refetchFrame,
    { t: 14, kind: 'scroll', from: 400, to: 380, bottom_gap_px: 20 },
    refetchMarker(),
  ]);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
});

test('a visible insert in the run before the marker is a finding even when the refetch run is clean', () => {
  const verdict = judgeEvents([
    paint,
    refetchRun(),
    ...refetchFrame,
    listInsert(12, 3, ['written-after-open']),
    refetchMarker(13, 4),
  ]);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
});

test('a marker after the next run does not complete the refetch', () => {
  const verdict = judgeEvents([paint, refetchRun(), ...refetchFrame, refetchMarker(12, 4)]);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
});

test('a refetch run whose marker never comes is a missing-signal finding', () => {
  const verdict = judgeEvents([paint, refetchRun(), ...refetchFrame]);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
  assert.ok(verdict.reasons.some((reason) => reason.startsWith('missing completion signal')));
});

// Rule 3 for a list that cannot scroll. The insert's frame records the list's geometry: a list whose scroll height
// equals its client height is at the bottom without a scroll, and a list that can scroll still needs its bottom scroll.
const frameWithGeometry = (scrollHeight, clientHeight) => ({
  t: 13,
  run: 2,
  kind: 'frame',
  scroll_top: 0,
  scroll_height: scrollHeight,
  client_height: clientHeight,
});
const insertWithMarker = () => [paint, listInsert(10, 2, ['allowed-insert']), markerCatchUp()];

test('an insert whose frame shows a list that cannot scroll settles without a scroll', () => {
  const verdict = judgeEvents([...insertWithMarker(), frameWithGeometry(730, 730)]);
  assert.equal(verdict.verdict, 'settled');
  assert.equal(verdict.allowed_insert_ms, 10);
  assert.equal(verdict.allowed_scroll, null);
  assert.equal(verdict.changes_after_paint, 0);
});

test('an insert whose frame shows a list that can scroll still needs its bottom scroll', () => {
  const verdict = judgeEvents([...insertWithMarker(), frameWithGeometry(900, 730)]);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, 10);
  assert.ok(verdict.reasons.includes('the one-step insert had no scroll to the bottom in its render frame'));
});

test('an insert whose frame has no geometry keeps the scroll rule', () => {
  const verdict = judgeEvents([...insertWithMarker(), { t: 13, run: 2, kind: 'frame' }]);
  assert.equal(verdict.verdict, 'finding');
  assert.ok(verdict.reasons.includes('the one-step insert had no scroll to the bottom in its render frame'));
});

// Rule 6: a rewrite's cause. The completion line shows before the first newer change, so the catch-up step is the
// insert in run 3, which hides the line and scrolls to the bottom in its frame. A rewrite in run 2 comes before that
// step, and a rewrite in run 3 shares the step's run.
const causeOf = (eventIndex) => ({ event_index: eventIndex, message_id: null, text_changed: false });
const messageCause = (messageId) => ({ event_index: null, message_id: messageId, text_changed: false });
const UNATTRIBUTED_CAUSE = { event_index: null, message_id: null, text_changed: false };
const rewriteRun = (causes, t, run, { inserted = 0, insertedIds = [] } = {}) => ({
  t,
  run,
  kind: 'list',
  inserted,
  inserted_ids: insertedIds,
  rewritten: causes.length,
  rewritten_keys: causes.map((_, index) => `id:node-${index}`),
  rewritten_causes: causes,
  rewritten_rerender: 0,
  rewritten_changed: causes.length,
  outside: [],
  outside_shown: 0,
});
// Paint, the line showing, a run of rewrites with the given causes, then the allowed insert with its line hiding, its
// bottom scroll and its frame. `insertCauses` are the rewrites that share the insert's run.
const rewriteAroundInsert = (causes, insertCauses = []) => [
  paint,
  { t: 1, run: 1, kind: 'line', shown: true },
  ...(causes.length > 0 ? [rewriteRun(causes, 5, 2)] : []),
  rewriteRun(insertCauses, 10, 3, { inserted: 1, insertedIds: ['allowed-insert'] }),
  { t: 10.5, run: 3, kind: 'line', shown: false },
  { t: 11, run: 3, kind: 'scroll', from: 0, to: 400, bottom_gap_px: 0 },
  { t: 13, run: 3, kind: 'frame' },
];

// The live-update rule, both ways: a rewrite caused above the open-time id does not count, in a run before the allowed
// insert and in the insert's own run.
test('a rewrite caused by an event above the open-time id does not count, before or in the allowed run', () => {
  const before = judgeEvents(rewriteAroundInsert([causeOf(130)]));
  assert.equal(before.verdict, 'settled');
  assert.equal(before.changes_after_paint, 0);
  const inRun = judgeEvents(rewriteAroundInsert([], [causeOf(130)]));
  assert.equal(inRun.verdict, 'settled');
  assert.equal(inRun.allowed_insert_ms, 10);
});

// The allowed-run exemption, both ways: a pre-open rewrite settles only in the allowed insert's run.
test('a rewrite caused by a pre-open event settles inside the allowed run', () => {
  const verdict = judgeEvents(rewriteAroundInsert([], [causeOf(124)]));
  assert.equal(verdict.verdict, 'settled');
  assert.equal(verdict.allowed_insert_ms, 10);
  assert.equal(verdict.changes_after_paint, 0);
});

test('the same pre-open rewrite in a run before the allowed insert is a finding', () => {
  const verdict = judgeEvents(rewriteAroundInsert([causeOf(124)]));
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, 10);
  assert.deepEqual(verdict.changes.map((change) => change.kind), ['rewrite']);
});

test('a rewrite with no attributable event is a finding in any run', () => {
  const before = judgeEvents(rewriteAroundInsert([UNATTRIBUTED_CAUSE]));
  assert.equal(before.verdict, 'finding');
  assert.deepEqual(before.changes.map((change) => change.kind), ['rewrite']);
  const inRun = judgeEvents(rewriteAroundInsert([], [UNATTRIBUTED_CAUSE]));
  assert.equal(inRun.verdict, 'finding');
  assert.deepEqual(inRun.changes.map((change) => change.kind), ['rewrite']);
});

test('a text change counts even when its node was caused above the open-time id', () => {
  const textChange = { event_index: 130, message_id: null, text_changed: true };
  const verdict = judgeEvents(rewriteAroundInsert([textChange]));
  assert.equal(verdict.verdict, 'finding');
  assert.deepEqual(verdict.changes.map((change) => change.kind), ['rewrite']);
});

// A message re-render is attributed by its message id: a message the server held before the open is a pre-open cause,
// and one it did not hold was written after the open.
test('a message re-render counts only for a message the server held before the open', () => {
  const heldRerender = judgeEvents(rewriteAroundInsert([messageCause('held-message-1')]), HELD_IDS);
  assert.equal(heldRerender.verdict, 'finding');
  const liveRerender = judgeEvents(rewriteAroundInsert([messageCause('written-after-open')]), HELD_IDS);
  assert.equal(liveRerender.verdict, 'settled');
});

// The side's exit status for one size's verdict, as the check's main() computes it from the judge.
const exitOf = (events, catchUpIds = []) => exitStatusOf([judgeEvents(events, catchUpIds)]);

// A run of re-renders: each node keeps its id, text and box, so the run changes nothing shown (rewritten_changed 0).
const rerenderRun = (causes, t, run) => ({
  t,
  run,
  kind: 'list',
  inserted: 0,
  inserted_ids: [],
  rewritten: causes.length,
  rewritten_keys: causes.map((_, index) => `id:copy-${index}`),
  rewritten_causes: causes,
  rewritten_rerender: causes.length,
  rewritten_changed: 0,
  outside: [],
  outside_shown: 0,
});

// A timeline whose only changes after the paint are invisible re-renders settles and exits 0. The re-renders are of a
// message the server held and of a node with no cause; neither changes what shows.
test('a warm open with only invisible re-renders settles and exits 0', () => {
  const events = [
    paint,
    rerenderRun([messageCause('held-message-1'), UNATTRIBUTED_CAUSE], 10, 2),
    rerenderRun([messageCause('held-message-1')], 20, 3),
  ];
  const verdict = judgeEvents(events, HELD_IDS);
  assert.equal(verdict.verdict, 'settled');
  assert.equal(verdict.changes_after_paint, 0);
  assert.deepEqual(verdict.reasons, []);
  assert.equal(exitOf(events, HELD_IDS), 0);
});

// Each change that shows is a finding and exits 1: a round-button group attached in a held event, a text change, a box
// move of a message the server held, an insert, and a change to an element outside the messages.
test('a visible change after the paint is a finding and exits 1', () => {
  const groupAttached = [paint, rewriteRun([causeOf(124)], 10, 2)];
  const textChanged = [paint, rewriteRun([{ event_index: 130, message_id: null, text_changed: true }], 10, 2)];
  const boxMoved = [paint, rewriteRun([messageCause('held-message-1')], 10, 2)];
  const inserted = [paint, listInsert(10, 2, ['new-message'])];
  const containerChanged = [paint, {
    t: 10,
    run: 2,
    kind: 'list',
    inserted: 0,
    inserted_ids: [],
    rewritten: 0,
    rewritten_keys: [],
    outside: ['div#load-more-sentinel.flex'],
    outside_shown: 1,
  }];
  const cases = [
    [groupAttached, 'rewrite'],
    [textChanged, 'rewrite'],
    [boxMoved, 'rewrite'],
    [inserted, 'insert'],
    [containerChanged, 'list'],
  ];
  for (const [events, kind] of cases) {
    const verdict = judgeEvents(events, HELD_IDS);
    assert.equal(verdict.verdict, 'finding');
    assert.deepEqual(verdict.changes.map((change) => change.kind), [kind]);
    assert.equal(exitOf(events, HELD_IDS), 1);
  }
});

// The open waits for the relayed run's round end. A fake session: the events route holds the messages the server wrote,
// and the relayed run's round end (event 4) is written only once the route has answered `readsBeforeRoundEnd` reads,
// the way the server writes it after the run leaves its in-flight states. The bootstrap route names the event count.
// The round marker of the relayed turn, a separator that is not run_end: the page hangs its button group on it.
const ROUND_MARKER = { id: 'round-end-4', role: 'separator', event_index: 4 };
const RUN_END_SEPARATOR = { id: 'round-end-4', role: 'separator', kind: 'run_end', event_index: 4 };
async function fakeRoundEndServer(readsBeforeRoundEnd, roundEnd = ROUND_MARKER) {
  const written = [
    { id: 'held-user-0', role: 'user', event_index: 0 },
    { id: 'held-reply-1', role: 'assistant', event_index: 1 },
    { id: 'held-user-2', role: 'user', event_index: 2 },
    { id: 'relay-user-3', role: 'user', event_index: 3 },
  ];
  let reads = 0;
  const server = http.createServer((request, response) => {
    const send = (body) => {
      response.writeHead(200, { 'content-type': 'application/json' });
      response.end(JSON.stringify(body));
    };
    const url = new URL(request.url, 'http://127.0.0.1');
    if (request.method === 'GET' && /\/api\/sessions\/[^/]+\/bootstrap$/.test(url.pathname)) {
      send({ event_count: written.length });
      return;
    }
    if (request.method === 'GET' && /\/api\/sessions\/[^/]+\/events$/.test(url.pathname)) {
      reads += 1;
      if (reads > readsBeforeRoundEnd && written.length === 4) written.push(roundEnd);
      send({ messages: [...written], has_more: false, next_before: null });
      return;
    }
    send(404, { detail: 'not in the fake server' });
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return { server, baseUrl: `http://127.0.0.1:${server.address().port}`, reads: () => reads };
}

test('the open reads the server state only after the relayed run writes its round end', async () => {
  const fake = await fakeRoundEndServer(3);
  // Keep the production poll loop, but let the fixture advance between reads without three wall-clock sleeps.
  const setTimeout = globalThis.setTimeout;
  globalThis.setTimeout = (callback, delay, ...args) => setTimeout(callback, delay === 250 ? 0 : delay, ...args);
  try {
    const ctx = { baseUrl: fake.baseUrl, key: 'test-key', sessionId: 'viewed-session' };
    const open = await readOpenState(ctx, 3, 5000);
    assert.equal(open.roundEndIndex, 4);
    assert.equal(open.lastEventIndex, 4);
    assert.ok(open.catchUpIds.includes('round-end-4'), 'the open state holds the round end');
    assert.ok(fake.reads() > 3, 'the wait read the route past the reads before the round end was written');
  } finally {
    globalThis.setTimeout = setTimeout;
    fake.server.close();
  }
});

test('an open whose relayed run never writes its round marker fails by name', async () => {
  const fake = await fakeRoundEndServer(Infinity);
  try {
    const ctx = { baseUrl: fake.baseUrl, key: 'test-key', sessionId: 'viewed-session' };
    await assert.rejects(readOpenState(ctx, 3, 0), (error) => error.message.includes('wrote no round marker'));
  } finally {
    fake.server.close();
  }
});

// The marker is the separator whose button group the page shows; a run_end separator alone does not end the wait.
test('an open does not end its wait on a run_end separator, which carries no round group', async () => {
  const fake = await fakeRoundEndServer(0, RUN_END_SEPARATOR);
  try {
    const ctx = { baseUrl: fake.baseUrl, key: 'test-key', sessionId: 'viewed-session' };
    await assert.rejects(readOpenState(ctx, 3, 0), (error) => error.message.includes('wrote no round marker'));
  } finally {
    fake.server.close();
  }
});

test('the judge needs the open-time last event index', () => {
  assert.throws(
    () => judge({ events: rewriteAroundInsert([]) }, { quietMs: QUIET_MS, boundMs: BOUND_MS, catchUpIds: [] }),
    /lastEventIndex/,
  );
});
