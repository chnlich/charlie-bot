// Tests of perf-side.sh's mock home: the side takes it from IMPROVE_MOCK_HOME, which the round sets, and it stops
// before its first read of the home when the home lacks a session directory that the side uses. Each case runs the
// script itself, with mock-home, curl and node stubbed on PATH by shell scripts that log their calls, so no browser
// starts and no server runs. The --only-row and --code-block-transient cases run the same way. The session ids and row
// names come from the script's own assignments, so this file names none. The code-block observer's cases
// (code-block-transient.mjs) run its injected source in a vm with a fake document, MutationObserver and clock, and the
// page timings run in a vm with fake performance entries, so no browser starts there either.
//   node --test dev/improve/page-load/perf-side.test.mjs

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

import {
  CODE_BLOCK_TIMEOUT_MS, CODE_BLOCK_TRANSIENT_SOURCE, PAGE_TIMINGS_SOURCE, readCodeBlockTransient,
  withCodeBlockTransient,
} from './code-block-transient.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const KIT_DIR = path.resolve(HERE, '../../..');
const SCRIPT = path.join(HERE, 'perf-side.sh');
const SERVE_URL = 'http://127.0.0.1:9';

const script = fs.readFileSync(SCRIPT, 'utf8');
const SESSION = /^SESSION=(\S+)$/m.exec(script)[1];
const PREWARM_SESSIONS = /^PREWARM_SESSIONS=\(([^)]*)\)$/m.exec(script)[1].trim().split(/\s+/);
const CODE_BLOCK_SESSION = /^CODE_BLOCK_SESSION=(\S+)$/m.exec(script)[1];
const ROW_NAMES = /^ROW_NAMES=\(([^)]*)\)$/m.exec(script)[1].trim().split(/\s+/);

// Each stub appends its name and arguments to the call log, then exits with its status. mock-home and curl succeed, and
// node fails, so a case that passes the mock-home check stops at the request capture.
const STUB_STATUS = { 'mock-home': 0, curl: 0, node: 1 };

