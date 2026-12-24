const assert = require('node:assert/strict');
const test = require('node:test');

const {
  FakeElement,
  fakeEngineNode,
  makeEngineTimers,
  installEngineTimers,
  installScrollTopClamp,
  settle,
  scrollTo,
  eMsg,
} = require('./turn_engine_harness');
const {baseSessionContext, createChatSidebarContext} = require('./session_context_stub');
const {jsonResponse} = require('./lib/fetch_mock');

// ---------------------------------------------------------------------------
// Open landing position: an idle session opens at the top of its latest
// assistant reply (the status block's home), a running or non-prose open
// keeps the bottom pin. These cases drive the real renderSessionView through
// the sidebar context, the way the first load and a session switch land.
// ---------------------------------------------------------------------------

const CLIENT_HEIGHT = 300;

// The engine's message-node factory with a per-message height override: the
// tall-reply case needs one message taller than the viewport, which the
// default leaf heights cannot express.
function heightNodeFactory(msg) {
  const el = fakeEngineNode(msg);
  if (msg.fakeHeight != null) el.__baseHeight = msg.fakeHeight;
  return el;
}

// One closed turn: user head, assistant conclusion, separator. `extra` rides
// on the assistant message so a turn can carry the height override.
function turn(prefix, i, extra = {}) {
  return [
    eMsg('user', `${prefix}h${i}`, `question ${i}`),
    eMsg('assistant', `${prefix}c${i}`, `answer ${i}`, extra),
    eMsg('separator', `${prefix}p${i}`, '', {thinking_seconds: 30 + i, event_index: 1000 + i}),
  ];
}

// Mirrors transcriptRig in chat_scroll_reading_position.test.js: a chat
// container with the turn engine supported, driving the real renderSessionView
// with a master session's bootstrap payload.
function openRig({
  messages,
  session = {},
  thinkingSince = null,
  pendingDraft = null,
  clientHeight = CLIENT_HEIGHT,
  stored = false,
  search = '',
  hash = '',
  opened = false,
  hasMore = false,
  oldestOrdinal = 0,
  fetch = null,
} = {}) {
  const root = new FakeElement('DIV', {id: 'messages', className: 'space-y-3'});
  root.clientHeight = clientHeight;
  installScrollTopClamp(root);
  const stream = new FakeElement('DIV', {id: 'streaming-msg'});
  root.appendChild(stream);
  // index.html's Thinking bar, which the render of a mid-turn session shows.
  const bar = {thinking: new FakeElement('DIV', {id: 'thinking', className: 'hidden'}),
    'thinking-time': new FakeElement('SPAN', {id: 'thinking-time'})};
  const {context} = baseSessionContext();
  // The page sets THINKING_SINCE from the payload before every open path
  // renders; the rig takes it as the scenario's flight state.
  context.THINKING_SINCE = thinkingSince;
  context.toasts = [];
  context.showToast = (msg) => context.toasts.push(msg);
  context.document.createElement = (tag) => new FakeElement(tag);
  context.document.createTreeWalker = () => ({});
  context.document.getElementById = (id) => {
    if (id === 'messages') return root;
    if (id === 'streaming-msg') return stream;
    if (id in bar) return bar[id];
    for (const child of root.children) {
      if (child.id === id) return child;
    }
    return null;
  };
  context.document.querySelector = () => null;
  context.document.querySelectorAll = () => [];
  const timers = makeEngineTimers();
  installEngineTimers(context, timers);
  context.setInterval = () => 0;
  context.clearInterval = () => {};
  context.fetch = fetch || (async () => (jsonResponse({}, 500)));
  // The page URL the open reads its draft link from: the query names the session, the fragment the card.
  context.location = Object.assign({}, context.location, {search, hash});
  // draft-link.js listens for clicks on the document as it loads; a test fires a click through that listener.
  const clickListeners = [];
  context.document.addEventListener = (type, fn) => {
    if (type === 'click') clickListeners.push(fn);
  };
  createChatSidebarContext(context);
  context.Chat.buildTurnEngineMessageNode = heightNodeFactory;
  const payloadSession = Object.assign(
      {id: 'session-a', name: 'open position', backend: 'claude-opus-4.6', round_ratings: {}},
      session);
  const payload = {
    session: payloadSession,
    messages,
    pending_draft: pendingDraft,
    event_count: 40,
    oldest_message_ordinal: oldestOrdinal,
    active_backend: 'claude-opus-4.6',
    active_backend_type: '',
    switchable_backends: [],
    has_more: hasMore,
  };
  if (payloadSession.profile === 'worker') {
    payload.worker_summary = {task_state: 'open', runs: [], closing: {}};
  }
  context.renderSessionView(payload, {stored, opened});
  const engine = context.Chat.activeTurnEngineFor(root);
  assert.ok(engine && engine.alive, 'the turn engine mounted for the open');
  const fireDocumentClick = (event) => clickListeners.forEach((fn) => fn(event));
  return {context, root, engine, timers, fireDocumentClick};
}

