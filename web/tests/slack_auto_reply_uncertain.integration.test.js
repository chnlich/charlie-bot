// ---------------------------------------------------------------------------
// The Slack auto-reply list page in a headless Chrome, for sends whose result
// is unknown. A synthetic server serves one draft row of the page template and
// answers the send routes; nothing is sent to Slack.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');

const {launchChrome, stopChrome} = require('./lib/browser_driver');
const {pointerClick} = require('./lib/hit_test');
const {until} = require('./session_page_fixture');

const template = fs.readFileSync(
    path.join(__dirname, '../features/slack_auto_reply/templates/slack_auto_reply.html'), 'utf8');
const between = (from, to) => {
  const start = template.indexOf(from);
  const end = template.indexOf(to, start);
  assert.ok(start >= 0 && end >= 0, `the template holds ${from} and ${to}`);
  return template.slice(start + from.length, end);
};

const SENTENCE = 'It is in main, but wait for the fix that lands today.';
const LINK = 'https://slack.com/archives/C1/p1';

// The row macro rendered for one draft row that offers Send. A condition or value that the macro gains and this table
// lacks fails the render.
function draftRow() {
  const conditions = {
    'item.send and item.may_be_out': false, 'item.tag': true, 'item.send': true, 'item.handled': false,
    'item.draft': true, 'item.sources': false, "group == 'needs'": false, 'not item.handled': true,
  };
  const values = {
    'item.channel': 'C1', 'item.ts': '1.0', "item.target_thread or ''": '', 'item.asker': 'Colleague C',
    'item.place': 'private channel', 'item.time': 'Dec 25, 01:15', 'item.tag.class': 'amb',
    'item.tag.label': 'Waiting for your click', 'item.text': 'Why did the job stop?',
    'item.draft.body': '[AI auto reply] A node ran out of memory.', 'item.draft.send_path': '/send',
    'item.slack_link': LINK,
  };
  const shown = [true];
  let html = '';
  const macro = between('{% macro row(item, group) %}', '{% endmacro %}');
  for (const token of macro.split(/({%[\s\S]*?%}|{{[\s\S]*?}})/)) {
    if (token.startsWith('{%')) {
      const words = token.slice(2, -2).trim();
      if (words === 'endif' || words === 'endfor') shown.pop();
      else if (words.startsWith('if ')) {
        const condition = words.slice(3);
        // A branch inside a hidden block is never evaluated; `item.sources` hides the only loop.
        if (shown.every(Boolean)) assert.ok(condition in conditions, `unknown condition ${condition}`);
        shown.push(Boolean(conditions[condition]));
      } else if (words.startsWith('for ')) shown.push(true);
      else if (words === 'else') shown.push(!shown.pop());
      else assert.fail(`unknown tag ${words}`);
    } else if (shown.every(Boolean)) {
      if (!token.startsWith('{{')) html += token;
      else {
        const name = token.slice(2, -2).trim();
        assert.ok(name in values, `unknown value ${name}`);
        html += values[name];
      }
    }
  }
  return html;
}

// `replies` answers the send calls in turn, and the last one repeats: a status with its body, or `null` for a call that
// gets no answer. The browser can resend a request whose connection closed without an answer.
async function withPage(replies, check) {
  const posts = [];
  const page = `<!DOCTYPE html><meta charset="utf-8"><style>${between('{% include \'partials/standalone_base_styles.html\' %}', '</style>')}</style>
<body data-session="s" data-register-path="/register" data-seen-path="/seen" data-rules-path="/rules"
  data-remove-path="/remove" data-send-template="/send/{draft_id}">
${draftRow()}<div id="remembered"></div>
<script>${between('<script>', '</script>')}</script>`;
  const server = http.createServer((req, res) => {
    const answer = (status, type, body) => res.writeHead(status, {'Content-Type': type}).end(body);
    if (req.method === 'GET') return answer(200, 'text/html; charset=utf-8', page);
    posts.push(req.url);
    if (req.url === '/register') return answer(200, 'application/json', '{"draft_id":"d2"}');
    const reply = replies.length > 1 ? replies.shift() : replies[0];
    if (reply === null) return req.socket.destroy();
    return answer(reply.status, 'application/json', JSON.stringify(reply.body));
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'slack-list-'));
  const chrome = await launchChrome(profile, '1200,900');
  try {
    const {Page} = await import('../../dev/poor-network/chrome.mjs');
    const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const tab = new Page(chrome.cdp, sessionId, targetId);
    await tab.send('Page.enable');
    await tab.send('Runtime.enable');
    await tab.send('Page.navigate', {url: `http://127.0.0.1:${server.address().port}/`});
    // The script that binds the clicks stands after the row, so the row alone is not ready to take a click.
    await until(() => tab.evaluate("document.readyState === 'complete' && Boolean(document.querySelector('.row'))"),
        'the loaded page');
    await check(tab, posts);
  } finally {
    await stopChrome(chrome);
    server.closeAllConnections();
    server.close();
    fs.rmSync(profile, {recursive: true, force: true});
  }
}

