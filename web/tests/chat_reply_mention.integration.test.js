const assert = require('node:assert/strict');
const test = require('node:test');

const {loadChatRendering} = require('./chat_rendering_context_stub');
const {loadRenderer} = require('./marked_renderer_harness');

// Posted replies and received messages name the people their mentions point at, from the inbound messages the page holds.
// The fixture ids and names are invented.

// The real parser and renderer: mentions reach the page as marked's own escaped text.
async function load() {
  const marked = await loadRenderer();
  const context = loadChatRendering();
  context.renderProseMarkdown = (text) => marked.parse(text);
  return context;
}

function inbound(platform, id, name) {
  return {role: 'agent_message', id: 'in-' + id, content: 'hi', timestamp: null, from_session_name: name,
    [platform]: {sender_user_id: id}};
}

function reply(context, platform, content) {
  return {html: context.renderMessage({role: 'thread_reply', id: 'r1', platform, content, timestamp: null}, 's1')};
}

const shown = (html) => html.slice(html.indexOf('">', html.indexOf('class="prose-msg"')) + 2);

test('a posted reply shows @name for a known mention and @someone for an unknown one', async () => {
  const context = await load();
  context.renderMessage(inbound('slack', 'U0EXAMPLE01', 'Dana Example'), 's1');
  const {html} = reply(context, 'slack', '<@U0EXAMPLE01> and <@U0EXAMPLE01>, ask <@U0EXAMPLE09>.');
  assert.ok(shown(html).includes('@Dana Example and @Dana Example, ask @someone.'), html);
  assert.ok(html.includes('data-raw="&lt;@U0EXAMPLE01&gt;'), 'the copied source keeps the mention');
});

test('both Discord mention forms read as the name, and code keeps the mention as written', async () => {
  const context = await load();
  context.renderMessage(inbound('discord', '100200300', 'Robin Example'), 's1');
  const {html} = reply(context, 'discord', '<@100200300> <@!100200300> `<@100200300>`\n\n```\n<@!100200300>\n```');
  const body = shown(html);
  assert.ok(body.includes('@Robin Example @Robin Example <code'), body);
  assert.ok(body.includes('&lt;@100200300&gt;</code>'), body);
  // The fenced block: the harness highlighter does not escape, so only the id's survival is asserted.
  assert.equal(body.split('@Robin Example').length - 1, 2, body);
  assert.ok(body.includes('@!100200300'), body);
});

test('a name that holds markup shows as text', async () => {
  const context = await load();
  context.renderMessage(inbound('slack', 'U0EXAMPLE02', '<img src=x onerror=alert(1)>'), 's1');
  const body = shown(reply(context, 'slack', '<@U0EXAMPLE02> done').html);
  assert.ok(!body.includes('<img'), body);
  assert.ok(body.includes('@&lt;img'), body);
});

test('a received message card names its mentions, and its code keeps them', async () => {
  const context = await load();
  const message = inbound('slack', 'U0EXAMPLE01', 'Dana Example');
  message.content = '<@U0EXAMPLE01> ask <@U0EXAMPLE09>: `<@U0EXAMPLE01>`\n```\n<@U0EXAMPLE09>\n```';
  const html = context.renderMessage(message, 's1');
  assert.ok(html.includes('@Dana Example ask @someone: `&lt;@U0EXAMPLE01&gt;`'), html);
  assert.ok(html.includes('```\n&lt;@U0EXAMPLE09&gt;\n```'), html);
});
