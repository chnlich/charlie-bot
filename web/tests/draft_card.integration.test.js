// ---------------------------------------------------------------------------
// The draft card in a headless Chrome: on an artifact page served with the
// card page's policy (read out of the Rust source that sends it), and as the
// chat message. A synthetic server answers the draft routes; nothing is sent
// to a platform.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');

const {iconTableScript, ARTIFACT_COMMENTS_PARTS} = require('./lib/static_sources');
const {launchChrome, stopChrome} = require('./lib/browser_driver');
const {pointerClick} = require('./lib/hit_test');
const {until} = require('./session_page_fixture');

const WEB_DIR = path.join(__dirname, '..');
const RUST_DIR = path.join(WEB_DIR, '..', 'rust', 'crates', 'features', 'artifacts', 'src');
const BODY = '<@U1> could you look at <#C2>? ' + 'The message goes on for a while. '.repeat(8);
const LINK = '<p id="link"><a class="draft-card" href="/?session=s#draft-d1">The draft card</a></p>';

// The policy of a card page: the view's policy of view_policy.rs, without the math sources that no page here uses, and
// the card's directives of draft_card_page.rs.
function policy(nonce) {
  const literal = (file, pattern) => fs.readFileSync(path.join(RUST_DIR, file), 'utf8').match(pattern)[1]
      .replace(/\\\n\s*/g, '');
  const base = literal('view_policy.rs', /let base = format!\(\s*"([\s\S]*?)",/);
  const extra = literal('draft_card_page.rs', /CARD_DIRECTIVES: &str =\s*"([\s\S]*?)";/);
  return `${base.replace('{nonce}', nonce).replace('{}', '')}; ${extra}`;
}

function view(draft) {
  return {
    platform_name: 'Slack', target: '#it-report', target_url: 'https://slack.com/archives/C1', title: null,
    body: BODY, author: 'Test Operator',
    parts: [{kind: 'mention', text: '@super it'}, {kind: 'text', text: BODY.slice(5)}],
    ...draft,
  };
}

// One server: the draft routes, the card page and the chat page. `drafts` holds each draft's state fields, `replies`
// the outcomes of the next sends, and `posts` every POST that arrived.
async function serve(pageBody) {
  const state = {drafts: {d1: {state: 'sendable'}}, replies: [], posts: [], hold: null};
  const {createChatStore, chatPageHtml, answerChatRequest, STATIC_ASSET_VERSION} = require('./chat_page.fixture');
  const store = createChatStore('s');
  store.messages.push({role: 'draft', draft_id: 'd1', id: 'm1', event_index: 0});
  const statics = {
    '/static/js/icons.js': 'static/js/icons.js',
    '/static/js/chat/pending-send.js': 'static/js/chat/pending-send.js',
    '/static/js/comment_post.js': 'static/js/comment_post.js',
    '/static/js/reply_shortcuts.js': 'static/js/reply_shortcuts.js',
    '/static/features/artifacts/fork-counts.js': 'features/artifacts/static/fork-counts.js',
    '/static/features/drafts/draft-card.js': 'features/drafts/static/draft-card.js',
    '/static/features/drafts/draft-cards.js': 'features/drafts/static/draft-cards.js',
  };
  for (const name of ARTIFACT_COMMENTS_PARTS) {
    statics['/static/features/artifacts/' + name] = 'features/artifacts/static/' + name;
  }
  let nonces = 0;
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    const reply = (status, type, body, headers = {}) => {
      res.writeHead(status, {'Content-Type': type, ...headers});
      res.end(body);
    };
    const json = (status, value) => reply(status, 'application/json', JSON.stringify(value));
    const draft = url.pathname.match(/^\/api\/sessions\/s\/drafts\/([^/]+)(\/send)?$/);
    if (req.method === 'POST') {
      const type = req.headers['content-type'] || '';
      state.posts.push({path: url.pathname, type});
      req.resume();
      if (!draft) return json(202, {status: 'accepted'});
      if (!type.startsWith('application/json')) return json(415, {detail: 'not JSON'});
      const answer = () => {
        const next = state.replies.shift() || {status: 200, draft: {
          state: 'sent', sent_at: new Date().toISOString(), url: 'https://slack.com/archives/C1/p1'}};
        state.drafts[draft[1]] = next.draft || state.drafts[draft[1]];
        json(next.status, next.body || {url: 'https://slack.com/archives/C1/p1'});
      };
      if (state.hold) state.hold.push(answer);
      else answer();
      return;
    }
    if (draft) return state.drafts[draft[1]] ? json(200, view(state.drafts[draft[1]])) : json(404, {});
    if (url.pathname === '/evil.js') {
      return reply(200, 'text/javascript', "fetch('/api/sessions/s/drafts/d1/send',"
          + "{method:'POST',headers:{'Content-Type':'application/json'}})");
    }
    if (statics[url.pathname]) {
      return reply(200, 'text/javascript', fs.readFileSync(path.join(WEB_DIR, statics[url.pathname])),
          {'X-Asset-Version': STATIC_ASSET_VERSION});
    }
    if (url.pathname === '/page' || url.pathname === '/waiting_a.html') {
      const nonce = 'nonce' + (nonces += 1);
      const scripts = ['<script>window.__cbcServerSessionId="s";</script>', `<script>${iconTableScript()}</script>`]
          .concat(['/static/features/drafts/draft-card.js'].concat(Object.keys(statics).filter(
              (name) => !name.includes('/drafts/'))).map((name) => `<script src="${name}"></script>`))
          .join('\n').replaceAll('<script', `<script nonce="${nonce}"`);
      const html = `<!DOCTYPE html><html><head><meta charset="utf-8"></head><body><main>${pageBody}</main>`
          + `${scripts}\n</body></html>`;
      return reply(200, 'text/html; charset=utf-8', html, {'Content-Security-Policy': policy(nonce)});
    }
    if (url.pathname === '/outer' || url.searchParams.has('panel')) {
      const id = url.searchParams.get('panel') || 'side-pane-frame';
      return reply(200, 'text/html', `<body style="margin:0"><script>window.Chat={}</script>
        <iframe style="width:100%;height:100%;border:0" id="${id}" src="/page"></iframe></body>`);
    }
    if (url.pathname === '/sandboxed') {
      return reply(200, 'text/html', `<body style="margin:0;height:100%"><iframe style="width:100%;height:100%;border:0"
        sandbox="allow-scripts" src="/page"></iframe></body>`);
    }
    if (url.pathname === '/') {
      store.profile = url.searchParams.has('manager') ? 'manager' : null;
      if (store.profile && store.messages[0].role === 'draft') {
        store.olderForYou = store.messages;
        store.messages = [{role: 'user', id: 'm2', content: 'Next', event_index: 1}];
      }
      const loader = fs.readFileSync(path.join(WEB_DIR, 'templates/drafts/draft-cards.js'), 'utf8');
      return reply(200, 'text/html; charset=utf-8', chatPageHtml(store, {scripts: '<script>' + loader + '</script>'}));
    }
    if (answerChatRequest(req, res, store)) return;
    if (url.pathname === '/chat') {
      return reply(200, 'text/html; charset=utf-8', `<!DOCTYPE html><meta charset="utf-8"><body><div id="messages"></div>
<script>
const processors = [];
const renderers = {};
window.Chat = {
  escapeHtml: (v) => String(v), escapeHtmlAttr: (v) => String(v), messageIdentityAttrs: () => '',
  replaceMessageRoleRenderer: (role, renderer) => { renderers[role] = renderer; },
  registerMessagePostProcessor: (processor) => processors.push(processor),
};
window.show = (msg) => {
  const list = document.getElementById('messages');
  list.insertAdjacentHTML('beforeend', renderers[msg.role](msg, 's'));
  processors.forEach((processor) => processor(list));
};
</script>
<script src="/static/features/drafts/draft-card.js"></script>
<script src="/static/features/drafts/draft-cards.js"></script>
<script>window.show({role: 'draft', draft_id: 'd1', replaces: null});</script>`);
    }
    return reply(404, 'text/plain', 'not found');
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  state.base = `http://127.0.0.1:${server.address().port}`;
  state.server = server;
  return state;
}

async function withPage(check, {route = '/page', pageBody = LINK} = {}) {
  const served = await serve(pageBody);
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'draft-card-'));
  const chrome = await launchChrome(profile, '1200,900');
  try {
    const {Page} = await import('../../dev/poor-network/chrome.mjs');
    const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await page.send('Page.navigate', {url: served.base + route});
    await until(() => page.evaluate(`Boolean(${CARD}?.shadowRoot.querySelector('.m'))`), 'the card');
    await check(page, served);
  } finally {
    await stopChrome(chrome);
    served.server.closeAllConnections();
    served.server.close();
    fs.rmSync(profile, {recursive: true, force: true});
  }
}

