const assert = require('node:assert/strict');
const test = require('node:test');

const {
  loadChatContext,
  msg,
  separator,
  mountCase,
  wrappers,
  mountEngine,
  settle,
  engineDebug,
  assertEngineInvariants,
  wrapsByKey,
  messageIdsUnder,
} = require('./turn_engine_harness');

// ---------------------------------------------------------------------------
// Turn-input placement: every input a session receives shows in the turn that
// handled it, outside the folded steps. A stimulus that arrives after a span's
// first assistant message was queued for a later round. The shared rule
// (shared.js splitTurnSpan) carries it out of the span, and it opens the next
// one. These tests pin that placement through both consumers: the turn engine
// over message entries and the legacy DOM path over rendered elements.
// Expectations are computed here from the message lists alone.
// ---------------------------------------------------------------------------

// --- fixtures ---------------------------------------------------------------
// Raw message JSON for the engine path; the ids double as the expectations'
// handles. `mid` marks a mid-round input (it arrives after the round's first
// assistant message).
function m(role, id, text, extra = {}) {
  return Object.assign(
      {role, id, content: text == null ? `${role} ${id}` : text, timestamp: '2026-04-02T10:07:00.000Z'},
      extra);
}

function sep(id, secs = 42) {
  return m('separator', id, '', {thinking_seconds: secs, event_index: 1000 + id.length});
}

// Sequence (a): a round answers A, an agent_message lands mid-round, the next
// round replies twice.
function sequenceA() {
  return [
    m('user', 'a', 'please switch the model and sweep the test sessions'),
    m('assistant', 's1', 'counting the sessions'),
    m('agent_message', 'mid1', 'relay: archive only the 12 e2e sessions'),
    m('assistant', 's2', 'archiving'),
    m('assistant', 'final', '12 test sessions archived'),
    sep('sep1'),
    m('assistant', 'r1', 'the archived set is listed'),
    m('assistant', 'r2', 'sweep complete, nothing else matched'),
    sep('sep2'),
  ];
}

// Sequence (b): one round consumes two inputs in a row.
function sequenceB() {
  return [
    m('user', 'a', 'run the sweep now'),
    m('agent_message', 'mid1', 'relay: also refresh the index'),
    m('assistant', 's1', 'sweeping'),
    m('assistant', 's2', 'refreshing'),
    m('assistant', 'final', 'sweep done, index refreshed'),
    sep('sep1'),
  ];
}

// The plan's model-switch boundary: a notice between the last input and the
// first assistant message.
function sequenceNotice() {
  return [
    m('user', 'a', 'the ask'),
    m('system', 'notice', 'model switched to the pinned one'),
    m('assistant', 's1', 'step one'),
    m('assistant', 's2', 'step two'),
    m('assistant', 'final', 'done'),
    sep('sep1'),
  ];
}

// (c): a carry whose handling round never closes — no later separator.
function sequenceC() {
  return [
    m('user', 'a', 'the ask'),
    m('assistant', 's1', 'working'),
    m('agent_message', 'mid1', 'relay: one more thing'),
    m('assistant', 'final', 'the answer'),
    sep('sep1'),
  ];
}

// A still_thinking round end (a queued input kept the round's busy interval
// alive) renders its separator like any other. The queued input then opens
// the turn that answers it, and nothing follows the final separator.
function sequenceStillThinking() {
  return [
    m('user', 'a', 'the ask'),
    m('assistant', 's1', 'first step'),
    m('user', 'mid', 'the queued follow-up'),
    m('assistant', 'final', 'first round conclusion'),
    sep('sep1', null),
    m('assistant', 'r1', 'second round step'),
    m('assistant', 'r2', 'second round conclusion'),
    sep('sep2'),
  ];
}

// (g): two adjacent rounds each receive one mid-round input, then a fourth
// round with no carry closes the run.
function sequenceG() {
  const turn = (head, mid, tag) => [
    m('user', head, `ask ${head}`),
    m('assistant', `s-${tag}1`, 'step one'),
    m('agent_message', mid, `relay ${mid}`),
    m('assistant', `s-${tag}2`, 'step two'),
    m('assistant', `c-${tag}`, `done ${head}`),
    sep(`sep-${tag}`),
  ];
  return [
    ...turn('a1', 'mid1', 't1'),
    ...turn('b1', 'mid2', 't2'),
    ...turn('c1', 'mid3', 't3'),
    m('user', 'd1', 'ask d1'),
    m('assistant', 's-t41', 'step one'),
    m('assistant', 'c-t4', 'done d1'),
    sep('sep-t4'),
  ];
}

// (h)/(i): a round with no own input — no stimulus before its first assistant
// message (a cron or resume round) — that receives one stimulus mid-round.
// The stimulus is queued for the next round: the closed round's fold excludes
// it and it opens the next turn.
function sequenceNoInput(role, id = 'mid1') {
  return [
    m('assistant', 's1', 'cron round step one'),
    m(role, id, `mid-round ${role} ${id}`),
    m('assistant', 's2', 'cron round step two'),
    m('assistant', 'final', 'cron round done'),
    sep('sep1'),
    m('assistant', 'r1', 'handling it'),
    m('assistant', 'r2', 'handled'),
    sep('sep2'),
  ];
}

// Every sequence the suite pins, one factory each: the property check (j)
// walks this list, so a sequence added to the suite joins the check with no
// extra wiring.
const SUITE_SEQUENCES = [
  ['(a)', sequenceA],
  ['(b)', sequenceB],
  ['notice', sequenceNotice],
  ['(c)', sequenceC],
  ['still_thinking', sequenceStillThinking],
  ['(g)', sequenceG],
  ['(h) agent_message', () => sequenceNoInput('agent_message')],
  ['(i) worker_summary', () => sequenceNoInput('worker_summary', 'mid-ws')],
  ['(i) scheduled_trigger', () => sequenceNoInput('scheduled_trigger', 'mid-trg')],
  ['(i) child_report', () => sequenceNoInput('child_report', 'mid-rep')],
  ['(i) user', () => sequenceNoInput('user', 'mid-user')],
];

