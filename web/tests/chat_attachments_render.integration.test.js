const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic, chatModules, runStaticModules} = require('./lib/static_sources');
const { createEscapingElement } = require('./lib/dom_vm');

const { escapeHtml } = require('./lib/sandbox_globals');

const { makeAnchor, makeProseRoot } = require('./chat_prose_stub');

function loadChatScript() {
  const context = {
    SESSION_ID: 'test-session',
    // index.html's host fact; the displayed-session module restates it in the tab title.
    PAGE_HOSTNAME: 'localhost:8000',
    SESSION_NAME: 'Session test-session',
    platform: {isMobile: false, onChange() {}},
    console: {error: () => {}},
    fetch: async () => ({
      ok: true,
      async text() {
        return '<main>Artifact</main>';
      },
    }),
    hljs: {highlight: (value) => ({value: escapeHtml(value)})},
    localStorage: {getItem: () => null, setItem: () => {}},
    marked: {parse: (txt) => txt},
    fixNestedFences: (txt) => txt,
    window: {
      addEventListener() {},
      location: {href: 'https://example.com/sessions/test-session'},
    },
    URL: globalThis.URL,
    Node: {ELEMENT_NODE: 1, TEXT_NODE: 3},
    document: {
      addEventListener() {},
      createElement(tagName) {
        if (tagName === 'template') {
          return {
            content: {firstElementChild: null},
            set innerHTML(value) {
              this.content.firstElementChild = {
                renderedHtml: String(value),
                nodeType: 1,
                dataset: {},
                classList: {contains: (className) => className === 'html-artifact'},
              };
            },
          };
        }
        return createEscapingElement(tagName);
      },
      getElementById() {
        return null;
      },
      querySelector() {
        return null;
      },
    },
  };

  vm.createContext(context);
  runStaticModules(context, chatModules());
  // The page's inline seed: no bootstrap registry, so these renders take the panel's path.
  context.bootstrapPlanRegistry = () => null;
  vm.runInContext(readPackageStatic('features', 'artifacts', 'artifact-link-family.js'), context, {filename: 'artifact-link-family.js'});
  vm.runInContext(readPackageStatic('features', 'artifacts', 'artifact-cards.js'), context, {filename: 'artifact-cards.js'});
  return context;
}

function makeText(value) {
  return {nodeType: 3, nodeValue: value};
}

function makeCodeEl(value) {
  return {
    nodeType: 1,
    tagName: 'CODE',
    childNodes: [makeText(value)],
    textContent: value,
    dataset: {},
    isConnected: true,
    closest(selector) {
      return selector === '.prose-msg' ? this.prose : null;
    },
  };
}

test('normalizeUserMessage strips legacy attachment footers and keeps file names for rendering', () => {
  const context = loadChatScript();

  const normalized = context.Chat.normalizeUserMessage(
    'Check this file\n\n[Attached files]\n- /tmp/report.pdf',
    null
  );

  assert.equal(normalized.content, 'Check this file');
  assert.equal(JSON.stringify(normalized.uploadedFiles), JSON.stringify([
    {filename: 'report.pdf', path: '/tmp/report.pdf'},
  ]));

  const html = context.renderUserMessageBubble('', null, null, normalized.uploadedFiles);
  assert.match(html, /message-attachment/);
  assert.match(html, /report\.pdf/);
});

test('renderUserMessageBubble wraps every text in a fold that starts clamped and undecided', () => {
  const context = loadChatScript();
  const multiline = Array.from({length: 11}, (_, i) => 'line ' + i).join('\n');
  for (const text of ['one line', multiline]) {
    const html = context.renderUserMessageBubble(text, null, null, null);
    // The bubble's class names the box its overflow rule clips. The open fold's control sticks to the
    // message list's floor, and a bubble that became its own scrollport would pin the control instead.
    assert.match(html, /<div class="user-msg-bubble max-w-\[75%\]/);
    assert.doesNotMatch(html, /overflow-hidden/);
    assert.match(html, /<div class="user-msg-fold" data-folded="true" data-overflows="false">/);
    assert.match(html, /<div class="user-msg-clamp whitespace-pre-wrap">/);
    // The fold's one control opens the clamp and folds it again: both labels ride in it, and styles.css picks
    // the one naming the next action from data-folded.
    assert.match(html, /<button type="button" class="user-msg-more" aria-expanded="false"/);
    assert.match(html, /class="user-msg-more-label"/);
    assert.match(html, /class="user-msg-less-label"/);
  }
});

test('a page comment bubble names each page file and keeps its server path as the title', () => {
  const context = loadChatScript();
  const text = '[Artifact comments · /sessions/s1/artifacts/plan_v1.html] (1)\n\n1. ▸ Q1\n   ↳ a <b>\n\n'
    + '[Artifact comments · /absolute_filepath/tmp/report.html] (1)\n\n1. ▸ Q1\n   ↳ b';
  const html = context.renderUserMessageBubble(text, null, null, null);
  assert.match(html, /<span title="\/sessions\/s1\/artifacts\/plan_v1\.html">plan_v1\.html<\/span>\] \(1\)/);
  assert.match(html, /<span title="\/absolute_filepath\/tmp\/report\.html">report\.html<\/span>/);
  assert.match(html, /a &lt;b&gt;/);
});

