// The first-screen verdict on a real recorded timeline. The fixture,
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

import { relayNewerEvent } from './ux-first-screen.mjs';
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
const paintIndex = recordedEvents.findIndex((event) => event.kind === 'paint');
const lineLeave = recordedEvents.find((event) => event.kind === 'line' && !event.shown);
const leaveRun = lineLeave.run;

const judgeEvents = (events) => judge({ events }, { quietMs: QUIET_MS, boundMs: BOUND_MS });
const countKind = (verdict, kind) => verdict.changes.filter((change) => change.kind === kind).length;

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