// Viewport-relative top of a message node in the fake layout (container top
// = 0); the anchored reply must sit at 0.
function anchorY(root, id) {
  const el = root.querySelector(`[data-message-id="${id}"]`);
  assert.ok(el, `message ${id} is in the DOM`);
  return el.getBoundingClientRect().top - root.getBoundingClientRect().top;
}

function distanceFromBottom(root) {
  return root.scrollHeight - root.scrollTop - root.clientHeight;
}

test('an idle open lands at the top of a last reply taller than the viewport', () => {
  const messages = [...turn('t0_', 0), ...turn('t1_', 1, {fakeHeight: 900})];
  const rig = openRig({messages});
  settle(rig.timers);
  assert.ok(distanceFromBottom(rig.root) > 1, 'the tall reply left the view above the bottom');
  assert.ok(Math.abs(anchorY(rig.root, 't1_c1')) <= 1, 'the last reply opens at the viewport top');
  assert.equal(rig.engine.pinnedIntent, false, 'an anchored open does not follow appends');
});

test('an idle open of a fitting reply lands at the bottom and follows the next turn', () => {
  // Eight finished turns: the last reply (70px) fits the 300px viewport while
  // the folded history around it does not, so the anchor restore clamps to
  // the maximum scroll. The open does not pin there. The engine records
  // "follow the next turn" when the mount restore leaves the view at the
  // bottom, so late layout changes cannot drag the view down. The next append
  // re-arms the pin when it lands.
  const messages = [];
  for (let i = 0; i < 8; i++) messages.push(...turn(`t${i}_`, i));
  const rig = openRig({messages});
  assert.ok(rig.root.scrollHeight > rig.root.clientHeight + 80, 'the history overflows the viewport');
  assert.ok(rig.engine.lastRestoreClamp, 'the anchor restore asked past the scroll range');
  assert.ok(distanceFromBottom(rig.root) <= 1, 'the clamped restore landed at the bottom');
  assert.equal(rig.engine.pinnedIntent, false, 'the open does not re-arm the pin');
  assert.equal(rig.engine.followNextTurn, true, 'the open records the deferred follow');
  settle(rig.timers);
  assert.equal(rig.engine.pinnedIntent, false, 'the idle slices do not pin');
  assert.equal(rig.engine.followNextTurn, true, 'the deferred follow survives the idle slices');

  // A WS-shaped arrival (no force) follows through the record.
  rig.context.appendMessageObject(eMsg('user', 'live-1', 'next question'), 'session-a', false);
  settle(rig.timers);
  assert.ok(distanceFromBottom(rig.root) <= 1, 'the append kept the view at the bottom');
  assert.equal(rig.engine.pinnedIntent, true, 'the append re-armed the pin');
  assert.equal(rig.engine.followNextTurn, false, 'the append consumed the record');
});

