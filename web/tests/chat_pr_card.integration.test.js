// A pull request message's card (chat/pr-card.js) on the real page in a headless Chrome (chat_page.fixture.js): what
// the closed card says for each kind of news, what Details holds, and that nothing in the outside body takes effect.
// Each message text is in the form rust/crates/features/github/src/listen/news.rs stores.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {answerChatRequest, createChatStore, openChatPage} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {pointerClick} = require('./lib/hit_test');
const {until} = require('./session_page_fixture');

const PULL = 'https://github.com/example/widgets/pull/7';
const HEADER = `example/widgets#7 feat: alert on failures\n${PULL}`;
const DISCUSSION = `${PULL}#discussion_r1`;

const BOT_BODY = [
  '<!-- synthetic-bot-meta',
  '{"id": "f-1", "severity": "hidden-json"}',
  '-->',
  '### Review finding',
  '🟡 **Medium Severity**',
  '',
  '**A scrape gap can notify after one minute.**',
  '',
  'When every series stops, the window empties. With `no_data_state`, a gap notifies.',
  '',
  '**Suggested action:** Replay a short gap through the rule.',
  '',
  '<details>',
  '<summary><b>Additional locations</b></summary>',
  '',
  '- <a href="https://example.com/one">first location</a>',
  '- <a href="https://example.com/two"><picture><source srcset="https://example.com/d.png">'
    + '<img alt="second location" src="https://example.com/l.png"></picture></a>',
  '',
  '</details>',
  '<!-- trailing marker -->',
].join('\n');

const HOSTILE_BODY = [
  'This line names the problem. The rest follows.',
  '',
  '<script>window.pwned = 1</script>',
  '<img src="/pwned.png" onerror="window.pwned = 2">',
  '![picture](/pwned.png)',
  '<div style="position:fixed" onclick="window.pwned = 3">styled</div>',
  '[run](javascript:window.pwned=4)',
  '<form action="/pwned"><input name="q"><button>go</button></form>',
  '- [ ] task',
  '',
  '```markdown',
  '![inside](/pwned.png)',
  '```',
  '',
  'Quoted `<!-- in code -->` stays. <!-- gone -->',
].join('\n');

const finding = (body, place = 'src/alert.tf:400', url = DISCUSSION) =>
  `**Review finding** on \`${place}\`: ${body}\n${url}`;

const NEWS = {
  finding: `${HEADER}\n${finding(BOT_BODY)}`,
  review: `${HEADER}\n**Review** (changes requested): ${BOT_BODY}\n${PULL}#pullrequestreview-2`,
  comment: `${HEADER}\n**Comment**: ${BOT_BODY}\n${PULL}#issuecomment-3`,
  two: `${HEADER}\n${finding('**First problem.**\n\nHigh severity\n\nMore on it.')}\n`
    + finding('![P1 Badge](https://example.com/p1.svg)\n**Second problem.**', 'src/b.tf:2', `${PULL}#discussion_r4`),
  check: `${HEADER}\n**Check failed**: unit-tests\nhttps://example.com/run/1`,
  merged: `${HEADER}\n**Merged** by colleague`,
  closed: `${HEADER}\n**Closed** without merging by colleague`,
  conflict: `${HEADER}\n**Merge conflict**: the branch conflicts with its base \`main\``,
  cut: `${HEADER}\n${finding('**Cut finding.**\n\nVisible text.\n~~~html\n<!-- hidden-json -->\n~~~\n<!-- open comment {"a": 1\n[cut; the link has the rest]')}`,
  hostile: `${HEADER}\n${finding(HOSTILE_BODY)}`,
  quoted: `${HEADER}\n${finding('**The filter misses `<!--` markers.**\n\n~~~js\nconst open = "<!--";\n~~~\n\nEscape them.')}`,
  nested: `${HEADER}\n${finding(['Nested blocks.', '', '> ~~~markdown', '> ![q](/pwned-quote.png)', '> ~~~', '',
    '- item', '  - inner', '', '    ~~~md', '    ![l](/pwned-list.png)', '    ~~~'].join('\n'))}`,
  plain: `${HEADER}\n**Comment**: please rename this. It reads wrong\n${PULL}#issuecomment-9`,
};

