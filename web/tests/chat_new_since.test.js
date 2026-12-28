const assert = require('node:assert/strict');
const test = require('node:test');

const {
  FakeElement,
  fakeEngineNode,
  makeEngineTimers,
  installEngineTimers,
  installScrollTopClamp,
  settle,
  eMsg,
  loadChatContext,
} = require('./turn_engine_harness');
const {jsonResponse} = require('./lib/fetch_mock');
const {runIconModule} = require('./lib/static_sources');

// ---------------------------------------------------------------------------
// "New since your last visit" — chat/new-since.js's spec and the turn engine's
// placement of its divider and nothing-new line, on the same fake DOM as the
// For-you and Everything suites. Rows are read back by their data hooks, so a
// case asserts structure and the label's count, not styling.
// ---------------------------------------------------------------------------

function nsContext(root, stream) {
  const timers = makeEngineTimers();
  const {context} = loadChatContext({
    createTreeWalker() {
      return {};
    },
    getElementById(id) {
      if (id === 'messages') return root;
      if (id === 'streaming-msg') return stream;
      return null;
    },
  });
  installEngineTimers(context, timers);
  context.fetch = async () => (jsonResponse({}, 500));
  context.Chat.buildTurnEngineMessageNode = fakeEngineNode;
  runIconModule(context);
  return {context, timers};
}

function nsRig(
    messages,
    {
      view = 'everything', newSinceSeq = null, newSinceCount = null, newSinceOpenEnd = null, hasMoreOlder = false,
      forYouHead = null, clientHeight = 900, sessionId = 'sess-ns', scrollToNewSince,
    } = {}) {
  const root = new FakeElement('DIV', {id: 'messages', className: 'space-y-3'});
  root.clientHeight = clientHeight;
  installScrollTopClamp(root);
  const stream = new FakeElement('DIV', {id: 'streaming-msg'});
  root.appendChild(stream);
  const {context, timers} = nsContext(root, stream);
  const options = {view, newSinceSeq, newSinceCount, newSinceOpenEnd, hasMoreOlder};
  if (forYouHead) options.forYouHead = forYouHead;
  if (scrollToNewSince !== undefined) options.scrollToNewSince = scrollToNewSince;
  const engine = context.Chat.TurnEngine.mountIfAvailable(root, messages, sessionId, options);
  assert.ok(engine && engine.alive, 'the engine mounts the chat container');
  settle(timers);
  return {context, root, stream, timers, engine};
}

// The marker nodes the engine placed, in document order.
function markerNodes(root) {
  return root.querySelectorAll('[data-new-since]');
}

function markerOf(root, kind) {
  return markerNodes(root).find((el) => el.dataset.newSince === kind) || null;
}

function dividerLabel(root) {
  const label = root.querySelector('.new-since-label');
  return label ? label.textContent : null;
}

// ---- fixtures ---------------------------------------------------------------
// Seen history ends at event index 3; what follows is this visit's "new".
function seenTurn() {
  return [
    eMsg('user', 'u-old', 'old question', {event_index: 1}),
    eMsg('assistant', 'a-old', 'old answer', {event_index: 2}),
    eMsg('separator', 's-old', '', {event_index: 3, thinking_seconds: 5}),
  ];
}

// Rows after index 3: the user's own send, two dot-lighting replies and an
// error row, then rows that never count (assistant text, a thread reply).
function newRows() {
  return [
    eMsg('user', 'u-new', 'my own message', {event_index: 4}),
    eMsg('web_reply', 'w1', 'first new reply', {event_index: 5}),
    eMsg('web_reply_notice', 'n1', 'a notice for you', {event_index: 6}),
    eMsg('system', 'err1', 'Error: it broke', {event_index: 7}),
    eMsg('assistant', 'a-new', 'assistant text', {event_index: 8}),
    eMsg('thread_reply', 't1', 'a thread reply', {event_index: 9}),
  ];
}

const SEEN = 3;

// ---- the pure spec ----------------------------------------------------------

test('spec draws nothing without a stored position', () => {
  const {context} = nsRig([]);
  const {spec, isNewRow} = context.Chat.NewSince;
  const items = [
    {msg: eMsg('web_reply', 'w', 'reply', {event_index: 9})},
    {msg: eMsg('user', 'u', 'mine', {event_index: 10})},
  ];
  const none = spec(items, {lastSeenSeq: null, seenCount: 1, hasMoreOlder: false});
  assert.equal(none.kind, 'none');
  assert.equal(spec(items, null).kind, 'none');
  assert.equal(isNewRow(items[0].msg), true);
  assert.equal(isNewRow(items[1].msg), false, 'the reader\'s own message is never new');
});

