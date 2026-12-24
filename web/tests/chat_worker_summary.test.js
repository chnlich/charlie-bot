'use strict';
// Worker summary card (chat/worker-summary.js): loads the module in a node vm
// against the Chat surface it resolves at runtime (rendering.js exports and
// shared.js globals). It asserts the card's states off its painted HTML. The
// fold rule and the duration words are rendering.js's own; the rest of the
// surface is stubbed.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const assert = require('node:assert/strict');

const {loadChatRendering} = require('./chat_rendering_context_stub');
const {runIconModule} = require('./lib/static_sources');

const ROOT = path.join(__dirname, '..');
const read = (name) => fs.readFileSync(path.join(ROOT, 'static/js/chat', name), 'utf8');

// One elapsed-time span of the card's markup; its text writes are counted.
function fakeElapsedSpan(since, prefix, text) {
  const span = {dataset: {elapsedSince: since, elapsedPrefix: prefix}, text, textWrites: 0};
  Object.defineProperty(span, 'textContent', {
    get() { return span.text; },
    set(v) { span.text = v; span.textWrites += 1; },
  });
  return span;
}

// The card element over its innerHTML string: each write is counted, and the
// elapsed-time spans the card ticks in place read back from the markup.
function mkEl(tag) {
  const el = {tagName: tag, className: '', sourceHtml: '', htmlWrites: 0, elapsedSpans: []};
  Object.defineProperty(el, 'innerHTML', {
    set(v) {
      el.sourceHtml = v;
      el.htmlWrites += 1;
      el.elapsedSpans = [...v.matchAll(/<span data-elapsed-since="([^"]*)" data-elapsed-prefix="([^"]*)">([^<]*)<\/span>/g)]
        .map((m) => fakeElapsedSpan(m[1], m[2], m[3]));
    },
    get() { return el.sourceHtml; },
  });
  el.querySelectorAll = (selector) => {
    assert.equal(selector, '[data-elapsed-since]');
    return el.elapsedSpans;
  };
  el.classList = {
    add() {}, remove() {},
    contains() { return false; },
  };
  return el;
}

// The page clock the card reads; a case moves it to tick the elapsed time.
const clock = {now: Date.parse('2026-10-17T09:00:30+00:00')};
class FakeDate extends Date {
  static now() { return clock.now; }
}