// The text of each visible match.
const visible = (tab, selector) => tab.evaluate(`[...document.querySelectorAll(${JSON.stringify(selector)})]
    .filter((node) => node.checkVisibility()).map((node) => node.textContent.trim().replace(/\\s+/g, ' '))`);
const actions = (tab) => visible(tab, '.row > .act > *');
const SEND = '[data-action="send"]';
const unknown = {status: 502, body: {detail: 'timed out', outcome: 'unknown'}};
const refused = {status: 502, body: {detail: 'not_in_channel', outcome: 'rejected'}};

for (const [name, reply] of [['an unknown outcome', unknown], ['no answer from the server', null],
  ['a server error without an outcome', {status: 500, body: {detail: 'the record failed'}}]]) {
  test(`a send that ends with ${name} shows that the message may be out`, async () => {
    await withPage([reply], async (tab) => {
      await pointerClick(tab, SEND);
      await until(async () => (await actions(tab)).includes('Send again'), 'the uncertain state');
      assert.deepEqual(await actions(tab), ['Open in Slack', 'Send again', 'Correct', 'Done']);
      assert.deepEqual(await visible(tab, '.row > .st'), ['May have been sent']);
      assert.deepEqual(await visible(tab, '.row > .unknown'),
          ['Slack did not answer. Check the conversation before you send again.']);
      assert.deepEqual(await visible(tab, '.row > .failed'), [], 'the error detail is not shown');
    });
  });
}

test('a refused send keeps the plain Send and shows the error', async () => {
  await withPage([refused], async (tab) => {
    await pointerClick(tab, SEND);
    await until(async () => (await visible(tab, '.row > .failed')).length > 0, 'the error in its row');
    assert.deepEqual(await visible(tab, '.row > .failed'), ['not_in_channel']);
    assert.deepEqual(await actions(tab), ['Send', 'Correct', 'Done']);
    assert.deepEqual(await visible(tab, '.row > .st'), ['Waiting for your click']);
  });
});

async function sendCorrection(tab) {
  await pointerClick(tab, '[data-action="toggle-correct"]');
  await tab.evaluate(`document.querySelector('textarea').value = ${JSON.stringify(SENTENCE)}`);
  await pointerClick(tab, '[data-action="correct"]');
}

test('a correction that ends unknown keeps its text, and a later refusal keeps the warning', async () => {
  await withPage([unknown, refused], async (tab, posts) => {
    await sendCorrection(tab);
    await until(async () => (await visible(tab, '.correct-unknown')).length > 0, 'the warning');
    assert.deepEqual(await visible(tab, '.correct-unknown a'), ['Open in Slack']);
    assert.deepEqual(await visible(tab, '[data-action="correct"]'), ['Send again']);
    assert.equal(await tab.evaluate("document.querySelector('textarea').value"), SENTENCE);
    assert.equal(posts.includes('/rules'), false);

    await pointerClick(tab, '[data-action="correct"]');
    await until(async () => (await visible(tab, '.result.bad')).length > 0, 'the error');
    assert.equal((await visible(tab, '.correct-unknown')).length, 1);
    assert.deepEqual(await visible(tab, '[data-action="correct"]'), ['Send again']);
  });
});

test('a refused correction shows its error alone', async () => {
  await withPage([refused], async (tab) => {
    await sendCorrection(tab);
    await until(async () => (await visible(tab, '.result.bad')).length > 0, 'the error');
    assert.deepEqual(await visible(tab, '.result.bad'), ['not_in_channel']);
    assert.deepEqual(await visible(tab, '.correct-unknown'), []);
    assert.deepEqual(await visible(tab, '[data-action="correct"]'), ['Send correction']);
  });
});
