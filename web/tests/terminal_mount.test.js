const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const { readPackageStatic } = require('./lib/static_sources');

const TERMINAL_MOUNT_JS = readPackageStatic('features', 'terminal', 'terminal_mount.js');
const PACKAGE_SCRIPTS_HTML =
    fs.readFileSync(path.join(__dirname, '..', 'features', 'terminal', 'templates', 'terminal', 'page_scripts.html'),
        'utf8');

// The first-click loader the terminal's page part carries: the tab button runs it, and it must load xterm before
// the module that mounts it.
function loadOpenTerminalTab() {
  const inline = /<script>([\s\S]*?)<\/script>/.exec(PACKAGE_SCRIPTS_HTML);
  assert.ok(inline, 'page_scripts.html carries its loader in an inline script');
  const calls = [];
  const context = {
    console: {error(...args) { calls.push(['error', ...args]); }},
    loadPageStyles(key, paths) {
      calls.push(['styles', key, paths]);
      return Promise.resolve();
    },
    loadPageScripts(key, paths) {
      calls.push(['scripts', key, paths]);
      return Promise.resolve();
    },
    switchTab(tab) {
      calls.push(['switch', tab]);
    },
    showToast(message, isError) {
      calls.push(['toast', isError]);
    },
  };
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(inline[1], context, {filename: 'terminal/page_scripts.html'});
  return {context, calls};
}

test('openTerminalTab loads xterm before the module that mounts it', async () => {
  const {context, calls} = loadOpenTerminalTab();
  context.openTerminalTab();
  await new Promise((resolve) => setImmediate(resolve));

  // JSON round-trips: deepStrictEqual rejects the vm realm's Array.prototype.
  const styles = calls.filter(([kind]) => kind === 'styles');
  const scripts = calls.filter(([kind]) => kind === 'scripts');
  assert.deepEqual(JSON.parse(JSON.stringify(styles.map(([, , paths]) => paths))),
    [['https://cdn.jsdelivr.net/npm/xterm@5.3.0/css/xterm.css']],
    'the terminal takes the xterm stylesheet with its scripts');
  const loaded = scripts.map(([, , paths]) => paths)[0];
  assert.equal(loaded[0], 'https://cdn.jsdelivr.net/npm/xterm@5.3.0/lib/xterm.js');
  assert.equal(loaded[1], 'https://cdn.jsdelivr.net/npm/xterm-addon-fit@0.8.0/lib/xterm-addon-fit.js');
  assert.equal(loaded[loaded.length - 1], '/static/features/terminal/terminal_panel.js');
  assert.ok(loaded.indexOf('/static/features/terminal/terminal_mount.js') > loaded.indexOf(
    'https://cdn.jsdelivr.net/npm/xterm@5.3.0/lib/xterm.js'), 'the mount follows xterm');
  assert.deepEqual(calls.filter(([kind]) => kind === 'switch'), [['switch', 'terminal']],
    'the tab switches once the files are in');
});

test('openTerminalTab reports a failed load instead of switching the tab', async () => {
  const {context, calls} = loadOpenTerminalTab();
  context.loadPageScripts = () => Promise.reject(new Error('the page script did not load: xterm.js'));
  context.openTerminalTab();
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(calls.filter(([kind]) => kind === 'switch'), [], 'the switch waits for the files');
  assert.equal(calls.filter(([kind]) => kind === 'error').length, 1, 'the failure is reported once');
  assert.deepEqual(calls.filter(([kind]) => kind === 'toast'), [['toast', true]], 'the page says the click failed');
});

function loadHelpers() {
  const constructed = [];
  function FakeTerminal(options) {
    this.options = options;
    this.addons = [];
    constructed.push(this);
  }
  FakeTerminal.prototype.loadAddon = function(addon) { this.addons.push(addon); };
  FakeTerminal.prototype.open = function(container) { this.container = container; };
  FakeTerminal.prototype.focus = function() { this.focused = true; };
  function FakeFitAddon() {}
  const context = {
    Terminal: FakeTerminal,
    FitAddon: {FitAddon: FakeFitAddon},
    wireTerminalClipboard(term) { term.clipboardWired = true; },
  };
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(TERMINAL_MOUNT_JS, context, {filename: 'terminal_mount.js'});
  return {context, constructed};
}

function makeContainer() {
  const listeners = [];
  return {
    listeners,
    addEventListener(type, handler, opts) { listeners.push({type, handler, opts}); },
  };
}