function loadCard() {
  clock.now = Date.parse('2026-10-17T09:00:30+00:00');
  const rendering = loadChatRendering();
  const elements = [];
  const context = {
    document: {
      createElement(tag) {
        const el = mkEl(tag);
        elements.push(el);
        return el;
      },
    },
    Date: FakeDate,
    SESSION_ID: 'sess-1',
    escapeHtml: (s) => String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;'),
    escapeHtmlAttr: (s) => String(s).replace(/"/g, '&quot;'),
    formatBubbleTime: (iso) => 'T(' + iso + ')',
    toolNameChipHtml: (name) => '<toolchip>' + name + '</toolchip>',
    Chat: {
      ForYou: {
        registerSummaryCardRenderer(renderer) { this.summaryCard = renderer; },
      },
      formatRunDuration: rendering.Chat.formatRunDuration,
      isLongPassage: rendering.Chat.isLongPassage,
      toolInputSummary: (name, input) => ({text: 'input of ' + name + ':' + input.command, limit: 0}),
      evidenceLinkHtml: (label, href) =>
        href ? '<a class="ok">' + label + '</a>' : '<span class="placeholder">' + label + '</span>',
      evidenceHref: (ref) => (ref ? '/evidence/' + encodeURIComponent(ref) : ''),
      deliveryLinksHtml: () => '<a class="ok">Diff</a>',
    },
  };
  context.Chat.wire = function(globals, chatOnly) {
    Object.assign(this, globals, chatOnly || {});
  };
  vm.createContext(context);
  runIconModule(context);
  vm.runInContext(read('worker-summary.js'), context, {filename: 'worker-summary.js'});
  return {
    context,
    elements,
    card: () => context.Chat.workerSummaryCard(),
    html: () => context.Chat.workerSummaryCard().innerHTML,
  };
}

const DELIVERED = {
  task_state: 'completed',
  closed_at: '2026-10-17T10:00:00+00:00',
  landed: 'origin/main@abc123',
  delivery: {raw_log_ref: 'log', events_ref: 'ev', result_ref: 'res'},
  runs: [
    {run_id: 'r1', kind: 'work', state: 'completed', backend_label: 'claude-haiku',
     started_at: '2026-10-17T09:00:00+00:00', ended_at: '2026-10-17T09:10:00.900+00:00', tool_calls: 161},
    {run_id: 'r2', kind: 'review', state: 'completed', backend_label: 'op-deepseek',
     started_at: '2026-10-17T09:12:00+00:00', ended_at: null, tool_calls: 9},
  ],
  closing: {work: {run_id: 'r1', text: 'done work'}, review: {run_id: 'r2', text: 'ok review'}},
  links: {task_spec_ref: 'spec', launch_prompt_ref: 'lp', raw_log_ref: 'log', events_ref: 'ev'},
};

test('a delivered task shows the Delivered status, ended time, landed commit, run rows, closing words and links', () => {
  const rig = loadCard();
  rig.context.Chat.applyWorkerSummary(DELIVERED);
  const html = rig.html();
  assert.match(html, /Delivered/);
  assert.match(html, /Ended T\(2026-10-17T10:00:00\+00:00\)/);
  assert.match(html, /Landed <span[^>]*>origin\/main@abc123<\/span>/);
  assert.match(html, /<a class="ok">Diff<\/a>/);
  // Each run one row: kind, backend, duration, state and tool calls, joined by
  // the separator dot — the review run carries no ended_at, so it has no
  // duration field.
  assert.match(html, /work run/);
  assert.match(html, /review run/);
  assert.match(html, /161 tool calls/);
  assert.match(html, /9 tool calls/);
  assert.match(html, /10m00s/);
  assert.match(html, /completed/);
  assert.match(html, /<span class="text-slate-500"> · <\/span>/);
  // Both roles' closing passages.
  assert.match(html, /Worker&#39;s last message|Worker's last message/);
  assert.match(html, /done work/);
  assert.match(html, /Review verdict/);
  assert.match(html, /ok review/);
  // The links row with every ref present resolves to links.
  assert.match(html, /<a class="ok">Task spec<\/a>/);
  assert.match(html, /<a class="ok">Launch prompt<\/a>/);
  assert.match(html, /<a class="ok">Raw log<\/a>/);
  assert.match(html, /<a class="ok">Events<\/a>/);
  assert.doesNotMatch(html, /placeholder/);
  assert.doesNotMatch(html, /Current step/);
});

test('a single tool call reads in the singular', () => {
  const rig = loadCard();
  rig.context.Chat.applyWorkerSummary({
    ...DELIVERED,
    runs: [{...DELIVERED.runs[0], tool_calls: 1}],
    closing: {work: null, review: null},
  });
  const html = rig.html();
  assert.match(html, /1 tool call/);
  assert.doesNotMatch(html, /1 tool calls/);
});

const RUNNING = {
  task_state: 'open',
  closed_at: null,
  landed: null,
  delivery: null,
  active: {
    run_id: 'r-live', started_at: '2026-10-17T09:00:00+00:00', tool_calls: 5,
    last_text: {timestamp: '2026-10-17T09:05:00+00:00', text: 'thinking about it\nmore detail'},
    last_tool: {timestamp: '2026-10-17T09:06:00+00:00', name: 'Bash', input: {command: 'uv run pytest'}},
  },
  runs: [
    {run_id: 'r-live', kind: 'work', state: 'running', backend_label: 'claude-haiku',
     started_at: '2026-10-17T09:00:00+00:00', ended_at: null, tool_calls: 5},
  ],
  closing: {work: null, review: null},
  links: {},
};

test('a running task shows the live state, elapsed time, current step and tool count', () => {
  const rig = loadCard();
  rig.context.Chat.applyWorkerSummary(RUNNING);
  const html = rig.html();
  assert.match(html, /Running/);
  assert.match(html, /animate-pulse-dot/);
  assert.match(html, />Running for 30s</);
  // The finished-state extras are absent while the run is live.
  assert.doesNotMatch(html, /Landed /);
  assert.doesNotMatch(html, /Worker's last message/);
  assert.match(html, /Current step/);
  assert.match(html, /5 tool calls/);
  assert.match(html, /<toolchip>Bash<\/toolchip>/);
  assert.match(html, /input of Bash:uv run pytest/);
  // Only the first line of the newest text paints.
  assert.match(html, /thinking about it/);
  assert.doesNotMatch(html, /more detail/);
  assert.match(html, /work run/);
});

test('a queued run reads Queued, another open run reads its own state', () => {
  const rig = loadCard();
  rig.context.Chat.applyWorkerSummary({
    task_state: 'open',
    runs: [{run_id: 'r', kind: 'work', state: 'queued', tool_calls: 0}],
    closing: {work: null, review: null}, links: {},
  });
  assert.match(rig.html(), /Queued/);
  rig.context.Chat.applyWorkerSummary({
    task_state: 'open',
    runs: [{run_id: 'r', kind: 'work', state: 'interrupted', tool_calls: 0}],
    closing: {work: null, review: null}, links: {},
  });
  assert.match(rig.html(), /Run interrupted/);
});

test('a closed task names its task state, its cause and the stop request with time and origin', () => {
  const rig = loadCard();
  rig.context.Chat.applyWorkerSummary({
    task_state: 'archived',
    closed_at: '2026-10-17T08:52:00+00:00',
    cause: {run_id: 'r-dead', timestamp: '2026-10-17T08:50:00+00:00', text: 'peer closed connection'},
    stop: {run_id: 'r-dead', request_id: 'ui-stop-179228780811', timestamp: '2026-10-17T08:51:00+00:00'},
    runs: [
      {run_id: 'r-dead', kind: 'work', state: 'interrupted', backend_label: 'op-deepseek-flash-free',
       started_at: '2026-10-17T08:40:00+00:00', ended_at: '2026-10-17T08:51:00+00:00', tool_calls: 3},
    ],
    closing: {work: null, review: null},
    links: {task_spec_ref: null, launch_prompt_ref: null, raw_log_ref: 'log', events_ref: null},
  });
  const html = rig.html();
  assert.match(html, /Task archived/);
  assert.match(html, /text-red-400/);
  assert.match(html, /Cause: peer closed connection/);
  assert.match(html, /Stop requested T\(2026-10-17T08:51:00\+00:00\) by stop button on this page/);
  // Missing refs stay gray placeholders.
  assert.match(html, /<span class="placeholder">Task spec<\/span>/);
  assert.match(html, /<span class="placeholder">Launch prompt<\/span>/);
  assert.match(html, /<span class="placeholder">Events<\/span>/);
  assert.match(html, /<a class="ok">Raw log<\/a>/);
});

test('stop origins read from the request id prefixes and fall back to the id itself', () => {
  const rig = loadCard();
  const apply = (requestId) => {
    rig.context.Chat.applyWorkerSummary({
      task_state: 'open',
      stop: {run_id: 'r', request_id: requestId, timestamp: '2026-10-17T08:51:00+00:00'},
      runs: [], closing: {work: null, review: null}, links: {},
    });
    return rig.html();
  };
  assert.match(apply('closed-task:123'), /by system, on task close/);
  assert.match(apply('ui-stop-179228780811'), /by stop button on this page/);
  assert.match(apply('chat-cancel:abc'), /by session cancel API/);
  assert.match(apply('improve:loop-1'), /by improve loop close/);
  assert.match(apply('someone-else'), /by request someone-else/);
});

test('a session with no summary empties the card', () => {
  const rig = loadCard();
  rig.context.Chat.applyWorkerSummary(DELIVERED);
  rig.context.Chat.applyWorkerSummary(null);
  assert.equal(rig.context.Chat.workerSummaryCard(), null);
});

test('a long closing passage folds, a short one does not', () => {
  const rig = loadCard();
  rig.context.Chat.applyWorkerSummary({
    ...DELIVERED,
    closing: {work: {run_id: 'r1', text: 'x'.repeat(400)}, review: null},
  });
  const html = rig.html();
  assert.match(html, /worker-summary-fold" data-fold-key="work" data-folded="true"/);
  assert.match(html, /Show all/);
  assert.doesNotMatch(html, /ok review/);
});

test('the repoll replaces the painted card', () => {
  const rig = loadCard();
  rig.context.Chat.applyWorkerSummary(DELIVERED);
  assert.match(rig.html(), /Delivered/);
  const card = rig.context.Chat.workerSummaryCard();
  rig.context.Chat.applyWorkerSummary({
    ...DELIVERED, task_state: 'open', closed_at: null, landed: null, delivery: null,
  });
  assert.equal(rig.context.Chat.workerSummaryCard(), card);
  assert.doesNotMatch(rig.html(), /Delivered/);
  assert.match(rig.html(), /Run completed/);
});

test('an equal summary repoll writes nothing to the card but its elapsed time', () => {
  const rig = loadCard();
  rig.context.Chat.applyWorkerSummary(DELIVERED);
  rig.context.Chat.applyWorkerSummary(structuredClone(DELIVERED));
  assert.equal(rig.card().htmlWrites, 1, 'the equal delivered summary leaves the card as painted');

  rig.context.Chat.mountWorkerSummary(RUNNING);
  const writes = rig.card().htmlWrites;
  const spans = rig.card().elapsedSpans;
  assert.deepEqual(spans.map((span) => span.text), ['Running for 30s']);
  rig.context.Chat.applyWorkerSummary(structuredClone(RUNNING));
  assert.equal(rig.card().htmlWrites, writes);
  assert.deepEqual(spans.map((span) => span.textWrites), [0], 'an unmoved clock rewrites no text');

  clock.now += 5000;
  rig.context.Chat.applyWorkerSummary(structuredClone(RUNNING));
  assert.equal(rig.card().htmlWrites, writes, 'the elapsed time ticks in place');
  assert.deepEqual(spans.map((span) => span.text), ['Running for 35s']);
});

test('an opened Show all fold stays open across a changed summary, and a session open folds it again', () => {
  const rig = loadCard();
  const long = {
    ...DELIVERED,
    closing: {work: {run_id: 'r1', text: 'w'.repeat(400)}, review: {run_id: 'r2', text: 'r'.repeat(400)}},
  };
  rig.context.Chat.applyWorkerSummary(long);
  assert.match(rig.html(), /data-fold-key="work" data-folded="true"/);
  assert.match(rig.html(), /data-fold-key="review" data-folded="true"/);

  // The reader opens the work passage's fold.
  const fold = {dataset: {foldKey: 'work', folded: 'true'}};
  const button = {closest: () => fold, setAttribute() {}};
  rig.context.Chat.toggleWorkerSummaryFold(button);
  assert.equal(fold.dataset.folded, 'false');

  rig.context.Chat.applyWorkerSummary({...long, runs: [{...long.runs[0], tool_calls: 162}, long.runs[1]]});
  assert.match(rig.html(), /162 tool calls/, 'the changed summary repainted the card');
  assert.match(rig.html(), /data-fold-key="work" data-folded="false"/);
  assert.match(rig.html(), /data-fold-key="review" data-folded="true"/);

  rig.context.Chat.mountWorkerSummary(long);
  assert.match(rig.html(), /data-fold-key="work" data-folded="true"/);
});

test('a reopened task with a running Run reads Running for, with no Ended and no Landed', () => {
  const rig = loadCard();
  rig.context.Chat.applyWorkerSummary({
    ...RUNNING,
    runs: [
      {run_id: 'r-old', kind: 'work', state: 'success', backend_label: 'claude-haiku',
       started_at: '2026-10-17T08:00:00+00:00', ended_at: '2026-10-17T08:10:00+00:00', tool_calls: 4},
      ...RUNNING.runs,
    ],
  });
  const html = rig.html();
  assert.match(html, />Running</);
  assert.match(html, />Running for 30s</);
  assert.doesNotMatch(html, /Ended/);
  assert.doesNotMatch(html, /Landed/);
});

test('a run_end separator reads its duration for 0 seconds and no duration for null', () => {
  const context = loadChatRendering();
  const separator = (seconds) => context.renderMessage({
    role: 'separator', kind: 'run_end', id: 'run-end', event_index: 13, thinking_seconds: seconds,
  }, 'sess-1');
  assert.match(separator(0), />run ended &middot; 0s</);
  assert.match(separator(null), />run ended</);
});

// The page's document carries a loader in the module's place (web/templates/js/chat/worker-summary.js).
// The loader stands a card node in the For-you list until the module lands; the module adopts that node
// and paints the summary a render or poll carried before it arrived. These cases run the loader first and
// then the module in the same context, the order the page meets them.
function loadThroughDocument({worker = false, noSession = false} = {}) {
  const rendering = loadChatRendering();
  const loaded = [];
  const context = {
    document: {
      createElement(tag) { return mkEl(tag); },
      getElementById() { return null; },
    },
    Date: FakeDate,
    SESSION_ID: 'sess-1',
    loadPageStyles() {
      return Promise.resolve();
    },
    loadPageScripts(key, paths) {
      loaded.push({key, paths});
      return new Promise(() => {});
    },
    console: {error: (message) => loaded.push({error: message})},
    escapeHtml: (s) => String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;'),
    escapeHtmlAttr: (s) => String(s).replace(/"/g, '&quot;'),
    formatBubbleTime: (iso) => 'T(' + iso + ')',
    toolNameChipHtml: (name) => '<toolchip>' + name + '</toolchip>',
    Chat: {
      ForYou: {
        registerSummaryCardRenderer(renderer) { this.summaryCard = renderer; },
        replaceSummaryCardRenderer(renderer) { this.summaryCard = renderer; },
      },
      formatRunDuration: rendering.Chat.formatRunDuration,
      isLongPassage: rendering.Chat.isLongPassage,
      toolInputSummary: (name, input) => ({text: 'input of ' + name + ':' + input.command, limit: 0}),
      evidenceLinkHtml: (label, href) => (href ? '<a>' + label + '</a>' : '<span>' + label + '</span>'),
      evidenceHref: (ref) => (ref ? '/evidence/' + encodeURIComponent(ref) : ''),
      deliveryLinksHtml: () => '<a>Diff</a>',
    },
  };
  context.Chat.wire = function(globals, chatOnly) { Object.assign(this, globals, chatOnly || {}); };
  context.globalThis = context;
  vm.createContext(context);
  runIconModule(context);
  // The page declares SESSION_BOOTSTRAP with a top-level const, so the loader
  // must read a bare reference: a globalThis property would let a wrong read
  // pass here and miss the real page.
  const profile = worker ? 'worker' : 'web';
  const bootstrap = noSession ? null : {session: {profile}};
  vm.runInContext('const SESSION_BOOTSTRAP = ' + JSON.stringify(bootstrap) + ';',
    context, {filename: 'index.html'});
  assert.equal(context.SESSION_BOOTSTRAP, undefined, 'a top-level const is no globalThis property');
  vm.runInContext(fs.readFileSync(path.join(ROOT, 'templates/js/chat/worker-summary.js'), 'utf8'),
    context, {filename: 'templates/js/chat/worker-summary.js'});
  // These cases mount no list, so the module finds no turn engine to re-project.
  context.Chat.activeTurnEngineFor = () => null;
  const land = () => vm.runInContext(read('worker-summary.js'), context, {filename: 'worker-summary.js'});
  return {context, loaded, land};
}

test('a web session never fetches the card and shows no card node', () => {
  const {context, loaded} = loadThroughDocument();
  assert.deepEqual(Array.from(loaded), []);
  assert.equal(context.Chat.workerSummaryCard(), null);
  context.Chat.applyWorkerSummary(null);
  assert.deepEqual(Array.from(loaded), [], 'no summary means no worker session, so no download');
  assert.equal(context.Chat.workerSummaryCard(), null);
});

test('a session-free shell does not fetch the card and shows no card node', () => {
  const {context, loaded} = loadThroughDocument({noSession: true});
  assert.deepEqual(Array.from(loaded), []);
  assert.equal(context.Chat.workerSummaryCard(), null);
});

test('a worker session starts the download while the document parses', async () => {
  const {loaded} = loadThroughDocument({worker: true});
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(loaded.length, 1);
  assert.equal(loaded[0].key, 'chat-worker-summary');
  assert.equal(loaded[0].paths.length, 1);
  assert.equal(loaded[0].paths[0], '/static/js/chat/worker-summary.js');
});

test('the module adopts the loader card and paints the summary it queued', () => {
  const {context, land} = loadThroughDocument({worker: true});
  const summary = {task_state: 'open', runs: [], closing: {work: null, review: null}, links: {}};

  // The session render feeds the summary before the module arrives: the loader stands its node in the list.
  context.Chat.mountWorkerSummary(summary);
  const stood = context.Chat.workerSummaryCard();
  assert.match(stood.className, /worker-summary/);
  assert.equal(stood.innerHTML, '');

  land();
  assert.equal(context.Chat.workerSummaryCard(), stood, 'the module fills the node the list already holds');
  assert.match(stood.innerHTML, /Open|Running/);
});

test('run rows, status header and stop line wrap instead of clipping on narrow cards', () => {
  const rig = loadCard();
  rig.context.Chat.applyWorkerSummary({
    ...DELIVERED,
    stop: {run_id: 'r1', request_id: 'custom-' + 'x'.repeat(80), timestamp: '2026-10-17T08:51:00+00:00'},
  });
  const html = rig.html();
  assert.match(html, /class="flex flex-wrap items-center gap-x-2 gap-y-1">/);
  assert.match(html, /class="flex flex-wrap items-center gap-1\.5 text-xs text-slate-400">/);
  assert.doesNotMatch(html, /class="flex items-center gap-1\.5 text-xs text-slate-400 whitespace-nowrap">/);
  assert.match(html, /<span class="inline-flex items-start gap-1\.5">work run<\/span>/);
  assert.match(html, /<span class="inline-flex items-start gap-1\.5"><span class="text-slate-500"> · <\/span>161 tool calls<\/span>/);
  assert.match(html, /class="text-xs text-slate-400 break-words">Stop requested /);
});