// --- independent expectations -----------------------------------------------
// The turn layout is recomputed from the message list alone, mirroring the
// rule the suites pin. Own inputs sit before the span's first assistant
// message, and later stimuli carry to the next span. The head keeps the
// user-over-stimulus priority over the inputs. The fold holds the work from the
// first assistant message to the conclusion, never a carried stimulus, in
// every branch. In a span with no own inputs it still starts after body[0],
// minus the carried stimuli.
function expectedTurns(msgs) {
  const spans = [];
  let span = [];
  let carriedIn = [];
  for (const message of msgs) {
    span.push(message);
    if (message.role === 'separator') {
      spans.push({items: span});
      span = [];
    }
  }
  const turns = [];
  for (const oneSpan of spans) {
    // The span the rule sees: the carried-in inputs open it, ahead of its own
    // messages, and the trailing separator is no part of the rule.
    const held = [...carriedIn, ...oneSpan.items];
    const body = held.slice(0, -1);
    const conclusion = [...body].reverse().find((message) => message.role === 'assistant') || null;
    const firstAssistant = body.findIndex((message) => message.role === 'assistant');
    const assistantAt = firstAssistant === -1 ? body.length : firstAssistant;
    const ownInputs = body.filter(
        (message, i) => STIMULUS_ROLES.includes(message.role) && i < assistantAt);
    const carried = body.filter(
        (message, i) => STIMULUS_ROLES.includes(message.role) && i >= assistantAt);
    const head = [...ownInputs].reverse().find((message) => message.role === 'user')
      || ownInputs[ownInputs.length - 1]
      || body[0];
    if (!head) {
      carriedIn = carried;
      continue;
    }
    const conclusionAt = conclusion ? body.indexOf(conclusion) : body.length;
    let fold;
    if (!conclusion) {
      fold = [];
    } else if (ownInputs.length) {
      const queued = new Set(carried);
      fold = body.slice(assistantAt, conclusionAt).filter((message) => !queued.has(message));
    } else {
      const queued = new Set(carried);
      fold = body.slice(1, conclusionAt).filter((message) => !queued.has(message));
    }
    turns.push({
      // The turn holds the carried-in inputs plus the span's own messages,
      // minus the stimuli queued for the next round.
      entries: held.filter((message) => !carried.includes(message)),
      head,
      conclusion,
      fold,
      carried,
    });
    carriedIn = carried;
  }
  // The pending tail opens with the last span's carried inputs, ahead of
  // the trailing unclosed messages — the order both consumers produce.
  return {turns, tail: [...carriedIn, ...span]};
}

const STIMULUS_ROLES = ['user', 'scheduled_trigger', 'agent_message', 'worker_summary', 'child_report'];
const TYPE_LABELS = {user: 'You', scheduled_trigger: 'Trigger', agent_message: 'Agent', worker_summary: 'Worker', child_report: 'Report'};

function ids(messages) {
  return messages.map((message) => message.id);
}

// --- engine readers -----------------------------------------------------------
// The engine object lives in the harness's vm context, so its arrays carry
// that realm's Array prototype. Spread them into test-realm arrays, or
// deepStrictEqual rejects them on prototype identity alone.
function engineTurns(engine) {
  return [...engine.segments].filter((seg) => seg.kind === 'turn').map((seg) => ({
    key: seg.key,
    headRole: seg.rowSpec.headRole,
    headText: seg.rowSpec.headText,
    conclusionText: seg.rowSpec.conclusionText,
    foldIds: [...seg.foldGroups.flat()].map((entry) => entry.msg.id),
    entryIds: [...seg.entries].map((entry) => entry.msg.id),
  }));
}

function assertEngineMatchesExpected(engine, msgs, label) {
  const want = expectedTurns(msgs);
  const got = engineTurns(engine);
  assert.equal(got.length, want.turns.length, `${label}: turn count`);
  got.forEach((turn, i) => {
    const expected = want.turns[i];
    assert.equal(turn.headRole, expected.head.role, `${label}: turn ${i} head role`);
    assert.equal(turn.headText, expected.head.content, `${label}: turn ${i} head text`);
    assert.equal(turn.conclusionText,
        expected.conclusion ? expected.conclusion.content : null, `${label}: turn ${i} conclusion`);
    assert.deepEqual(turn.foldIds, ids(expected.fold), `${label}: turn ${i} fold`);
    assert.deepEqual(turn.entryIds, ids(expected.entries), `${label}: turn ${i} entries`);
    const separatorId = expected.entries[expected.entries.length - 1].id;
    const keyParts = [expected.head.id, expected.conclusion ? expected.conclusion.id : '', separatorId];
    assert.equal(turn.key, keyParts.join('|'), `${label}: turn ${i} key`);
  });
  // Every input lives in exactly one segment; the pending tail (if any) holds
  // exactly the last span's carried inputs.
  const pendingSegs = [...engine.segments].filter((seg) => seg.kind === 'flat' && seg.pending);
  const pendingIds = pendingSegs.flatMap((seg) => [...seg.entries].map((entry) => entry.msg.id));
  assert.deepEqual(pendingIds, ids(want.tail), `${label}: pending tail`);
}

// --- DOM readers --------------------------------------------------------------
function rowField(row, className) {
  const field = row.querySelector(`.${className}`);
  assert.ok(field, `row is missing .${className}`);
  return field.textContent;
}

function messageChildren(el) {
  return el.children.filter((child) => child.dataset && child.dataset.messageId);
}

function foldIdsOf(wrap) {
  return wrap.querySelectorAll('.turn-fold-content')
      .flatMap((content) => messageChildren(content).map((el) => el.dataset.messageId));
}

function directIdsOf(wrap) {
  return messageChildren(wrap).map((el) => el.dataset.messageId);
}

function assertDomMatchesExpected(root, msgs, label) {
  const want = expectedTurns(msgs);
  const found = wrappers(root);
  assert.equal(found.length, want.turns.length, `${label}: wrapper count`);
  found.forEach((wrap, i) => {
    const expected = want.turns[i];
    const row = wrap.querySelector('.turn-row');
    assert.equal(rowField(row, 'turn-row-tag'), TYPE_LABELS[expected.head.role] || 'Turn',
        `${label}: turn ${i} tag`);
    assert.equal(rowField(row, 'turn-row-title'), expected.head.content, `${label}: turn ${i} title`);
    assert.equal(rowField(row, 'turn-row-conclusion'),
        expected.conclusion ? expected.conclusion.content : '', `${label}: turn ${i} conclusion line`);
    assert.deepEqual(foldIdsOf(wrap), ids(expected.fold), `${label}: turn ${i} fold`);
    // The turn's own inputs sit in the wrap, outside the fold band, ahead of
    // the work; the carried-in inputs open the wrap ahead of the span.
    const direct = directIdsOf(wrap);
    const expectedIds = ids(expected.entries);
    assert.deepEqual(direct.filter((id) => !ids(expected.fold).includes(id)).slice(0, 1),
        expectedIds.slice(0, 1), `${label}: turn ${i} first node`);
    ids(expected.entries).forEach((id) => {
      assert.ok(direct.includes(id) || foldIdsOf(wrap).includes(id),
          `${label}: turn ${i} entry ${id} left the wrapper`);
    });
    ownInputsOf(expected).forEach((id) => {
      assert.equal(foldIdsOf(wrap).includes(id), false, `${label}: turn ${i} input ${id} folded`);
    });
  });
  // Outside every wrapper exactly the pending stimuli remain, flat at
  // container level.
  const wrappedIds = new Set(want.turns.flatMap((turn) => ids(turn.entries)));
  const flat = messageChildren(root).map((el) => el.dataset.messageId)
      .filter((id) => !wrappedIds.has(id));
  assert.deepEqual(flat, ids(want.tail), `${label}: flat tail`);
}

function ownInputsOf(turn) {
  return ids(turn.entries.filter((message) => STIMULUS_ROLES.includes(message.role)));
}