test('a short reply whose tail placeholder shrinks follows the next turn', () => {
  // Eight finished turns, then one trailing system message after the last
  // separator. The engine groups it into a pending flat segment that opens as
  // a placeholder at its estimate, 64 + 14 × 21 = 358px for 1000 chars. That
  // is far taller than the 54px it renders at. The mount restore leaves the
  // view above the bottom and sets no record. Then the placeholder resolving
  // shrinks the content, the restore clamps the view to the bottom, and the
  // engine sets the record there.
  const messages = [];
  for (let i = 0; i < 8; i++) messages.push(...turn(`t${i}_`, i));
  messages.push(eMsg('system', 'tail-1', 'x'.repeat(1000), {fakeHeight: 30}));
  const rig = openRig({messages});
  assert.ok(rig.root.querySelector('.turn-placeholder'), 'the tail segment opened as a placeholder');
  assert.ok(distanceFromBottom(rig.root) > 1, 'the mount restore left the view above the bottom');
  assert.equal(rig.engine.followNextTurn, false, 'no follow record before the placeholder resolves');
  settle(rig.timers);
  assert.equal(rig.root.querySelector('.turn-placeholder'), null, 'every placeholder resolved');
  assert.ok(distanceFromBottom(rig.root) <= 1, 'the shrink left the view at the bottom');
  assert.equal(rig.engine.followNextTurn, true, 'the restore at the bottom set the record');

  rig.context.appendMessageObject(eMsg('user', 'live-1', 'next question'), 'session-a', false);
  settle(rig.timers);
  assert.ok(distanceFromBottom(rig.root) <= 1, 'the append brought the view to the bottom');
  assert.equal(rig.engine.pinnedIntent, true, 'the append re-armed the pin');
});

test('a tall reply keeps its top and sets no record when the tail placeholder shrinks', () => {
  // The same trailing placeholder under a reply taller than the viewport: the
  // shrink lands below the anchored reply, and the restore holds the reply top
  // at the viewport top. The view never reaches the bottom, so the engine sets
  // no record.
  const messages = [];
  for (let i = 0; i < 8; i++) messages.push(...turn(`t${i}_`, i, i === 7 ? {fakeHeight: 900} : {}));
  messages.push(eMsg('system', 'tail-1', 'x'.repeat(1000), {fakeHeight: 30}));
  const rig = openRig({messages});
  settle(rig.timers);
  assert.equal(rig.root.querySelector('.turn-placeholder'), null, 'every placeholder resolved');
  assert.equal(rig.engine.followNextTurn, false, 'the view never reached the bottom');
  assert.ok(Math.abs(anchorY(rig.root, 't7_c7')) <= 1, 'the reply top held the viewport top');
});

test('an idle open of a fitting reply keeps the reply top when the view shrinks', () => {
  // Size the viewport to the content below the reply top, measured by a probe
  // open. The reply top opens exactly at the viewport top with the view
  // exactly at the bottom — the shape a late usage strip or trigger tray
  // then shrinks. A bottom-pinned view would follow the shrink and push the
  // reply top off the first screen; the deferred follow holds the position.
  const messages = [];
  for (let i = 0; i < 8; i++) messages.push(...turn(`t${i}_`, i));
  const probe = openRig({messages});
  settle(probe.timers);
  const replyContentTop = probe.root.scrollTop + anchorY(probe.root, 't7_c7');
  const belowReply = probe.root.scrollHeight - replyContentTop;

  const rig = openRig({messages, clientHeight: belowReply});
  settle(rig.timers);
  assert.ok(distanceFromBottom(rig.root) <= 1, 'the open landed at the bottom');
  assert.ok(Math.abs(anchorY(rig.root, 't7_c7')) <= 1, 'the reply top opens at the viewport top');

  const beforeTop = anchorY(rig.root, 't7_c7');
  rig.root.clientHeight = belowReply - 60;
  rig.engine.handleResize();
  settle(rig.timers);
  const afterTop = anchorY(rig.root, 't7_c7');
  assert.ok(
      Math.abs(afterTop - beforeTop) <= 1,
      `the reply top held its place across the shrink (${beforeTop} -> ${afterTop})`);
  assert.ok(afterTop >= 0, 'the reply top stayed on the first screen');
  assert.equal(rig.engine.pinnedIntent, false, 'the shrink did not pin');
  assert.equal(rig.engine.followNextTurn, true, 'the open\'s deferred follow survived the shrink');
});