const message = (id, content, index) => ({
  role: 'agent_message', id, content, timestamp: null, event_index: index, from_session_name: 'review-bot',
  github: {place: 'example.widgets.7', sender_role: 'bot'},
});

let server = null;
let chrome = null;
let profileDir = null;
const requested = [];
const stores = new Map();

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-card-'));
  chrome = await launchChrome(profileDir, '1280,900');
  server = http.createServer((req, res) => {
    requested.push(req.url);
    for (const store of stores.values()) {
      if (answerChatRequest(req, res, store)) return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
});

after(async () => {
  await stopChrome(chrome);
  server.closeAllConnections();
  await new Promise((resolve) => server.close(resolve));
  fs.rmSync(profileDir, {recursive: true, force: true});
});

// Opens a session that holds one message of `kind`, in For you (a manager's session) or Everything.
async function openCard(kind, profile = 'manager') {
  const store = createChatStore(`pr-card-${kind}-${profile}`);
  store.profile = profile;
  const msg = message('m1', NEWS[kind], 0);
  if (['slack', 'discord', 'feishu'].includes(kind)) {
    msg[kind] = msg.github;
    delete msg.github;
    msg.content = '<!-- hidden-json -->deploy failed\nrolling back `<!--` now';
  }
  store.messages.push(msg);
  stores.set(store.sessionId, store);
  const {page} = await openChatPage(chrome.cdp, `http://127.0.0.1:${server.address().port}`, store.sessionId);
  await until(() => page.evaluate('document.querySelector(\'#messages [data-message-id="m1"]\') !== null'),
    'the message to paint');
  return page;
}

const CARD = '#messages [data-message-id="m1"]';
// What the reader sees: a closed Details draws nothing below its summary.
const seen = (page) => page.evaluate(`document.querySelector('${CARD}').innerText`);
const openAll = (page) => page.evaluate(`document.querySelectorAll('${CARD} details').forEach((d) => d.open = true)`);
const count = (page, selector) => page.evaluate(`document.querySelectorAll('${CARD} :is(${selector})').length`);

function assertNoMarks(text) {
  assert.doesNotMatch(text, /<!--|-->|hidden-json|trailing marker|<\/?(details|summary|a|img|picture)\b|\*\*|###/, text);
}

for (const [kind, label] of [['finding', 'Review finding'], ['review', 'Review: changes requested'],
  ['comment', 'Comment']]) {
  test(`a ${kind} shows its severity and problem line, and folds the rest`, async () => {
    const page = await openCard(kind);
    const closed = await seen(page);
    if (kind === 'finding') await saveProofScreenshot(page);
    assert.ok(closed.includes(label), closed);
    assert.match(closed, /Medium severity/);
    assert.match(closed, /A scrape gap can notify after one minute\./);
    assert.doesNotMatch(closed, /When every series stops|Suggested action/);
    assertNoMarks(closed);
    assert.equal(await page.evaluate(`document.querySelector('${CARD} .pr-title a').getAttribute('href')`), PULL);

    await pointerClick(page, `${CARD} summary`);
    const opened = await seen(page);
    assert.match(opened, /When every series stops/);
    assert.match(opened, /Suggested action:/);
    assert.match(opened, /Additional locations\s+first location\s+second location/);
    assertNoMarks(opened);
    assert.equal(opened.split('A scrape gap can notify').length, 2, 'the problem line is not repeated');
    assert.equal(await count(page, 'img'), 0);
    assert.equal(await count(page, 'a[href^="https://example.com/"]:not([target="_blank"])'), 0);
    assert.equal(await count(page, 'a[href="https://example.com/two"]'), 1);
  });
}

test('a card with several findings shows each with its severity and its own fold', async () => {
  const page = await openCard('two');
  const closed = await seen(page);
  assert.match(closed, /2 review findings/);
  assert.match(closed, /High severity\s+First problem\./);
  assert.match(closed, /P1\s+Second problem\./);
  assert.equal(await count(page, 'details'), 2);
  await pointerClick(page, `${CARD} summary`);
  assert.match(await seen(page), /src\/alert\.tf:400\s+More on it\./);
  assert.equal(await count(page, 'details[open]'), 1);
});

for (const [kind, expected] of [['check', /Check failed[\s\S]*unit-tests/], ['merged', /Merged/],
  ['closed', /Closed without merging/], ['conflict', /Merge conflict[\s\S]*conflicts with its base `?main/]]) {
  test(`${kind} news has no fold`, async () => {
    const page = await openCard(kind);
    const text = await seen(page);
    assert.match(text, expected);
    assertNoMarks(text);
    assert.equal(await count(page, 'details'), 0);
    if (kind === 'check') assert.equal(await count(page, '.pr-headline a[href="https://example.com/run/1"]'), 1);
  });
}

test('a comment that the length cut left open shows nowhere', async () => {
  const page = await openCard('cut');
  await openAll(page);
  const text = await seen(page);
  assert.match(text, /Cut finding\.[\s\S]*Visible text\.[\s\S]*\[cut; the link has the rest\]/);
  assert.doesNotMatch(text, /open comment|hidden-json|<!--/);
});

test('nothing in a hostile body takes effect', async () => {
  const page = await openCard('hostile');
  await openAll(page);
  const text = await seen(page);
  assert.match(text, /This line names the problem\./);
  assert.doesNotMatch(text, /<!--|in code|-->/);
  assert.doesNotMatch(text, /gone/);
  assert.equal(await count(page, 'img, script, form, input, [onclick*="pwned"], [onerror], [style*="fixed"]'), 0);
  assert.equal(await count(page, 'a[href^="javascript"]'), 0);
  assert.equal(await count(page, '.code-header button[onclick*="renderMarkdown"]'), 0);
  assert.equal(await page.evaluate('window.pwned'), undefined);
  assert.deepEqual(requested.filter((url) => url.includes('pwned') && !url.includes('session=')), []);
});

test('a markdown block in a quote or a list has no Render button', async () => {
  const page = await openCard('nested');
  await openAll(page);
  await saveProofScreenshot(page);
  assert.equal(await count(page, 'blockquote .code-block, li .code-block'), 2);
  assert.equal(await count(page, '.code-header button[onclick*="renderMarkdown"]'), 0);
  assert.equal(await count(page, 'img'), 0);
  assert.deepEqual(requested.filter((url) => url.includes('pwned-')), []);
});

test('a body with no Markdown names its first sentence', async () => {
  const page = await openCard('plain');
  assert.match(await seen(page), /please rename this\.\s+Details/);
});

test('Everything draws the same card, the keyboard opens Details, and it stays open over an update', async () => {
  const page = await openCard('finding', null);
  assert.match(await seen(page), /A scrape gap can notify after one minute\./);
  await page.evaluate(`document.querySelector('${CARD} summary').focus()`);
  for (const type of ['keyDown', 'keyUp']) {
    await page.send('Input.dispatchKeyEvent', {type, key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13,
      text: type === 'keyDown' ? '\r' : undefined});
  }
  await until(() => count(page, 'details[open]'), 'Details to open from the keyboard');

  await page.evaluate(`(() => {
    const engine = Chat.activeTurnEngineFor(document.getElementById('messages'));
    window.before = document.querySelector('${CARD}');
    engine.replaceMessage(${JSON.stringify(message('m1', NEWS.finding, 0))});
  })()`);
  await until(() => page.evaluate(`document.querySelector('${CARD}') !== window.before`), 'the message to repaint');
  assert.equal(await count(page, 'details[open]'), 1);
});

test('a quoted comment opener hides nothing after it', async () => {
  const page = await openCard('quoted');
  await openAll(page);
  assert.match(await seen(page), /The filter misses <!-- markers\.[\s\S]*const open = "<!--";[\s\S]*Escape them\./);
});

for (const platform of ['slack', 'discord', 'feishu']) {
  test(`a ${platform} message keeps its lines and its text, without a complete comment`, async () => {
    const page = await openCard(platform);
    const text = await seen(page);
    assert.match(text, /deploy failed\nrolling back `<!--` now/);
    assert.doesNotMatch(text, /hidden-json/);
  });
}
