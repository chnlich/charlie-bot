const assert = require('node:assert/strict');
const test = require('node:test');

const {loadChatRendering} = require('./chat_rendering_context_stub');

// ---------------------------------------------------------------------------
// The message roles the web reply channel adds to the chat: a web_reply is the
// agent's message to the user (an agent-side bubble holding its markdown). A
// web_reply_notice is a one-line centered notice of plain text. A
// web_reply_check is the audit marker of one reply's text and draws nothing.
// The error row a failed turn writes (a system message whose text starts with
// "Error: ") follows. A handler result row carries its kind, and the row draws the
// check or the cross from that kind.
// ---------------------------------------------------------------------------

test('a web reply renders as an agent-side bubble around its markdown body', () => {
  const context = loadChatRendering();
  const html = context.renderMessage(
      {role: 'web_reply', id: 'r1', content: '**done**, see the page', timestamp: null}, 'sess-1');
  assert.ok(html.includes('data-message-role="web_reply"'));
  assert.ok(html.includes('rounded-bl-md'), 'the agent side of the chat');
  assert.ok(html.includes('class="prose-msg" data-raw="**done**, see the page"'), 'the markdown body');
});

test('a web reply in a thread session names its private destination beside the Web badge', () => {
  const context = loadChatRendering();
  context.getDisplayedSessionPlatform = () => 'slack';
  const html = context.renderMessage(
      {role: 'web_reply', id: 'r2', content: 'Private update.', timestamp: null}, 'sess-1');
  assert.match(html, />Web<\/span>/);
  assert.match(html, /Web reply · private, not posted to Slack/);
});

test('a web reply notice renders centered, with its text escaped as plain text', () => {
  const context = loadChatRendering();
  const html = context.renderMessage(
      {role: 'web_reply_notice', id: 'n1', content: '<b>no reply</b>', timestamp: null}, 'sess-1');
  assert.ok(html.includes('data-message-role="web_reply_notice"'));
  assert.ok(html.includes('justify-center'));
  assert.ok(!html.includes('<b>'), 'the notice text is not markup');
  assert.ok(html.includes('&lt;b&gt;no reply&lt;/b&gt;'));
});

// A notice's text can run to thousands of characters, and the pill must hold all of it. The pill takes the rounded
// rectangle a system line takes, so the notice and the system line share one shape.
test('a long web reply notice draws the rounded rectangle a system line draws', () => {
  const context = loadChatRendering();
  const longText = 'Session status check. ' + 'A list line of the open items. '.repeat(150);
  const pillClass = (html) => html.match(/<div class="(bg-slate-700\/50[^"]*)"/)[1];
  const notice = context.renderMessage(
      {role: 'web_reply_notice', id: 'n2', content: longText, timestamp: null}, 'sess-1');
  const system = context.renderMessage(
      {role: 'system', id: 's2', content: longText, timestamp: null}, 'sess-1');
  assert.equal(pillClass(notice), pillClass(system), 'a long notice takes the system line\'s pill class');
});

test('a web reply check draws nothing and does not reach the unknown-role error', () => {
  const context = loadChatRendering();
  const html = context.renderMessage(
      {role: 'web_reply_check', id: 'c1', content: 'web reply check', timestamp: null}, 'sess-1');
  assert.equal(html, '');
});

test('a reply cold-read check draws nothing, under its own role and the legacy role', () => {
  const context = loadChatRendering();
  for (const message of [
    {role: 'cold_read_check', name: 'reply', id: 'c1', content: 'web reply check', timestamp: null},
    {role: 'web_reply_check', id: 'c2', content: 'web reply check', timestamp: null},
  ]) {
    assert.equal(context.renderMessage(message, 'sess-1'), '', message.role);
  }
});

test('an item cold-read check renders as the centered pill, under its own role and the legacy role', () => {
  const context = loadChatRendering();
  for (const message of [
    {role: 'cold_read_check', name: 'ask', id: 'c1', content: 'Cold read of a Waiting on you item', timestamp: null},
    {role: 'cold_read_check', name: 'settle', id: 'c2', content: 'Cold read of the kept Waiting on you items', timestamp: null},
    {role: 'web_ask_check', id: 'c3', content: 'Cold read of a Waiting on you item', timestamp: null},
  ]) {
    const html = context.renderMessage(message, 'sess-1');
    assert.ok(html.includes('data-message-role="' + message.role + '"'), message.role);
    assert.ok(html.includes('justify-center'), message.role);
    const radiusClass = message.role === 'web_ask_check' ? 'rounded-2xl' : 'rounded-full';
    assert.ok(html.includes(radiusClass), message.role);
    if (message.role === 'web_ask_check') {
      assert.ok(html.includes('whitespace-normal break-words'), message.role);
      assert.ok(!html.includes('truncate'), message.role);
    }
    assert.ok(html.includes(context.escapeHtml(message.content)), message.role);
  }
});