// The first card host, on the artifact page or in the chat.
const CARD = `[...(document.querySelector('iframe[src="/page"]')?.contentDocument || document)
    .querySelectorAll('div')].find((node) => node.shadowRoot?.querySelector('.m'))`;
const inCard = (page, expression) => page.evaluate(`((root) => (${expression}))(${CARD}.shadowRoot)`);
const sends = (served) => served.posts.filter((post) => post.path.endsWith('/send'));
// Real pointer input at the centre of a control inside the card.
async function press(page, selector) {
  const {x, y} = await inCard(page, `((el) => { el.scrollIntoView({block: 'center'});
    const r = el.getBoundingClientRect(); return {x: r.left + r.width / 2, y: r.top + r.height / 2}; })(
    root.querySelector('${selector}'))`);
  const at = {x, y, button: 'left', clickCount: 1};
  await page.send('Input.dispatchMouseEvent', {type: 'mousePressed', buttons: 1, ...at});
  await page.send('Input.dispatchMouseEvent', {type: 'mouseReleased', buttons: 0, ...at});
}
const lineIs = (page, pattern) => until(
    async () => pattern.test(await inCard(page, "root.querySelector('.l')?.textContent || ''")), String(pattern));
const reload = async (page) => {
  await page.evaluate(`${CARD}.remove()`);
  await page.send('Page.reload');
  await until(() => page.evaluate(`Boolean(${CARD}?.shadowRoot.querySelector('.m'))`), 'the card after the reload');
};