test('createTerminal mounts one Terminal with the shared options', () => {
  const {context, constructed} = loadHelpers();
  const container = {};
  const {term, fitAddon} = context.createTerminal(container);
  assert.equal(constructed.length, 1);
  assert.equal(term, constructed[0]);
  assert.ok(fitAddon instanceof context.FitAddon.FitAddon);
  // JSON round-trip: deepStrictEqual rejects the vm realm's Object.prototype.
  assert.deepEqual(JSON.parse(JSON.stringify(term.options)), {
    cursorBlink: true,
    fontSize: 13,
    fontFamily: '"Fira Code", ui-monospace, SFMono-Regular, Menlo, Consolas, monospace',
    theme: {background: '#000000', foreground: '#e2e8f0'},
    minimumContrastRatio: 4.5,
    scrollback: 50000,
    convertEol: false,
    allowProposedApi: true,
  });
  assert.equal(term.addons.length, 1);
  assert.equal(term.addons[0], fitAddon);
  assert.equal(term.container, container);
  assert.equal(term.clipboardWired, true);
  assert.equal(term.focused, true);
});

test('wireTerminalTouchScroll wires the touch lifecycle as passive listeners', () => {
  const {context} = loadHelpers();
  const container = makeContainer();
  context.wireTerminalTouchScroll(container, {scrollLines() {}});
  assert.deepEqual(
    container.listeners.map(l => l.type),
    ['touchstart', 'touchmove', 'touchend', 'touchcancel']
  );
  for (const l of container.listeners) assert.equal(l.opts.passive, true);
});

test('wireTerminalTouchScroll merges caller listener options', () => {
  const {context} = loadHelpers();
  const container = makeContainer();
  const signal = {};
  context.wireTerminalTouchScroll(container, {scrollLines() {}}, {signal});
  for (const l of container.listeners) {
    assert.equal(l.opts.passive, true);
    assert.equal(l.opts.signal, signal);
  }
});

test('touch drag scrolls by rounded tenths of the y delta', () => {
  const {context} = loadHelpers();
  const container = makeContainer();
  const scrolled = [];
  const term = {scrollLines(n) { scrolled.push(n); }};
  context.wireTerminalTouchScroll(container, term);
  const byType = Object.fromEntries(container.listeners.map(l => [l.type, l.handler]));
  byType.touchmove({changedTouches: [{screenY: 100}]});
  assert.deepEqual(scrolled, []);
  byType.touchstart({touches: [{screenY: 100}]});
  byType.touchmove({changedTouches: [{screenY: 127}]});
  byType.touchmove({changedTouches: [{screenY: 120}]});
  assert.deepEqual(scrolled, [-3, 1]);
  byType.touchend({});
  byType.touchmove({changedTouches: [{screenY: 10}]});
  assert.deepEqual(scrolled, [-3, 1]);
});

test('fitTerminalAndSendResize fits, then sends the fitted grid', () => {
  const {context} = loadHelpers();
  const fits = [];
  const sent = [];
  const fitAddon = {fit() { fits.push(1); }};
  const term = {cols: 120, rows: 30};
  context.fitTerminalAndSendResize(term, fitAddon, (cols, rows) => sent.push([cols, rows]));
  assert.equal(fits.length, 1);
  assert.deepEqual(sent, [[120, 30]]);
});

test('fitTerminalAndSendResize skips the send on a zero-sized grid', () => {
  const {context} = loadHelpers();
  const fits = [];
  const sent = [];
  const fitAddon = {fit() { fits.push(1); }};
  context.fitTerminalAndSendResize({cols: 0, rows: 0}, fitAddon, (cols, rows) => sent.push([cols, rows]));
  assert.equal(fits.length, 1);
  assert.deepEqual(sent, []);
});

test('fitTerminalAndSendResize swallows a fit failure into one warning', () => {
  const {context} = loadHelpers();
  const warnings = [];
  context.console = {warn(...args) { warnings.push(args); }};
  const sent = [];
  const fitAddon = {fit() { throw new Error('boom'); }};
  const term = {cols: 80, rows: 24};
  context.fitTerminalAndSendResize(term, fitAddon, (cols, rows) => sent.push([cols, rows]));
  assert.equal(warnings.length, 1);
  assert.deepEqual(sent, []);
});

test('scheduleAfterTerminalPaint defers across two animation frames', () => {
  const {context} = loadHelpers();
  const queue = [];
  context.requestAnimationFrame = fn => queue.push(fn);
  let ran = 0;
  context.scheduleAfterTerminalPaint(() => { ran += 1; });
  assert.equal(queue.length, 1);
  assert.equal(ran, 0);
  queue.shift()();
  assert.equal(queue.length, 1);
  assert.equal(ran, 0);
  queue.shift()();
  assert.equal(ran, 1);
});

test('terminalScriptsReady passes once both xterm globals are present', () => {
  const {context} = loadHelpers();
  context.window = context;
  assert.equal(context.terminalScriptsReady(), true);
});

test('terminalScriptsReady logs once and fails when xterm.js did not load', () => {
  const {context} = loadHelpers();
  context.window = {};
  const errors = [];
  context.console = {error(...args) { errors.push(args); }};
  assert.equal(context.terminalScriptsReady(), false);
  assert.equal(errors.length, 1);
  context.window = {Terminal: context.Terminal};
  assert.equal(context.terminalScriptsReady(), false);
  assert.equal(errors.length, 2);
});