// A sandbox with a stub directory, an output directory, a call log, and an empty home for the case to fill. A case
// may give the node stub its own status and a body that runs before the status line.
function withSandbox(run, nodeStub = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'perf-side-test-'));
  try {
    const sandbox = {
      root,
      bin: path.join(root, 'bin'),
      out: path.join(root, 'out'),
      log: path.join(root, 'calls.log'),
      home: path.join(root, 'home'),
    };
    fs.mkdirSync(sandbox.bin);
    fs.mkdirSync(sandbox.out);
    fs.mkdirSync(sandbox.home);
    for (const [name, status] of Object.entries(STUB_STATUS)) {
      const stub = path.join(sandbox.bin, name);
      const { status: exit = status, body = '' } = name === 'node' ? nodeStub : {};
      fs.writeFileSync(stub,
        `#!/usr/bin/env bash\nprintf '${name} %s\\n' "$*" >>'${sandbox.log}'\n${body}\nexit ${exit}\n`);
      fs.chmodSync(stub, 0o755);
    }
    return run(sandbox);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

// Ends the side's process group. The host-contention sampler outlives the side by up to one five-second sleep, and a
// relay stub that ignores SIGTERM outlives it too, so the group is killed here. A group with no process left is already
// gone, and that is the one error this accepts.
function endGroup(pid) {
  try {
    process.kill(-pid, 'SIGKILL');
  } catch (error) {
    if (error.code !== 'ESRCH') {
      throw error;
    }
  }
}

// Runs the side with the round's variables. IMPROVE_MOCK_HOME is set only when a value is given, and the environment
// is built here, so a value from the caller's shell never reaches the script. `extraEnv` adds the case's own variables.
// The run has a limit, so a side that never ends fails the case instead of holding the test run.
function runSide(sandbox, mockHome, { args = [], extraEnv = {} } = {}) {
  const env = {
    PATH: `${sandbox.bin}:${process.env.PATH}`,
    IMPROVE_SIDE_OUTPUT: sandbox.out,
    IMPROVE_KIT_REVISION: '0'.repeat(40),
    IMPROVE_KIT_DIR: KIT_DIR,
    CHARLIEBOT_SERVE_URL: SERVE_URL,
    CHARLIEBOT_SERVE_AUTH_HEADER: 'Authorization: Bearer test-key',
    ...extraEnv,
  };
  if (mockHome !== undefined) {
    env.IMPROVE_MOCK_HOME = mockHome;
  }
  const result = spawnSync('bash', [SCRIPT, 'test', ...args], {
    env, encoding: 'utf8', detached: true, timeout: 20000,
  });
  endGroup(result.pid);
  if (result.error) {
    throw result.error;
  }
  return { status: result.status, output: result.stdout + result.stderr };
}

// The calls the stubs logged, one per line, in the order they ran.
function callsOf(sandbox) {
  return fs.existsSync(sandbox.log) ? fs.readFileSync(sandbox.log, 'utf8').split('\n').filter(Boolean) : [];
}

// The node stub of a row run: the relay prints the startup line that the side waits for, and a capture's request count
// is one. Every other node call succeeds, so the side reaches its last step.
const ROW_NODE = {
  status: 0,
  body: `case "$*" in
*relay.mjs*) echo 'http://127.0.0.1:1' ;;
*--request-count*) echo 1 ;;
esac`,
};

test('the side stops with a message that names IMPROVE_MOCK_HOME when the variable is unset or empty', () => {
  withSandbox((sandbox) => {
    for (const value of [undefined, '']) {
      const { status, output } = runSide(sandbox, value);
      assert.equal(status, 1, `IMPROVE_MOCK_HOME=${value}: ${output}`);
      assert.ok(output.includes('IMPROVE_MOCK_HOME'), output);
    }
    assert.equal(fs.existsSync(sandbox.log), false, 'no stub ran before the variable check failed');
  });
});

test('an empty mock home stops the side at the first session directory it lacks, named by its full path', () => {
  withSandbox((sandbox) => {
    const { status, output } = runSide(sandbox, sandbox.home);
    assert.equal(status, 1, output);
    assert.ok(output.includes(path.join(sandbox.home, SESSION)), output);
    assert.ok(!output.includes(path.join(sandbox.home, PREWARM_SESSIONS[0])), output);
    assert.equal(fs.existsSync(sandbox.log), false, 'no stub ran before the path check failed');
  });
});

test('a home that lacks a prewarm session directory names that prewarm path before any read of the home', () => {
  withSandbox((sandbox) => {
    fs.mkdirSync(path.join(sandbox.home, SESSION));
    fs.mkdirSync(path.join(sandbox.home, PREWARM_SESSIONS[0]));
    const { status, output } = runSide(sandbox, sandbox.home);
    assert.equal(status, 1, output);
    assert.ok(output.includes(path.join(sandbox.home, PREWARM_SESSIONS[1])), output);
    assert.equal(fs.existsSync(sandbox.log), false, 'no stub ran before the path check failed');
  });
});

test('a complete home passes the path check, and the side reaches the prewarm and the capture', () => {
  withSandbox((sandbox) => {
    for (const session of [SESSION, ...PREWARM_SESSIONS]) {
      fs.mkdirSync(path.join(sandbox.home, session));
    }
    const { status, output } = runSide(sandbox, sandbox.home);
    const calls = fs.readFileSync(sandbox.log, 'utf8').split('\n');
    assert.equal(calls[0], `mock-home check ${sandbox.home} ${SERVE_URL}`, output);
    for (const session of PREWARM_SESSIONS) {
      assert.ok(calls.some((call) => call.startsWith('curl ') && call.includes(`/?session=${session}`)), output);
    }
    assert.ok(calls.some((call) => call.startsWith('node ')), output);
    assert.equal(status, 1, output);
  });
});

test('--only-row chat-repeat captures the chat page alone, runs that row, and skips the server-side measures', () => {
  withSandbox((sandbox) => {
    for (const session of [SESSION, ...PREWARM_SESSIONS]) {
      fs.mkdirSync(path.join(sandbox.home, session));
    }
    const { status, output } = runSide(sandbox, sandbox.home, { args: ['--only-row', 'chat-repeat'] });
    const calls = callsOf(sandbox);
    assert.equal(status, 0, output);
    const captures = calls.filter((call) => call.includes('capture-requests.mjs'));
    assert.equal(captures.length, 1, output);
    assert.ok(captures[0].includes(`/?session=${SESSION}`), output);
    const pageloads = `node ${KIT_DIR}/dev/improve/page-load/pageloads.mjs --only-row chat-repeat test ${sandbox.out}`;
    assert.ok(calls.includes(pageloads), output);
    assert.ok(!calls.some((call) => call.includes('measure-server.mjs')), output);
  }, ROW_NODE);
});

test('an unknown --only-row name exits 2 and lists the rows, and no stub runs', () => {
  withSandbox((sandbox) => {
    const { status, output } = runSide(sandbox, sandbox.home, { args: ['--only-row', 'chat-bogus'] });
    assert.equal(status, 2, output);
    for (const row of ROW_NAMES) {
      assert.ok(output.includes(row), output);
    }
    assert.equal(fs.existsSync(sandbox.log), false, 'no stub ran before the row check failed');
  });
});

// The node stub of a run whose relay ignores SIGTERM: it prints its address, then loops until SIGKILL. The page loads
// pass, so the side's status is the page loads' status.
const STUBBORN_RELAY_NODE = {
  status: 0,
  body: `case "$*" in
*relay.mjs*) trap '' TERM; echo 'http://127.0.0.1:1'; while :; do sleep 0.05; done ;;
*--request-count*) echo 1 ;;
esac`,
};

test('a relay that ignores SIGTERM is SIGKILLed, the side logs one SIGKILL line, and its status is the loads', () => {
  withSandbox((sandbox) => {
    for (const session of [SESSION, ...PREWARM_SESSIONS]) {
      fs.mkdirSync(path.join(sandbox.home, session));
    }
    const { status, output } = runSide(sandbox, sandbox.home, {
      args: ['--only-row', 'chat-repeat'],
      extraEnv: { IMPROVE_RELAY_STOP_GRACE_S: '0.1' },
    });
    assert.equal(status, 0, output);
    const sigkillLines = output.split('\n').filter((line) => line.startsWith('SIDE relay needed SIGKILL'));
    assert.deepEqual(sigkillLines, ['SIDE relay needed SIGKILL after 0.1 s'], output);
    assert.ok(output.includes('SIDE page loads done'), output);
  }, STUBBORN_RELAY_NODE);
});

test('--code-block-transient reaches pageloads.mjs ahead of --only-row in either order, and selects that row', () => {
  for (const args of [
    ['--code-block-transient', '--only-row', 'chat-warm'],
    ['--only-row', 'chat-warm', '--code-block-transient'],
  ]) {
    withSandbox((sandbox) => {
      for (const session of [SESSION, CODE_BLOCK_SESSION, ...PREWARM_SESSIONS]) {
        fs.mkdirSync(path.join(sandbox.home, session));
      }
      const { status, output } = runSide(sandbox, sandbox.home, { args });
      const calls = callsOf(sandbox);
      assert.equal(status, 0, output);
      const captures = calls.filter((call) => call.includes('capture-requests.mjs'));
      assert.equal(captures.length, 1, output);
      assert.ok(captures[0].includes(`/?session=${CODE_BLOCK_SESSION}`), output);
      const pageloads = `node ${KIT_DIR}/dev/improve/page-load/pageloads.mjs `
        + `--code-block-transient --only-row chat-warm test ${sandbox.out}`;
      assert.ok(calls.includes(pageloads), `${args.join(' ')}: ${output}`);
      assert.ok(!calls.some((call) => call.includes('measure-server.mjs')), output);
    }, ROW_NODE);
  }
});

test('--code-block-transient stops before the first load when the home lacks the code-block session', () => {
  withSandbox((sandbox) => {
    for (const session of [SESSION, ...PREWARM_SESSIONS]) {
      fs.mkdirSync(path.join(sandbox.home, session));
    }
    const { status, output } = runSide(sandbox, sandbox.home, { args: ['--code-block-transient'] });
    assert.equal(status, 1, output);
    assert.ok(output.includes(path.join(sandbox.home, CODE_BLOCK_SESSION)), output);
    assert.ok(output.includes('seed-copies/20261215-codeblock'), output);
    const calls = callsOf(sandbox);
    assert.ok(!calls.some((call) => call.includes('pageloads.mjs') || call.includes('capture-requests.mjs')), output);
  }, ROW_NODE);
});

test('--preload-pair without a repeat row exits 2 before any stub runs, with or without --only-row', () => {
  for (const args of [['--preload-pair'], ['--preload-pair', '--only-row', 'chat-warm']]) {
    withSandbox((sandbox) => {
      const { status, output } = runSide(sandbox, sandbox.home, { args });
      assert.equal(status, 2, output);
      assert.ok(output.includes('--preload-pair needs --only-row with a repeat row'), output);
      assert.equal(fs.existsSync(sandbox.log), false, `${args.join(' ')}: a stub ran before the refusal`);
    });
  }
});

test('--preload-pair with a repeat row passes pageloads.mjs the switch and the row, without server measures', () => {
  withSandbox((sandbox) => {
    for (const session of [SESSION, ...PREWARM_SESSIONS]) {
      fs.mkdirSync(path.join(sandbox.home, session));
    }
    const args = ['--preload-pair', '--only-row', 'chat-repeat'];
    const { status, output } = runSide(sandbox, sandbox.home, { args });
    const calls = callsOf(sandbox);
    assert.equal(status, 0, output);
    const pageloads = `node ${KIT_DIR}/dev/improve/page-load/pageloads.mjs `
      + `--preload-pair --only-row chat-repeat test ${sandbox.out}`;
    assert.ok(calls.includes(pageloads), output);
    assert.ok(!calls.some((call) => call.includes('measure-server.mjs')), output);
  }, ROW_NODE);
});

test('without --code-block-transient the full run passes pageloads.mjs no switch, as before the switch existed', () => {
  withSandbox((sandbox) => {
    for (const session of [SESSION, ...PREWARM_SESSIONS]) {
      fs.mkdirSync(path.join(sandbox.home, session));
    }
    const { status, output } = runSide(sandbox, sandbox.home);
    const calls = callsOf(sandbox);
    assert.equal(status, 0, output);
    assert.ok(calls.includes(`node ${KIT_DIR}/dev/improve/page-load/pageloads.mjs test ${sandbox.out}`), output);
    assert.ok(calls.some((call) => call.includes('measure-server.mjs')), output);
  }, ROW_NODE);
});

// The observer's source runs in a vm context whose globals are a fake document, MutationObserver, timers and clock. The
// clock moves only when the test says so. `advanceTo` fires each pending timer that is due by then, at its due time and
// earliest first, as a browser does, and `deliver` advances the clock to the batch's time before it calls the callback.
function observedPage() {
  const page = { now: 0, observers: [], timers: [], disconnects: 0 };
  const sandbox = {
    document: {},
    performance: { now: () => page.now },
    MutationObserver: class {
      constructor(callback) {
        this.callback = callback;
        this.options = null;
        page.observers.push(this);
      }

      observe(target, options) {
        this.target = target;
        this.options = options;
      }

      disconnect() {
        page.disconnects += 1;
      }
    },
    setTimeout: (callback, ms) => {
      const timer = { callback, ms, due: page.now + ms, cleared: false, fired: false };
      page.timers.push(timer);
      return timer;
    },
    clearTimeout: (timer) => {
      if (timer !== null) timer.cleared = true;
    },
  };
  vm.createContext(sandbox);
  vm.runInContext(CODE_BLOCK_TRANSIENT_SOURCE, sandbox);
  page.observer = page.observers[0];
  page.done = sandbox.__codeBlockTransient;
  page.pendingTimer = () => page.timers.find((timer) => !timer.cleared && !timer.fired);
  page.advanceTo = (at) => {
    for (let timer = page.pendingTimer(); timer !== undefined && timer.due <= at; timer = page.pendingTimer()) {
      page.now = timer.due;
      timer.fired = true;
      timer.callback();
    }
    page.now = at;
  };
  page.deliver = (at, mutations) => {
    page.advanceTo(at);
    page.observer.callback(mutations);
  };
  return page;
}

// A <code> element inside a <pre>, as the parse leaves it: escaped plain text as its only child, a data-hl marker, and
// a class that the highlighter does not touch.
function codeBlock() {
  return {
    nodeType: 1,
    tagName: 'CODE',
    parentElement: { tagName: 'PRE' },
    className: 'language-js',
    attributes: { 'data-hl': 'marker' },
    childNodes: [{ nodeType: 3, textContent: 'const x = 1;' }],
    get firstElementChild() {
      return this.childNodes.find((node) => node.nodeType === 1) ?? null;
    },
    querySelectorAll: () => [],
  };
}

// The highlighter's deferred write, as markdown-render.js makes it: `el.innerHTML` replaces the block's children with
// the highlighted markup, and `el.removeAttribute('data-hl')` drops the marker. The class is not changed. The write
// applies at the call; the test delivers its childList mutation to the observer's callback. Returns that mutation.
function highlight(block) {
  const token = { nodeType: 1, tagName: 'SPAN', className: 'kw', childNodes: [], querySelectorAll: () => [] };
  const removed = block.childNodes;
  block.childNodes = [token];
  delete block.attributes['data-hl'];
  return [{ type: 'childList', target: block, addedNodes: [token], removedNodes: removed }];
}

function inserted(...nodes) {
  return [{ type: 'childList', addedNodes: nodes }];
}

// The page's performance entries as the timings expression reads them: its paint entries and its navigation entry.
function performanceOf({ paints, dclMs }) {
  return {
    getEntriesByType: (type) => {
      if (type === 'paint') return paints;
      if (type === 'navigation') return [{ domContentLoadedEventEnd: dclMs }];
      throw new Error(`unexpected entry type ${type}`);
    },
  };
}

// The paint entries of a page whose first paint is at `firstPaintMs`. first-contentful-paint comes first, so a read
// that takes the first entry instead of the first-paint entry fails.
const paintedAt = (firstPaintMs) => [
  { name: 'first-contentful-paint', startTime: firstPaintMs + 10 },
  { name: 'first-paint', startTime: firstPaintMs },
];
const TIMINGS = { paints: paintedAt(40), dclMs: 300 };

// The tab as the driver reads it: the observer's promise for its own expression, and the page's timings for the
// timings expression, run in a vm whose `performance` holds `timings`. `calls` keeps the expressions in read order.
function readerOf(page, timings = TIMINGS) {
  const calls = [];
  return {
    calls,
    evaluate: async (expression) => {
      calls.push(expression);
      if (expression === 'globalThis.__codeBlockTransient') return page.done;
      return vm.runInNewContext(expression, { performance: performanceOf(timings) });
    },
  };
}

// Reads the record as a driver would, and returns it with plain objects.
async function recordOf(page, timings = TIMINGS) {
  return JSON.parse(JSON.stringify(await readCodeBlockTransient(readerOf(page, timings))));
}

test('the observer watches childList mutations under the document, where the highlighter writes', () => {
  const page = observedPage();
  assert.deepEqual(JSON.parse(JSON.stringify(page.observer.options)), { childList: true, subtree: true });
  assert.equal(page.pendingTimer().ms, CODE_BLOCK_TIMEOUT_MS);
  assert.equal(CODE_BLOCK_TIMEOUT_MS, 15000);
});

test('three blocks at known times get their deltas, and the page timings are read after the observer', async () => {
  const page = observedPage();
  const first = codeBlock();
  const second = codeBlock();
  const third = codeBlock();
  page.deliver(100, inserted(first));
  page.deliver(110, inserted(second));
  page.deliver(120, inserted(third));
  // The highlighter writes each block between two callbacks: first at 148 ms, second at 157 ms, third at 171 ms. The
  // callback after each write is the first to see its tokens, at 150, 160 and 175 ms.
  page.deliver(150, highlight(first));
  page.deliver(160, highlight(second));
  page.deliver(175, highlight(third));

  const reader = readerOf(page);
  const record = JSON.parse(JSON.stringify(await readCodeBlockTransient(reader)));
  assert.deepEqual(reader.calls, ['globalThis.__codeBlockTransient', PAGE_TIMINGS_SOURCE]);
  assert.deepEqual(record, {
    timed_out: false,
    block_count: 3,
    blocks: [
      { inserted_ms: 100, token_ms: 150, delta_ms: 50 },
      { inserted_ms: 110, token_ms: 160, delta_ms: 50 },
      { inserted_ms: 120, token_ms: 175, delta_ms: 55 },
    ],
    first_paint_ms: 40,
    dcl_ms: 300,
    first_paint_to_highlight_ms: 135,
  });
  assert.equal(page.disconnects, 1);
  assert.equal(page.pendingTimer(), undefined, 'the stop timer is cleared when every block has a token');
});

test('no code block: the observer runs to its 15 seconds, and first paint to highlight is null', async () => {
  const page = observedPage();
  page.advanceTo(CODE_BLOCK_TIMEOUT_MS - 1);
  assert.equal(page.disconnects, 0, 'the observer does not stop before its 15 seconds');
  page.advanceTo(CODE_BLOCK_TIMEOUT_MS);
  assert.equal(page.disconnects, 1);
  // Not read through JSON: JSON would turn a -Infinity from an empty block list into null and hide it.
  const record = await readCodeBlockTransient(readerOf(page));
  assert.equal(record.timed_out, true);
  assert.equal(record.block_count, 0);
  assert.equal(record.first_paint_ms, 40);
  assert.equal(record.dcl_ms, 300);
  assert.equal(record.first_paint_to_highlight_ms, null);
});

test('a block without a token child node leaves first paint to highlight null, not the other timings', async () => {
  const page = observedPage();
  const highlighted = codeBlock();
  const plain = codeBlock();
  page.deliver(100, inserted(highlighted, plain));
  page.deliver(130, highlight(highlighted));
  page.advanceTo(100 + CODE_BLOCK_TIMEOUT_MS);
  const record = await recordOf(page);
  assert.equal(record.first_paint_to_highlight_ms, null);
  assert.equal(record.first_paint_ms, 40);
  assert.equal(record.dcl_ms, 300);
});

test('a page with no first-paint entry gives null first paint and null highlight time, and keeps its DCL', async () => {
  const page = observedPage();
  const block = codeBlock();
  page.deliver(100, inserted(block));
  page.deliver(150, highlight(block));
  const record = await recordOf(page, { paints: [], dclMs: 300 });
  assert.equal(record.block_count, 1);
  assert.equal(record.first_paint_ms, null);
  assert.equal(record.first_paint_to_highlight_ms, null);
  assert.equal(record.dcl_ms, 300);
});

test('a DOMContentLoaded end of 0 is null, and the highlight time still counts from first paint', async () => {
  const page = observedPage();
  const block = codeBlock();
  page.deliver(100, inserted(block));
  page.deliver(150, highlight(block));
  const record = await recordOf(page, { paints: paintedAt(40), dclMs: 0 });
  assert.equal(record.dcl_ms, null);
  assert.equal(record.first_paint_ms, 40);
  assert.equal(record.first_paint_to_highlight_ms, 110);
});

test('a token before first paint gives a negative first paint to highlight, and the value is kept', async () => {
  const page = observedPage();
  const block = codeBlock();
  page.deliver(20, inserted(block));
  page.deliver(30, highlight(block));
  const record = await recordOf(page);
  assert.equal(record.blocks[0].token_ms, 30);
  assert.equal(record.first_paint_ms, 40);
  assert.equal(record.first_paint_to_highlight_ms, -10);
});

test('a block with no token child node is null, and the stop follows the last insertion by 15 seconds', async () => {
  const page = observedPage();
  const highlighted = codeBlock();
  const plain = codeBlock();
  page.deliver(100, inserted(highlighted, plain));
  page.deliver(130, highlight(highlighted));
  assert.equal(page.disconnects, 0, 'the observer keeps running while a recorded block has no token child node');

  page.advanceTo(100 + CODE_BLOCK_TIMEOUT_MS);

  const record = await recordOf(page);
  assert.equal(record.timed_out, true);
  assert.equal(record.block_count, 2);
  assert.deepEqual(record.blocks, [
    { inserted_ms: 100, token_ms: 130, delta_ms: 30 },
    { inserted_ms: 100, token_ms: null, delta_ms: null },
  ]);
  assert.equal(page.disconnects, 1);
});

test('a block inserted at 10.9 s and highlighted at 19.2 s records its token time, past 15 seconds', async () => {
  const page = observedPage();
  const block = codeBlock();
  page.deliver(10900, inserted(block));
  page.deliver(19200, highlight(block));
  const record = await recordOf(page);
  assert.deepEqual(record, {
    timed_out: false,
    block_count: 1,
    blocks: [{ inserted_ms: 10900, token_ms: 19200, delta_ms: 8300 }],
    first_paint_ms: 40,
    dcl_ms: 300,
    first_paint_to_highlight_ms: 19160,
  });
  assert.equal(page.disconnects, 1);
});

test('a block that never gets a token stops 15 seconds after its insertion, with timed_out true', async () => {
  const page = observedPage();
  page.deliver(10900, inserted(codeBlock()));
  assert.equal(page.pendingTimer().due, 25900);
  page.advanceTo(25899);
  assert.equal(page.disconnects, 0, 'the observer runs until 15 seconds after the insertion');
  page.advanceTo(25900);
  const record = await recordOf(page);
  assert.equal(record.timed_out, true);
  assert.deepEqual(record.blocks, [{ inserted_ms: 10900, token_ms: null, delta_ms: null }]);
  assert.equal(page.disconnects, 1);
});

test('each block recorded restarts the 15 seconds, so the stop follows the last insertion', async () => {
  const page = observedPage();
  page.deliver(100, inserted(codeBlock()));
  page.deliver(12000, inserted(codeBlock()));
  assert.equal(page.pendingTimer().due, 27000);
  page.advanceTo(26999);
  assert.equal(page.disconnects, 0);
  page.advanceTo(27000);
  const record = await recordOf(page);
  assert.equal(record.timed_out, true);
  assert.equal(record.block_count, 2);
  assert.equal(page.disconnects, 1);
});

test('a failure in the observer callback reaches no page script and fails the driver read', async () => {
  const page = observedPage();
  assert.doesNotThrow(() => page.observer.callback([{ type: 'childList' }]));
  assert.equal(page.disconnects, 1);
  await assert.rejects(
    readCodeBlockTransient({ evaluate: async () => page.done }),
    /the code-block observer failed in the page/,
  );
});

test('a sample without a code-block record is returned unchanged, so the switch-off output has no new field', () => {
  const sample = { interval_ms: 1234, netlog: 'netlog-chat-cold-0.json' };
  assert.equal(withCodeBlockTransient(sample, { host: {} }), sample);
});