// Sequence (a)'s item specs for the DOM path: buildElement reads text/ts off
// the item, so the raw message JSON is restated in that shape.
function messageItem(message) {
  if (message.role === 'separator') return separator(message.id, message.thinking_seconds);
  return msg(message.role, message.id, {text: message.content, ts: message.timestamp});
}

// --- (a) both paths -----------------------------------------------------------
test('(a) a mid-round input opens the turn that handles it, on both paths', () => {
  const msgs = sequenceA();

  const {context, root, timers, engine} = mountEngine(msgs);
  settle(timers);
  assertEngineMatchesExpected(engine, msgs, 'engine mount');
  assert.deepEqual([...engineDebug(context, root).keys], ['a|final|sep1', 'mid1|r2|sep2'],
      'engine mount: segment keys');
  assertEngineInvariants(context, root, root.children[root.children.length - 1], 'engine mount');

  const dom = mountCase(msgs.map((message) => messageItem(message)));
  dom.context.applyTurnOutline(dom.root);
  assertDomMatchesExpected(dom.root, msgs, 'dom mount');
});

// --- (b) both paths -----------------------------------------------------------
test('(b) one round consuming two inputs keeps both outside the fold', () => {
  const msgs = sequenceB();

  const {context, root, timers, engine} = mountEngine(msgs);
  settle(timers);
  assertEngineMatchesExpected(engine, msgs, 'engine mount');
  assertEngineInvariants(context, root, root.children[root.children.length - 1], 'engine mount');

  const dom = mountCase(msgs.map(messageItem));
  dom.context.applyTurnOutline(dom.root);
  assertDomMatchesExpected(dom.root, msgs, 'dom mount');

  // The head is the user ask even though the agent_message lands after it.
  const turn = engineTurns(engine)[0];
  assert.equal(turn.headRole, 'user');
  assert.equal(turn.headText, 'run the sweep now');
  assert.deepEqual(turn.foldIds, ['s1', 's2']);
});

// A notice between the last input and the first assistant message stays
// outside the fold with the inputs (the plan's model-switch boundary).
test('a notice between the last input and the first assistant message stays outside the fold', () => {
  const msgs = sequenceNotice();
  const {context, root, timers, engine} = mountEngine(msgs);
  settle(timers);
  assertEngineMatchesExpected(engine, msgs, 'engine mount');
  assert.deepEqual(engineTurns(engine)[0].foldIds, ['s1', 's2']);
});

// --- (c) a carry with no handling round yet -----------------------------------
test('(c) a carried input with no later separator waits in the pending tail, rendered', () => {
  const msgs = sequenceC();
  const {context, root, timers, engine} = mountEngine(msgs);
  settle(timers);

  assertEngineMatchesExpected(engine, msgs, 'engine mount');
  const debug = engineDebug(context, root);
  assert.equal(debug.pending[debug.pending.length - 1], true, 'the carry stays pending');
  assertEngineInvariants(context, root, root.children[root.children.length - 1], 'engine mount');

  const dom = mountCase(msgs.map(messageItem));
  dom.context.applyTurnOutline(dom.root);
  assertDomMatchesExpected(dom.root, msgs, 'dom mount');
  // The carried node is a direct child of the container, right after the
  // wrapper — visible, owned by no turn yet.
  const wrap = wrappers(dom.root)[0];
  const carried = dom.root.children[dom.root.children.indexOf(wrap) + 1];
  assert.equal(carried.dataset.messageId, 'mid1', 'carried node sits after the wrapper');
});

// --- (d) live append equals one-shot mount ------------------------------------
test('(d) feeding sequence (a) message by message yields the one-shot mount segments', () => {
  const msgs = sequenceA();
  const {context, root, timers, engine} = mountEngine([]);
  msgs.forEach((message) => engine.appendMessage(Object.assign({}, message), false));
  settle(timers);

  assertEngineMatchesExpected(engine, msgs, 'live append');
  assertEngineInvariants(context, root, root.children[root.children.length - 1], 'live append');

  const mounted = mountEngine(msgs);
  settle(mounted.timers);
  assert.deepEqual(engineTurns(engine), engineTurns(mounted.engine), 'segments equal the mount');
});

// --- still_thinking round end -------------------------------------------------
// The history projection emits a separator for every round end, still_thinking
// included. A queued mid-round input then opens the turn that answers it
// instead of falling below the final separator.
test('a still_thinking round end renders its separator, so the queued input opens turn 2', () => {
  const msgs = sequenceStillThinking();

  const placement = (engine, label) => {
    const turns = engineTurns(engine);
    assert.equal(turns.length, 2, `${label}: exactly two turns`);
    assert.deepEqual(turns.map((turn) => turn.key), ['a|final|sep1', 'mid|r2|sep2'],
        `${label}: the second turn's head is mid`);
    assert.equal(turns[0].entryIds.includes('mid'), false, `${label}: turn 1 does not hold mid`);
  };
  const nothingPending = (context, root, label) => {
    // debug.pending comes from the harness's vm realm: spread it before the
    // deepStrictEqual prototype check.
    assert.deepEqual([...engineDebug(context, root).pending], [false, false],
        `${label}: no message follows the final separator`);
  };

  const {context, root, timers, engine} = mountEngine(msgs);
  settle(timers);
  assertEngineMatchesExpected(engine, msgs, 'engine mount');
  placement(engine, 'engine mount');
  nothingPending(context, root, 'engine mount');
  assertEngineInvariants(context, root, root.children[root.children.length - 1], 'engine mount');

  const live = mountEngine([]);
  msgs.forEach((message) => live.engine.appendMessage(Object.assign({}, message), false));
  settle(live.timers);
  assertEngineMatchesExpected(live.engine, msgs, 'live append');
  placement(live.engine, 'live append');
  nothingPending(live.context, live.root, 'live append');
  assertEngineInvariants(live.context, live.root, live.root.children[live.root.children.length - 1],
      'live append');
  assert.deepEqual(engineTurns(live.engine), engineTurns(engine), 'segments equal the mount');

  const dom = mountCase(msgs.map(messageItem));
  dom.context.applyTurnOutline(dom.root);
  assertDomMatchesExpected(dom.root, msgs, 'dom mount');
  assert.equal(wrappers(dom.root).length, 2, 'dom mount: exactly two turns');
  assert.equal(directIdsOf(wrappers(dom.root)[1])[0], 'mid', 'dom mount: turn 2 opens with mid');
  assert.equal(messageIdsUnder(wrappers(dom.root)[0]).includes('mid'), false,
      'dom mount: turn 1 does not hold mid');
  assert.equal(dom.root.children[dom.root.children.length - 1], wrappers(dom.root)[1],
      'dom mount: nothing follows the final separator');
});

