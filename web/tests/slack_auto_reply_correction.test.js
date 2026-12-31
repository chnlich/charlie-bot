const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

const template = readFileSync(
  path.join(__dirname, '../features/slack_auto_reply/templates/slack_auto_reply.html'),
  'utf8',
);
// The page script is the template's one inline script; its markup is not run here.
const script = template.slice(
  template.indexOf('<script>') + '<script>'.length,
  template.indexOf('</script>'),
);

function makeClassList() {
  const classes = new Set();
  return {
    add: (...tokens) => tokens.forEach((token) => classes.add(token)),
    remove: (...tokens) => tokens.forEach((token) => classes.delete(token)),
    contains: (token) => classes.has(token),
    toggle: (token, force) => {
      if (force) classes.add(token);
      else classes.delete(token);
      return classes.has(token);
    },
  };
}

function makeElement(fields = {}) {
  return {
    textContent: '', hidden: false, disabled: false, value: '', className: '',
    dataset: {}, classList: makeClassList(), children: [],
    append(...nodes) { this.children.push(...nodes); },
    querySelectorAll: () => [],
    ...fields,
  };
}

// One correction row: the operator's sentence in its text box, and the row's Correction button. A click reaches the page
// handler only while the button is enabled, as in a browser, which sends no click to a disabled button.
function loadPage(sentence, handlers) {
  const calls = [];
  const result = makeElement({ className: 'result' });
  const area = makeElement({ value: sentence });
  const panel = makeElement({ className: 'correct' });
  const row = makeElement({ className: 'row', dataset: { channel: 'D1', ts: '1000.1', thread: '1000.0' } });
  const button = makeElement({ dataset: { action: 'correct' } });
  const unknown = makeElement({ className: 'correct-unknown', hidden: true });
  const parts = { textarea: area, '.result': result, '.correct': panel, '.correct-unknown': unknown };
  row.querySelector = (selector) => parts[selector];
  button.closest = (selector) => {
    if (selector === 'button[data-action]') return button;
    if (selector === '.row') return row;
    return null;
  };
  const remembered = makeElement({ id: 'remembered' });
  const title = makeElement({ id: 'remembered-title', hidden: true });
  let clickListener = null;

  async function fetch(url, options = {}) {
    calls.push({ url, options });
    const handler = handlers[url];
    if (!handler) throw new Error(`no stub for ${url}`);
    try {
      const body = await handler(options.body === undefined ? undefined : JSON.parse(options.body));
      return { ok: true, status: 200, statusText: 'OK', text: async () => JSON.stringify(body) };
    } catch (error) {
      return {
        ok: false, status: 500, statusText: 'Internal Server Error',
        text: async () => JSON.stringify({ detail: error.message }),
      };
    }
  }

  const context = {
    document: {
      body: {
        dataset: {
          session: 'session-1',
          registerPath: '/api/register',
          seenPath: '/api/seen',
          rulesPath: '/api/rules',
          removePath: '/api/rules/remove',
          sendTemplate: '/api/send/{draft_id}',
        },
      },
      getElementById: (id) => ({ remembered, 'remembered-title': title })[id],
      addEventListener: (type, listener) => {
        if (type === 'click') clickListener = listener;
      },
      createElement: (tag) => makeElement({ tagName: tag }),
    },
    location: { reload() {} },
    fetch,
  };
  vm.runInNewContext(script, context);

  const click = async () => {
    if (button.disabled) return;
    await clickListener({ target: button });
  };
  return { area, button, result, remembered, title, click, calls };
}

const RULE = 'Say when a follow-up fix is still open.';

test('a second click while the correction is in flight posts the sentence once', async () => {
  let openGate;
  const gate = new Promise((resolve) => { openGate = resolve; });
  const page = loadPage(RULE, {
    '/api/register': () => gate.then(() => ({ draft_id: 'd1' })),
    '/api/send/d1': async () => ({}),
    '/api/rules': async () => ({ outcome: 'none' }),
  });

  const first = page.click();
  assert.equal(page.button.disabled, true, 'the button is disabled while the post is in flight');
  const second = page.click();
  openGate();
  await Promise.all([first, second]);

  assert.deepEqual(page.calls.map((call) => call.url), ['/api/register', '/api/send/d1', '/api/rules']);
  assert.equal(page.calls[1].options.headers['Content-Type'], 'application/json', 'the send route refuses any other type');
  assert.deepEqual(JSON.parse(page.calls[0].options.body), {
    session_id: 'session-1',
    platform: 'slack',
    target: { channel: 'D1', thread: '1000.0' },
    body: RULE,
  });
});

for (const [name, answer, said, listed] of [
  ['a new rule', { outcome: 'written', rule: RULE }, `Posted. Remembered: ${RULE}`, 1],
  ['a rule the file holds', { outcome: 'already_there', rule: RULE }, `Posted. Already remembered: ${RULE}`, 0],
  ['a refused rule', { outcome: 'rejected', reason: 'the rule names X' }, 'Posted. Not remembered: the rule names X', 0],
  ['no rule', { outcome: 'none' }, 'Posted. No rule came out of it.', 0],
  ['a failed rule call', new Error('the rule call timed out'), 'the rule call timed out', 0],
]) {
  test(`${name} is reported, and a retry posts the sentence no second time`, async () => {
    const page = loadPage(RULE, {
      '/api/register': async () => ({ draft_id: 'd1' }),
      '/api/send/d1': async () => ({}),
      '/api/rules': async () => { if (answer instanceof Error) throw answer; return answer; },
    });

    await page.click();
    assert.equal(page.result.textContent, said);
    assert.equal(page.result.classList.contains('bad'), answer instanceof Error);
    assert.equal(page.remembered.children.length, listed);
    assert.equal(page.title.hidden, listed === 0, 'the heading shows once a rule is listed');
    assert.equal(page.area.value, '', 'the sentence leaves the box once it is posted');

    await page.click();
    assert.equal(page.result.textContent, 'Write the sentence to send first.');
    assert.equal(page.calls.length, 3);
  });
}
