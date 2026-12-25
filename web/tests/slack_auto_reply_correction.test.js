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
  const status = makeElement({ id: 'status', hidden: true });
  const remembered = makeElement({ id: 'remembered' });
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
      getElementById: (id) => ({ status, remembered })[id],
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
  const posts = (url) => calls.filter((call) => call.url === url).length;
  return { area, button, result, remembered, row, click, calls, posts };
}

test('a second click while the correction is in flight posts the sentence once', async () => {
  let openGate;
  const gate = new Promise((resolve) => { openGate = resolve; });
  const page = loadPage('Say when a follow-up fix is still open.', {
    '/api/register': () => gate.then(() => ({ draft_id: 'd1' })),
    '/api/send/d1': async () => ({}),
    '/api/rules': async () => ({ outcome: 'none' }),
  });

  const first = page.click();
  assert.equal(page.button.disabled, true, 'the button is disabled while the post is in flight');
  const second = page.click();
  openGate();
  await Promise.all([first, second]);

  assert.equal(page.posts('/api/register'), 1);
  assert.equal(page.posts('/api/send/d1'), 1);
  const send = page.calls.find((call) => call.url === '/api/send/d1');
  assert.equal(send.options.headers['Content-Type'], 'application/json', 'the send route refuses any other type');
  assert.deepEqual(JSON.parse(page.calls[0].options.body), {
    session_id: 'session-1',
    platform: 'slack',
    target: { channel: 'D1', thread: '1000.0' },
    body: 'Say when a follow-up fix is still open.',
  });
  assert.equal(page.area.value, '', 'the sentence leaves the box once it is posted');
  assert.equal(page.button.disabled, false);
});

test('a retry after a failed rule call posts the sentence no second time', async () => {
  const page = loadPage('Say when a follow-up fix is still open.', {
    '/api/register': async () => ({ draft_id: 'd1' }),
    '/api/send/d1': async () => ({}),
    '/api/rules': async () => { throw new Error('the rule call timed out'); },
  });

  await page.click();
  assert.equal(page.result.textContent, 'the rule call timed out');
  assert.equal(page.result.classList.contains('bad'), true);
  assert.equal(page.button.disabled, false, 'the button is enabled again for a retry');

  await page.click();
  assert.equal(page.result.textContent, 'Write the sentence to send first.');
  assert.equal(page.posts('/api/register'), 1);
  assert.equal(page.posts('/api/send/d1'), 1);
});

test('a rule the checks refuse leaves the sentence posted once and says it is not remembered', async () => {
  const page = loadPage('Colleague A, job 4821 stopped.', {
    '/api/register': async () => ({ draft_id: 'd1' }),
    '/api/send/d1': async () => ({}),
    '/api/rules': async () => ({ outcome: 'rejected', reason: 'the rule names a Slack user' }),
  });

  await page.click();
  assert.equal(page.posts('/api/register'), 1);
  assert.equal(page.posts('/api/send/d1'), 1);
  assert.equal(page.result.textContent, 'Posted. Not remembered: the rule names a Slack user');
  assert.equal(page.result.classList.contains('bad'), false);
  assert.equal(page.area.value, '', 'the sentence leaves the box once it is posted');
});

test('a rule the file already holds is named as already remembered and is not listed a second time', async () => {
  const rule = 'Say when a follow-up fix is still open.';
  const page = loadPage('Say when a follow-up fix is still open.', {
    '/api/register': async () => ({ draft_id: 'd1' }),
    '/api/send/d1': async () => ({}),
    '/api/rules': async () => ({ outcome: 'already_there', rule }),
  });

  await page.click();
  assert.equal(page.posts('/api/send/d1'), 1);
  assert.match(page.result.textContent, /Say when a follow-up fix is still open\./);
  assert.equal(page.result.classList.contains('bad'), false);
  assert.equal(page.remembered.children.length, 0, 'the rule is not listed a second time');
});