test('a fitting reply opened at the bottom follows an append that lands after a shrink', () => {
  const messages = [];
  for (let i = 0; i < 8; i++) messages.push(...turn(`t${i}_`, i));
  const rig = openRig({messages});
  settle(rig.timers);
  assert.equal(rig.engine.followNextTurn, true, 'the open records the deferred follow');

  rig.root.clientHeight = CLIENT_HEIGHT - 60;
  rig.engine.handleResize();
  settle(rig.timers);
  assert.equal(rig.engine.pinnedIntent, false, 'the shrink did not pin');
  assert.equal(rig.engine.followNextTurn, true, 'the shrink kept the deferred follow');

  rig.context.appendMessageObject(eMsg('user', 'live-1', 'next question'), 'session-a', false);
  settle(rig.timers);
  assert.ok(distanceFromBottom(rig.root) <= 1, 'the append brought the view to the bottom');
  assert.equal(rig.engine.pinnedIntent, true, 'the append re-armed the pin');
  assert.equal(rig.engine.followNextTurn, false, 'the append consumed the record');
});

test('a reader scroll after a fitting open cancels the deferred follow', () => {
  const messages = [];
  for (let i = 0; i < 8; i++) messages.push(...turn(`t${i}_`, i));
  const rig = openRig({messages});
  settle(rig.timers);
  assert.equal(rig.engine.followNextTurn, true, 'the open records the deferred follow');

  scrollTo(rig.timers, rig.root, rig.root.scrollTop - 100);
  settle(rig.timers);
  assert.equal(rig.engine.followNextTurn, false, 'the reader scroll cleared the record');
  assert.equal(rig.engine.pinnedIntent, false, 'an upward scroll does not pin');

  const parked = rig.root.scrollTop;
  rig.context.appendMessageObject(eMsg('user', 'live-1', 'next question'), 'session-a', false);
  settle(rig.timers);
  assert.equal(rig.root.scrollTop, parked, 'the append left the reader where they parked');
});

test('an idle open of a tall reply keeps the reply top when the view shrinks', () => {
  const messages = [...turn('t0_', 0), ...turn('t1_', 1, {fakeHeight: 900})];
  const rig = openRig({messages});
  settle(rig.timers);
  assert.ok(Math.abs(anchorY(rig.root, 't1_c1')) <= 1, 'the tall reply opens at the viewport top');

  rig.root.clientHeight = CLIENT_HEIGHT - 60;
  rig.engine.handleResize();
  settle(rig.timers);
  assert.ok(Math.abs(anchorY(rig.root, 't1_c1')) <= 1, 'the reply top stayed at the viewport top');
});

test('a session with a turn in flight keeps the bottom-pinned mount', () => {
  const messages = [...turn('t0_', 0), ...turn('t1_', 1, {fakeHeight: 900})];
  const rig = openRig({messages, thinkingSince: '2026-04-02T10:00:00.000Z'});
  settle(rig.timers);
  assert.equal(rig.engine.pinnedIntent, true, 'the default mount is bottom-pinned');
  assert.ok(distanceFromBottom(rig.root) <= 1, 'the open landed at the bottom');
});

test('a worker session keeps the bottom-pinned mount', () => {
  const messages = [...turn('t0_', 0), ...turn('t1_', 1, {fakeHeight: 900})];
  const rig = openRig({messages, session: {profile: 'worker'}});
  settle(rig.timers);
  assert.equal(rig.engine.pinnedIntent, true, 'the default mount is bottom-pinned');
  assert.ok(distanceFromBottom(rig.root) <= 1, 'the open landed at the bottom');
});