// --- (e) pagination across turn 1's separator ---------------------------------
test('(e) a page boundary after turn 1 separator re-derives to the single mount', () => {
  const msgs = sequenceA();
  const boundary = msgs.findIndex((message) => message.id === 'sep1');
  const newerPage = msgs.slice(boundary + 1);          // [r1, r2, sep2]
  const olderPage = msgs.slice(0, boundary + 1);       // [a .. sep1]

  const {context, root, timers, engine} = mountEngine(newerPage);
  settle(timers);
  engine.prependMessages(olderPage);
  settle(timers);

  assertEngineMatchesExpected(engine, msgs, 'after prepend');
  assertEngineInvariants(context, root, root.children[root.children.length - 1], 'after prepend');

  const mounted = mountEngine(msgs);
  settle(mounted.timers);
  assert.deepEqual(engineTurns(engine), engineTurns(mounted.engine), 'segments equal the mount');
});

// --- (g) a carry cascading across settled segments -----------------------------
test('(g) carries cascade across settled segments when a page boundary precedes two rounds', () => {
  // Two adjacent rounds each receive one mid-round input, and the page
  // boundary sits before both. The boundary additionally cuts the third
  // round's span between its first assistant message and its own mid-round
  // input. So the mounted page had mis-counted that input as the round's own
  // (the plan's one-turn-early window). Prepending re-derives the third settled
  // segment: its first assistant now arrives from the page, so its mid-round
  // input becomes a carry. That carry re-derives the fourth settled segment in
  // turn.
  const msgs = sequenceG();
  // The mounted page starts at turn 3's mid-round input — after the span's
  // first assistant message. Everything earlier rides the prepended page.
  const boundary = msgs.findIndex((message) => message.id === 'mid3');
  const newerPage = msgs.slice(boundary);
  const olderPage = msgs.slice(0, boundary);

  const {context, root, timers, engine} = mountEngine(newerPage);
  settle(timers);
  const rederivesBefore = engine.stats.rederivesOfSettledTurns;
  engine.prependMessages(olderPage);
  settle(timers);

  assertEngineMatchesExpected(engine, msgs, 'after prepend');
  assert.ok(engine.stats.rederivesOfSettledTurns >= rederivesBefore + 2,
      'the carry re-derived both settled segments');
  assertEngineInvariants(context, root, root.children[root.children.length - 1], 'after prepend');

  const mounted = mountEngine(msgs);
  settle(mounted.timers);
  assert.deepEqual(engineTurns(engine), engineTurns(mounted.engine), 'segments equal the mount');
});

// --- (h) a no-input round that receives a stimulus mid-round -------------------
// The production shape behind the carried-fold defect: a round with no chat
// input (cron, resume) receives a stimulus mid-round, most often a
// worker_summary. The stimulus is queued for the next round, so the closed
// round's fold must hold only its own steps, and its row must count only them.
// With the carry still in the fold, opening the closed turn pointed
// installTurnFold's insertion reference at a node the next turn owns and
// threw ("reference child not found").
test('(h) a no-input round folds only its own steps, on both paths', () => {
  const msgs = sequenceNoInput('agent_message');

  const {context, root, timers, engine} = mountEngine(msgs);
  settle(timers);
  assertEngineMatchesExpected(engine, msgs, 'engine mount');
  const turns = engineTurns(engine);
  assert.deepEqual(turns.map((turn) => turn.key), ['s1|final|sep1', 'mid1|r2|sep2'],
      'segment keys');
  assert.equal(turns[0].headRole, 'assistant', 'turn 1 keeps its head with no input');
  assert.equal(turns[0].headText, 'cron round step one');
  assert.deepEqual(turns[0].foldIds, ['s2'], 'turn 1 folds only its own step');
  assert.equal(turns[0].entryIds.includes('mid1'), false, 'mid1 left turn 1');
  assert.equal(turns[1].headRole, 'agent_message', 'mid1 heads turn 2');
  assertEngineInvariants(context, root, root.children[root.children.length - 1], 'engine mount');

  // The closed round's row counts its own steps only.
  const foldedWrap = wrapsByKey(root).get('s1|final|sep1');
  assert.ok(foldedWrap, 'turn 1 wrap is in the DOM');
  assert.equal(rowField(foldedWrap.querySelector('.turn-row'), 'turn-row-steps'), '1 step',
      'turn 1 row step count');

  // Opening turn 1 and expanding its N-steps band must not throw, and the
  // carry's node stays inside turn 2's wrap.
  engine.setOverride('s1|final|sep1', true);
  settle(timers);
  const openWrap = wrapsByKey(root).get('s1|final|sep1');
  const bar = openWrap.querySelector('.turn-fold-bar');
  assert.ok(bar, 'turn 1 shows its N-steps band');
  bar.onclick.call(bar);
  settle(timers);
  const expandedWrap = wrapsByKey(root).get('s1|final|sep1');
  const expandedBar = expandedWrap.querySelector('.turn-fold-bar');
  assert.equal(expandedBar.getAttribute('aria-expanded'), 'true', 'turn 1 band expanded');
  assert.deepEqual(
      messageChildren(expandedWrap.querySelector('.turn-fold-content'))
          .map((el) => el.dataset.messageId),
      ['s2'], 'turn 1 band holds only its own step');
  const wrap2 = wrapsByKey(root).get('mid1|r2|sep2');
  assert.ok(wrap2, 'turn 2 wrap is in the DOM');
  assert.ok(messageIdsUnder(wrap2).includes('mid1'), 'mid1 still lives in turn 2');

  // The DOM path agrees without a second copy of the rule.
  const dom = mountCase(msgs.map(messageItem));
  dom.context.applyTurnOutline(dom.root);
  assertDomMatchesExpected(dom.root, msgs, 'dom mount');
  const domWrap1 = wrappers(dom.root)[0];
  assert.equal(rowField(domWrap1.querySelector('.turn-row'), 'turn-row-steps'), '1 step',
      'dom turn 1 row step count');
  const domWrap2 = wrappers(dom.root)[1];
  assert.equal(directIdsOf(domWrap2)[0], 'mid1', 'dom turn 2 opens with mid1');
});

// --- (i) the same shape for every stimulus role --------------------------------
// Any stimulus role can arrive mid-round in a no-input round: a worker
// summary, a scheduled trigger, a child report, a user message during a cron
// round. The placement must not depend on the role.
test('(i) every stimulus role arriving mid-round in a no-input round carries out of the fold', () => {
  for (const role of ['worker_summary', 'scheduled_trigger', 'child_report', 'user']) {
    const msgs = sequenceNoInput(role, `mid-${role}`);

    const {context, root, timers, engine} = mountEngine(msgs);
    settle(timers);
    assertEngineMatchesExpected(engine, msgs, `${role}: engine mount`);
    const turns = engineTurns(engine);
    assert.deepEqual(turns.map((turn) => turn.key),
        [`s1|final|sep1`, `mid-${role}|r2|sep2`], `${role}: segment keys`);
    assert.equal(turns[0].headRole, 'assistant', `${role}: turn 1 keeps its head`);
    assert.deepEqual(turns[0].foldIds, ['s2'], `${role}: turn 1 folds only its own step`);
    assert.equal(turns[0].entryIds.includes(`mid-${role}`), false,
        `${role}: the carry left turn 1`);
    assert.equal(turns[1].headRole, role, `${role}: the carry heads turn 2`);
    assertEngineInvariants(context, root, root.children[root.children.length - 1],
        `${role}: engine mount`);

    // Opening turn 1 does not throw with the carry out of its fold.
    engine.setOverride('s1|final|sep1', true);
    settle(timers);
    assert.ok(messageIdsUnder(wrapsByKey(root).get(`mid-${role}|r2|sep2`))
        .includes(`mid-${role}`), `${role}: the carry still lives in turn 2`);

    const dom = mountCase(msgs.map(messageItem));
    dom.context.applyTurnOutline(dom.root);
    assertDomMatchesExpected(dom.root, msgs, `${role}: dom mount`);
  }
});