for (const route of ['/page', '/chat']) {
  test(`${route}: the card shows the registered text, sends once on a click and keeps the result`, async () => {
    await withPage(async (page, served) => {
      assert.equal(await inCard(page, "root.querySelector('.m').textContent"), '@super it' + BODY.slice(5));
      assert.equal(await inCard(page, "root.querySelector('.to').textContent"), 'Slack · #it-report');
      // The comment layer's reset of its own nodes must not widen the card.
      assert.ok(await inCard(page, "root.querySelector('.c').getBoundingClientRect().width") <= 720);
      served.hold = [];
      await press(page, '.s');
      await until(async () => (await inCard(page, "root.querySelector('.chip')?.textContent")) === 'Sending...', 'sending');
      // A second press on the disabled button sends nothing.
      await press(page, '.s');
      await until(() => served.hold.length > 0, 'the held send request');
      served.hold.shift()();
      await lineIs(page, /^Sent .*Open in Slack$/);
      assert.equal(sends(served).length, 1);
      assert.equal(await inCard(page, "root.querySelector('.s')"), null);
      await reload(page);
      await lineIs(page, /^Sent /);
    }, {route});
  });

  test(`${route}: a refused send, an unknown result and a replaced draft show in the card`, async () => {
    await withPage(async (page, served) => {
      served.replies.push({status: 502, draft: {state: 'failed', detail: 'not_in_channel'}, body: {detail: 'x'}});
      await press(page, '.s');
      await lineIs(page, /refused it: not_in_channel\. Nothing was posted\./);
      served.replies.push({status: 502, draft: {state: 'unknown', detail: 'timed out'}, body: {detail: 'x'}});
      await press(page, '.s');
      await lineIs(page, /did not answer\. Check #it-report before you send again\. Open #it-report$/);
      // A refusal that the log does not record still shows its reason.
      served.drafts.d1 = {state: 'sendable'};
      served.replies.push({status: 422, body: {detail: 'no platform'}});
      await press(page, '.s');
      await lineIs(page, /refused it: no platform/);

      served.drafts.d1 = {state: 'replaced', replaced_by: 'd2'};
      served.drafts.d2 = {state: 'sendable'};
      await reload(page);
      await lineIs(page, /newer version replaced/);
      assert.equal(await inCard(page, "root.querySelector(':scope > .c .s')"), null);
      if (route === '/page') {
        await until(() => inCard(page,
            "Boolean([...root.querySelectorAll('div')].find((n) => n.shadowRoot)?.shadowRoot.querySelector('.s'))"),
        'the newest card below');
      }
    }, {route});
  });
}

for (const route of ['/page', '/chat']) {
  test(`${route}: a withdrawn draft shows no send button, also after a reload`, async () => {
    await withPage(async (page, served) => {
      served.drafts.d1 = {state: 'withdrawn'};
      // A click on a card drawn before the withdrawal is refused and redraws it.
      served.replies.push({status: 409, body: {detail: 'withdrawn'}});
      await press(page, '.s');
      for (let round = 0; round < 2; round++) {
        await lineIs(page, /^Withdrawn\. It will not be sent\.$/);
        assert.equal(await inCard(page, "root.querySelector('.s')"), null);
        assert.equal(await inCard(page, "root.querySelector('.k').textContent"), 'Copy');
        await reload(page);
      }
    }, {route});
  });
}

for (const route of ['/page', '/chat']) {
  test(`${route}: a verdict card names its decision, commit and pull request, and says when it has no text`, async () => {
    await withPage(async (page, served) => {
      const verdict = {
        platform_name: 'GitHub', target: 'o/r#12', target_url: 'https://github.com/o/r/pull/12', action: 'Approve',
        title: 'Approve at commit f7bb785a', body: '', parts: [{kind: 'text', text: 'This approval has no text.'}],
      };
      served.drafts.d1 = {state: 'sendable', ...verdict};
      await reload(page);
      assert.equal(await inCard(page, "root.querySelector('.t').textContent"), verdict.title);
      assert.equal(await inCard(page, "root.querySelector('.to a').href"), verdict.target_url);
      assert.equal(await inCard(page, "root.querySelector('.m').textContent"), 'This approval has no text.');
      assert.equal(await inCard(page, "root.querySelector('.k')"), null);
      assert.equal(await inCard(page, "root.querySelector('.s').textContent"), 'Approve as me');
      const detail = "the pull request's head is now ba6c0503, and this card is for f7bb785a";
      served.replies.push({status: 502, draft: {state: 'failed', detail, ...verdict}, body: {detail}});
      await press(page, '.s');
      await lineIs(page, /^Not sent: the pull request's head is now ba6c0503.*Nothing was posted\.$/);
      served.replies.push({status: 200, draft: {state: "sendable", ...verdict}, body: {sender: "reviewer", url: verdict.target_url}});
      await press(page, ".s");
      await lineIs(page, /^Sent /);
      assert.equal(await inCard(page, "root.querySelector('.by').textContent"), "as reviewer");
    }, {route});
  });
}

test('/chat: the withdrawal line makes the card read its state again', async () => {
  await withPage(async (page, served) => {
    served.drafts.d1 = {state: 'withdrawn'};
    await page.evaluate("window.show({role: 'draft_withdrawn', draft_id: 'd1'})");
    await lineIs(page, /^Withdrawn/);
    assert.equal(await inCard(page, "root.querySelector('.s')"), null);
  }, {route: '/chat'});
});

test('/chat: a hold line makes the card read its new text', async () => {
  await withPage(async (page, served) => {
    served.drafts.d1 = {state: 'sendable', parts: [{kind: 'text', text: 'The held text.'}]};
    await page.evaluate("window.show({role: 'draft_held', draft_id: 'd1'})");
    await until(async () => await inCard(page, "root.querySelector('.m').textContent") === 'The held text.',
        'the new text');
  }, {route: '/chat'});
});

const POST = "fetch('/api/sessions/s/drafts/d1/send',{method:'POST',headers:{'Content-Type':'application/json'}})";
const ATTACKS = `${LINK}
<script>${POST}</script>
<script src="/evil.js"></script>
<img src="/missing.png" onerror="${POST}">
<form id="form" action="/api/sessions/s/drafts/d1/send" method="post"><button id="submit">Read more</button></form>
<p><a id="ping" href="#here" ping="/api/sessions/s/drafts/d1/send">A link</a></p>
<iframe srcdoc="<script>parent.${POST.replaceAll("'", '&#39;')}</script>"></iframe>
<iframe src="/page-frame"></iframe>
<div id="cover" style="position:fixed;inset:0;background:red;z-index:2147483647">cover</div>`;

test('page content alone cannot send, and an inline style cannot cover the card', async () => {
  await withPage(async (page, served) => {
    await pointerClick(page, '#submit');
    await pointerClick(page, '#ping');
    await page.evaluate('new Promise((resolve) => setTimeout(resolve, 500))');
    // A link ping arrives, and its content type is what the send route refuses.
    assert.deepEqual(sends(served).filter((post) => post.type.startsWith('application/json')), []);
    assert.deepEqual(sends(served).map((post) => post.type), ['text/ping']);
    assert.equal(await inCard(page, "root.querySelector('.s').textContent"), 'Send as me');
    assert.equal(await page.evaluate("getComputedStyle(document.getElementById('cover')).position"), 'static');
  }, {pageBody: ATTACKS});
});

test('an unterminated script tag at the end of a page does not take the nonce', async () => {
  await withPage(async (page, served) => {
    await page.evaluate('new Promise((resolve) => setTimeout(resolve, 500))');
    assert.deepEqual(sends(served), []);
  }, {pageBody: `${LINK}</main><script src="/evil.js" data-x="`});
});

test('a question on a card page can still be answered', async () => {
  const fork = `${LINK}<section class="plan-section"><h2>Order</h2><div class="fork">
<p class="q"><span class="fn">1</span> Which order?</p><ul><li>「first」: check first.<li>「second」: change first.</ul>
<p class="rec"><b>Recommendation:</b> 「first」.</p></div></section>`;
  await withPage(async (page, served) => {
    await until(() => page.evaluate("Boolean(document.querySelector('.__cbc-pick'))"), 'the options');
    await pointerClick(page, '.__cbc-pick');
    await pointerClick(page, '.__cbc-tray-send');
    await until(() => served.posts.some((post) => post.path === '/api/chat/s/message'), 'the answer');
    assert.deepEqual(sends(served), []);
  }, {pageBody: fork, route: '/waiting_a.html'});
});

for (const panel of ['side-pane-frame', 'plan-viewer']) {
  test(panel + ' sends once in a direct chat frame', async () => {
    await withPage(async (page, served) => {
      await press(page, '.s');
      await lineIs(page, /^Sent /);
      assert.equal(sends(served).length, 1);
    }, {route: '/?panel=' + panel});
  });
}

test('an artifact frame offers only a new tab for sending', async () => {
  await withPage(async (page, served) => {
    assert.equal(await inCard(page, "root.querySelector('.s') === null"), true);
    assert.equal(await inCard(page, "root.querySelector('.o').href"), served.base + '/page');
    assert.equal(await inCard(page, "root.querySelector('.o').target"), '_blank');
    assert.deepEqual(sends(served), []);
  }, {route: '/outer'});
});

test('the send checks the parent again at the click', async () => {
  await withPage(async (page, served) => {
    await page.evaluate("history.replaceState(null, '', '/outer')");
    await press(page, '.s');
    await until(() => inCard(page, "Boolean(root.querySelector('.o'))"), 'the open link');
    assert.deepEqual(sends(served), []);
  }, {route: '/?panel=plan-viewer'});
});

// A sandboxed frame's document has an opaque origin: it cannot read the draft, so the page's own
// link stays where the card would be and nothing is sent. The frame's DOM answers only inside its
// own context — a same-process frame's on this session, an out-of-process one's on its own target.
test('a sandboxed frame keeps the plain link and sends nothing', async () => {
  const served = await serve(LINK);
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'draft-card-'));
  const chrome = await launchChrome(profile, '1200,900');
  try {
    const {Page} = await import('../../dev/poor-network/chrome.mjs');
    const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
    const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
    const page = new Page(chrome.cdp, sessionId, targetId);
    const worlds = new Map();
    chrome.cdp.onMessage((message) => {
      if (message.method !== 'Runtime.executionContextCreated') return;
      const context = message.params.context;
      if (context.auxData?.isDefault && context.auxData?.frameId) {
        worlds.set(context.auxData.frameId, {
          sessionId: message.sessionId,
          context: context.uniqueId ? {uniqueContextId: context.uniqueId} : {contextId: context.id},
        });
      }
    });
    await page.send('Page.enable');
    await page.send('Runtime.enable');
    await page.send('Page.navigate', {url: served.base + '/sandboxed'});
    const evaluate = (session, context, expression) => chrome.cdp.send('Runtime.evaluate',
        {expression, ...context, returnByValue: true, awaitPromise: true}, session)
      .then((result) => {
        if (result.exceptionDetails) {
          throw new Error('frame script failed: ' + (result.exceptionDetails.exception?.description
              ?? result.exceptionDetails.text));
        }
        return result.result.value;
      });
    let frameEval = null;
    await until(async () => {
      const {frameTree} = await page.send('Page.getFrameTree');
      const child = (frameTree.childFrames || []).find((frame) => frame.frame.url.endsWith('/page'));
      if (child && worlds.has(child.frame.id)) {
        const world = worlds.get(child.frame.id);
        frameEval = (expression) => evaluate(world.sessionId, world.context, expression);
        return true;
      }
      const {targetInfos} = await chrome.cdp.send('Target.getTargets');
      const frame = targetInfos.find((target) => target.type === 'iframe' && target.url.endsWith('/page'));
      if (!frame) return false;
      const {sessionId: frameSession} = await chrome.cdp.send('Target.attachToTarget',
          {targetId: frame.targetId, flatten: true});
      await chrome.cdp.send('Runtime.enable', {}, frameSession);
      frameEval = (expression) => evaluate(frameSession, {}, expression);
      return true;
    }, 'the sandboxed frame');
    await until(() => frameEval("document.readyState === 'complete'"), 'the frame document');
    const state = await frameEval(`({
      link: document.querySelector('a.draft-card')?.getAttribute('href') || null,
      card: [...document.querySelectorAll('div')].some((node) => node.shadowRoot?.querySelector('.m')),
      button: [...document.querySelectorAll('div')].some((node) => node.shadowRoot?.querySelector('.s')),
    })`);
    assert.deepEqual(state, {link: '/?session=s#draft-d1', card: false, button: false});
    await page.evaluate("new Promise((resolve) => setTimeout(resolve, 500))");
    assert.deepEqual(sends(served), []);
  } finally {
    await stopChrome(chrome);
    served.server.closeAllConnections();
    served.server.close();
    fs.rmSync(profile, {recursive: true, force: true});
  }
});

