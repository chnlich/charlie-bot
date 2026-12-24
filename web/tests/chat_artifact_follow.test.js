// ---------------------------------------------------------------------------
// Late artifact layout follows the turn engine's pin intent when an engine
// hosts #messages, never the 150px geometry band. A plan card inserted after
// the render, or an HTML artifact frame growing to its document height, is late
// layout. A fitting reply opens at the bottom unpinned, and a late card or frame
// landing there must not yank the view down. The stub has no real engine, so
// the cases install a minimal fake as Chat.activeTurnEngineFor's answer. That
// fake exposes pinnedIntent and records jumpToBottom calls; the real
// restoreBottomPin (chat/scroll.js) routes the jump through it.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');

const { loadArtifactsScript } = require('./artifacts_context_stub');
const { makeAnchor, makeProseRoot } = require('./chat_prose_stub');
const { SESSION_DIR } = require('./lib/sandbox_globals');

const ARTIFACT_HREF = '/absolute_filepath' + SESSION_DIR + '/artifacts/report.html';

// A chat container parked 100px above the bottom: inside shouldAutoScroll's
// 150px band, so the legacy geometry read would follow — the engine's intent
// must be the only follow input.
function makeContainer() {
  return { scrollTop: 600, scrollHeight: 1000, clientHeight: 300 };
}

function installFakeEngine(context, container, pinnedIntent) {
  const engine = {
    pinnedIntent,
    jumpCalls: 0,
    jumpToBottom() {
      this.jumpCalls++;
      container.scrollTop = container.scrollHeight;
    },
    // The reading anchor an unpinned card insertion captures and restores (chat/turn-engine).
    captureReadingAnchor() {
      return {scrollTop: container.scrollTop};
    },
    restoreReadingAnchor(place) {
      container.scrollTop = place.scrollTop;
    },
  };
  context.Chat.activeTurnEngineFor = (el) => (el === container ? engine : null);
  return engine;
}

// The card markup the renderer builds, read back as an element: the compact
// card flow reads its classes and writes dataset ordinals.
function parseCardElement(html) {
  const classMatch = html.match(/^<div class="([^"]*)"/);
  return { className: classMatch ? classMatch[1] : '', dataset: {}, innerHTML: html };
}

function makeTemplate() {
  return {
    content: { firstElementChild: null },
    set innerHTML(value) {
      this.content.firstElementChild = parseCardElement(String(value));
    },
  };
}

// An expanded card's frame and the card around it.
function makeFrame(cardDataset) {
  const card = { dataset: cardDataset };
  return { dataset: { frameId: 'f1' }, style: {}, closest: () => card };
}

function makeDocument(container, frame) {
  return {
    addEventListener: () => {},
    getElementById: (id) => (id === 'messages' ? container : null),
    querySelector: () => frame || null,
    querySelectorAll: () => [],
    createElement: (tag) => (tag === 'template' ? makeTemplate() : { dataset: {}, style: {} }),
    createTextNode: (value) => ({ nodeType: 3, nodeValue: String(value) }),
    createDocumentFragment: () => ({ nodeType: 11, childNodes: [] }),
  };
}

function loadWithEngine(container, pinnedIntent, frame) {
  const messageHandlers = [];
  const context = loadArtifactsScript({
    document: makeDocument(container, frame),
    withScroll: true,
    window: {
      innerHeight: 800,
      location: { href: 'https://charliebot.example/' },
      addEventListener: (type, fn) => {
        if (type === 'message') messageHandlers.push(fn);
      },
    },
  });
  const engine = installFakeEngine(context, container, pinnedIntent);
  // The geometry helper the no-engine branch reads (chat/shared.js is not
  // loaded here). It is only reached without an engine, but its absence would
  // turn a base-file run of these cases into a ReferenceError instead of the
  // behavioral failure they pin.
  context.shouldAutoScroll = (el) => el.scrollHeight - el.scrollTop - el.clientHeight < 150;
  return { context, engine, messageHandlers };
}

async function insertPlanCard(context) {
  const { root, parent } = makeProseRoot({ anchors: [makeAnchor(ARTIFACT_HREF)] });
  context.Chat.embedLinkedHtmlArtifacts(root);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(parent.inserted.length, 1, 'the compact card was inserted');
}

test('a plan card insertion with an unpinned engine leaves the scroll position alone', async () => {
  const container = makeContainer();
  const { context, engine } = loadWithEngine(container, false);

  await insertPlanCard(context);

  assert.equal(container.scrollTop, 600, 'the card did not yank the view to the bottom');
  assert.equal(engine.jumpCalls, 0, 'no jump to the bottom went through the engine');
});

