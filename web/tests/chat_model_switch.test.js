const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {createElement} = require('./lib/dom_vm');
const {loadScripts} = require('./lib/static_sources');

// The line's elements, and the document listeners that close its panel.
function lineContext() {
  const elements = new Map();
  for (const id of ['model-switch', 'model-switch-line', 'model-switch-panel', 'model-switch-icon',
    'model-switch-old', 'model-switch-new', 'model-switch-time', 'model-switch-panel-old',
    'model-switch-panel-new', 'model-switch-panel-time', 'model-switch-panel-detail']) {
    const hidden = id === 'model-switch' || id === 'model-switch-panel';
    const element = createElement({id, className: hidden ? 'hidden' : ''});
    element.scrollWidth = 0;
    element.clientWidth = 0;
    element.setAttribute = (name, value) => { element[name] = value; };
    elements.set(id, element);
  }
  elements.get('model-switch').appendChild(elements.get('model-switch-line'));
  const listeners = {};
  const context = vm.createContext({
    document: {
      getElementById: (id) => elements.get(id),
      addEventListener: (type, listener) => { listeners[type] = listener; },
    },
    ResizeObserver: class { observe() {} },
    cbIcon: () => '<svg></svg>',
  });
  loadScripts(context, ['chat/namespace.js']);
  context.Chat.formatBubbleTime = (stamp) => 'at ' + stamp;
  loadScripts(context, ['chat/model-switch.js']);
  const open = () => !elements.get('model-switch-panel').classList.contains('hidden');
  const present = () => !elements.get('model-switch').classList.contains('hidden');
  const click = () => elements.get('model-switch-line')._listeners.click.forEach((listener) => listener({}));
  return {context, elements, listeners, open, present, click};
}

function notice(to, fields = {}) {
  return {configured_model: 'A', served_models: [to], content: 'A is out.', timestamp: 't1', ...fields};
}

test('the line appears, changes and goes with the field', () => {
  const {context, elements, present} = lineContext();
  assert.equal(present(), false);
  context.Chat.setModelSwitch(notice('B'));
  assert.equal(present(), true);
  assert.equal(elements.get('model-switch-new').textContent, 'B');
  assert.ok(elements.get('model-switch-line').title.includes('A is out.'));
  context.Chat.setModelSwitch(notice('C', {subagent: false, reason: 'cyber'}));
  assert.equal(elements.get('model-switch-new').textContent, 'C');
  assert.ok(elements.get('model-switch-panel-detail').textContent.includes('cyber'));
  context.Chat.setModelSwitch(null);
  assert.equal(present(), false);
});

test('a click, a click elsewhere and Escape close the panel, and a repeated answer leaves it open', () => {
  const {context, elements, listeners, open, click} = lineContext();
  context.Chat.setModelSwitch(notice('B'));
  click();
  assert.equal(open(), true);
  context.Chat.setModelSwitch(notice('B'));
  assert.equal(open(), true);
  click();
  assert.equal(open(), false);

  click();
  listeners.click({target: elements.get('model-switch-line')});
  assert.equal(open(), true, 'a click on the line is not elsewhere');
  listeners.click({target: createElement()});
  assert.equal(open(), false);

  click();
  listeners.keydown({key: 'Escape'});
  assert.equal(open(), false);
});