test('openMountOptions anchors the last assistant message and defaults otherwise', () => {
  const rig = openRig({messages: [...turn('t0_', 0)]});
  const openMountOptions = rig.context.openMountOptions;
  assert.ok(openMountOptions, 'openMountOptions is exposed for the open path');

  // Messages after the reply carry other roles (the closed turn's separator,
  // a system notice); the anchor stays on the reply.
  const messages = [
    eMsg('user', 'h1', 'question'),
    eMsg('assistant', 'c1', 'answer'),
    eMsg('separator', 'p1', '', {thinking_seconds: 30, event_index: 1001}),
    eMsg('system', 's1', 'notice'),
  ];
  const session = {id: 'session-a', name: 'open position', round_ratings: {}};
  const data = {pending_draft: null};

  // Field-wise comparison: options come from the vm context, whose Object
  // prototype deepStrictEqual's realm check would reject.
  const options = openMountOptions(session, data, messages);
  assert.equal(options && options.pinned, false, 'the anchor mount is unpinned');
  assert.equal(options && options.readingAnchor && options.readingAnchor.kind, 'message', 'anchor kind');
  assert.equal(options && options.readingAnchor && options.readingAnchor.id, 'c1', 'anchor is the last assistant message');
  assert.equal(options && options.readingAnchor && options.readingAnchor.offset, 0, 'anchor offset');

  assert.equal(openMountOptions({profile: 'worker'}, data, messages), null, 'worker session');
  rig.context.THINKING_SINCE = '2026-04-02T10:00:00.000Z';
  assert.equal(openMountOptions(session, data, messages), null, 'turn in flight');
  rig.context.THINKING_SINCE = null;
  assert.equal(openMountOptions(session, {pending_draft: {content: 'partial'}}, messages), null, 'draft content');
  assert.equal(openMountOptions(session, {pending_draft: {thinking: 'mid-thought'}}, messages), null, 'draft thinking');
  assert.equal(
      openMountOptions(session, data, [eMsg('user', 'h1', 'question')]),
      null, 'no assistant message');
});

// Counts the list's writes from now on: each child it adds, removes or replaces, and each scrollTop write that moves
// the position. The engine writes its list through these instance methods and the scroll setter, so a wrapper on the
// list sees every write the engine makes.
function countListWrites(root) {
  const writes = {children: 0, scrolls: 0};
  for (const name of ['appendChild', 'insertBefore', 'removeChild']) {
    const original = root[name];
    root[name] = function countedWrite(...args) {
      writes.children++;
      return original.apply(this, args);
    };
  }
  const scroll = Object.getOwnPropertyDescriptor(root, 'scrollTop');
  Object.defineProperty(root, 'scrollTop', {
    configurable: true,
    get() { return scroll.get.call(this); },
    set(value) {
      if (value !== scroll.get.call(this)) writes.scrolls++;
      scroll.set.call(this, value);
    },
  });
  return writes;
}

// A stored copy's first window is built before its paint, so the idle pass after the paint writes nothing to the list:
// no child is replaced and no scroll position moves. The reader's anchored open and a bottom-pinned open both hold.
test('a stored first screen writes no list child and no scroll position after its paint', () => {
  const messages = [];
  for (let i = 0; i < 30; i++) messages.push(...turn('p', i));
  for (const thinkingSince of [null, '2026-04-02T10:00:00.000Z']) {
    const {root, timers} = openRig({messages, thinkingSince, stored: true});
    const writes = countListWrites(root);
    settle(timers);
    assert.deepEqual(writes, {children: 0, scrolls: 0},
        `the idle pass after the paint (thinkingSince ${thinkingSince})`);
  }
});

// The one insert that ends a stored first screen's catch-up adds its own message and moves no window member. A window
// sized from the paint's estimates would shrink here, removing and re-inserting the rows above the reader.
test('the insert that completes a stored first screen adds only its own node', () => {
  const messages = [];
  for (let i = 0; i < 30; i++) messages.push(...turn('p', i));
  for (const thinkingSince of [null, '2026-04-02T10:00:00.000Z']) {
    const {root, timers, engine} = openRig({messages, thinkingSince, stored: true});
    settle(timers);
    const writes = countListWrites(root);
    engine.appendMessage(eMsg('assistant', 'missed1', 'a missed answer', {event_index: 2000}));
    settle(timers);
    assert.ok(writes.children <= 2,
        `the insert writes ${writes.children} list children (thinkingSince ${thinkingSince})`);
  }
});