test('makePtySenders emits the shared pty_input / pty_resize shapes', () => {
  const {context} = loadHelpers();
  context.encodeBytesB64 = s => 'B64<' + s + '>';
  const sent = [];
  const {sendInput, sendResize} = context.makePtySenders(obj => sent.push(obj));
  sendInput('ls\n');
  sendResize(120, 30);
  // JSON round-trip: deepStrictEqual rejects the vm realm's Object.prototype.
  assert.deepEqual(JSON.parse(JSON.stringify(sent)), [
    {type: 'pty_input', data: 'B64<ls\n>'},
    {type: 'pty_resize', cols: 120, rows: 30},
  ]);
});

test('makeTerminalFitBridge fits and sends through the surface\'s live refs', () => {
  const {context} = loadHelpers();
  const sent = [];
  let term = {cols: 120, rows: 30};
  let fitAddon = {fit() {}};
  const bridge = context.makeTerminalFitBridge((cols, rows) => sent.push([cols, rows]), () => term, () => fitAddon);
  bridge.fitAndSendResize();
  assert.deepEqual(sent, [[120, 30]]);
  term = {cols: 80, rows: 24};
  bridge.fitAndSendResize();
  assert.deepEqual(sent, [[120, 30], [80, 24]]);
});

test('makeTerminalFitBridge skips the fit while a ref is absent', () => {
  const {context} = loadHelpers();
  const sent = [];
  let term = {cols: 120, rows: 30};
  const fitAddon = {fit() {}};
  const bridge = context.makeTerminalFitBridge((cols, rows) => sent.push([cols, rows]), () => term, () => fitAddon);
  term = null;
  bridge.fitAndSendResize();
  assert.deepEqual(sent, []);
});

test('makeTerminalFitBridge defers the scheduled fit across two frames', () => {
  const {context} = loadHelpers();
  const frames = [];
  context.requestAnimationFrame = fn => frames.push(fn);
  const sent = [];
  const term = {cols: 120, rows: 30};
  const fitAddon = {fit() {}};
  const bridge = context.makeTerminalFitBridge((cols, rows) => sent.push([cols, rows]), () => term, () => fitAddon);
  bridge.scheduleFitAndSendResize();
  assert.deepEqual(sent, []);
  frames.shift()();
  frames.shift()();
  assert.deepEqual(sent, [[120, 30]]);
});

test('makeTerminalFitBridge applies the surface guard before touching the refs', () => {
  const {context} = loadHelpers();
  const sent = [];
  let open = false;
  const term = {cols: 120, rows: 30};
  const fitAddon = {fit() {}};
  const bridge =
      context.makeTerminalFitBridge((cols, rows) => sent.push([cols, rows]), () => term, () => fitAddon, () => open);
  bridge.fitAndSendResize();
  assert.deepEqual(sent, []);
  open = true;
  bridge.fitAndSendResize();
  assert.deepEqual(sent, [[120, 30]]);
});

test('makeTerminalFitBridge reports each fit the guard admitted to onFitted', () => {
  const {context} = loadHelpers();
  let open = true;
  let fitted = 0;
  const term = {cols: 120, rows: 30};
  const fitAddon = {fit() {}};
  const bridge = context.makeTerminalFitBridge(() => {}, () => term, () => fitAddon, () => open, () => { fitted += 1; });
  bridge.fitAndSendResize();
  assert.equal(fitted, 1);
  open = false;
  bridge.fitAndSendResize();
  assert.equal(fitted, 1);
});

test('wireTerminalRelayout refits after paint, font load, and container resize', () => {
  const {context} = loadHelpers();
  const frames = [];
  context.requestAnimationFrame = fn => frames.push(fn);
  const fontWaiters = [];
  context.document = {fonts: {ready: {then(fn) { fontWaiters.push(fn); }}}};
  const observers = [];
  context.ResizeObserver = class {
    constructor(fn) { this.fn = fn; observers.push(this); }
    observe(container) { this.container = container; }
  };
  const fits = [];
  const container = {};
  const resizeObs = context.wireTerminalRelayout(container, () => fits.push(1));
  assert.equal(resizeObs, observers[0]);
  assert.equal(observers[0].container, container);
  frames.shift()();
  frames.shift()();
  assert.equal(fits.length, 1);
  fontWaiters.shift()();
  assert.equal(fits.length, 2);
  observers[0].fn();
  assert.equal(fits.length, 3);
});

test('wireTerminalRelayout skips the font refit when document.fonts is absent', () => {
  const {context} = loadHelpers();
  const frames = [];
  context.requestAnimationFrame = fn => frames.push(fn);
  context.document = {};
  const observers = [];
  context.ResizeObserver = class {
    constructor(fn) { this.fn = fn; observers.push(this); }
    observe() {}
  };
  context.wireTerminalRelayout({}, () => {});
  assert.equal(observers.length, 1);
  assert.equal(frames.length, 1);
});