test('the clamp verdict is kept while the message is open, so its control stays', () => {
  const context = loadChatScript();
  const sizes = {unobserve() {}};
  const clampOf = (fold, scrollHeight, clientHeight) => ({
    isConnected: true,
    parentElement: fold,
    scrollHeight,
    clientHeight,
  });

  const folded = {dataset: {folded: 'true', overflows: 'false'}};
  context.Chat.fitUserMessageClamps([clampOf(folded, 880, 200)], sizes);
  assert.equal(folded.dataset.overflows, 'true');

  // Opening the message unclamps it: the observer re-enters with equal heights, and that must not take the
  // verdict away, because the control that folds the message again depends on it.
  const open = {dataset: {folded: 'false', overflows: 'true'}};
  context.Chat.fitUserMessageClamps([clampOf(open, 880, 880)], sizes);
  assert.equal(open.dataset.overflows, 'true');

  const detached = {dataset: {folded: 'true', overflows: 'true'}};
  let unobserved = false;
  const gone = {isConnected: false, parentElement: detached};
  context.Chat.fitUserMessageClamps([gone], {unobserve() { unobserved = true; }});
  assert.equal(detached.dataset.overflows, 'true');
  assert.equal(unobserved, true);
});

test('a clamp verdict that repeats writes no attribute of its message', () => {
  const context = loadChatScript();
  const writes = [];
  const dataset = new Proxy({folded: 'true', overflows: 'false'}, {
    set(target, key, value) {
      writes.push(key);
      target[key] = value;
      return true;
    },
  });
  const fold = {dataset};
  // The first layout of a short message decides the verdict its markup already holds.
  context.Chat.fitUserMessageClamps([{isConnected: true, parentElement: fold, scrollHeight: 200, clientHeight: 200}],
    {unobserve() {}});
  assert.deepEqual(writes, []);
  assert.equal(fold.dataset.overflows, 'false');
});

test('renderUserMessageBubble shows a registered input mode\'s badge, and none for a typed message', () => {
  const context = loadChatScript();
  context.Chat.registerInputMode('voice', '&#127908; Voice');

  assert.match(context.renderUserMessageBubble('hello', 'voice', null, null), /Voice/);
  assert.doesNotMatch(context.renderUserMessageBubble('hello', null, null, null), /Voice/);
});




test('resolveHtmlArtifactLink accepts raw URL strings and anchor elements', () => {
  const context = loadChatScript();

  const pathHref = '/absolute_filepath/%2Ftmp%2Freport/artifacts/plot.html';
  const fullHref = 'https://example.com/absolute_filepath/%2Ftmp%2Freport/artifacts/plot.html';

  const pathResult = context.Chat.resolveHtmlArtifactLink(pathHref);
  assert.equal(pathResult.absPath, '//tmp/report/artifacts/plot.html');
  assert.equal(pathResult.fetchUrl, '/absolute_filepath/%2Ftmp%2Freport/artifacts/plot.html');

  const fullResult = context.Chat.resolveHtmlArtifactLink(fullHref);
  assert.equal(fullResult.absPath, '//tmp/report/artifacts/plot.html');
  assert.equal(fullResult.fetchUrl, '/absolute_filepath/%2Ftmp%2Freport/artifacts/plot.html');

  const anchor = {
    getAttribute(name) {
      return name === 'href' ? pathHref : null;
    },
  };
  const anchorResult = context.Chat.resolveHtmlArtifactLink(anchor);
  assert.equal(anchorResult.absPath, '//tmp/report/artifacts/plot.html');

  assert.equal(context.Chat.resolveHtmlArtifactLink('/absolute_filepath/report/artifacts/plot.txt'), null);
  assert.equal(context.Chat.resolveHtmlArtifactLink('/other/path/artifacts/plot.html'), null);
  assert.equal(context.Chat.resolveHtmlArtifactLink('not a url'), null);
});