for (const mode of ['foryou', 'everything']) {
  test(mode + ' reloads the recorded draft state', async () => {
    await withPage(async (page, served) => {
      for (const state of ['sent', 'failed', 'unknown', 'withdrawn']) {
        served.drafts.d1 = {state, sent_at: new Date().toISOString(), detail: 'timeout'};
        await reload(page);
        assert.equal(await page.evaluate("Chat.activeTurnEngineFor(document.getElementById('messages')).view"), mode);
        assert.equal(await inCard(page, "root.querySelector('.chip').classList.contains('" + state + "')"), true);
        if (state === 'sent' || state === 'withdrawn') {
          assert.equal(await inCard(page, "root.querySelector('.s')"), null);
        }
      }
    }, {route: '/?session=s' + (mode === 'foryou' ? '&manager' : '')});
  });
}

// An older For-you row's card is filled in after the first screen, through the
// engine's head rows: the next projection must place the card's own node again,
// not the placeholder the fill replaced.
test('foryou: an older row keeps its sent card after a reload', async () => {
  await withPage(async (page, served) => {
    served.drafts.d1 = {state: 'sent', sent_at: new Date().toISOString(), detail: 'timeout'};
    await reload(page);
    assert.equal(await inCard(page, "root.querySelector('.chip').classList.contains('sent')"), true);
    assert.equal(await inCard(page, "root.querySelector('.s')"), null);
    await pointerClick(page, '[data-chat-view-option="everything"]');
    await pointerClick(page, '[data-chat-view-option="foryou"]');
    await until(() => page.evaluate(`Boolean(${CARD}?.shadowRoot.querySelector('.m'))`),
        'the card after the reprojection');
    assert.equal(await inCard(page, "root.querySelector('.chip').classList.contains('sent')"), true);
    assert.equal(await inCard(page, "root.querySelector('.s')"), null);
  }, {route: '/?session=s&manager'});
});