// ---------------------------------------------------------------------------
// Draft links: `/?session=<id>#draft-<draft id>` opens the session at the card
// with that draft id, its bottom (the send button) in view. The card is matched
// by its draft id as data. The jump runs once per opened link and never sends.
// ---------------------------------------------------------------------------

const SESSION_QUERY = '?session=session-a';
const DRAFT_FLASH_CLASS = 'draft-card-flash';
const MANAGER = {profile: 'manager'};

// A draft card as the engine holds it: `draftId` is the id a link names, and the message id is the engine's own.
function draftCard(draftId, extra = {}) {
  return eMsg('draft', `msg-${draftId}`, `draft ${draftId}`,
      Object.assign({draft_id: draftId, fakeHeight: 120}, extra));
}

// A session whose first message is the card, with eight finished turns after it. An idle open of such a session
// leaves the card above the viewport.
function historyWithCard(draftId = 'd1', extra = {}) {
  const messages = [draftCard(draftId, extra)];
  for (let i = 0; i < 8; i++) messages.push(...turn(`t${i}_`, i));
  return messages;
}

// The card's top and bottom in the viewport (container top = 0), or null when the card is not rendered.
function cardSpan(root, id) {
  const el = root.querySelector(`[data-message-id="${id}"]`);
  if (!el) return null;
  const top = anchorY(root, id);
  return {top, bottom: top + el.getBoundingClientRect().height};
}

function inView(root, id) {
  const span = cardSpan(root, id);
  return span !== null && span.top >= 0 && span.bottom <= CLIENT_HEIGHT;
}

const encoder = new TextEncoder();

// An events page as the older-page loader reads it: its JSON body arrives as one chunk.
function eventsPage(payload) {
  const bytes = encoder.encode(JSON.stringify(payload));
  let sent = false;
  return {
    ok: true,
    status: 200,
    body: {
      getReader() {
        return {
          async read() {
            if (sent) return {done: true};
            sent = true;
            return {done: false, value: bytes};
          },
        };
      },
    },
  };
}

// Lets the older-page loader's promise chain run to its landing.
async function flush() {
  for (let i = 0; i < 10; i++) await new Promise((resolve) => setImmediate(resolve));
}

test('a session opened through a draft link brings the card into view', () => {
  const rig = openRig({messages: historyWithCard(), search: SESSION_QUERY, hash: '#draft-d1', opened: true});
  settle(rig.timers);
  assert.ok(
      inView(rig.root, 'msg-d1'), `the card sits in the viewport (${JSON.stringify(cardSpan(rig.root, 'msg-d1'))})`);
  assert.equal(rig.engine.pinnedIntent, false, 'the jump holds the card, not the bottom');
});

test('a For you session opened through a draft link brings the card into view', () => {
  const rig = openRig({
    messages: historyWithCard(), session: MANAGER, search: SESSION_QUERY, hash: '#draft-d1', opened: true,
  });
  settle(rig.timers);
  assert.ok(
      inView(rig.root, 'msg-d1'), `the card sits in the viewport (${JSON.stringify(cardSpan(rig.root, 'msg-d1'))})`);
});

test('a session opened without a draft link keeps the bottom-pinned open', () => {
  const rig = openRig({messages: historyWithCard(), session: MANAGER, search: SESSION_QUERY, opened: true});
  settle(rig.timers);
  assert.equal(rig.engine.pinnedIntent, true, 'the open is bottom-pinned');
  assert.ok(distanceFromBottom(rig.root) <= 1, 'the open landed at the bottom');
});