// --- (j) the fold/carried property over every sequence the suite pins ----------
test('(j) every closed segment folds only its own entries, and no stimulus lands in two segments', () => {
  for (const [name, factory] of SUITE_SEQUENCES) {
    const msgs = factory();
    const {context, root, timers, engine} = mountEngine(msgs);
    settle(timers);
    // The oracle agrees with the engine on the whole layout, fold lists
    // included.
    assertEngineMatchesExpected(engine, msgs, `${name}: oracle`);

    const segments = [...engine.segments].map((seg) => ({
      kind: seg.kind,
      entryIds: [...seg.entries].map((entry) => entry.msg.id),
      foldIds: seg.kind === 'turn' ? [...seg.foldGroups.flat()].map((entry) => entry.msg.id) : [],
      stimulusIds: [...seg.entries]
          .filter((entry) => STIMULUS_ROLES.includes(entry.msg.role))
          .map((entry) => entry.msg.id),
    }));
    for (const seg of segments) {
      if (seg.kind !== 'turn') continue;
      for (const id of seg.foldIds) {
        assert.ok(seg.entryIds.includes(id), `${name}: fold entry ${id} outside its segment`);
      }
    }
    const seen = new Set();
    for (const seg of segments) {
      for (const id of seg.stimulusIds) {
        assert.equal(seen.has(id), false, `${name}: stimulus ${id} lands in two segments`);
        seen.add(id);
      }
    }
  }
});

test('a turn headed by a received chat-platform message names its mentions in the folded row', () => {
  const slack = (id, user, name, text) => m('agent_message', id, text,
      {from_session_name: name, slack: {sender_user_id: user, listener_arrival: 'thread', place: 'P'}});
  const engineState = mountEngine([
    slack('in1', 'U0EXAMPLE01', 'Dana Example', 'Noted.'), m('assistant', 'a1'), sep('s1'),
    slack('in2', 'U0EXAMPLE02', 'Robin Example', '<@U0EXAMPLE01> ask <@U0EXAMPLE09> about `<@U0EXAMPLE01>`'),
    m('assistant', 'a2'), sep('s2'),
  ]);
  settle(engineState.timers);
  const titles = wrappers(engineState.root).map((wrap) => rowField(wrap.querySelector('.turn-row'), 'turn-row-title'));
  assert.equal(titles[1], '@Dana Example ask @someone about <@U0EXAMPLE01>');
});

// --- (f) DOM parity with the engine -------------------------------------------
test('(f) the DOM path places head, fold and carried nodes exactly as the engine', () => {
  for (const [name, msgs] of [['(a)', sequenceA()], ['(b)', sequenceB()]]) {
    const engineState = mountEngine(msgs);
    settle(engineState.timers);
    const engineTurnList = engineTurns(engineState.engine);

    const dom = mountCase(msgs.map(messageItem));
    dom.context.applyTurnOutline(dom.root);
    const found = wrappers(dom.root);
    assert.equal(found.length, engineTurnList.length, `${name}: turn count`);

    found.forEach((wrap, i) => {
      const turn = engineTurnList[i];
      const row = wrap.querySelector('.turn-row');
      assert.equal(rowField(row, 'turn-row-tag'), TYPE_LABELS[turn.headRole] || 'Turn',
          `${name}: turn ${i} tag`);
      assert.equal(rowField(row, 'turn-row-title'), turn.headText, `${name}: turn ${i} title`);
      assert.deepEqual(foldIdsOf(wrap), turn.foldIds, `${name}: turn ${i} fold`);
      // Outside the fold band the wrap holds the remaining entries in order.
      const unfolded = [...turn.entryIds].filter((id) => !turn.foldIds.includes(id));
      assert.deepEqual(directIdsOf(wrap), unfolded, `${name}: turn ${i} node order`);
    });
  }
});

// The shared rule itself: stimulus roles come from the one list in shared.js,
// so an agent_message head reads as Agent through the row builder.
test('the shared rule exports one stimulus list both consumers read', () => {
  const {context} = loadChatContext({
    getElementById: () => null,
  });
  // The rule runs in the harness's vm context, so its return values carry that
  // realm's prototypes: compare field by field.
  const split = context.splitTurnSpan(
      [{role: 'agent_message', id: 1}, {role: 'assistant', id: 2}],
      (message) => message.role,
      () => false);
  assert.deepEqual([...split.ownInputs].map((message) => message.id), [1], 'own inputs');
  assert.deepEqual([...split.carried].map((message) => message.id), [], 'carried');
  assert.equal(split.head.id, 1, 'head');
  assert.equal(split.conclusion.id, 2, 'conclusion');
  assert.deepEqual([...split.fold].map((message) => message.id), [], 'fold');
});

// The reload of an answer stored as two rows is one assistant message (the Rust
// codec test `an_answer_in_two_rows_is_one_message`), so the fold keeps it whole.
test('a reloaded two-row answer stays whole outside the fold', () => {
  const {context} = loadChatContext({getElementById: () => null});
  const answer = 'The first sentence.The second one.The third one.';
  const split = context.splitTurnSpan(
      [{role: 'user', id: 'u', content: 'ask'}, {role: 'assistant', id: 'legacy:1', content: answer}],
      (message) => message.role,
      () => false);
  assert.equal(split.conclusion.content, answer);
  assert.deepEqual([...split.fold], []);
});

test('a model switch notice stays outside the folded steps', () => {
  const {context} = loadChatContext({getElementById: () => null});
  const split = context.splitTurnSpan(
      ['user', 'assistant', 'tool', 'model_fallback_notice', 'tool', 'assistant'].map((role, id) => ({role, id})),
      (message) => message.role,
      () => false);
  assert.deepEqual([...split.folds].map((group) => [...group].map((message) => message.id)), [[1, 2], [4]]);
});