test('a plan card insertion with a pinned engine keeps the reading anchor, with no jump to the bottom', async () => {
  const container = makeContainer();
  const { context, engine } = loadWithEngine(container, true);

  await insertPlanCard(context);

  assert.equal(engine.jumpCalls, 0, 'no jump to the bottom: a jump re-projects the list under the reader');
  assert.equal(container.scrollTop, 600, 'the reader kept the place the anchor captured');
});

test('a card in a row the pinned engine is still building starts no second build of that row', () => {
  const container = makeContainer();
  const { context, engine } = loadWithEngine(container, true);
  // The bootstrap answer carries a registry, so the card renders inside the row's build.
  context.bootstrapPlanRegistry = () => ({ plans: [] });
  let builds = 0;
  let parent = null;
  function buildRow() {
    builds++;
    assert.ok(builds < 5, 'the row build calls itself without end');
    const row = makeProseRoot({ anchors: [makeAnchor(ARTIFACT_HREF)] });
    row.prose.isConnected = false;
    parent = row.parent;
    context.Chat.embedLinkedHtmlArtifacts(row.root);
  }
  // The real engine's jump reprojects the list, which builds each row that is not mounted yet.
  engine.jumpToBottom = buildRow;

  buildRow();

  assert.equal(builds, 1, 'the row was built once');
  assert.equal(parent.inserted.length, 1, 'the row received its card');
});

test('a plan card rendered in a detached row takes no pin or jump, even with a pinned engine', async () => {
  const container = makeContainer();
  const { context, engine } = loadWithEngine(container, true);
  const anchor = makeAnchor(ARTIFACT_HREF);
  anchor.isConnected = false;
  const { root, parent, prose } = makeProseRoot({ anchors: [anchor] });
  prose.isConnected = false;
  // A turn engine's ready fragment is built detached and joins the page later; its card renders during the build.
  prose.__turnEngineReadyFragment = true;
  context.Chat.embedLinkedHtmlArtifacts(root);
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(parent.inserted.length, 1, 'the card landed in the detached row');
  assert.equal(engine.jumpCalls, 0, 'no jump: a pin during the row build re-enters the build');
  assert.equal(container.scrollTop, 600, 'the list was not moved while the row was being built');
});

test('an html-artifact-height message with an unpinned engine leaves the scroll position alone', () => {
  const container = makeContainer();
  const frame = makeFrame({});
  const { engine, messageHandlers } = loadWithEngine(container, false, frame);
  assert.equal(messageHandlers.length, 1, 'the frame height listener is installed');

  messageHandlers[0]({ data: { type: 'html-artifact-height', id: 'f1', height: 400 } });

  assert.equal(frame.style.height, '402px', 'the frame still grew to its document height');
  assert.equal(container.scrollTop, 600, 'the growth did not yank the view to the bottom');
  assert.equal(engine.jumpCalls, 0, 'no jump to the bottom went through the engine');
});

test('an html-artifact-height message with a pinned engine lands at the bottom through jumpToBottom', () => {
  const container = makeContainer();
  const frame = makeFrame({});
  const { engine, messageHandlers } = loadWithEngine(container, true, frame);

  messageHandlers[0]({ data: { type: 'html-artifact-height', id: 'f1', height: 400 } });

  assert.equal(frame.style.height, '402px', 'the frame still grew to its document height');
  assert.equal(engine.jumpCalls, 1, 'the follow routed through the engine');
  assert.equal(container.scrollTop, container.scrollHeight, 'the view ended at the bottom');
});

test('each height of a card the reader just expanded shows that card until the reader scrolls', () => {
  const container = makeContainer();
  const frame = makeFrame({ artifactReveal: '' });
  const { engine, messageHandlers } = loadWithEngine(container, true, frame);
  const shown = [];
  // The real engine's showExpanded ends the bottom follow.
  engine.showExpanded = (card) => {
    engine.pinnedIntent = false;
    shown.push(card);
  };

  const height = (value) => messageHandlers[0]({ data: { type: 'html-artifact-height', id: 'f1', height: value } });
  // The frame's default height comes first, the page's own after it.
  height(150);
  height(400);
  assert.deepEqual(shown, [frame.closest(), frame.closest()]);

  container.scrollTop = 100;
  height(500);
  assert.equal(shown.length, 2, 'a reader who scrolled keeps their place');
  assert.equal(engine.jumpCalls, 0, 'no jump: it pushed the pressed control off screen');
});