test('the jump marks the card for a moment, then clears the mark', () => {
  const rig = openRig({messages: historyWithCard(), search: SESSION_QUERY, hash: '#draft-d1', opened: true});
  const card = rig.root.querySelector('[data-message-id="msg-d1"]');
  assert.ok(card, 'the linked card is rendered');
  assert.ok(card.classList.contains(DRAFT_FLASH_CLASS), 'the card is marked as the jump lands');
  settle(rig.timers);
  assert.equal(card.classList.contains(DRAFT_FLASH_CLASS), false, 'the mark clears after its moment');
});

test('a draft link to a card in unloaded older history loads older pages until the card lands', async () => {
  const bootstrap = [];
  for (let i = 0; i < 8; i++) bootstrap.push(...turn(`t${i}_`, i));
  const older = [draftCard('d1'), ...turn('o0_', 0)];
  const urls = [];
  const fetch = async (url) => {
    urls.push(url);
    return eventsPage({messages: older, has_more: false, next_before: 400});
  };
  const rig = openRig({
    messages: bootstrap, search: SESSION_QUERY, hash: '#draft-d1', opened: true,
    hasMore: true, oldestOrdinal: 500, fetch,
  });
  await flush();
  settle(rig.timers);
  assert.deepEqual(urls, ['/api/sessions/session-a/events?before=500&limit=40'],
      'one older page carried the card');
  assert.ok(inView(rig.root, 'msg-d1'), 'the card landed in view');
  assert.ok(urls.every((url) => !url.includes('/send')), 'the link sends nothing');
});

test('a draft link to a replaced card lands on the newest card that replaced it', () => {
  const messages = [draftCard('d1'), draftCard('d2', {replaces: 'd1'})];
  for (let i = 0; i < 8; i++) messages.push(...turn(`t${i}_`, i));
  const rig = openRig({messages, search: SESSION_QUERY, hash: '#draft-d1', opened: true});
  settle(rig.timers);
  assert.ok(inView(rig.root, 'msg-d2'), 'the newest replacing card is in view');
});

test('a draft link to a draft the session does not hold says so once and keeps the open where it was', () => {
  const plain = openRig({messages: historyWithCard(), search: SESSION_QUERY, opened: true});
  settle(plain.timers);
  const parked = plain.root.scrollTop;

  const rig = openRig({messages: historyWithCard(), search: SESSION_QUERY, hash: '#draft-no-such-card', opened: true});
  settle(rig.timers);
  assert.equal(rig.context.toasts.length, 1, 'the page says so once');
  assert.equal(rig.engine.alive, true, 'the engine stays mounted');
  assert.equal(rig.root.scrollTop, parked, 'the open stays where the plain open put it');
});

test('a click on a draft link into the open session brings its card into view', () => {
  const rig = openRig({messages: historyWithCard(), session: MANAGER, search: SESSION_QUERY, opened: true});
  settle(rig.timers);
  const urls = [];
  rig.context.fetch = async (url) => {
    urls.push(url);
    return jsonResponse({}, 500);
  };
  const followLink = rig.context.Sidebar.draftLink.followLink;
  assert.equal(followLink('/?session=session-a#draft-d1'), true, 'a link into this session is handled');
  settle(rig.timers);
  assert.ok(inView(rig.root, 'msg-d1'), 'the card is in view after the click');
  assert.equal(followLink('/?session=session-b#draft-d1'), false, 'a link into another session is left to the browser');
  assert.ok(urls.every((url) => !url.includes('/send')), 'the link sends nothing');
});