test('spec counts only the rows the unread dot counts', () => {
  const {context} = nsRig([]);
  const {spec, isNewRow} = context.Chat.NewSince;
  const cases = [
    ['web_reply', true],
    ['web_reply_notice', true],
    ['system', 'Error: boom', true],
    ['system', 'Backend switched: a to b', false],
    ['user', false],
    ['assistant', false],
    ['thread_reply', false],
    ['listener', false],
    ['draft', false],
    ['web_status', false],
  ];
  for (const [role, content, expected] of cases.map((c) => c.length === 2 ? [c[0], null, c[1]] : c)) {
    const msg = eMsg(role, 'm', content || `${role} text`, {event_index: 9});
    assert.equal(isNewRow(msg), expected, `${role} ${JSON.stringify(content)}`);
  }

  const items = [
    eMsg('user', 'u', 'mine', {event_index: 4}),
    eMsg('web_reply', 'w', 'reply', {event_index: 5}),
    eMsg('system', 'e', 'Error: x', {event_index: 6}),
    eMsg('assistant', 'a', 'text', {event_index: 7}),
    eMsg('thread_reply', 't', 'thread', {event_index: 8}),
  ];
  const result = spec(items, {lastSeenSeq: 3, seenCount: 2, hasMoreOlder: false});
  assert.equal(result.kind, 'divider');
  assert.equal(result.anchor, items[1], 'the anchor is the caller\'s own first new item');
  assert.equal(result.count, 2, 'only the reply and the error row count');
});

test('the divider label is the server count, with no floor mark', () => {
  const {context} = nsRig([]);
  const {buildDividerNode} = context.Chat.NewSince;
  // The window holds one new row and older history is still unloaded: the label
  // still names the server's three, without a "+" that would mark a floor.
  const node = buildDividerNode({count: 3});
  assert.equal(node.querySelector('.new-since-label').textContent, '3 new since your last visit');
});

test('spec answers the nothing-new line when the server counted none', () => {
  const {context} = nsRig([]);
  const {spec} = context.Chat.NewSince;
  const items = [eMsg('user', 'u', 'mine', {event_index: 9})];
  assert.equal(spec(items, {lastSeenSeq: 5, seenCount: 0, hasMoreOlder: false}).kind, 'line');
  assert.equal(spec(items, {lastSeenSeq: 5, seenCount: 0, hasMoreOlder: true}).kind, 'line',
      'the count is the proof: the window need not reach the stored position');
});

test('spec throws when a stored position arrives without the server count', () => {
  const {context} = nsRig([]);
  const {spec} = context.Chat.NewSince;
  assert.throws(() => spec([], {lastSeenSeq: 5, seenCount: null, hasMoreOlder: false}),
      /without new_since_seen_count/);
});