// --- (k) a received input is drawn at its receipt point ------------------------
// The log of one turn: u1, u2 and u3 are received during it, u4 is not yet. A
// received input's received_index is the log index of its delivery row; it is
// drawn after the steps before that index and before the rest of the turn.
function receiptLog() {
  return [
    m('user', 'u0', 'ask zero', {event_index: 0}),
    m('assistant', 's1', 'step one', {event_index: 1}),
    m('user', 'u1', 'first input', {event_index: 2, received_index: 4}),
    m('assistant', 's2', 'step two', {event_index: 3}),
    m('user', 'u2', 'second input', {event_index: 5, received_index: 7}),
    m('assistant', 's3', 'step three', {event_index: 6}),
    m('user', 'u3', 'third input', {event_index: 8, received_index: 10}),
    m('assistant', 's4', 'step four', {event_index: 9}),
    m('user', 'u4', 'fourth input, not received', {event_index: 11}),
    m('assistant', 'final', 'the answer', {event_index: 12}),
    sep('sep1'),
  ];
}

// The live feed as the server emits it: a receipt ('!id') arrives as a
// message_update after the steps that precede the delivery row. A move ('>id')
// arrives as a message_move when the attached run that took the message ends
// without a delivery row for it.
const LIVE_FEED = ['u0', 's1', 'u1', 's2', '!u1', 'u2', 's3', '!u2', 'u3', 's4', '!u3', 'u4', 'final', 'sep1'];

function withoutReceipt(message) {
  const copy = Object.assign({}, message);
  delete copy.received_index;
  return copy;
}

// A message this page sent ('*id'): the send draws it under its request id, and the echo rekeys that entry to the
// committed copy, as the page's _commitMessage does.
function sendFromPage(engine, committed) {
  const optimistic = {
    role: committed.role,
    id: committed.request_id,
    request_id: committed.request_id,
    content: committed.content,
    delivery_status: 'Sending…',
  };
  engine.appendMessage(optimistic, false);
  engine.rekeyMessage({role: committed.role, id: committed.request_id, content: committed.content},
      withoutReceipt(committed));
}

function feedLive(engine, byId, steps) {
  steps.forEach((step) => {
    if (step.startsWith('!')) {
      engine.replaceMessage(Object.assign({}, byId.get(step.slice(1))));
    } else if (step.startsWith('>')) {
      engine.moveMessage(step.slice(1));
    } else if (step.startsWith('*')) {
      sendFromPage(engine, byId.get(step.slice(1)));
    } else {
      engine.appendMessage(withoutReceipt(byId.get(step)), false);
    }
  });
}

// The segments an engine draws, as ids: each turn's key, text and entries,
// and the ids of its pending flat tail.
function summaryOf(engine) {
  const turns = [...engine.segments].filter((seg) => seg.kind === 'turn').map((seg) => ({
    key: seg.key,
    headText: seg.rowSpec.headText,
    conclusionText: seg.rowSpec.conclusionText,
    entryIds: [...seg.entries].map((entry) => entry.msg.id),
  }));
  const pendingIds = [...engine.segments].filter((seg) => seg.kind === 'flat' && seg.pending)
      .flatMap((seg) => [...seg.entries].map((entry) => entry.msg.id));
  return {turns, pendingIds};
}

// Each turn's fold groups, as ids: one group per run of steps between receipts.
function foldGroupsOf(engine) {
  return [...engine.segments].filter((seg) => seg.kind === 'turn')
      .flatMap((seg) => [...seg.foldGroups].map((group) => [...group].map((entry) => entry.msg.id)));
}

// The wrapper's children in draw order: a fold bar as 'bar', each fold group's
// steps in place, and every other message node by id.
function wrapSequenceOf(wrap) {
  return wrap.children.flatMap((child) => {
    if (child.classList.contains('turn-fold-bar')) return ['bar'];
    if (child.classList.contains('turn-fold-content')) {
      return messageChildren(child).map((el) => el.dataset.messageId);
    }
    return child.dataset.messageId ? [child.dataset.messageId] : [];
  });
}

function domItem(message) {
  return Object.assign(messageItem(message),
      {eventIndex: message.event_index, receivedIndex: message.received_index});
}

const RECEIPT_TURN = {
  key: 'u0|final|sep1',
  headText: 'ask zero',
  conclusionText: 'the answer',
  entryIds: ['u0', 's1', 's2', 'u1', 's3', 'u2', 's4', 'u3', 'final', 'sep1'],
};
const RECEIPT_FOLD_GROUPS = [['s1', 's2'], ['s3'], ['s4']];

test('(k) a received input sits inside its turn at the receipt, live and on page load', () => {
  const log = receiptLog();
  const byId = new Map(log.map((message) => [message.id, message]));

  const mounted = mountEngine(log);
  settle(mounted.timers);
  const live = mountEngine([]);
  feedLive(live.engine, byId, LIVE_FEED);
  settle(live.timers);

  const expected = {turns: [RECEIPT_TURN], pendingIds: ['u4']};
  assert.deepEqual(summaryOf(mounted.engine), expected, 'page load');
  assert.deepEqual(summaryOf(live.engine), expected, 'live append');
  assert.deepEqual(foldGroupsOf(mounted.engine), RECEIPT_FOLD_GROUPS, 'page load folds');
  assert.deepEqual(foldGroupsOf(live.engine), RECEIPT_FOLD_GROUPS, 'live append folds');
  assertEngineInvariants(live.context, live.root, live.root.children[live.root.children.length - 1],
      'live append');

  // The same log, one turn still running (no closing separator yet): the
  // receipts are placed in the pending tail on both paths.
  const openMount = mountEngine(log.slice(0, -1));
  settle(openMount.timers);
  const openLive = mountEngine([]);
  feedLive(openLive.engine, byId, LIVE_FEED.slice(0, -1));
  settle(openLive.timers);
  const openExpected = {
    turns: [],
    pendingIds: ['u0', 's1', 's2', 'u1', 's3', 'u2', 's4', 'u3', 'u4', 'final'],
  };
  assert.deepEqual(summaryOf(openMount.engine), openExpected, 'page load, turn running');
  assert.deepEqual(summaryOf(openLive.engine), openExpected, 'live append, turn running');
});

test('(k) the legacy DOM path draws the received inputs in the same places', () => {
  const log = receiptLog();
  const dom = mountCase(log.map(domItem));
  dom.context.applyTurnOutline(dom.root);

  const found = wrappers(dom.root);
  assert.equal(found.length, 1, 'one turn wrapper');
  assert.deepEqual(wrapSequenceOf(found[0]),
      ['u0', 'bar', 's1', 's2', 'u1', 'bar', 's3', 'u2', 'bar', 's4', 'u3', 'final', 'sep1']);
  const below = dom.root.children[dom.root.children.indexOf(found[0]) + 1];
  assert.equal(below.dataset.messageId, 'u4', 'the input no turn has received waits below the turn');
});

// Runs `action` with the engine's console.error captured, and returns the lines it logged.
function capturedErrors(context, action) {
  const original = context.console.error;
  const lines = [];
  context.console.error = (line) => lines.push(String(line));
  try {
    action();
  } finally {
    context.console.error = original;
  }
  return lines;
}