test('a click on a same-session Waiting on you item in the Status view shows the list and brings the card into view', () => {
  const rig = openRig({messages: historyWithCard(), session: MANAGER, search: SESSION_QUERY, opened: true});
  settle(rig.timers);
  rig.context.setChatView('status');
  assert.equal(rig.root.classList.contains('hidden'), true, 'the Status view hides the message list');
  // The Open link of a Waiting on you item: a link into the open session's draft card.
  const link = new FakeElement('A');
  link.setAttribute('href', '/?session=session-a#draft-d1');
  let prevented = false;
  rig.fireDocumentClick({
    target: {closest: (selector) => (selector === 'a[href]' ? link : null)},
    button: 0, ctrlKey: false, metaKey: false, shiftKey: false, altKey: false,
    preventDefault() { prevented = true; },
  });
  settle(rig.timers);
  assert.equal(prevented, true, 'the link is handled in place');
  assert.equal(rig.root.classList.contains('hidden'), false, 'the click shows the message list');
  assert.ok(
      inView(rig.root, 'msg-d1'), `the card sits in the viewport (${JSON.stringify(cardSpan(rig.root, 'msg-d1'))})`);
});

test('a draft link into another session is left to the browser; the page it opens shows the card', () => {
  const rig = openRig({messages: historyWithCard(), session: MANAGER, search: SESSION_QUERY, opened: true});
  settle(rig.timers);
  const followLink = rig.context.Sidebar.draftLink.followLink;
  assert.equal(followLink('/?session=session-b#draft-d1'), false, 'the other session\'s link is left to the browser');
  const opened = openRig({
    messages: historyWithCard(),
    session: {...MANAGER, id: 'session-b'},
    search: '?session=session-b',
    hash: '#draft-d1',
    opened: true,
  });
  settle(opened.timers);
  assert.ok(inView(opened.root, 'msg-d1'), 'the page the link opens shows the card in view');
});

test('a jump runs once per opened link: a reader scroll stays put through a later append', () => {
  const rig = openRig({
    messages: historyWithCard(), session: MANAGER, search: SESSION_QUERY, hash: '#draft-d1', opened: true,
  });
  settle(rig.timers);
  assert.ok(inView(rig.root, 'msg-d1'), 'the jump landed the card');
  scrollTo(rig.timers, rig.root, rig.root.scrollTop - 200);
  settle(rig.timers);
  const parked = rig.root.scrollTop;

  rig.context.appendMessageObject(eMsg('user', 'live-1', 'next question'), 'session-a', false);
  settle(rig.timers);
  assert.equal(rig.root.scrollTop, parked, 'the append left the reader where they parked');
  assert.equal(rig.engine.pinnedIntent, false, 'the jump did not pin the view');
});

// A session whose card is in older history, with a fetch the test controls. The page is session-a, as the link names.
function unloadedCardRig(fetch) {
  const bootstrap = [];
  for (let i = 0; i < 8; i++) bootstrap.push(...turn(`t${i}_`, i));
  return openRig({
    messages: bootstrap, search: SESSION_QUERY, hash: '#draft-d1', opened: true,
    hasMore: true, oldestOrdinal: 500, fetch,
  });
}

test('an older page that fails for good ends a draft link seek: a later scroll away from the top asks for no page',
    async () => {
      const urls = [];
      const rig = unloadedCardRig(async (url) => {
        urls.push(url);
        return {ok: false, status: 404};
      });
      await flush();
      assert.equal(urls.length, 1, 'the seek asked for one older page');
      scrollTo(rig.timers, rig.root, 300);
      await rig.context.Sidebar.sessionViewParts.loadOlderIfNeeded(rig.root, false);
      assert.equal(urls.length, 1, 'the reader is away from the top, so the page request is not made');
    });

test('a draft link seek left by a switch to another session asks for no page in that session from the top',
    async () => {
      const urls = [];
      let release;
      const held = new Promise((resolve) => { release = resolve; });
      const rig = unloadedCardRig(async (url) => {
        urls.push(url);
        await held;
        return eventsPage({messages: [], has_more: false, next_before: 400});
      });
      await flush();
      assert.equal(urls.length, 1, 'the seek asked for one older page');
      rig.context.SESSION_ID = 'session-b';
      release();
      await flush();
      scrollTo(rig.timers, rig.root, 300);
      await rig.context.Sidebar.sessionViewParts.loadOlderIfNeeded(rig.root, false);
      assert.equal(urls.length, 1, 'session-b asks for no page while the reader is away from its top');
    });
