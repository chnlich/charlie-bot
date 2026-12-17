// ---------------------------------------------------------------------------
// The usage-strip harness both ext_usage_render suites load: a fake DOM for
// the strip's rows, an in-memory localStorage, and the vm load of
// features/usage/static/ext_usage.js with page-timers.js and the icon module
// ahead of it. It also carries the payload builders the rows render from.
// The unit suite and the integration suite build every case from these
// helpers, so one fix reaches both.
// ---------------------------------------------------------------------------
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { runIconModule } = require('./lib/static_sources');

class FakeClassList {
  constructor(element, initialClassName = '') {
    this._element = element;
    this._classes = new Set(initialClassName.split(/\s+/).filter(Boolean));
  }

  _sync() {
    this._element._className = [...this._classes].join(' ');
  }

  _replace(className) {
    this._classes = new Set(className.split(/\s+/).filter(Boolean));
    this._sync();
  }

  add(...classes) {
    for (const name of classes) this._classes.add(name);
    this._sync();
  }

  remove(...classes) {
    for (const name of classes) this._classes.delete(name);
    this._sync();
  }

  toggle(name, force) {
    if (force === true) {
      this._classes.add(name);
    } else if (force === false) {
      this._classes.delete(name);
    } else if (this._classes.has(name)) {
      this._classes.delete(name);
    } else {
      this._classes.add(name);
    }
    this._sync();
  }

  contains(name) {
    return this._classes.has(name);
  }
}

class FakeElement {
  constructor(tagName = 'div', initialClassName = '') {
    this.tagName = tagName;
    this.textContent = '';
    this.style = {};
    this.children = [];
    this.attributes = new Map();
    this._listeners = {};
    this._className = '';
    this.classList = new FakeClassList(this, initialClassName);
    Object.defineProperty(this, 'className', {
      get: () => this._className,
      set: (value) => this.classList._replace(value),
    });
    this.className = initialClassName;
  }

  appendChild(child) {
    this.children.push(child);
    return child;
  }

  replaceChildren(...nodes) {
    this.children = [...nodes];
  }

  setAttribute(name, value) {
    this.attributes.set(name, String(value));
  }

  getAttribute(name) {
    return this.attributes.has(name) ? this.attributes.get(name) : null;
  }

  addEventListener(type, handler) {
    (this._listeners[type] = this._listeners[type] || []).push(handler);
  }
}

function _walk(root, predicate) {
  for (const child of root.children) {
    if (predicate(child)) return child;
    const found = _walk(child, predicate);
    if (found) return found;
  }
  return null;
}

function _byAttr(attr, value) {
  return (el) => el.getAttribute(attr) === value;
}

function _rowByKey(strip, key) {
  return _walk(strip, _byAttr('data-key', key));
}

function _field(row, name) {
  return _walk(row, _byAttr('data-field', name));
}

// Controllable in-memory localStorage: call counts let tests prove the
// default is never written back.
function makeStorage(initial = {}) {
  const map = new Map(Object.entries(initial));
  return {
    calls: { get: 0, set: 0 },
    getItem(key) { this.calls.get += 1; return map.has(key) ? map.get(key) : null; },
    setItem(key, value) { this.calls.set += 1; map.set(key, String(value)); },
    removeItem(key) { map.delete(key); },
  };
}

function makeThrowingStorage() {
  const denied = (op) => () => { throw new Error('localStorage ' + op + ' refused'); };
  return { getItem: denied('getItem'), setItem: denied('setItem'), removeItem: denied('removeItem') };
}

// The server stamps each live window with bar_tone (rust/crates/runtime/services/src/usage.rs, bar_tone). A fixture
// window that names no tone gets the same rule here, so a test states a tone itself only when its case turns on one.
const NEAR_EXHAUSTION_MS = 45 * 60000;
function _barToneOf(win, nowMs) {
  const utilization = win.utilization;
  if (utilization >= 100) return 'near_full';
  if (utilization >= 90) {
    const resetMs = win.resets_at ? Date.parse(win.resets_at) : NaN;
    if (!Number.isFinite(resetMs)) return 'warn';
    const untilReset = resetMs - nowMs;
    if (untilReset > NEAR_EXHAUSTION_MS) return 'near_full';
    return untilReset > 0 ? 'imminent_reset' : 'warn';
  }
  return utilization >= 50 ? 'warn' : 'ok';
}

function _stampBarTones(data) {
  const nowMs = Date.now();
  for (const provider of Object.values((data && data.providers) || {})) {
    for (const win of provider.windows || []) {
      if (win.bar_tone !== undefined || win.expired === true || typeof win.utilization !== 'number') continue;
      win.bar_tone = _barToneOf(win, nowMs);
    }
  }
  return data;
}

// An invented overall-quota reading, shaped like the server's `quota` sibling
// (rust quota_line.rs). The tone matches the percent by the server's rule.
function _quotaFixture(overrides = {}) {
  return {
    percent: 62,
    tone: 'ok',
    next: { at_ms: Date.now() + 2 * HOUR, kind: 'reset', add: 20, who: ['alpha', 'beta'] },
    unread: [],
    ...overrides,
  };
}

// Stamps the `quota` sibling the server sends with every envelope: a Claude
// entry gets the fixture reading, no Claude entry gets null. A payload that
// sets its own `quota` keeps it.
function _stampQuota(data) {
  if (!data || data.quota !== undefined) return data;
  const hasClaude = Object.values(data.providers || {}).some((entry) => entry && entry.provider === 'claude');
  data.quota = hasClaude ? _quotaFixture() : null;
  return data;
}

