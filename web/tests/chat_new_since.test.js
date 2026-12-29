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

const VIEWS = ['foryou', 'everything'];
const SESSION = 'sess-ns';

// An open of SESSION: `seen` is the stored position, `count` the server's count after it, and `openEnd` the index the
// open left next. `seeks` collects the older-page seeks the engine asks the page for, and `errors` the console's.
function openRig(messages, {
  view = 'everything', seen = null, count = null, openEnd = null, hasMoreOlder = false, forYouHead = [],
  clientHeight = 900, worker = false,
} = {}) {
  const root = new FakeElement('DIV', {id: 'messages', className: 'space-y-3'});
  root.clientHeight = clientHeight;
  installScrollTopClamp(root);
  const stream = new FakeElement('DIV', {id: 'streaming-msg'});
  root.appendChild(stream);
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
  if (worker) {
    const card = new FakeElement('DIV', {className: 'worker-summary'});
    context.Chat.ForYou.setSession({profile: 'worker'});
    context.Chat.ForYou.replaceSummaryCardRenderer(() => card);
  }
  const errors = [];
  context.console.error = (...args) => errors.push(args.join(' '));
  const seeks = [];
  context.Chat.registerOlderSeek({
    pending: () => false,
    seek: (container, isLoaded, settleSeek, limitFor) => seeks.push({isLoaded, limitFor}),
  });
  const {NewSince} = context.Chat;
  NewSince.noteOpen(SESSION, seen, count, hasMoreOlder, openEnd, true);
  const engine = context.Chat.TurnEngine.mountIfAvailable(root, messages, SESSION, {view, forYouHead});
  assert.ok(engine && engine.alive, 'the engine mounts the chat container');
  settle(timers);
  return {
    NewSince, root, engine, seeks, errors,
    settle: () => settle(timers),
    arrive(msg) {
      context.appendMessageObject(msg, SESSION, false);
      settle(timers);
    },
    landOlderPage(page) {
      engine.setHasMoreOlder(false);
      engine.prependMessages(page);
      settle(timers);
    },
    rowOf: (id) => root.querySelector(`[data-message-id="${id}"]`),
    // The one marker on the page as [kind, text], or null when none is drawn.
    marker() {
      const nodes = root.querySelectorAll('[data-new-since]');
      assert.ok(nodes.length <= 1, 'a page never draws two markers');
      return nodes.length ? [nodes[0].dataset.newSince, nodes[0].textContent] : null;
    },
    markerNode: () => root.querySelector('[data-new-since]'),
  };
}

const divider = (count) => ['divider', `${count} new since your last visit`];
const LINE = ['line', 'No new replies since your last visit'];

const reply = (id, index) => eMsg('web_reply', id, `reply ${id}`, {event_index: index});
const mine = (id, index) => eMsg('user', id, `message ${id}`, {event_index: index});
const errorRow = (id, index) => eMsg('system', id, 'Error: it broke', {event_index: index});

// ---- fixtures ---------------------------------------------------------------
// Seen history ends at event index 3; what follows is this visit's "new".
const SEEN = 3;

function seenTurn() {
  return [
    mine('u-old', 1),
    eMsg('assistant', 'a-old', 'old answer', {event_index: 2}),
    eMsg('separator', 's-old', '', {event_index: 3, thinking_seconds: 5}),
  ];
}

// The user's own send, three rows the count names, then rows that never count.
function newRows() {
  return [
    mine('u-new', 4),
    reply('w1', 5),
    eMsg('web_reply_notice', 'n1', 'a notice for you', {event_index: 6}),
    errorRow('err1', 7),
    eMsg('assistant', 'a-new', 'assistant text', {event_index: 8}),
    eMsg('thread_reply', 't1', 'a thread reply', {event_index: 9}),
  ];
}

// ---- the pure spec ----------------------------------------------------------

test('only the rows the unread dot counts are new', () => {
  const {isNewRow} = openRig([]).NewSince;
  for (const [role, content, expected] of [
    ['web_reply', 'text', true],
    ['web_reply_notice', 'text', true],
    ['system', 'Error: boom', true],
    ['system', 'Backend switched: a to b', false],
    ['user', 'text', false],
    ['assistant', 'text', false],
    ['thread_reply', 'text', false],
    ['listener', 'text', false],
    ['draft', 'text', false],
    ['web_status', 'text', false],
  ]) {
    assert.equal(isNewRow(eMsg(role, 'm', content)), expected, `${role} ${content}`);
  }
});