test('spec throws when the loaded rows contradict the server count', () => {
  const {context} = nsRig([]);
  const {spec} = context.Chat.NewSince;
  // A loaded new row below the open's count: the server and the page's rule disagree.
  assert.throws(
      () => spec([eMsg('web_reply', 'w', 'reply', {event_index: 20})],
          {lastSeenSeq: 5, seenCount: 0, hasMoreOlder: false}),
      /exceed the server's count 0/);
  // The server counts rows the loaded history does not hold at all.
  assert.throws(
      () => spec([eMsg('user', 'u', 'mine', {event_index: 9})],
          {lastSeenSeq: 5, seenCount: 3, hasMoreOlder: false}),
      /none is loaded/);
});

test('a live reply or send clears the nothing-new line and preserves the divider', () => {
  const {context} = nsRig([]);
  const {spec} = context.Chat.NewSince;
  const items = [eMsg('user', 'u', 'mine', {event_index: 9}), eMsg('web_reply', 'w', 'live', {event_index: 10})];
  // The open left index 10 next, so the reply arrived after it: the server counted none, and the line leaves.
  const arrived = spec(items, {lastSeenSeq: 5, seenCount: 0, hasMoreOlder: false, openEnd: 10});
  assert.equal(arrived.kind, 'none');
  // A re-render paints a longer history. A send since the open's first paint still ends the line.
  const rerendered = spec([items[0]], {lastSeenSeq: 5, seenCount: 0, hasMoreOlder: false, openEnd: 10, visitFrom: 9});
  assert.equal(rerendered.kind, 'none');
  // An open that counted one new row keeps its divider and count when a later reply arrives below it.
  const openRow = eMsg('web_reply', 'o', 'open reply', {event_index: 7});
  const withArrival = [openRow, ...items];
  const divided = spec(withArrival, {lastSeenSeq: 5, seenCount: 1, hasMoreOlder: false, openEnd: 10});
  assert.equal(divided.kind, 'divider');
  assert.equal(divided.count, 1);
  assert.equal(divided.anchor, openRow);
  // The same reply, counted by the open itself, stays the server's one.
  const counted = spec(items, {lastSeenSeq: 5, seenCount: 1, hasMoreOlder: false, openEnd: 11});
  assert.equal(counted.count, 1);
});

test('a count mismatch draws no marker, reports it once, and the open still renders', () => {
  const root = new FakeElement('DIV', {id: 'messages', className: 'space-y-3'});
  root.clientHeight = 900;
  installScrollTopClamp(root);
  const stream = new FakeElement('DIV', {id: 'streaming-msg'});
  root.appendChild(stream);
  const {context, timers} = nsContext(root, stream);
  const errors = [];
  context.console.error = (...args) => errors.push(args.join(' '));
  // The server counted none after the stored position, yet a counted row is
  // loaded: spec throws, and the open must still render with no marker.
  const engine = context.Chat.TurnEngine.mountIfAvailable(
      root, [...seenTurn(), eMsg('web_reply', 'w1', 'reply', {event_index: 5})],
      'sess-mismatch', {view: 'foryou', newSinceSeq: SEEN, newSinceCount: 0});
  assert.ok(engine && engine.alive, 'the open renders despite the mismatch');
  settle(timers);
  assert.equal(markerNodes(root).length, 0, 'no marker draws on a mismatch');
  assert.ok(root.querySelector('[data-message-id="w1"]'), 'the messages still render');
  assert.equal(errors.length, 1, 'the mismatch reports once however often the spec runs');
  assert.match(errors[0], /sess-mismatch/);
  assert.match(errors[0], /exceed the server's count 0/);
});

// ---- the server's count ------------------------------------------------------
// `new_since_seen_count` names the rows the whole history holds after the
// stored position, so the spec never has to guess from the window: 0 proves
// nothing new, N seeks older pages until N rows are loaded, and the divider's
// count is the server's, never the window's.

test('spec count 0 draws the nothing-new line even with older pages pending', () => {
  const {context} = nsRig([]);
  const {spec} = context.Chat.NewSince;
  const items = [eMsg('user', 'u', 'mine', {event_index: 9})];
  const state = {lastSeenSeq: 5, seenCount: 0, hasMoreOlder: true};
  assert.equal(spec(items, state).kind, 'line',
      'the server counted the whole history: an empty window is proof, not a gap');
  assert.equal(spec([], state).kind, 'line');
});

test('spec count N asks for older pages while the window cannot cover it', () => {
  const {context} = nsRig([]);
  const {spec} = context.Chat.NewSince;
  const one = [eMsg('web_reply', 'w', 'reply', {event_index: 20})];
  const seeking = spec(one, {lastSeenSeq: 5, seenCount: 3, hasMoreOlder: true});
  assert.equal(seeking.kind, 'seek');
  assert.equal(seeking.count, 3);
  // Covered: the loaded rows meet the count, so the divider is above the first one.
  const covered = spec(
      [...one, eMsg('web_reply', 'w2', 'reply', {event_index: 21}),
        eMsg('system', 'e', 'Error: x', {event_index: 22})],
      {lastSeenSeq: 5, seenCount: 3, hasMoreOlder: true});
  assert.equal(covered.kind, 'divider');
  assert.equal(covered.count, 3, 'the label is the server count, not the window count');
  assert.equal(covered.anchor, one[0], 'the anchor is the earliest loaded new row');
});

test('spec count N with exhausted history divides what loaded', () => {
  const {context} = nsRig([]);
  const {spec} = context.Chat.NewSince;
  const partial = spec(
      [eMsg('web_reply', 'w', 'reply', {event_index: 20})],
      {lastSeenSeq: 5, seenCount: 3, hasMoreOlder: false});
  assert.equal(partial.kind, 'divider');
  assert.equal(partial.count, 3);
  assert.equal(partial.anchor.event_index, 20, 'the anchor is the loaded row itself');
});

// ---- For you ----------------------------------------------------------------

test('For you draws the divider above the first new row with its count', () => {
  const rig = nsRig([...seenTurn(), ...newRows()],
      {view: 'foryou', newSinceSeq: SEEN, newSinceCount: 3});
  const divider = markerOf(rig.root, 'divider');
  assert.ok(divider, 'the divider is in the list');
  assert.equal(dividerLabel(rig.root), '3 new since your last visit');
  const firstNew = rig.root.querySelector('[data-message-id="w1"]');
  assert.ok(firstNew, 'the first new reply renders');
  // The divider sits directly before the first new row in the flat list.
  assert.equal(firstNew.previousElementSibling, divider);
  assert.equal(markerOf(rig.root, 'line'), null, 'no nothing-new line beside a divider');
});

test('For you shows the nothing-new line at the list end when nothing is new', () => {
  const rig = nsRig(seenTurn(), {view: 'foryou', newSinceSeq: SEEN, newSinceCount: 0});
  assert.equal(markerOf(rig.root, 'divider'), null);
  const line = markerOf(rig.root, 'line');
  assert.ok(line, 'the nothing-new line is in the list');
  assert.equal(line.textContent, 'No new replies since your last visit');
  // It ends the list: only the stream holder follows it.
  const after = line.nextElementSibling;
  assert.ok(after && after.classList.contains('hidden'), 'the line is the last visible row');
});

test('For you draws neither marker without a stored position', () => {
  const rig = nsRig([...seenTurn(), ...newRows()], {view: 'foryou', newSinceSeq: null});
  assert.equal(markerNodes(rig.root).length, 0);
});

test('For you counts a head row the bootstrap carried as new', () => {
  const rig = nsRig(newRows(), {
    view: 'foryou',
    newSinceSeq: SEEN,
    newSinceCount: 4,
    forYouHead: [eMsg('web_reply', 'w-head', 'an older reply', {event_index: 5})],
  });
  assert.equal(dividerLabel(rig.root), '4 new since your last visit');
});

// What ends the line during a visit: this page's optimistic bubble (no index yet), a send or a counted reply the
// server committed after the open. Rows the dot never counts leave it.
for (const view of ['foryou', 'everything']) {
  const open = () => nsRig(seenTurn(), {view, newSinceSeq: SEEN, newSinceCount: 0, newSinceOpenEnd: 4});
  const arrive = (rig, msg) => {
    rig.context.appendMessageObject(msg, 'sess-ns', false);
    settle(rig.timers);
  };

  for (const [name, msg] of [
    ['a send, before the server answers', eMsg('user', 'r1', 'status now?', {delivery_status: 'Sending…'})],
    ['a committed send', eMsg('user', 'u-live', 'status now?', {event_index: 4})],
    ['a live reply', eMsg('web_reply', 'w-live', 'live reply', {event_index: 10})],
    ['a live error row', eMsg('system', 'e-live', 'Error: it broke', {event_index: 10})],
  ]) {
    test(`${view}: ${name} removes the nothing-new line for the rest of the open`, () => {
      const rig = open();
      assert.ok(markerOf(rig.root, 'line'), 'the line shows at the open');
      arrive(rig, msg);
      assert.equal(markerNodes(rig.root).length, 0, 'neither line nor divider remains');
      for (const other of [view === 'foryou' ? 'everything' : 'foryou', view]) {
        rig.engine.setView(other);
        settle(rig.timers);
        assert.equal(markerNodes(rig.root).length, 0, `it does not return in ${other}`);
      }
    });
  }

  test(`${view}: a row the dot never counts leaves the nothing-new line`, () => {
    const rig = open();
    arrive(rig, eMsg('thread_reply', 't-live', 'a thread reply', {event_index: 10}));
    assert.ok(markerOf(rig.root, 'line'));
  });

  test(`${view}: an older page leaves the nothing-new line`, () => {
    const rig = nsRig(seenTurn(),
        {view, newSinceSeq: SEEN, newSinceCount: 0, newSinceOpenEnd: 4, hasMoreOlder: true});
    rig.engine.prependMessages([eMsg('user', 'u-older', 'older', {event_index: 0})]);
    settle(rig.timers);
    assert.ok(markerOf(rig.root, 'line'));
  });
}

test('a re-render of the same open keeps the first paint\'s end index; a new open takes its own', () => {
  const {context} = nsRig([]);
  const {noteOpen, stateFor} = context.Chat.NewSince;
  noteOpen('sess-r', SEEN, 0, false, 4, true);
  noteOpen('sess-r', SEEN, 0, false, 9, false);
  assert.equal(stateFor('sess-r').visitFrom, 4);
  noteOpen('sess-r', SEEN, 0, false, 9, true);
  assert.equal(stateFor('sess-r').visitFrom, 9);
});

test('an older page moves the divider above the first new row, with the server count', () => {
  // Three new rows counted by the server; the window holds two, the third sits
  // older than the window. The divider waits at the top of the loaded rows.
  const rig = seekRig(
      [eMsg('web_reply', 'w1', 'reply', {event_index: 20}), eMsg('web_reply', 'w2', 'reply', {event_index: 21})],
      {view: 'foryou', newSinceSeq: 5, newSinceCount: 3, hasMoreOlder: true});
  assert.equal(dividerLabel(rig.root), '3 new since your last visit');
  assert.equal(markerOf(rig.root, 'divider').nextElementSibling, rig.root.querySelector('[data-message-id="w1"]'),
      'while older pages load, the count waits above the first loaded row');
  // The page that lands reaches back past the stored position and holds the
  // third new row: the divider moves above it.
  rig.engine.setHasMoreOlder(false);
  rig.engine.prependMessages([
    eMsg('user', 'u-old', 'old', {event_index: 3}),
    eMsg('web_reply', 'w-old', 'older reply', {event_index: 7}),
    eMsg('separator', 's-old', '', {event_index: 8, thinking_seconds: 3}),
  ]);
  settle(rig.timers);
  assert.equal(dividerLabel(rig.root), '3 new since your last visit');
  const firstNew = rig.root.querySelector('[data-message-id="w-old"]');
  assert.ok(firstNew, 'the older reply loaded');
  assert.equal(firstNew.previousElementSibling, markerOf(rig.root, 'divider'));
});

test('a reply that arrives during the visit does not move an evicted anchor\'s divider', () => {
  // The open counted one new reply at index 2. The reader scrolls down past it, so the window no longer holds it;
  // a reply that arrives during the visit then lands in the window. The divider stays at the window's top edge.
  const messages = [
    eMsg('user', 'u0', 'start', {event_index: 1}),
    eMsg('web_reply', 'w-anchor', 'the first new reply', {event_index: 2}),
  ];
  let index = 3;
  for (let i = 0; i < 160; i++) {
    messages.push(eMsg('user', `pu${i}`, `question ${i}`, {event_index: index++}));
    messages.push(eMsg('assistant', `pa${i}`, `answer ${i} with some words`, {event_index: index++}));
    messages.push(eMsg('separator', `ps${i}`, '', {event_index: index++, thinking_seconds: 3}));
  }
  const rig = nsRig(messages, {
    view: 'everything', newSinceSeq: 1, newSinceCount: 1, newSinceOpenEnd: index, clientHeight: 300,
  });
  rig.engine.pinnedIntent = true;
  rig.engine.reproject('resize');
  settle(rig.timers);
  assert.equal(rig.root.querySelector('[data-message-id="w-anchor"]'), null, 'the window has evicted the anchor');
  rig.engine.pinnedIntent = true;
  rig.context.appendMessageObject(eMsg('web_reply', 'w-live', 'live reply', {event_index: index}), 'sess-ns', false);
  settle(rig.timers);
  assert.ok(rig.root.querySelector('[data-message-id="w-live"]'), 'the live reply is on the page');
  const divider = markerOf(rig.root, 'divider');
  assert.ok(divider, 'the divider stays in the list');
  assert.equal(dividerLabel(rig.root), '1 new since your last visit');
  assert.equal(divider.nextElementSibling, rig.engine.domBySeg.get(rig.engine.segments[rig.engine.window.start]),
      'the divider waits at the window\'s top edge, not above the reply that arrived during the visit');
});

// ---- Everything -------------------------------------------------------------

test('Everything draws the divider above the same first new message', () => {
  const rig = nsRig([...seenTurn(), ...newRows()],
      {view: 'everything', newSinceSeq: SEEN, newSinceCount: 3});
  const divider = markerOf(rig.root, 'divider');
  assert.ok(divider, 'the divider is in the list');
  assert.equal(dividerLabel(rig.root), '3 new since your last visit');
  const firstNew = rig.root.querySelector('[data-message-id="w1"]');
  assert.ok(firstNew);
  assert.equal(firstNew.previousElementSibling, divider,
      'the line sits on the same message in Everything as in For you');
});

test('Everything puts the divider above a folded turn\'s row', () => {
  const messages = [
    eMsg('user', 'u1', 'old question', {event_index: 1}),
    eMsg('web_reply', 'w1', 'the new reply', {event_index: 2}),
    eMsg('separator', 's1', '', {event_index: 3, thinking_seconds: 9}),
    eMsg('user', 'u2', 'later question', {event_index: 4}),
    eMsg('assistant', 'a2', 'later answer', {event_index: 5}),
    eMsg('separator', 's2', '', {event_index: 6, thinking_seconds: 9}),
  ];
  const rig = nsRig(messages, {view: 'everything', newSinceSeq: 1, newSinceCount: 1});
  const divider = markerOf(rig.root, 'divider');
  assert.ok(divider);
  assert.equal(dividerLabel(rig.root), '1 new since your last visit');
  const wraps = rig.root.querySelectorAll('.turn-wrap');
  assert.equal(wraps.length, 2, 'two settled turns');
  assert.equal(wraps[0].dataset.turnOpen, 'false', 'the older turn is folded');
  assert.equal(divider.nextElementSibling, wraps[0],
      'a folded turn shows one row, so the marker rides above it');
});

test('an open that overflows the viewport scrolls the divider to the top', () => {
  // Enough new replies that the list is far taller than the viewport.
  const messages = [eMsg('user', 'u0', 'start', {event_index: 1})];
  for (let i = 1; i <= 30; i++) {
    messages.push(eMsg('web_reply', `w${i}`, `reply number ${i} with some text`, {event_index: 10 + i}));
  }
  const rig = nsRig(messages, {view: 'everything', newSinceSeq: 1, newSinceCount: 30, clientHeight: 300});
  const divider = markerOf(rig.root, 'divider');
  assert.ok(divider);
  assert.equal(rig.engine.pinnedIntent, false, 'the open lands reading, not pinned to the bottom');
  const top = divider.getBoundingClientRect().top;
  assert.ok(Math.abs(top - 12) < 1.5,
      `the divider rests 12px under the viewport's top edge, reads ${top}`);
});

test('an open whose new content fits keeps the bottom pin', () => {
  const rig = nsRig([...seenTurn(), ...newRows()], {
    view: 'everything', newSinceSeq: SEEN, newSinceCount: 3, clientHeight: 2000,
  });
  assert.ok(markerOf(rig.root, 'divider'));
  assert.equal(rig.engine.pinnedIntent, true, 'a fitting list keeps following the bottom');
  assert.equal(rig.root.scrollHeight - rig.root.scrollTop - rig.root.clientHeight <= 1, true,
      'content that fits stays pinned at the bottom');
});

test('For you overflows scroll the divider to the top too', () => {
  const messages = [eMsg('user', 'u0', 'start', {event_index: 1})];
  for (let i = 1; i <= 30; i++) {
    messages.push(eMsg('web_reply', `w${i}`, `reply number ${i}`, {event_index: 10 + i}));
  }
  const rig = nsRig(messages, {view: 'foryou', newSinceSeq: 1, newSinceCount: 30, clientHeight: 300});
  const divider = markerOf(rig.root, 'divider');
  assert.ok(divider);
  assert.equal(rig.engine.pinnedIntent, false);
  const top = divider.getBoundingClientRect().top;
  assert.ok(Math.abs(top - 12) < 1.5, `the divider rests at the top edge, reads ${top}`);
});

// ---- the engine's older-page seek --------------------------------------------
// The server's count can name rows the window never loaded: the spec answers
// 'seek' and the engine asks the page's older-page seek (registered.olderSeek,
// sidebar/session-older.js in the page, a stub here) to land pages until the
// spec's coverage holds. The count shows at once, at the top of the loaded rows.

function seekRig(messages, options) {
  const root = new FakeElement('DIV', {id: 'messages', className: 'space-y-3'});
  root.clientHeight = 900;
  installScrollTopClamp(root);
  const stream = new FakeElement('DIV', {id: 'streaming-msg'});
  root.appendChild(stream);
  const {context, timers} = nsContext(root, stream);
  const seeks = [];
  context.Chat.registerOlderSeek({
    pending: () => false,
    seek: (container, isLoaded, settle, limitFor) => seeks.push({isLoaded, settle, limitFor}),
  });
  const engine = context.Chat.TurnEngine.mountIfAvailable(root, messages, 'sess-seek', options);
  assert.ok(engine && engine.alive, 'the engine mounts the chat container');
  settle(timers);
  return {context, root, stream, timers, engine, seeks};
}

test('For you seeks older pages until the count is covered, with the count shown at once', () => {
  // The window holds one of the three new rows; the other two sit below it.
  const rig = seekRig(
      [eMsg('user', 'u-w', 'window question', {event_index: 50}),
        eMsg('web_reply', 'w1', 'visible reply', {event_index: 60})],
      {view: 'foryou', newSinceSeq: 3, newSinceCount: 3, hasMoreOlder: true});
  const early = markerOf(rig.root, 'divider');
  assert.ok(early, 'the count shows at once, at the top of the loaded rows');
  assert.equal(dividerLabel(rig.root), '3 new since your last visit');
  assert.equal(early.nextElementSibling, rig.root.querySelector('[data-message-id="u-w"]'),
      'the divider waits above the first loaded row');
  assert.ok(rig.seeks.length >= 1, 'the spec asked the page for older pages');
  assert.equal(rig.seeks[0].isLoaded(), false, 'the coverage check still seeks');
  assert.equal(typeof rig.seeks[0].limitFor, 'function', 'the seek sizes each request to the gap');
  assert.equal(rig.seeks[0].limitFor(100), 97,
      'the ask is the events between the cursor and the stored position (100 - 3)');
  // The page lands the older rows the window lacked.
  rig.engine.setHasMoreOlder(false);
  rig.engine.prependMessages([
    eMsg('user', 'u-p', 'older question', {event_index: 5}),
    eMsg('web_reply', 'w0', 'hidden reply', {event_index: 10}),
    eMsg('system', 'e0', 'Error: earlier', {event_index: 11}),
  ]);
  settle(rig.timers);
  assert.equal(dividerLabel(rig.root), '3 new since your last visit');
  const divider = markerOf(rig.root, 'divider');
  assert.ok(divider);
  const firstNew = rig.root.querySelector('[data-message-id="w0"]');
  assert.ok(firstNew, 'the divider anchors on the earliest loaded new row');
  assert.equal(firstNew.previousElementSibling, divider);
});

test('Everything seeks older pages the same way', () => {
  const rig = seekRig(
      [eMsg('user', 'u-w', 'window question', {event_index: 50}),
        eMsg('web_reply', 'w1', 'visible reply', {event_index: 60})],
      {view: 'everything', newSinceSeq: 3, newSinceCount: 3, hasMoreOlder: true});
  assert.ok(markerOf(rig.root, 'divider'), 'the count shows at once');
  assert.equal(dividerLabel(rig.root), '3 new since your last visit');
  assert.ok(rig.seeks.length >= 1);
  rig.engine.setHasMoreOlder(false);
  rig.engine.prependMessages([
    eMsg('user', 'u-p', 'older question', {event_index: 5}),
    eMsg('web_reply', 'w0', 'hidden reply', {event_index: 10}),
    eMsg('system', 'e0', 'Error: earlier', {event_index: 11}),
  ]);
  settle(rig.timers);
  assert.equal(dividerLabel(rig.root), '3 new since your last visit');
  assert.ok(markerOf(rig.root, 'divider'));
});

test('a server count of 0 shows the nothing-new line even with older pages pending', () => {
  const rig = nsRig([eMsg('user', 'u', 'mine', {event_index: 9})],
      {view: 'foryou', newSinceSeq: 5, newSinceCount: 0, hasMoreOlder: true});
  assert.ok(markerOf(rig.root, 'line'), 'the count is the proof the window lacked');
  assert.equal(markerOf(rig.root, 'divider'), null);
});

// ---- the open's recorded state ----------------------------------------------

test('noteOpen feeds the mount, and the read reports the newest event index', () => {
  const messages = [...seenTurn(), eMsg('web_reply', 'w1', 'reply', {event_index: 5})];
  const root = new FakeElement('DIV', {id: 'messages', className: 'space-y-3'});
  root.clientHeight = 900;
  installScrollTopClamp(root);
  const stream = new FakeElement('DIV', {id: 'streaming-msg'});
  root.appendChild(stream);
  const {context, timers} = nsContext(root, stream);
  // session-open.js records the position before the engine mounts; the mount
  // option stays empty here on purpose.
  context.Chat.NewSince.noteOpen('sess-open', SEEN, 1, false, 6);
  const engine = context.Chat.TurnEngine.mountIfAvailable(root, messages, 'sess-open', {view: 'foryou'});
  assert.ok(engine);
  settle(timers);
  assert.equal(dividerLabel(root), '1 new since your last visit',
      'the mount reads the position and count the open recorded, not a mount option');
  assert.equal(context.Chat.NewSince.maxSeenSeq('sess-open'), 5,
      'the read reports the newest event index the engine holds');
  assert.equal(context.Chat.NewSince.maxSeenSeq('sess-other'), null,
      'another session reports no position');
});

// ---- worker sessions ---------------------------------------------------------
// A worker's For you shows its summary card and Chao's messages only; the
// counted rows (its run errors) live in Everything, and the view cannot page
// older history. The marker still reads the server's count over the whole
// loaded transcript: count 0 draws the nothing-new line, count N draws the
// divider at the top of the list — never a seek the view could not resolve.

function workerNsRig(
    messages,
    {view = 'foryou', newSinceSeq = null, newSinceCount = null, newSinceOpenEnd = null, hasMoreOlder = false} = {}) {
  const root = new FakeElement('DIV', {id: 'messages', className: 'space-y-3'});
  root.clientHeight = 900;
  installScrollTopClamp(root);
  const stream = new FakeElement('DIV', {id: 'streaming-msg'});
  root.appendChild(stream);
  const {context, timers} = nsContext(root, stream);
  context.Chat.ForYou.setSession({profile: 'worker'});
  const card = new FakeElement('DIV', {className: 'worker-summary'});
  context.Chat.ForYou.replaceSummaryCardRenderer(() => card);
  const seeks = [];
  context.Chat.registerOlderSeek({
    pending: () => false,
    seek: (container, isLoaded, settleSeek, limitFor) =>
      seeks.push({isLoaded, settle: settleSeek, limitFor}),
  });
  const engine = context.Chat.TurnEngine.mountIfAvailable(root, messages, 'sess-worker', {
    view, newSinceSeq, newSinceCount, newSinceOpenEnd, hasMoreOlder,
  });
  assert.ok(engine && engine.alive, 'the engine mounts the chat container');
  settle(timers);
  return {context, root, stream, timers, engine, seeks};
}

// A worker transcript's counted row: a run error, which For you never shows.
function workerError(id, index) {
  return eMsg('system', id, 'Error: the run failed', {event_index: index, kind: 'run_error'});
}

test('worker For you draws the server count\'s divider at the top of the list', () => {
  const rig = workerNsRig(
      [eMsg('user', 'u1', 'the task', {event_index: 4}),
        eMsg('assistant', 'a1', 'working', {event_index: 5}),
        workerError('e1', 6),
        eMsg('user', 'u2', 'a later message', {event_index: 7})],
      {newSinceSeq: 3, newSinceCount: 1, newSinceOpenEnd: 8});
  const divider = markerOf(rig.root, 'divider');
  assert.ok(divider, 'the divider is in the list');
  assert.equal(dividerLabel(rig.root), '1 new since your last visit');
  assert.equal(rig.root.firstElementChild, divider,
      'no shown row can anchor it, so the count holds the top of the list');
  assert.equal(rig.seeks.length, 0, 'the view cannot page, so no seek arms');
  assert.equal(markerOf(rig.root, 'line'), null);
});

test('worker For you shows the count at once while counted rows sit below the window', () => {
  // The open counted two run errors the loaded transcript tail does not reach.
  const rig = workerNsRig(
      [eMsg('user', 'u1', 'the task', {event_index: 20})],
      {newSinceSeq: 3, newSinceCount: 2, newSinceOpenEnd: 21, hasMoreOlder: true});
  const early = markerOf(rig.root, 'divider');
  assert.ok(early, 'the count shows at once, at the top of the list');
  assert.equal(dividerLabel(rig.root), '2 new since your last visit');
  assert.equal(rig.root.firstElementChild, early);
  assert.equal(rig.seeks.length, 0, 'a seek the view cannot resolve never arms');
  // An older page landing brings one counted row into the transcript: the
  // divider keeps the top place and the server's count.
  rig.engine.setHasMoreOlder(false);
  rig.engine.prependMessages([
    eMsg('user', 'u0', 'older', {event_index: 8}),
    workerError('e0', 9),
  ]);
  settle(rig.timers);
  assert.equal(dividerLabel(rig.root), '2 new since your last visit');
  assert.equal(rig.root.firstElementChild, markerOf(rig.root, 'divider'));
});

test('worker Everything asks for the whole transcript the position cannot gap', () => {
  // Everything pages a worker's history; the cursor counts transcript messages
  // and the stored position counts transcript events, so no gap is measurable —
  // the seek asks for the open's event_count, which bounds the message count.
  const rig = workerNsRig(
      [eMsg('user', 'u1', 'the task', {event_index: 20})],
      {view: 'everything', newSinceSeq: 3, newSinceCount: 2, newSinceOpenEnd: 21, hasMoreOlder: true});
  assert.ok(rig.seeks.length >= 1, 'the spec asked the page for older pages');
  assert.equal(typeof rig.seeks[0].limitFor, 'function');
  assert.equal(rig.seeks[0].limitFor(7), 21,
      'the ask is the whole transcript, not a cursor-minus-position gap');
});

test('worker For you draws the nothing-new line when the server counted none', () => {
  const rig = workerNsRig(
      [eMsg('user', 'u1', 'the task', {event_index: 4}), workerError('e1', 5)],
      {newSinceSeq: 5, newSinceCount: 0, newSinceOpenEnd: 6, hasMoreOlder: true});
  assert.equal(markerOf(rig.root, 'divider'), null);
  assert.ok(markerOf(rig.root, 'line'), 'count 0 is the proof the window lacked');
});

test('a worker send removes the nothing-new line in both views', () => {
  for (const view of ['foryou', 'everything']) {
    const rig = workerNsRig(
        [eMsg('user', 'u1', 'the task', {event_index: 4})],
        {view, newSinceSeq: 5, newSinceCount: 0, newSinceOpenEnd: 6});
    assert.ok(markerOf(rig.root, 'line'));
    rig.context.appendMessageObject(
        eMsg('user', 'r1', 'status now?', {delivery_status: 'Sending…'}), 'sess-worker', true);
    settle(rig.timers);
    assert.equal(markerNodes(rig.root).length, 0);
  }
});

test('worker For you draws neither marker without a stored position', () => {
  const rig = workerNsRig(
      [eMsg('user', 'u1', 'the task', {event_index: 4}), workerError('e1', 5)],
      {newSinceSeq: null, newSinceCount: null, newSinceOpenEnd: 6});
  assert.equal(markerNodes(rig.root).length, 0);
});