test('(k) a repeated receipt changes nothing', () => {
  const byId = new Map(receiptLog().map((message) => [message.id, message]));
  const live = mountEngine([]);
  feedLive(live.engine, byId, LIVE_FEED);
  settle(live.timers);
  const before = summaryOf(live.engine);

  live.engine.replaceMessage(Object.assign({}, byId.get('u1')));
  settle(live.timers);
  assert.deepEqual(summaryOf(live.engine), before, 'the same receipt again');
});

test('(k) a receipt that moves a message within a closed turn draws the turn as the page load does', () => {
  const log = receiptLog();
  const byId = new Map(log.map((message) => [message.id, message]));
  const moved = log.map((message) => (message.id === 'u1' ? Object.assign({}, message, {received_index: 9}) : message));
  const mounted = mountEngine(moved);
  settle(mounted.timers);
  const live = mountEngine([]);
  feedLive(live.engine, byId, LIVE_FEED);
  live.engine.replaceMessage(Object.assign({}, byId.get('u1'), {received_index: 9}));
  settle(live.timers);

  assert.deepEqual(summaryOf(live.engine), summaryOf(mounted.engine), 'live feed matches page load');
  assert.deepEqual(foldGroupsOf(live.engine), foldGroupsOf(mounted.engine), 'folds match page load');
  assertEngineInvariants(live.context, live.root, live.root.children[live.root.children.length - 1],
      'live append');
});

test('(k) a receipt for a message the list does not hold is logged, and the later events still appear', () => {
  const byId = new Map(receiptLog().map((message) => [message.id, message]));
  const live = mountEngine([]);
  feedLive(live.engine, byId, ['u0', 's1']);
  const logged = capturedErrors(live.context, () => live.engine.replaceMessage(
      m('user', 'ghost', 'before the loaded history', {event_index: 0, received_index: 1})));
  assert.equal(logged.length, 1, 'one line logged');
  assert.match(logged[0], /ghost/);
  feedLive(live.engine, byId, ['s2', 'final', 'sep1']);
  settle(live.timers);

  assert.deepEqual(entryIdsOf(summaryOf(live.engine)), [['u0', 's1', 's2', 'final', 'sep1']], 'later events');
});

// --- (k) a message that arrives before the turn's first output ---------------
// The same turn takes the message, so the page log and the live feed agree
// wherever the delivery row sits: before the first step or between steps.
function entryIdsOf(summary) {
  return summary.turns.map((turn) => turn.entryIds);
}

test('(k) a message received before the turn\'s first output sits at its receipt, live and on page load', () => {
  const log = [
    m('user', 'u0', 'ask zero', {event_index: 0}),
    m('user', 'u1', 'arrived before any output', {event_index: 1, received_index: 2}),
    m('assistant', 's1', 'step one', {event_index: 3}),
    m('assistant', 'final', 'the answer', {event_index: 4}),
    sep('sepA'),
  ];
  const byId = new Map(log.map((message) => [message.id, message]));
  const mounted = mountEngine(log);
  settle(mounted.timers);
  const live = mountEngine([]);
  feedLive(live.engine, byId, ['u0', 'u1', '!u1', 's1', 'final', 'sepA']);
  settle(live.timers);

  const expected = [['u0', 'u1', 's1', 'final', 'sepA']];
  assert.deepEqual(entryIdsOf(summaryOf(mounted.engine)), expected, 'page load');
  assert.deepEqual(entryIdsOf(summaryOf(live.engine)), expected, 'live append');
  assert.deepEqual(summaryOf(mounted.engine).pendingIds, [], 'page load pending');
  assert.deepEqual(summaryOf(live.engine).pendingIds, [], 'live append pending');
  assert.deepEqual(foldGroupsOf(live.engine), foldGroupsOf(mounted.engine), 'folds agree');
  assertEngineInvariants(live.context, live.root, live.root.children[live.root.children.length - 1],
      'live append');
});

test('(k) a message received after the first output splits the steps at its receipt, live and on page load', () => {
  const log = [
    m('user', 'u0', 'ask zero', {event_index: 0}),
    m('assistant', 's1', 'step one', {event_index: 1}),
    m('user', 'u1', 'arrived after step one', {event_index: 2, received_index: 3}),
    m('assistant', 'final', 'the answer', {event_index: 4}),
    sep('sepA'),
  ];
  const byId = new Map(log.map((message) => [message.id, message]));
  const mounted = mountEngine(log);
  settle(mounted.timers);
  const live = mountEngine([]);
  feedLive(live.engine, byId, ['u0', 's1', 'u1', '!u1', 'final', 'sepA']);
  settle(live.timers);

  const expected = [['u0', 's1', 'u1', 'final', 'sepA']];
  assert.deepEqual(entryIdsOf(summaryOf(mounted.engine)), expected, 'page load');
  assert.deepEqual(entryIdsOf(summaryOf(live.engine)), expected, 'live append');
  assert.deepEqual(summaryOf(mounted.engine).pendingIds, [], 'page load pending');
  assert.deepEqual(summaryOf(live.engine).pendingIds, [], 'live append pending');
  assertEngineInvariants(live.context, live.root, live.root.children[live.root.children.length - 1],
      'live append');
});

test('(l) a message no turn has received yet stays at the bottom, live and on page load', () => {
  const waiting = m('user', 'u1', 'still waiting', {event_index: 2});
  const log = [
    m('user', 'u0', 'ask zero', {event_index: 0}),
    m('assistant', 's1', 'step one', {event_index: 1}),
    m('assistant', 's2', 'step two', {event_index: 3}),
    sep('sepA'),
    waiting,
  ];
  const byId = new Map(log.map((message) => [message.id, message]));
  const mounted = mountEngine(log);
  settle(mounted.timers);
  const live = mountEngine([]);
  feedLive(live.engine, byId, ['u0', 's1', 'u1', 's2', 'sepA']);
  settle(live.timers);

  assert.deepEqual(entryIdsOf(summaryOf(mounted.engine)), [['u0', 's1', 's2', 'sepA']], 'page load');
  assert.deepEqual(entryIdsOf(summaryOf(live.engine)), [['u0', 's1', 's2', 'sepA']], 'live append');
  assert.deepEqual(summaryOf(mounted.engine).pendingIds, ['u1'], 'page load pending');
  assert.deepEqual(summaryOf(live.engine).pendingIds, ['u1'], 'live append pending');
});

// --- (k) a message a later turn receives --------------------------------------
// A receipt is logged past the separator of the turn that the message arrived in, so the next turn draws the
// message at its receipt. The separator carries its log index, which the placement compares with the receipt.
function closing(id, eventIndex) {
  return m('separator', id, '', {thinking_seconds: 42, event_index: eventIndex});
}