function loadExtUsageScript(options = {}) {
  const strip = new FakeElement('div', 'hidden flex items-center gap-4');
  const chip = new FakeElement('button', 'hidden absolute');
  // The payload the server inlines as `#ext-usage-initial`, when the caller gives one.
  const initialNode = options.initialPayload === undefined ? null : new FakeElement('script');
  if (initialNode) initialNode.textContent = JSON.stringify(_stampQuota(options.initialPayload));
  const storage = options.storage || makeStorage();
  const documentHandlers = {};
  const fetched = [];
  const document = {
    readyState: options.readyState || 'loading',
    addEventListener(type, handler) {
      documentHandlers[type] = handler;
    },
    getElementById(id) {
      if (id === 'ext-usage-strip') return strip;
      if (id === 'ext-usage-toggle') return chip;
      if (id === 'ext-usage-initial') return initialNode;
      return null;
    },
    createElement(tag) {
      return new FakeElement(tag);
    },
  };
  const context = {
    console,
    Date,
    document,
    localStorage: storage,
    // config.js's shared meter-fill literal; this harness skips config.js.
    PROGRESS_BAR_FILL_CLASS: 'h-full rounded-full transition-all duration-300',
    // Never settles: the DOMContentLoaded bootstrap chain must not resolve
    // fetches during unit tests, and must not throw out of the handler either.
    fetch(url) {
      fetched.push(url);
      return new Promise(() => {});
    },
    setInterval() {
      return 0;
    },
    clearInterval() {},
    registerWsMessageHandler() {},
  };
  context.window = context;
  if (options.platform !== undefined) {
    context.platform = options.platform;
  }

  const scriptPath = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../features/usage/static/ext_usage.js');
  const scriptSource = fs.readFileSync(scriptPath, 'utf8');
  const pageTimersPath = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../static/js/page-timers.js');
  const pageTimersSource = fs.readFileSync(pageTimersPath, 'utf8');
  vm.createContext(context);
  runIconModule(context);
  // page-timers.js loads first, matching the script order in index.html — the
  // strip's refresh timers register through it.
  vm.runInContext(pageTimersSource, context, { filename: pageTimersPath });
  // Bridge the lexical module binding (a top-level binding is not a property
  // of the vm context object). This lets tests read the one in-memory collapsed
  // boolean rather than inferring it from DOM state.
  vm.runInContext(
    scriptSource + '\nglobalThis._peekExtUsageCollapsed = () => _extUsageCollapsed;',
    context,
    { filename: scriptPath });
  const renderExtUsage = context.renderExtUsage;
  context.renderExtUsage = (data) => renderExtUsage(_stampQuota(_stampBarTones(data)));

  return {
    context,
    strip,
    chip,
    storage,
    fetched,
    isCollapsed: () => context._peekExtUsageCollapsed(),
    fireDOMContentLoaded() {
      assert.ok(documentHandlers.DOMContentLoaded, 'ext_usage.js registered a DOMContentLoaded handler');
      documentHandlers.DOMContentLoaded();
    },
  };
}

// Dispatches a click through every registered listener, returning how many
// fired — listener accumulation idempotence failures show up as counts > 1.
function _click(element) {
  const handlers = (element._listeners && element._listeners.click) || [];
  assert.ok(handlers.length > 0, 'expected a click listener on <' + element.tagName + '>');
  for (const handler of handlers) handler();
  return handlers.length;
}

const MINUTE = 60000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

// Payloads are built relative to now so a fixed calendar date can never drift
// into "expired" and silently change what these tests assert.
function _iso(offsetMs) {
  return new Date(Date.now() + offsetMs).toISOString();
}

function _claudePayload(overrides = {}) {
  return {
    provider: 'claude',
    provider_label: 'Claude',
    account: 'main',
    windows: [
      { window_minutes: 300, utilization: 42.0, resets_at: _iso(2 * HOUR) },
      { window_minutes: 10080, utilization: 10.0, resets_at: _iso(3 * DAY) },
    ],
    fetched_at: _iso(-1 * MINUTE),
    ...overrides,
  };
}

function _codexPayload(overrides = {}) {
  return {
    provider: 'codex',
    provider_label: 'Codex',
    account: 'main',
    windows: [{ window_minutes: 10080, utilization: 96.0, resets_at: _iso(2 * DAY) }],
    fetched_at: _iso(-1 * MINUTE),
    token_count_observed_at: _iso(-2 * MINUTE),
    spend: null,
    ...overrides,
  };
}
function scopedClaudeFixture() {
  return {
    provider: 'claude',
    provider_label: 'Claude',
    account: 'main',
    windows: [
      { window_minutes: 300, utilization: 42.0, resets_at: _iso(2 * HOUR) },
      { window_minutes: 10080, utilization: 10.0, resets_at: _iso(3 * DAY) },
      { window_minutes: 10080, utilization: 51.0, resets_at: _iso(3 * DAY), scope_label: 'Fable' },
    ],
    fetched_at: _iso(-1 * MINUTE),
  };
}

export {
  FakeElement,
  makeStorage,
  makeThrowingStorage,
  loadExtUsageScript,
  _walk,
  _byAttr,
  _rowByKey,
  _field,
  _click,
  _iso,
  _claudePayload,
  _codexPayload,
  _quotaFixture,
  scopedClaudeFixture,
  MINUTE,
  HOUR,
  DAY,
};
