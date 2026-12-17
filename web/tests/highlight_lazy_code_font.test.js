// ---------------------------------------------------------------------------
// The code font class in highlight-lazy.js, run as the page runs it. USE_LAZY_HIGHLIGHT off loads the highlight library
// in the head, before this script, so no code block waits for a load: the class is set once the page has parsed. With
// the lazy form the library is not loaded yet, so the class waits for the load.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const {test} = require('node:test');

const SOURCE = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'highlight-lazy.js'), 'utf8');

function classList() {
  const names = new Set();
  return {add: (name) => names.add(name), remove: (name) => names.delete(name), contains: (name) => names.has(name)};
}

// Runs the script in a vm with a stub document, then dispatches DOMContentLoaded as the parser does when the page has
// parsed. With `libraryLoaded`, the library's global is present, as the head script leaves it. Returns the root
// element's class list.
function runLazyScript({libraryLoaded}) {
  const documentElement = {classList: classList()};
  const listeners = new Map();
  const context = {
    document: {
      documentElement,
      head: {appendChild() {}},
      createElement: () => ({}),
      addEventListener: (type, listener) => listeners.set(type, listener),
    },
  };
  if (libraryLoaded) context.hljs = {highlightAuto() { return {value: ''}; }};
  vm.createContext(context);
  vm.runInContext(SOURCE, context, {filename: 'highlight-lazy.js'});
  const parsed = listeners.get('DOMContentLoaded');
  if (parsed) parsed();
  return documentElement.classList;
}

test('the code font class is set once the page has parsed when the highlight library is already loaded', () => {
  assert.equal(runLazyScript({libraryLoaded: true}).contains('code-font-ready'), true);
});

test('the code font class waits for the highlight library when the library is not loaded yet', () => {
  assert.equal(runLazyScript({libraryLoaded: false}).contains('code-font-ready'), false);
});
