// ---------------------------------------------------------------------------
// Fake DOM for the node --test vm harnesses (no jsdom). Three builders:
//
// - createElement / createEscapingElement: the superset of every DOM member
//   the loaded chat/sidebar bundle touches. A member the script reads but the
//   stub lacks throws inside the vm and fails the loading test. addEventListener
//   records handlers on `_listeners`; tests that dispatch nothing pay nothing
//   for the record.
// - FakeElement: the render collectors' element. Its innerHTML is the
//   concatenation of its own literal string content plus its children's
//   innerHTML, which mirrors both `renderMessagesIntoContainer` (wholesale
//   `.innerHTML =`) and `_appendRenderedMessage` (discrete child appends)
//   without an HTML parser.
// - createStorage: the browser's localStorage / sessionStorage as a Map.
// ---------------------------------------------------------------------------
const {escapeHtml, escapeHtmlText} = require('./sandbox_globals');

function createClassList(initial = '') {
  const names = new Set(String(initial).split(/\s+/).filter(Boolean));
  return {
    add: (...items) => items.forEach((item) => { if (item) names.add(item); }),
    remove: (...items) => items.forEach((item) => names.delete(item)),
    contains: (item) => names.has(item),
    toggle: (item, force) => {
      if (force === undefined) {
        if (names.has(item)) { names.delete(item); return false; }
        names.add(item); return true;
      }
      if (force) names.add(item); else names.delete(item);
      return !!force;
    },
    replace: (value) => {
      names.clear();
      String(value).split(/\s+/).filter(Boolean).forEach((item) => names.add(item));
    },
    toString: () => Array.from(names).join(' '),
  };
}

function createElement(overrides = {}) {
  let innerHTML = overrides.innerHTML || '';
  const element = {
    tagName: overrides.tagName || 'DIV',
    value: overrides.value || '',
    textContent: overrides.textContent || '',
    checked: overrides.checked || false,
    disabled: overrides.disabled || false,
    readOnly: overrides.readOnly || false,
    dataset: overrides.dataset || {},
    style: overrides.style || {},
    id: overrides.id || '',
    children: [],
    options: [],
    // The fake keeps one HTML string per element, so only the end position can append to it. Any other position
    // throws: the fake cannot place markup before an existing child.
    insertAdjacentHTML(position, html) {
      if (position !== 'beforeend') {
        throw new Error(`insertAdjacentHTML('${position}') is not modelled by the fake DOM`);
      }
      innerHTML += html;
    },
    // Only the no-argument form, which empties the element; a node argument is not modelled.
    replaceChildren(...nodes) {
      if (nodes.length) throw new Error('replaceChildren(nodes) is not modelled by the fake DOM');
      innerHTML = '';
      element.children = [];
      element.options = [];
    },
    parentNode: null,
    // The DOM's element-only view of the parent link: a node whose parent is
    // not an element (the document) has no parentElement.
    get parentElement() {
      return this.parentNode && this.parentNode.tagName ? this.parentNode : null;
    },
    classList: createClassList(overrides.className || ''),
    // className reads and writes the class list, as the DOM's does.
    get className() { return this.classList.toString(); },
    set className(value) { this.classList.replace(value); },
    // Node.contains: the node itself, or a descendant of it.
    contains(node) {
      return node === this || this.children.some((child) =>
        child === node || (typeof child.contains === 'function' && child.contains(node)));
    },
    appendChild(child) {
      if (child && child.parentNode) child.parentNode.removeChild(child);
      if (child) child.parentNode = this;
      this.children.push(child);
      if (child && child.tagName === 'OPTION') {
        this.options.push(child);
        if (child.selected || !this.value) this.value = child.value;
      }
      return child;
    },
    prepend(child) {
      if (child && child.parentNode) child.parentNode.removeChild(child);
      if (child) child.parentNode = this;
      this.children.unshift(child);
      return child;
    },
    insertBefore(child, referenceChild) {
      if (child && child.parentNode) child.parentNode.removeChild(child);
      if (child) child.parentNode = this;
      if (!referenceChild) { this.children.push(child); return child; }
      const index = this.children.indexOf(referenceChild);
      if (index === -1) throw new Error('reference child not found');
      this.children.splice(index, 0, child);
      return child;
    },
    removeChild(child) {
      const index = this.children.indexOf(child);
      if (index === -1) throw new Error('child not found');
      this.children.splice(index, 1);
      if (child && child.tagName === 'OPTION') {
        const optionIndex = this.options.indexOf(child);
        if (optionIndex !== -1) this.options.splice(optionIndex, 1);
      }
      if (child) child.parentNode = null;
      return child;
    },
    after(child) {
      if (!this.parentNode) return;
      if (child && child.parentNode) child.parentNode.removeChild(child);
      if (child) child.parentNode = this.parentNode;
      const index = this.parentNode.children.indexOf(this);
      this.parentNode.children.splice(index + 1, 0, child);
    },
    remove() {
      if (this.parentNode) this.parentNode.removeChild(this);
      this.removed = true;
    },
    focus() {},
    addEventListener(type, handler) {
      if (!this._listeners) this._listeners = {};
      if (!this._listeners[type]) this._listeners[type] = [];
      this._listeners[type].push(handler);
    },
    setAttribute(name, value) { this[name] = value; },
    getAttribute(name) { return this[name]; },
    // setAttribute stores every name on the element itself, so a removal clears that entry too; a data- name also
    // clears its dataset property.
    removeAttribute(name) {
      delete this[name];
      if (name.startsWith('data-')) {
        delete this.dataset[name.replace(/^data-(.)/, (_, c) => c.toUpperCase())];
      }
    },
    // The one closest use the sidebar bundle makes today reads the row's group
    // container by class. The walk follows the stub's parentNode links.
    closest(selector) {
      const wanted = selector.startsWith('.') ? {class: selector.slice(1)}
        : selector.startsWith('#') ? {id: selector.slice(1)} : {tag: selector.toUpperCase()};
      for (let node = this; node; node = node.parentElement) {
        if (wanted.class ? (node.classList && node.classList.contains(wanted.class))
            : wanted.id ? node.id === wanted.id : node.tagName === wanted.tag) return node;
      }
      return null;
    },
    querySelectorAll: () => [],
    querySelector: () => null,
  };

  Object.defineProperty(element, 'firstElementChild', {
    get() { return element.children[0] || null; },
  });
  Object.defineProperty(element, 'lastChild', {
    get() { return element.children[element.children.length - 1] || null; },
  });
  Object.defineProperty(element, 'innerHTML', {
    get() { return innerHTML; },
    set(value) { innerHTML = value; element.children = []; element.options = []; },
  });

  return Object.assign(element, overrides);
}

