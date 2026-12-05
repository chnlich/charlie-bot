// The first-screen verdict on a real recorded timeline. The fixture,
// fixtures/ux-first-screen/timeline-c22eda4de2.json, is the timeline that first-screen-side.sh wrote on host3 at
// origin/main c22eda4de2: the side's output is
// ~/improve/ux/evidence/20261205T0538Z-firstscreen-scroll-amend/side-output-20261205T054535Z-PaSorO. Each case takes
// that timeline's 1536x900 events and edits only what its name says. The above-bottom case uses the measured scroll
// from timeline-c22eda4de2-above-bottom.json, recorded at
// ~/improve/ux/evidence/20261205T0551Z-firstscreen-scroll-fixture/side-output-20261205T055921Z-ZfTAOa. That
// scratch-only trial injected one scroll 2 CSS px above bottom after the line left.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { judge } from './ux-first-screen-judge.mjs';

const QUIET_MS = 3000;
const BOUND_MS = 30000;
const FIXTURE = path.join(
  path.dirname(fileURLToPath(import.meta.url)),
  'fixtures',
  'ux-first-screen',
  'timeline-c22eda4de2.json',
);
const ABOVE_BOTTOM_FIXTURE = path.join(
  path.dirname(fileURLToPath(import.meta.url)),
  'fixtures',
  'ux-first-screen',
  'timeline-c22eda4de2-above-bottom.json',
);

const recorded = JSON.parse(fs.readFileSync(FIXTURE, 'utf8'));
const recordedEvents = recorded.sizes.find((size) => size.size === '1536x900').events;
const aboveBottomRecorded = JSON.parse(fs.readFileSync(ABOVE_BOTTOM_FIXTURE, 'utf8'));
const aboveBottomEvents = aboveBottomRecorded.sizes.find((size) => size.size === '1536x900').events;
const paintIndex = recordedEvents.findIndex((event) => event.kind === 'paint');
const lineLeave = recordedEvents.find((event) => event.kind === 'line' && !event.shown);
const leaveRun = lineLeave.run;
const scrollsNearLineLeave = recordedEvents.filter((event) => event.kind === 'scroll'
  && (event.run === leaveRun || (event.t >= lineLeave.t && event.t - lineLeave.t <= 26.6)));
const bottomScroll = scrollsNearLineLeave.find((event) => event.run !== leaveRun
  && Math.abs(event.bottom_gap_px) <= 1);
const sameRunScroll = scrollsNearLineLeave.find((event) => event.run === leaveRun);

const judgeEvents = (events) => judge({ events }, { quietMs: QUIET_MS, boundMs: BOUND_MS });
const countKind = (verdict, kind) => verdict.changes.filter((change) => change.kind === kind).length;
// Neither c22 capture has a one-step insert, so each candidate changes the recorded line-leave list event into one.
const completionEvents = (sourceEvents, scrollEvents) => {
  const sourcePaintIndex = sourceEvents.findIndex((event) => event.kind === 'paint');
  const sourceLeaveRun = sourceEvents.find((event) => event.kind === 'line' && !event.shown).run;
  const sourceInsert = sourceEvents.find((event) => event.kind === 'list' && event.run === sourceLeaveRun);
  return sourceEvents
    .filter((event, index) => index <= sourcePaintIndex || event.kind === 'line' || event.kind === 'mark'
      || event === sourceInsert || scrollEvents.includes(event))
    .map((event) => (event === sourceInsert
      ? { ...event, inserted: 1, rewritten: 0, rewritten_keys: [] }
      : event));
};
const baseCompletionEvents = (scrollEvents) => completionEvents(recordedEvents, scrollEvents);

test('the recorded timeline is a finding that names each change with its kind, and no insert is allowed', () => {
  const verdict = judgeEvents(recordedEvents);
  assert.equal(verdict.verdict, 'finding');
  assert.equal(verdict.allowed_insert_ms, null);
  assert.equal(countKind(verdict, 'rewrite'), 13);
  assert.equal(countKind(verdict, 'scroll'), 5);
  assert.equal(countKind(verdict, 'insert'), 2);
  assert.equal(countKind(verdict, 'list'), 2);
  assert.equal(verdict.changes_after_paint, 22);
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

test('one insert and one bottom scroll pass, and the mark may clear after the line', () => {
  assert.ok(bottomScroll, 'the real line-leave recording includes a bottom scroll in a separate callback');
  const verdict = judgeEvents(baseCompletionEvents([bottomScroll]));
  assert.equal(verdict.verdict, 'settled');
  assert.equal(verdict.allowed_insert_ms, verdict.completion_line.left_at_ms);
  assert.equal(verdict.allowed_scroll.association, 'within_26_6_ms');
  assert.equal(Math.round((bottomScroll.t - lineLeave.t) * 10) / 10, 24.8);
  assert.ok(verdict.completion_mark.cleared_at_ms > verdict.completion_line.left_at_ms);
  assert.equal(verdict.settled_at_ms,
    Math.max(verdict.allowed_scroll.at_ms, verdict.completion_line.left_at_ms,
      verdict.completion_mark.cleared_at_ms) + QUIET_MS);
  assert.ok(verdict.settled_at_ms <= BOUND_MS);
});

test('the same insert with a second scroll is a finding', () => {
  assert.ok(bottomScroll);
  assert.ok(sameRunScroll);
  const verdict = judgeEvents(baseCompletionEvents([bottomScroll, sameRunScroll]));
  assert.equal(verdict.allowed_insert_ms, verdict.completion_line.left_at_ms);
  assert.equal(countKind(verdict, 'scroll'), 1);
  assert.equal(verdict.allowed_scroll.association, 'same_run');
  assert.equal(verdict.verdict, 'finding');
});

test('a bottom scroll outside the associated callback window is a finding', () => {
  assert.ok(bottomScroll);
  const laterScroll = recordedEvents.find((event) => event.kind === 'scroll'
    && event.t - lineLeave.t > 26.6 && Math.abs(event.bottom_gap_px) <= 1);
  assert.ok(laterScroll);
  const verdict = judgeEvents(baseCompletionEvents([laterScroll]));
  assert.equal(verdict.allowed_insert_ms, verdict.completion_line.left_at_ms);
  assert.equal(verdict.allowed_scroll, null);
  assert.equal(countKind(verdict, 'scroll'), 1);
  assert.equal(verdict.verdict, 'finding');
});

test('a scroll tied to the completion insert that ends above the bottom is a finding', () => {
  const fixtureLineLeave = aboveBottomEvents.find((event) => event.kind === 'line' && !event.shown);
  const fixtureAboveBottomScroll = aboveBottomEvents.find((event) => event.kind === 'scroll'
    && event.t >= fixtureLineLeave.t && event.t - fixtureLineLeave.t <= 26.6 && event.bottom_gap_px > 1);
  assert.ok(fixtureAboveBottomScroll);
  assert.equal(fixtureAboveBottomScroll.bottom_gap_px, 2);
  const verdict = judgeEvents(completionEvents(aboveBottomEvents, [fixtureAboveBottomScroll]));
  assert.equal(verdict.allowed_insert_ms, verdict.completion_line.left_at_ms);
  assert.equal(verdict.allowed_scroll, null);
  assert.equal(countKind(verdict, 'scroll'), 1);
  assert.equal(verdict.verdict, 'finding');
  assert.ok(verdict.reasons.some((reason) => reason.includes('no scroll to the bottom')));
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