// Mounts the page log and feeds the live steps, then checks the turns each path draws. Returns both engines.
function assertSameTurns(log, liveFeed, expectedTurns, expectedPending, label) {
  const byId = new Map(log.map((message) => [message.id, message]));
  const mounted = mountEngine(log);
  settle(mounted.timers);
  const live = mountEngine([]);
  feedLive(live.engine, byId, liveFeed);
  settle(live.timers);

  assert.deepEqual(entryIdsOf(summaryOf(mounted.engine)), expectedTurns, label + ': page load');
  assert.deepEqual(entryIdsOf(summaryOf(live.engine)), expectedTurns, label + ': live feed');
  assert.deepEqual(summaryOf(mounted.engine).pendingIds, expectedPending, label + ': page load pending');
  assert.deepEqual(summaryOf(live.engine).pendingIds, expectedPending, label + ': live feed pending');
  assert.deepEqual(foldGroupsOf(live.engine), foldGroupsOf(mounted.engine), label + ': folds agree');
  assertEngineInvariants(live.context, live.root, live.root.children[live.root.children.length - 1], label);
  return {mounted, live};
}

test('(k) a message that arrives before turn A\'s first output is drawn in turn B at its receipt', () => {
  // u1 arrives while A has no output yet. A never takes it: the delivery row sits after A's separator, inside B.
  const log = [
    m('user', 'u0', 'ask zero', {event_index: 0}),
    m('user', 'u1', 'arrived before the first output', {event_index: 1, received_index: 6}),
    m('assistant', 's1', 'step one', {event_index: 2}),
    m('assistant', 'final', 'the answer', {event_index: 3}),
    closing('sepA', 4),
    m('assistant', 's3', 'step three', {event_index: 5}),
    m('assistant', 's4', 'step four', {event_index: 7}),
    m('assistant', 'final2', 'the second answer', {event_index: 8}),
    closing('sepB', 9),
  ];
  const liveFeed = ['u0', 'u1', 's1', 'final', 'sepA', 's3', '!u1', 's4', 'final2', 'sepB'];
  assertSameTurns(log, liveFeed,
      [['u0', 's1', 'final', 'sepA'], ['s3', 'u1', 's4', 'final2', 'sepB']], [], 'before first output, later turn');
});

test('(k) a message that arrives after turn A\'s first output splits turn B at its receipt', () => {
  const log = [
    m('user', 'u0', 'ask zero', {event_index: 0}),
    m('assistant', 's1', 'step one', {event_index: 1}),
    m('user', 'u1', 'arrived after the first output', {event_index: 2, received_index: 6}),
    m('assistant', 's2', 'step two', {event_index: 3}),
    closing('sepA', 4),
    m('assistant', 's3', 'step three', {event_index: 5}),
    m('assistant', 's4', 'step four', {event_index: 7}),
    m('assistant', 'final', 'the answer', {event_index: 8}),
    closing('sepB', 9),
  ];
  const liveFeed = ['u0', 's1', 'u1', 's2', 'sepA', 's3', '!u1', 's4', 'final', 'sepB'];
  assertSameTurns(log, liveFeed,
      [['u0', 's1', 's2', 'sepA'], ['s3', 'u1', 's4', 'final', 'sepB']], [], 'after first output, later turn');
});

test('(k) a message no turn has received stays at the bottom after a turn ends, live and on page load', () => {
  const log = [
    m('user', 'u0', 'ask zero', {event_index: 0}),
    m('assistant', 's1', 'step one', {event_index: 1}),
    m('assistant', 's2', 'step two', {event_index: 3}),
    closing('sepA', 4),
    m('user', 'u1', 'still waiting', {event_index: 5}),
  ];
  assertSameTurns(log, ['u0', 's1', 's2', 'sepA', 'u1'], [['u0', 's1', 's2', 'sepA']], ['u1'],
      'received by no turn');
});

test('(k) a message no turn receives, arriving before turn A\'s first output, stays at the bottom once A ends', () => {
  // A receives u0 at its delivery row and never takes u1, which arrived before A's first output. The page load
  // draws u1 after A's separator, as the server projects it. The live feed holds u1 where it arrived, and the
  // separator moves it to the same place.
  const log = [
    m('user', 'u0', 'ask zero', {event_index: 0, received_index: 1}),
    m('assistant', 's1', 'step one', {event_index: 3}),
    m('assistant', 'final', 'the answer', {event_index: 4}),
    closing('sepA', 5),
    m('user', 'u1', 'arrived before the first output', {event_index: 2}),
  ];
  assertSameTurns(log, ['u0', '!u0', 'u1', 's1', 'final', 'sepA'], [['u0', 's1', 'final', 'sepA']], ['u1'],
      'arrived before the first output, received by no turn');
});

// --- (m) a message no turn receives is drawn after its turn, live and on page load ---
// The page log is the server's order. The live feed sends the same message
// with a move ('>id') when its attached run ends without a delivery row for it.
test('(m) a message this page sent, which no turn receives, moves after its turn once its echo is in', () => {
  // The send draws the message under its request id. The move frame names the committed id, so the echo must have
  // given the entry that id for the move to find it.
  const log = [
    m('assistant', 's1', 'step one', {event_index: 1}),
    m('assistant', 'final', 'the answer', {event_index: 2}),
    closing('sepA', 3),
    m('user', 'u1', 'sent from this page', {event_index: 0, request_id: 'req-u1'}),
  ];
  assertSameTurns(log, ['*u1', 's1', 'final', 'sepA', '>u1'], [['s1', 'final', 'sepA']], ['u1'],
      'sent from this page, received by no turn');
});

test('(m) a message no turn receives, arriving before turn A\'s first output, is drawn after turn A on both paths', () => {
  const log = [
    m('assistant', 's1', 'step one', {event_index: 1}),
    m('assistant', 'final', 'the answer', {event_index: 2}),
    closing('sepA', 3),
    m('user', 'u1', 'arrived before the first output', {event_index: 0}),
  ];
  assertSameTurns(log, ['u1', 's1', 'final', 'sepA', '>u1'], [['s1', 'final', 'sepA']], ['u1'],
      'arrived before the first output, received by no turn');
});

test('(m) two messages that opened a turn with no delivery row stay at its head on both paths', () => {
  const log = [
    m('user', 'u0', 'ask zero', {event_index: 0}),
    m('user', 'u1', 'the second ask', {event_index: 1}),
    m('assistant', 's1', 'step one', {event_index: 2}),
    m('assistant', 'final', 'the answer', {event_index: 3}),
    closing('sepA', 4),
  ];
  assertSameTurns(log, ['u0', 'u1', 's1', 'final', 'sepA'], [['u0', 'u1', 's1', 'final', 'sepA']], [],
      'two opening messages, no delivery row');
});

test('(m) a third message that arrives before the first output moves after turn A; the two that opened it stay', () => {
  const log = [
    m('user', 'u0', 'ask zero', {event_index: 0}),
    m('user', 'u1', 'the second ask', {event_index: 1}),
    m('assistant', 's1', 'step one', {event_index: 3}),
    m('assistant', 'final', 'the answer', {event_index: 4}),
    closing('sepA', 5),
    m('user', 'u2', 'arrived before the first output', {event_index: 2}),
  ];
  assertSameTurns(log, ['u0', 'u1', 'u2', 's1', 'final', 'sepA', '>u2'],
      [['u0', 'u1', 's1', 'final', 'sepA']], ['u2'], 'third message, no delivery row');
});