test('spec answers from the server count and the loaded rows', () => {
  const {spec} = openRig([]).NewSince;
  const loaded = [mine('u', 4), reply('w', 6), errorRow('e', 7), eMsg('thread_reply', 't', 'text', {event_index: 8})];
  // [case, state, the marker's kind, its count, the index in `loaded` of the row it sits above]
  for (const [name, state, kind, count, anchor] of [
    ['no recorded open', null, 'none'],
    ['no stored position', {lastSeenSeq: null, seenCount: null}, 'none'],
    ['every counted row is loaded', {lastSeenSeq: 5, seenCount: 2, hasMoreOlder: true}, 'divider', 2, 1],
    ['older pages hold the rest', {lastSeenSeq: 5, seenCount: 9, hasMoreOlder: true}, 'seek', 9, 0],
    ['the history ends short of the count', {lastSeenSeq: 5, seenCount: 9, hasMoreOlder: false}, 'divider', 9, 1],
    ['the count is proof, whatever the window holds', {lastSeenSeq: 8, seenCount: 0, hasMoreOlder: true}, 'line'],
    ['a reply after the open keeps the count and the anchor',
      {lastSeenSeq: 5, seenCount: 1, hasMoreOlder: false, openEnd: 7}, 'divider', 1, 1],
    ['a reply after the open ends the line', {lastSeenSeq: 5, seenCount: 0, hasMoreOlder: false, openEnd: 6}, 'none'],
    ['a send after the first paint ends the line of a re-render',
      {lastSeenSeq: 8, seenCount: 0, hasMoreOlder: false, openEnd: 9, visitFrom: 4}, 'none'],
  ]) {
    const result = spec(loaded, state);
    assert.deepEqual([result.kind, result.count, result.anchor], [kind, count, loaded[anchor]], name);
  }
  for (const [items, state, message] of [
    [[], {lastSeenSeq: 5, seenCount: null}, /without new_since_seen_count/],
    [loaded, {lastSeenSeq: 5, seenCount: 1}, /2 loaded new rows exceed the server's count 1/],
    [loaded, {lastSeenSeq: 8, seenCount: 3}, /none is loaded/],
  ]) {
    assert.throws(() => spec(items, state), message);
  }
});

test('a count mismatch draws no marker, reports it once, and the open still renders', () => {
  const rig = openRig([...seenTurn(), reply('w1', 5)], {view: 'foryou', seen: SEEN, count: 0});
  assert.equal(rig.marker(), null);
  assert.ok(rig.rowOf('w1'), 'the messages still render');
  assert.equal(rig.errors.length, 1, 'the mismatch reports once however often the spec runs');
  assert.match(rig.errors[0], /sess-ns: new-since: 1 loaded new rows exceed the server's count 0/);
});

test('a re-render of the same open keeps the first paint\'s end index; a new open takes its own', () => {
  const {noteOpen, stateFor} = openRig([]).NewSince;
  noteOpen('sess-r', SEEN, 0, false, 4, true);
  noteOpen('sess-r', SEEN, 0, false, 9, false);
  assert.equal(stateFor('sess-r').visitFrom, 4);
  noteOpen('sess-r', SEEN, 0, false, 9, true);
  assert.equal(stateFor('sess-r').visitFrom, 9);
});

test('the read reports the newest event index of the displayed session alone', () => {
  const {NewSince} = openRig([...seenTurn(), reply('w1', 5)]);
  assert.equal(NewSince.maxSeenSeq(SESSION), 5);
  assert.equal(NewSince.maxSeenSeq('sess-other'), null);
});

// ---- placement --------------------------------------------------------------

test('Everything puts the divider above a folded turn\'s row', () => {
  const rig = openRig([
    mine('u1', 1),
    reply('w1', 2),
    eMsg('separator', 's1', '', {event_index: 3, thinking_seconds: 9}),
    mine('u2', 4),
    eMsg('assistant', 'a2', 'later answer', {event_index: 5}),
    eMsg('separator', 's2', '', {event_index: 6, thinking_seconds: 9}),
  ], {seen: 1, count: 1});
  assert.deepEqual(rig.marker(), divider(1));
  const older = rig.root.querySelector('.turn-wrap');
  assert.equal(older.dataset.turnOpen, 'false', 'the older turn is folded');
  assert.equal(rig.markerNode().nextElementSibling, older);
});

test('For you counts a head row the bootstrap carried as new', () => {
  const rig = openRig(newRows(), {view: 'foryou', seen: SEEN, count: 4, forYouHead: [reply('w-head', 4)]});
  assert.deepEqual(rig.marker(), divider(4));
  assert.equal(rig.rowOf('w-head').previousElementSibling, rig.markerNode());
});

for (const view of VIEWS) {
  test(`${view}: the divider sits above the first new row, and no stored position draws nothing`, () => {
    const rig = openRig([...seenTurn(), ...newRows()], {view, seen: SEEN, count: 3});
    assert.deepEqual(rig.marker(), divider(3));
    assert.equal(rig.rowOf('w1').previousElementSibling, rig.markerNode());
    assert.equal(openRig([...seenTurn(), ...newRows()], {view}).marker(), null);
  });

  test(`${view}: the count shows at once and older pages load until they cover it or the history ends`, () => {
    // The window holds one of the four new rows, and the last older page brings two more.
    const rig = openRig([mine('u-w', 50), reply('w1', 60)], {view, seen: SEEN, count: 4, hasMoreOlder: true});
    assert.deepEqual(rig.marker(), divider(4));
    const [seek] = rig.seeks;
    assert.equal(seek.isLoaded(), false);
    assert.equal(seek.limitFor(100), 97, 'the ask is the events between the cursor and the stored position');
    if (view === 'foryou') assert.equal(rig.markerNode().nextElementSibling, rig.rowOf('u-w'), 'above the first row');
    rig.landOlderPage([mine('u-p', 2), reply('w0', 10), errorRow('e0', 11)]);
    assert.equal(seek.isLoaded(), true);
    assert.deepEqual(rig.marker(), divider(4));
    assert.equal(rig.rowOf('w0').previousElementSibling, rig.markerNode());
  });

  test(`${view}: new content taller than the viewport opens with the divider at the top`, () => {
    const replies = Array.from({length: 30}, (_, i) => reply(`w${i}`, 10 + i));
    const rig = openRig([mine('u0', 1), ...replies], {view, seen: 1, count: 30, clientHeight: 300});
    assert.equal(rig.engine.pinnedIntent, false, 'the open lands reading, not pinned to the bottom');
    const {top} = rig.markerNode().getBoundingClientRect();
    assert.ok(Math.abs(top - 12) < 1.5, `the divider rests 12px under the viewport's top edge, reads ${top}`);
  });

  test(`${view}: the nothing-new line ends the list and outlasts an older page and a row that never counts`, () => {
    const rig = openRig(seenTurn(), {view, seen: SEEN, count: 0, openEnd: 4, hasMoreOlder: true});
    assert.deepEqual(rig.marker(), LINE);
    const after = rig.markerNode().nextElementSibling;
    assert.ok(view === 'foryou' ? after.classList.contains('hidden') : after === rig.engine.bottomSpacer);
    rig.landOlderPage([mine('u-older', 0)]);
    rig.arrive(eMsg('thread_reply', 't-live', 'a thread reply', {event_index: 10}));
    assert.deepEqual(rig.marker(), LINE);
  });

  // What ends the line during a visit: this page's optimistic bubble (no index yet), a send or a counted reply the
  // server committed after the open.
  for (const [name, msg, worker] of [
    ['a send, before the server answers', eMsg('user', 'r1', 'status now?', {delivery_status: 'Sending…'}), false],
    ['a send to a worker', eMsg('user', 'r2', 'status now?', {delivery_status: 'Sending…'}), true],
    ['a committed send', mine('u-live', 4), false],
    ['a live reply', reply('w-live', 10), false],
    ['a live error row', errorRow('e-live', 10), false],
  ]) {
    test(`${view}: ${name} removes the nothing-new line for the rest of the open`, () => {
      const rig = openRig(seenTurn(), {view, worker, seen: SEEN, count: 0, openEnd: 4});
      assert.deepEqual(rig.marker(), LINE);
      rig.arrive(msg);
      assert.equal(rig.marker(), null);
      for (const other of [...VIEWS].sort((a) => (a === view ? 1 : -1))) {
        rig.engine.setView(other);
        rig.settle();
        assert.equal(rig.marker(), null, `it does not return in ${other}`);
      }
    });
  }
}

test('an open whose new content fits keeps the bottom pin', () => {
  const {root, engine, marker} = openRig([...seenTurn(), ...newRows()], {seen: SEEN, count: 3, clientHeight: 2000});
  assert.deepEqual(marker(), divider(3));
  assert.equal(engine.pinnedIntent, true, 'a fitting list keeps following the bottom');
  assert.ok(root.scrollHeight - root.scrollTop - root.clientHeight <= 1);
});

test('a reply that arrives during the visit does not move an evicted anchor\'s divider', () => {
  // The open counted one new reply at index 2, and the pinned window at the history's end no longer holds it.
  const messages = [mine('u0', 1), reply('w-anchor', 2)];
  for (let i = 0; i < 160; i++) {
    messages.push(
        mine(`pu${i}`, 3 + 3 * i),
        eMsg('assistant', `pa${i}`, `answer ${i} with some words`, {event_index: 4 + 3 * i}),
        eMsg('separator', `ps${i}`, '', {event_index: 5 + 3 * i, thinking_seconds: 3}));
  }
  const openEnd = 3 + 3 * 160;
  const rig = openRig(messages, {seen: 1, count: 1, openEnd, clientHeight: 300});
  const {engine} = rig;
  engine.pinnedIntent = true;
  engine.reproject('resize');
  rig.settle();
  assert.equal(rig.rowOf('w-anchor'), null, 'the window has evicted the anchor');
  engine.pinnedIntent = true;
  rig.arrive(reply('w-live', openEnd));
  assert.ok(rig.rowOf('w-live'), 'the live reply is on the page');
  assert.deepEqual(rig.marker(), divider(1));
  assert.equal(rig.markerNode().nextElementSibling, engine.domBySeg.get(engine.segments[engine.window.start]),
      'the divider waits at the window\'s top edge, not above the reply that arrived during the visit');
});

// ---- worker sessions ---------------------------------------------------------
// A worker's For you shows its summary card and Chao's messages only; the
// counted rows (its run errors) live in Everything, and the view cannot page
// older history. The count therefore holds the top of the list, and never
// starts a seek the view could not resolve.

test('worker For you shows the count at the top of the list and never seeks', () => {
  const task = [mine('u1', 20), errorRow('e1', 21)];
  for (const [name, state, expected] of [
    ['every counted row is loaded', {seen: 3, count: 1, openEnd: 22}, divider(1)],
    ['counted rows sit below the window', {seen: 3, count: 2, openEnd: 22, hasMoreOlder: true}, divider(2)],
    ['nothing is new', {seen: 21, count: 0, openEnd: 22, hasMoreOlder: true}, LINE],
    ['no stored position', {openEnd: 22}, null],
  ]) {
    const rig = openRig(task, {view: 'foryou', worker: true, ...state});
    const check = () => {
      assert.deepEqual(rig.marker(), expected, name);
      assert.equal(rig.root.firstElementChild === rig.markerNode(), Boolean(state.count), name);
      assert.equal(rig.seeks.length, 0, name);
    };
    check();
    if (state.count === 2) {
      rig.landOlderPage([mine('u0', 8), errorRow('e0', 9)]);
      check();
    }
  }
});

test('worker Everything asks for the whole transcript the position cannot gap', () => {
  // The cursor counts transcript messages and the stored position counts transcript events, so no gap is measurable:
  // the seek asks for the open's event_count, which bounds the message count.
  const rig = openRig([mine('u1', 20)], {worker: true, seen: 3, count: 2, openEnd: 21, hasMoreOlder: true});
  assert.equal(rig.seeks[0].limitFor(7), 21);
});