test('the For you view lists the cold-read checks under no role', () => {
  const {FOR_YOU_RULE} = require('./lib/static_sources');
  for (const role of ['cold_read_check', 'web_ask_check', 'web_reply_check']) {
    assert.ok(!FOR_YOU_RULE.roles.includes(role), role);
  }
});

// The usage lines and the reason that a failed charlie-code run writes to its error row.
const ERROR_TEXT = 'Error: Agent error: Usage: charlie-code [OPTIONS]\n'
    + 'Try \'charlie-code --help\' for help.\n\n'
    + 'Error: Invalid value: --image: \'/tmp/example.jpg\' is 5000000 bytes; the limit is 4194304 bytes (4 MiB)';

test('an error row renders left-aligned in the red palette with every line of its text', () => {
  const context = loadChatRendering();
  const timestamp = '2026-04-02T10:07:00.000Z';
  const html = context.renderMessage(
      {role: 'system', id: 'e1', content: ERROR_TEXT, timestamp}, 'sess-1');
  for (const line of ERROR_TEXT.split('\n').filter(Boolean)) {
    assert.ok(html.includes(context.escapeHtml(line)), `the row shows "${line}"`);
  }
  assert.ok(html.includes('whitespace-pre-wrap'), 'the line breaks show');
  assert.ok(html.includes('max-h-48 overflow-y-auto'), 'a long text scrolls inside the row');
  assert.ok(html.includes('justify-start'), 'the row sits on the agent side');
  assert.ok(html.includes(`title="${context.Chat.formatBubbleTime(timestamp)}"`), 'the row keeps its timestamp');
  assert.ok(!html.includes('truncate'), 'nothing cuts the text to one line');
});

test('a system pill wraps its text, so a long quota failover notice stays whole', () => {
  const context = loadChatRendering();
  const short = context.renderMessage(
      {role: 'system', id: 's1', content: 'Backend switched: one to two', timestamp: null}, 'sess-1');
  assert.ok(short.includes('justify-center'));
  const notice = 'Subscription quota reset: switched from CC · Member A (member-a) to Pool A → CC · Member B '
      + '(member-b); CC · Member A recovers at 2030-01-02T03:04+00:00';
  const long = context.renderMessage(
      {role: 'system', id: 's2', content: notice, timestamp: null}, 'sess-1');
  assert.ok(long.includes(context.escapeHtml(notice)), 'the whole notice is in the pill');
  for (const html of [short, long]) {
    assert.ok(html.includes('whitespace-normal break-words'), 'the pill wraps its text');
    assert.ok(!html.includes('truncate'), 'nothing cuts the pill text to one line');
  }
});

test('a model fallback notice renders as the centered system pill with its stored text', () => {
  const context = loadChatRendering();
  // A notice stored before the reason and subagent fields existed carries only its role and text, and still renders.
  const html = context.renderMessage(
      {role: 'model_fallback_notice', id: 'm1',
        content: 'Answered by claude-opus-4-8 instead of claude-opus-5-6 until this turn ends. '
          + 'Reason: safeguard refusal (cyber).',
        timestamp: null}, 'sess-1');
  assert.ok(html.includes('data-message-role="model_fallback_notice"'));
  assert.ok(html.includes('justify-center'), 'the notice sits in the centered pill');
  assert.ok(html.includes('whitespace-normal break-words'), 'the pill wraps its text');
  assert.ok(!html.includes('truncate'), 'nothing cuts the notice text to one line');
});

test('a handler_ok row draws the check ahead of its task and message', () => {
  const context = loadChatRendering();
  const html = context.renderMessage(
      {role: 'system', kind: 'handler_ok', id: 'h1', content: 'lint: clean', timestamp: null}, 'sess-1');
  assert.ok(html.includes(context.cbIcon('done', 12) + ' lint: clean'), 'the check leads the text');
  assert.ok(html.includes('justify-center'), 'the row stays a centered pill');
  // A row stored before the kind field has no mark: its text keeps the check it was stored with.
  const legacy = context.renderMessage(
      {role: 'system', id: 'h0', content: '\u2713 lint: clean', timestamp: null}, 'sess-1');
  assert.ok(legacy.includes('\u2713 lint: clean'), 'the stored text shows as it was');
  assert.ok(!legacy.includes('class="cb-icon'), 'a row without a kind draws no icon');
});

test('a handler_error row draws the cross ahead of its task and message', () => {
  const context = loadChatRendering();
  const html = context.renderMessage(
      {role: 'system', kind: 'handler_error', id: 'h2', content: 'test: 2 failed', timestamp: null}, 'sess-1');
  assert.ok(html.includes(context.cbIcon('failed', 12) + ' test: 2 failed'), 'the cross leads the text');
  assert.ok(html.includes('justify-center'), 'the row stays a centered pill');
});