// Production escapeHtml (web/static/js/chat/shared.js) escapes through the
// DOM: document.createElement('div'), set textContent, read innerHTML back.
// The vm harnesses have no browser document, so a document.createElement stub
// must return an element whose textContent setter escapes into innerHTML.
function createEscapingElement(tagName) {
  const element = createElement({tagName: String(tagName).toUpperCase()});
  let rawText = '';
  Object.defineProperty(element, 'textContent', {
    get() { return rawText; },
    set(value) {
      rawText = String(value);
      element.innerHTML = escapeHtml(value);
    },
  });
  return element;
}

class FakeElement {
  constructor(tag = 'DIV') {
    this.tagName = String(tag).toUpperCase();
    this.children = [];
    this.parentElement = null;
    this.dataset = {};
    this.classList = createClassList();
    this._html = '';
    this._text = '';
    this.scrollTop = 0;
    this.scrollHeight = 0;
    this.clientHeight = 0;
  }

  get innerHTML() {
    return this._html + this.children.map((c) => c.innerHTML).join('');
  }

  set innerHTML(html) {
    this._html = html;
    this.children = [];
  }

  get textContent() {
    return this._text;
  }

  set textContent(value) {
    this._text = String(value || '');
    this.innerHTML = escapeHtmlText(this._text);
  }

  get firstElementChild() {
    return this.children[0] || null;
  }

  appendChild(child) {
    child.parentElement = this;
    this.children.push(child);
    return child;
  }

  insertAdjacentHTML(position, html) {
    if (position !== 'beforeend') throw new Error(`FakeElement only fakes beforeend, got ${position}`);
    // The real call leaves existing nodes untouched; the getter concatenates _html back.
    this._html += html;
  }

  insertBefore(child, ref) {
    child.parentElement = this;
    if (!ref) {
      this.children.push(child);
      return child;
    }
    const idx = this.children.indexOf(ref);
    this.children.splice(idx === -1 ? this.children.length : idx, 0, child);
    return child;
  }

  removeChild(child) {
    const idx = this.children.indexOf(child);
    if (idx !== -1) this.children.splice(idx, 1);
    return child;
  }

  remove() {
    if (this.parentElement) this.parentElement.removeChild(this);
  }

  querySelector() {
    return null;
  }

  querySelectorAll() {
    return [];
  }
}

// The page's document as the visibility and timer code reads it: a hidden flag, listeners that a test dispatches by
// name, and element lookups by id. `readyState` is passed through as given, so a caller that omits it reads undefined.
function createDocument({readyState} = {}) {
  const listeners = new Map();
  return {
    readyState,
    hidden: false,
    elements: new Map(),
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    removeEventListener() {},
    dispatch(type) {
      (listeners.get(type) || []).forEach((fn) => fn());
    },
    getElementById(id) {
      return this.elements.get(id) || null;
    },
    querySelector: () => null,
    querySelectorAll: () => [],
    createElement: () => ({style: {}, classList: {add() {}, remove() {}, toggle() {}}, setAttribute() {}}),
    body: {appendChild() {}, style: {}, dataset: {}},
  };
}

// A Storage-shaped Map: getItem answers null for an absent key, setItem stores the string form.
// `items` is the backing Map, for suites that read what a run wrote.
function createStorage(initial = {}) {
  const items = new Map(Object.entries(initial));
  return {
    items,
    getItem: (key) => (items.has(key) ? items.get(key) : null),
    setItem: (key, value) => { items.set(key, String(value)); },
    removeItem: (key) => { items.delete(key); },
  };
}

// The window's matchMedia for a suite that fixes the answer: every query matches or misses alike, and the result
// carries the query as `media`.
function createMatchMedia(matches) {
  return (query) => ({matches, media: query});
}

// The stand-in a suite assigns for ResizeObserver or MutationObserver: it takes the callback and does nothing.
class NoopObserver {
  observe() {}

  disconnect() {}
}

// Resolves after `times` turns of the event loop: each await lets the promise jobs and one setImmediate run.
async function settle(times = 1) {
  for (let i = 0; i < times; i++) await new Promise((resolve) => setImmediate(resolve));
}

module.exports = {
  createClassList,
  createElement,
  createEscapingElement,
  createDocument,
  createMatchMedia,
  FakeElement,
  NoopObserver,
  createStorage,
  settle,
};
