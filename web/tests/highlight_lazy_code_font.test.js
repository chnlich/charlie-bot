// ---------------------------------------------------------------------------
// The code font class in highlight-lazy.js, run as the page runs it, and the CSS rules that draw in Fira Code. The
// script runs in a vm with a stub document. USE_LAZY_HIGHLIGHT off loads the highlight library in the head, before this
// script, so no code block waits for a load: the class is set once the page has parsed. With the lazy form the library
// is not loaded yet, so the class waits for the load, and a page with no code block sets it at page-current.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const {test} = require('node:test');

const SOURCE = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'highlight-lazy.js'), 'utf8');
const WEB_DIR = path.join(__dirname, '..');
const CLASS = 'code-font-ready';

function classList() {
  const names = new Set();
  return {add: (name) => names.add(name), remove: (name) => names.delete(name), contains: (name) => names.has(name)};
}

// Runs the script in a vm with a stub document. `libraryLoaded` leaves the library's global in place, as the head
// script does. The returned page fires the page's events, and its `scripts` are the script elements appended.
function loadPage({libraryLoaded}) {
  const documentElement = {classList: classList()};
  const listeners = new Map();
  const scripts = [];
  const context = {
    document: {
      documentElement,
      head: {appendChild: (script) => scripts.push(script)},
      createElement: () => ({}),
      addEventListener: (type, listener) => listeners.set(type, listener),
    },
  };
  if (libraryLoaded) context.hljs = {highlightAuto() { return {value: ''}; }};
  vm.createContext(context);
  vm.runInContext(SOURCE, context, {filename: 'highlight-lazy.js'});
  return {
    classes: documentElement.classList,
    context,
    scripts,
    fire(type) {
      const listener = listeners.get(type);
      if (listener) listener();
    },
  };
}

// A rule's selectors, and whether its declarations name the Fira Code family. Comments are dropped, the at-rules
// (@font-face) are skipped, and a rule inside @media is read as its own rule.
function firaRules(css) {
  const text = css.replace(/\/\*[\s\S]*?\*\//g, '');
  const rules = [];
  for (const match of text.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
    const prelude = match[1].trim();
    if (prelude.startsWith('@') || !/fira/i.test(match[2])) continue;
    rules.push(prelude.split(',').map((selector) => selector.trim()));
  }
  return rules;
}

function cssFiles(dir) {
  return fs.readdirSync(dir, {withFileTypes: true}).flatMap((entry) => {
    if (entry.name === 'node_modules') return [];
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) return cssFiles(full);
    return entry.name.endsWith('.css') ? [full] : [];
  });
}

test('the code font class is set once the page has parsed when the highlight library is already loaded', () => {
  const page = loadPage({libraryLoaded: true});
  page.fire('DOMContentLoaded');
  assert.equal(page.classes.contains(CLASS), true);
});

test('the code font class waits for the highlight library when the library is not loaded yet', () => {
  const page = loadPage({libraryLoaded: false});
  page.fire('DOMContentLoaded');
  assert.equal(page.classes.contains(CLASS), false);
});

test('the code font class is set after the library has loaded and its waiters have run', () => {
  const page = loadPage({libraryLoaded: false});
  page.fire('DOMContentLoaded');
  let classInWaiter = null;
  page.context.requestHighlight(() => {
    classInWaiter = page.classes.contains(CLASS);
  });
  assert.equal(page.classes.contains(CLASS), false, 'the class is set while the library travels');
  page.context.hljs = {highlightAuto() { return {value: ''}; }};
  page.scripts[0].onload();
  assert.equal(classInWaiter, false, 'the class was set before the waiter highlighted the code');
  assert.equal(page.classes.contains(CLASS), true, 'the class is not set once the library has loaded');
});

test('a page with no code block sets the code font class at page-current and never requests the library', () => {
  const page = loadPage({libraryLoaded: false});
  page.fire('DOMContentLoaded');
  assert.equal(page.classes.contains(CLASS), false);
  page.fire('charliebot:page-current');
  assert.equal(page.classes.contains(CLASS), true, 'the class is not set at page-current');
  assert.equal(page.scripts.length, 0, 'the library was requested with no code block');
});

test('a library load that fails leaves the code font class off at page-current', () => {
  const page = loadPage({libraryLoaded: false});
  page.fire('DOMContentLoaded');
  page.context.requestHighlight(() => {});
  assert.throws(() => page.scripts[0].onerror(), /the highlight library did not load/);
  page.fire('charliebot:page-current');
  assert.equal(page.classes.contains(CLASS), false, 'the class is set after the library failed to load');
});

test('a library load that starts clears the class until the library has loaded', () => {
  const page = loadPage({libraryLoaded: false});
  page.fire('DOMContentLoaded');
  page.fire('charliebot:page-current');
  assert.equal(page.classes.contains(CLASS), true);
  page.context.requestHighlight(() => {});
  assert.equal(page.classes.contains(CLASS), false, 'the class stays set while a block waits for the library');
  page.context.hljs = {highlightAuto() { return {value: ''}; }};
  page.scripts[0].onload();
  assert.equal(page.classes.contains(CLASS), true);
});

test('every rule that draws in Fira Code sits under the code font class', () => {
  let rules = 0;
  const failures = [];
  for (const file of cssFiles(WEB_DIR)) {
    for (const selectors of firaRules(fs.readFileSync(file, 'utf8'))) {
      rules += 1;
      for (const selector of selectors) {
        if (!selector.startsWith(`.${CLASS} `)) failures.push(`${path.relative(WEB_DIR, file)}: ${selector}`);
      }
    }
  }
  assert.ok(rules > 0, 'the scan found no rule that names Fira Code, so it cannot check the gate');
  assert.deepEqual(failures, [], 'these rules name Fira Code outside the code font class');
});