test('embedLinkedHtmlArtifacts stamps artifact prose links and rendered card open URLs with session fragment', async () => {
  const context = loadChatScript();
  context.SESSION_ID = 'view-session';
  const artifactAnchor = makeAnchor('/absolute_filepath/%2Ftmp%2Freport/artifacts/plot.html#old');
  const plainAnchor = makeAnchor('/absolute_filepath/%2Ftmp%2Freport/readme.txt#keep');
  const {root, parent} = makeProseRoot({anchors: [artifactAnchor, plainAnchor]});

  context.Chat.embedLinkedHtmlArtifacts(root);
  assert.equal(
    artifactAnchor.getAttribute('href'),
    '/absolute_filepath/%2Ftmp%2Freport/artifacts/plot.html#cbsession=view-session&section=old'
  );
  assert.equal(plainAnchor.getAttribute('href'), '/absolute_filepath/%2Ftmp%2Freport/readme.txt#keep');

  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(parent.inserted.length, 1);
  assert.match(
    parent.inserted[0].renderedHtml,
    /href="\/absolute_filepath\/\/tmp\/report\/artifacts\/plot\.html#cbsession=view-session"/
  );
});

test('findArtifactLinkInCode extracts artifact URLs from inline code text', () => {
  const context = loadChatScript();
  function code(text) {
    return {textContent: text};
  }

  const pathResult = context.Chat.findArtifactLinkInCode(code('/absolute_filepath/%2Ftmp%2Freport/artifacts/plot.html'));
  assert.equal(pathResult.absPath, '//tmp/report/artifacts/plot.html');

  const fullResult = context.Chat.findArtifactLinkInCode(code('See https://example.com/absolute_filepath/%2Ftmp%2Freport/artifacts/plot.html here'));
  assert.equal(fullResult.absPath, '//tmp/report/artifacts/plot.html');

  assert.equal(context.Chat.findArtifactLinkInCode(code('just some code')), null);
  assert.equal(context.Chat.findArtifactLinkInCode(code('https://example.com/absolute_filepath/report/artifacts/plot.txt')), null);
});

test('embedLinkedHtmlArtifacts embeds a bare artifact path in plain prose text', async () => {
  const context = loadChatScript();
  const barePath = '/absolute_filepath/home/x/.charliebot/sessions/abc/artifacts/report.html';
  const {root, parent} = makeProseRoot({childNodes: [makeText(barePath)]});

  context.Chat.embedLinkedHtmlArtifacts(root);
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(parent.inserted.length, 1);
  assert.match(parent.inserted[0].renderedHtml, /html-artifact/);
  assert.match(
    parent.inserted[0].renderedHtml,
    /artifacts\/report\.html#cbsession=test-session/
  );
});

test('embedLinkedHtmlArtifacts embeds an artifact path inside a <code> span', async () => {
  const context = loadChatScript();
  const path = '/absolute_filepath/home/x/.charliebot/sessions/abc/artifacts/report.html';
  const codeSpan = makeCodeEl(path);
  const {root, parent} = makeProseRoot({childNodes: [codeSpan], codes: [codeSpan]});

  context.Chat.embedLinkedHtmlArtifacts(root);
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(parent.inserted.length, 1);
});

test('embedLinkedHtmlArtifacts does not double-embed a path in both plain text and a <code> span', async () => {
  const context = loadChatScript();
  const path = '/absolute_filepath/home/x/.charliebot/sessions/abc/artifacts/report.html';
  const codeSpan = makeCodeEl(path);
  const {root, parent} = makeProseRoot({
    childNodes: [makeText(path), codeSpan],
    codes: [codeSpan],
  });

  context.Chat.embedLinkedHtmlArtifacts(root);
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(parent.inserted.length, 1);
});

test('embedLinkedHtmlArtifacts ignores plain text that does not match the artifact pattern', async () => {
  const context = loadChatScript();
  const {root, parent} = makeProseRoot({
    childNodes: [makeText(
        'See /absolute_filepath/home/x/readme.txt and arbitrary /absolute_filepath/some/random/path')],
  });

  context.Chat.embedLinkedHtmlArtifacts(root);
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(parent.inserted.length, 0);
});

test('embedLinkedHtmlArtifacts does not double-embed a path in both plain text and an <a> link', async () => {
  const context = loadChatScript();
  const path = '/absolute_filepath/home/x/.charliebot/sessions/abc/artifacts/report.html';
  const anchor = makeAnchor(path);
  const {root, parent} = makeProseRoot({anchors: [anchor], childNodes: [makeText(path)]});

  context.Chat.embedLinkedHtmlArtifacts(root);
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(parent.inserted.length, 1);
});

test('embedLinkedHtmlArtifacts does not embed bare paths in the streaming message', async () => {
  const context = loadChatScript();
  const barePath = '/absolute_filepath/home/x/.charliebot/sessions/abc/artifacts/report.html';
  const {root, parent} = makeProseRoot({id: 'streaming-msg', childNodes: [makeText(barePath)]});

  context.Chat.embedLinkedHtmlArtifacts(root);
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(parent.inserted.length, 0);
});
