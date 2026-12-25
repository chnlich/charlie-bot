const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');

const {answerChatRequest, createChatStore, openChatPage} = require('./chat_page.fixture');
const {loadChatRendering} = require('./chat_rendering_context_stub');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {until} = require('./session_page_fixture');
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

// The reply cards of a partly loaded history, in a headless Chrome on the chat page fixture: the messages that name the
// people are not loaded, so the names come with the page answers.
test('a partly loaded history names the mentions in the first screen and in an older page', async () => {
  const reply = (index, id) => ({role: 'thread_reply', platform: 'slack', content: `<@${id}> the build is ready`,
    id: `m${index}`, event_index: index, timestamp: '2026-12-24T10:00:00Z'});
  const store = createChatStore('reply-mention');
  store.messages = [reply(50, 'U0EXAMPLE01')];
  store.mentionNames = {'slack:U0EXAMPLE01': 'Dana Example'};
  store.returning = {lastSeenSeq: 50, newCount: 0};
  const olderPage = {messages: [reply(10, 'U0EXAMPLE02')], has_more: false, next_before: 0,
    mention_names: {'slack:U0EXAMPLE02': 'Robin Example'}};
  const server = http.createServer((req, res) => {
    if (answerChatRequest(req, res, store)) return;
    const older = req.url.startsWith('/api/sessions/reply-mention/events?');
    res.writeHead(older ? 200 : 404, {'Content-Type': 'application/json'});
    res.end(older ? JSON.stringify(olderPage) : '');
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'reply-mention-chrome-'));
  let chrome = null;
  try {
    chrome = await launchChrome(profileDir, '1280,900');
    const {page} = await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, 'reply-mention');
    const shownList = () => page.evaluate('document.getElementById("messages").innerText');
    await until(async () => (await shownList()).split('the build is ready').length === 3, 'both reply cards');
    await saveProofScreenshot(page);
    const list = await shownList();
    assert.ok(list.includes('@Dana Example the build is ready'), list);
    assert.ok(list.includes('@Robin Example the build is ready'), list);
  } finally {
    if (chrome) stopChrome(chrome);
    fs.rmSync(profileDir, {recursive: true, force: true});
    server.closeAllConnections();
    server.close();
  }
});
