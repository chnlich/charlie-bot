// ---------------------------------------------------------------------------
// The Talk tab's entries and the trial talk in a headless Chrome. The fixture serves the session page with the talk feature's page
// parts rendered in (chat_page.fixture.js's `parts`) and can hold the document open right after the header's paint,
// so the Talk button is on screen while document.readyState stays 'loading', the window the
// lost tap lived in. The voice endpoint, the live socket and the microphone are the dev/talk-page fakes, as
// browser-check.mjs runs them.
//
// A kept tap must reach listening on the configured session at 1920x955 with a mouse and at 411x830 with touch,
// with its audio context made inside the tap itself; several early taps must open Talk once; a tap on another tab
// before the entry lands must leave that tab with the microphone off; and a post-ready tap and a ?talk=1 address
// must behave as before. With a trial configured, one tap from an ordinary session must reach the trial's listening,
// a pause inside a sentence must bring no sound from the front, and the front's own audio in the microphone must
// start no utterance. A busy main thread must lose no microphone audio and bring no sound from the front early.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary, as the other browser suites.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {answerChatRequest, chatPageHtml, createChatStore} = require('./chat_page.fixture');
const {bootstrapPayload} = require('./session_context_stub');
const {renderJinja, until} = require('./session_page_fixture');
const {readPackageStatic} = require('./lib/static_sources');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const FAKE_VOICE = require('../../dev/talk-page/fake-voice.js');

const SESSION_ID = 'session-early-tap';
const CHIEF_SESSION = 'session-chief';
const TRIAL_SESSION = 'session-trial';
const SIZES = [
  {name: '1920x955 mouse', width: 1920, height: 955, touch: false},
  {name: '411x830 touch', width: 411, height: 830, touch: true},
];

// The server's table for the English set, as the page receives it (`page_table` in talk/languages.rs) — the same
// table lib/talk_harness.js gives the unit suite.
const TALK_TABLE = {
  code: 'en',
  sentences: {voice: 'This is a voice message. It is not a take off.', reply: 'The reply just read is from {name}.', lead: 'To send: ', confirm: 'Say yes to send.'},
  approvalWords: ['起飞', '起飛', '按推荐', '按推薦', 'take off', 'go with the recommended', 'go with the recommendation'],
  yesWords: ['对', '對', 'yes'],
  refusalWords: ['不对', '不對', '不是', '不', '不要', '不行', '别发', '別發', '先别发', '先別發', '不要发', '不发', '对先别发',
    '对别发', '取消', '算了', 'no', 'nope', 'cancel', 'stop', "don't send", "don't send it"],
  skipWords: ['跳过', '下一条', 'skip', 'next'],
};

// The talk feature's three page parts rendered for the fixture: the enabled gate strips, the trial gate keeps its
// block only when a trial session is named, and the server values land where the template's tojson calls sit.
function renderTalkParts({talkSession = SESSION_ID, trialSession = null} = {}) {
  const json = (value) => JSON.stringify(value).replace(/</g, '\\u003c');
  const resolve = (name) => renderJinja(readPackageStatic('features', 'talk', name)
    .replace(/\{%-?\s*if talk_trial\(\)\s*-?%\}([\s\S]*?)\{%-?\s*endif\s*-?%\}/g, (_match, inner) => {
      const [withTrial, without = ''] = inner.split(/\{%-?\s*else\s*-?%\}/);
      return trialSession ? withTrial : without;
    })
    .replace(/\{%-?\s*if talk_enabled\(\)\s*-?%\}/g, '')
    .replace(/\{%-?\s*endif\s*-?%\}/g, '')
    .replace(/\{\{-?\s*talk_table\(\)\s*\|\s*tojson\s*-?\}\}/g, () => json(TALK_TABLE))
    .replace(/\{\{-?\s*talk_session\(\)\s*\|\s*tojson\s*-?\}\}/g, () => json(talkSession))
    .replace(/\{\{-?\s*talk_trial\(\)\s*\|\s*tojson\s*-?\}\}/g, () => json(trialSession)));
  return {
    tab_buttons: resolve('page_tab_buttons.html'),
    tab_panels: resolve('page_tab_panels.html'),
    scripts: resolve('page_scripts.html'),
  };
}

function deferred() {
  let resolve;
  const promise = new Promise((done) => { resolve = done; });
  return {promise, resolve};
}

// Where the header's paint has run and the tabs show: the marker behind the paint script (index.html). A checkout
// without the marker (the base run of dev/web-bug-proof.mjs) shows them from the header's end.
const afterHeaderPaint = (html) => {
  const marker = '<span data-header-painted hidden></span>';
  const end = html.includes(marker) ? marker : '</header>';
  return html.indexOf(end) + end.length;
};

// The session page with the talk parts, held open right after the header's paint, so the
// Talk button is on screen while document.readyState stays 'loading', until releaseDocument ends the response. A
// module named in `holdModule` has its fetches and script tag held the same way, so a test can act while the
// entry's scripts load; moduleArrived resolves on its first held request and releaseModule frees them all.
async function startServer(
  {parts, sessionId = SESSION_ID, holdDocument = false, holdModule = null, holdBootstrap = false} = {}) {
  const store = createChatStore(sessionId);
  // With the sidebar's session list in place, app.js reaches initPage, which installs the back button's handler.
  const html = chatPageHtml(store, parts).replace('<div id="sidebar" style="display:none"></div>',
    '<div id="sidebar" style="display:none"><div id="session-list"></div></div>');
  const documentGate = deferred();
  const moduleGate = deferred();
  const moduleArrived = deferred();
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    if (req.method === 'GET' && url.pathname === '/') {
      if (url.searchParams.get('session') !== store.sessionId) {
        res.writeHead(404, {'content-type': 'text/plain'});
        res.end('not found');
        return;
      }
      if (!holdDocument) {
        res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
        res.end(html);
        return;
      }
      const at = afterHeaderPaint(html);
      res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8'});
      res.write(html.slice(0, at));
      documentGate.promise.then(() => { if (!res.destroyed) res.end(html.slice(at)); });
      return;
    }
    if (holdModule && url.pathname === holdModule) {
      moduleArrived.resolve();
      moduleGate.promise.then(() => { if (!res.destroyed) answerChatRequest(req, res, store); });
      return;
    }
    // The first screen a session switch asks for; held, the switch never lands.
    const bootstrap = url.pathname.match(/^\/api\/sessions\/([^/]+)\/bootstrap$/);
    if (bootstrap) {
      if (holdBootstrap) return;
      res.writeHead(200, {'Content-Type': 'application/json'});
      res.end(JSON.stringify(bootstrapPayload(bootstrap[1], 0, false)));
      return;
    }
    if (answerChatRequest(req, res, store)) return;
    res.writeHead(404, {'content-type': 'text/plain'});
    res.end('not found');
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const base = `http://127.0.0.1:${server.address().port}`;
  return {
    base,
    releaseDocument: () => documentGate.resolve(),
    moduleArrived: moduleArrived.promise,
    releaseModule: () => moduleGate.resolve(),
    close: async () => {
      server.closeAllConnections();
      await new Promise((resolve) => server.close(resolve));
    },
  };
}

// Logs, in `window.__order`, each microphone request and each audio context in the order the page makes them. The
// fake microphone makes a context of its own after its request is logged.
const RECORD_ORDER = `if (location.href.startsWith('http')) {
  const order = window.__order = [];
  const Real = window.AudioContext;
  window.AudioContext = class extends Real {
    constructor(...args) {
      super(...args);
      order.push('context');
    }
  };
  const open = navigator.mediaDevices.getUserMedia;
  navigator.mediaDevices.getUserMedia = (constraints) => {
    order.push('mic');
    return open(constraints);
  };
}`;

// A page on the served document at one size, with the voice fakes in place before its scripts run. `sessions` is the
// task tree the talk polls and `pageSession` the session whose reads pass through to the server, as browser-check
// seeds them.
async function openPage(chrome, base, size, {url, sessions = [], pageSession = null, userAgent = null} = {}) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId: cdpSession} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(chrome.cdp, cdpSession, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Emulation.setDeviceMetricsOverride',
    {width: size.width, height: size.height, deviceScaleFactor: 1, mobile: size.touch || size.width < 500});
  if (size.touch) await page.send('Emulation.setTouchEmulationEnabled', {enabled: true, maxTouchPoints: 5});
  const seed = `if (location.href.startsWith('http')) {
    window.__fake.sessions = ${JSON.stringify(sessions)};
    window.__fake.pageSession = ${JSON.stringify(pageSession)};
  }`;
  await page.send('Page.addScriptToEvaluateOnNewDocument', {source: FAKE_VOICE + seed});
  if (userAgent) {
    await page.send('Emulation.setUserAgentOverride', {userAgent});
    await page.send('Page.addScriptToEvaluateOnNewDocument', {source: RECORD_ORDER});
  }
  await page.send('Page.navigate', {url});
  return {page, targetId};
}

// One tap on the element's center: touch events on a touch size, the mouse press and release otherwise.
async function tapSelector(page, selector, touch) {
  const [x, y] = await page.evaluate(`(() => {
    const r = document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect();
    return [r.x + r.width / 2, r.y + r.height / 2];
  })()`);
  if (touch) {
    await page.send('Input.dispatchTouchEvent', {type: 'touchStart', touchPoints: [{x, y}]});
    await page.send('Input.dispatchTouchEvent', {type: 'touchEnd', touchPoints: []});
  } else {
    await page.send('Input.dispatchMouseEvent', {type: 'mousePressed', x, y, button: 'left', clickCount: 1});
    await page.send('Input.dispatchMouseEvent', {type: 'mouseReleased', x, y, button: 'left', clickCount: 1});
  }
}

// The Talk button painted on a document that is still parsing.
const BUTTON_PAINTED = `document.readyState === 'loading'
  && document.getElementById('btn-talk')
  && document.getElementById('btn-talk').getClientRects().length > 0`;

// Two animation frames: the frame that shows the button has been presented by the time they resolve. Layout alone
// does not show it — getClientRects forces it — and a tap sent before the page's first shown frame can be dropped.
const FRAMES_PRESENTED = `new Promise((resolve) => requestAnimationFrame(
  () => requestAnimationFrame(resolve)))`;

// The Talk button a person could see on the held document: laid out, and inside a frame the browser presented.
async function waitForTalkButton(page) {
  await until(() => page.evaluate(BUTTON_PAINTED), 'the Talk button on the held document');
  await page.evaluate(FRAMES_PRESENTED);
}

const STATE_KEY = `document.getElementById('talk-state')?.dataset.key`;
const TAB_TALK_HIDDEN = `document.getElementById('tab-talk')?.classList.contains('hidden')`;
const BUTTON_SELECTED = `document.getElementById('btn-talk')?.classList.contains('bg-blue-600/20')`;
const BUTTON_IDLE = `!document.getElementById('btn-talk')?.classList.contains('bg-blue-600/20')`;

// What a kept tap leaves while the document is still held: the kept entry named, the button marked, and the audio
// context the tap's own handler made already running. The click is a task of its own on the page, so the state is
// read until it lands; a tap that was lost never lands it.
async function assertKeptTapHeld(page) {
  await until(() => page.evaluate(`window.talkKeptTap?.source === 'tab' && ${BUTTON_SELECTED}`),
    'the kept tap to be held', 5000);
  await until(() => page.evaluate(`window.talkAudioContext?.state === 'running'`),
    'the tap\'s audio context to be running inside the gesture', 5000);
}

// The entry landed: Talk is the shown tab, one token request and one live socket that the harness answers
// connected, and the connected frame is what moves the state line to listening.
async function assertListening(page) {
  await until(() => page.evaluate(`window.__fake.socket !== null
    && window.__fake.sent.some((frame) => frame.event_type === 'interaction.connect')`),
    'the live socket to send its connect frame', 60000);
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);
  await until(() => page.evaluate(`${STATE_KEY} === 'listening'`), 'the kept tap to reach listening', 60000);
  assert.equal(await page.evaluate(`window.__fake.tokens`), 1, 'one voice token request');
  assert.equal(await page.evaluate(`window.__fake.sockets`), 1, 'one live socket');
  assert.equal(await page.evaluate(TAB_TALK_HIDDEN), false, 'the Talk panel shown');
  assert.equal(await page.evaluate(BUTTON_SELECTED), true, 'the Talk button marked selected');
  assert.equal(await page.evaluate(`new URLSearchParams(location.search).get('talk')`), '1');
}

// Nothing of Talk ran: no token, no socket, no microphone, the panel hidden and the button idle.
async function assertNoTalk(page) {
  assert.equal(await page.evaluate(`window.__fake.tokens`), 0, 'no voice token request');
  assert.equal(await page.evaluate(`window.__fake.sockets`), 0, 'no live socket');
  assert.equal(await page.evaluate(`window.__fake.micStreams.length`), 0, 'the microphone never opened');
  assert.equal(await page.evaluate(TAB_TALK_HIDDEN), true, 'the Talk panel stays hidden');
  assert.equal(await page.evaluate(BUTTON_IDLE), true, 'the Talk button stays idle');
}

let profileDir = null;
let chrome = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'talk-early-tap-chrome-'));
  chrome = await launchChrome(profileDir, '1920,955');
});
after(() => {
  if (chrome) stopChrome(chrome);
  fs.rmSync(profileDir, {recursive: true, force: true});
});

const sessions = () => [{id: SESSION_ID, name: 'Session under test', unread: false, messages: []}];

for (const size of SIZES) {
  test(`an early tap on Talk at ${size.name} is kept and reaches listening once the page is ready`, async () => {
    const parts = renderTalkParts();
    const server = await startServer({parts, holdDocument: true});
    const {page, targetId} = await openPage(chrome, server.base, size,
      {url: `${server.base}/?session=${SESSION_ID}`, sessions: sessions(), pageSession: SESSION_ID});
    try {
      await waitForTalkButton(page);
      await tapSelector(page, '#btn-talk', size.touch);
      await assertKeptTapHeld(page);
      server.releaseDocument();
      await assertListening(page);
    } finally {
      server.releaseDocument();
      await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
      await server.close();
    }
  });

  test(`several early taps on Talk at ${size.name} open it once`, async () => {
    const parts = renderTalkParts();
    const server = await startServer({parts, holdDocument: true});
    const {page, targetId} = await openPage(chrome, server.base, size,
      {url: `${server.base}/?session=${SESSION_ID}`, sessions: sessions(), pageSession: SESSION_ID});
    try {
      await waitForTalkButton(page);
      for (let i = 0; i < 3; i++) await tapSelector(page, '#btn-talk', size.touch);
      await assertKeptTapHeld(page);
      server.releaseDocument();
      await assertListening(page);
    } finally {
      server.releaseDocument();
      await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
      await server.close();
    }
  });

  test(`an early Talk tap then an early Chat tap at ${size.name} leaves Chat with the microphone off`, async () => {
    const parts = renderTalkParts();
    const server = await startServer({parts, holdDocument: true});
    const {page, targetId} = await openPage(chrome, server.base, size,
      {url: `${server.base}/?session=${SESSION_ID}`, sessions: sessions(), pageSession: SESSION_ID});
    try {
      await waitForTalkButton(page);
      await tapSelector(page, '#btn-talk', size.touch);
      await assertKeptTapHeld(page);
      await tapSelector(page, '#btn-chat', size.touch);
      server.releaseDocument();
      // The kept entry is cancelled: the page settles on Chat, Talk never opens.
      await until(() => page.evaluate(`document.readyState === 'complete'`), 'the document to finish', 30000);
      await new Promise((resolve) => setTimeout(resolve, 500));
      await assertNoTalk(page);
      assert.equal(await page.evaluate(`document.getElementById('tab-chat')?.classList.contains('hidden')`), false,
        'the Chat panel shown');
    } finally {
      server.releaseDocument();
      await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
      await server.close();
    }
  });

  test(`an early Talk tap then a Chat tap while its modules load at ${size.name} leaves Chat with the microphone off`,
    async () => {
      const parts = renderTalkParts();
      const server = await startServer({parts, holdDocument: true, holdModule: '/static/features/talk/talk-controller.js'});
      const {page, targetId} = await openPage(chrome, server.base, size,
        {url: `${server.base}/?session=${SESSION_ID}`, sessions: sessions(), pageSession: SESSION_ID});
      try {
        await waitForTalkButton(page);
        await tapSelector(page, '#btn-talk', size.touch);
        await assertKeptTapHeld(page);
        server.releaseDocument();
        // The kept entry fires at the boot pass and its modules load; the controller's fetch is held, so the entry
        // is still in flight when the Chat tap lands.
        await server.moduleArrived;
        await tapSelector(page, '#btn-chat', size.touch);
        server.releaseModule();
        await until(() => page.evaluate(`document.readyState === 'complete'`), 'the document to finish', 30000);
        await new Promise((resolve) => setTimeout(resolve, 500));
        await assertNoTalk(page);
        assert.equal(await page.evaluate(`document.getElementById('tab-chat')?.classList.contains('hidden')`), false,
          'the Chat panel shown');
      } finally {
        server.releaseDocument();
        server.releaseModule();
        await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
        await server.close();
      }
    });

}

test('a tap on Talk after the page is ready opens and starts it as before', async () => {
  const size = SIZES[0];
  const parts = renderTalkParts();
  const server = await startServer({parts});
  const {page, targetId} = await openPage(chrome, server.base, size,
    {url: `${server.base}/?session=${SESSION_ID}`, sessions: sessions(), pageSession: SESSION_ID});
  try {
    await until(() => page.evaluate(`document.readyState !== 'loading'
      && typeof openTalkTab === 'function'
      && document.getElementById('btn-talk')?.getClientRects().length > 0`),
      'the ready page with its Talk button');
    await tapSelector(page, '#btn-talk', size.touch);
    await assertListening(page);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
    await server.close();
  }
});

test('a ?talk=1 address still opens the Talk start screen without auto-starting', async () => {
  const size = SIZES[0];
  const parts = renderTalkParts();
  const server = await startServer({parts});
  const {page, targetId} = await openPage(chrome, server.base, size,
    {url: `${server.base}/?session=${SESSION_ID}&talk=1`, sessions: sessions(), pageSession: SESSION_ID});
  try {
    await until(() => page.evaluate(`document.getElementById('tab-talk')
      && !document.getElementById('tab-talk').classList.contains('hidden')
      && !document.getElementById('talk-start').closest('.talk-stage').hidden
      && document.getElementById('talk-main').hidden`),
      'the Talk start screen', 60000);
    await new Promise((resolve) => setTimeout(resolve, 300));
    assert.equal(await page.evaluate(`window.__fake.tokens`), 0, 'no voice token request without a from source');
    assert.equal(await page.evaluate(`window.__fake.micStreams.length`), 0, 'the microphone never opened');
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
    await server.close();
  }
});

// ---------------------------------------------------------------------------
// With `voice.talk.trial` configured.
// ---------------------------------------------------------------------------

const TRIAL_STATE = `document.getElementById('talk-trial')?.dataset.key`;
const trialParts = () => renderTalkParts({talkSession: CHIEF_SESSION, trialSession: TRIAL_SESSION});

// A page on an ordinary session with a trial configured. `run(page, server)` gets it before any tap.
async function withTrialPage(size, {address = `/?session=${SESSION_ID}`, userAgent, ...serverOptions}, run) {
  const server = await startServer({parts: trialParts(), ...serverOptions});
  const {page, targetId} = await openPage(chrome, server.base, size,
    {url: server.base + address, userAgent,
      sessions: [{id: TRIAL_SESSION, name: 'Trial', unread: false, messages: []}]});
  try {
    if (!serverOptions.holdDocument) {
      await until(() => page.evaluate(`document.readyState === 'complete' && typeof openTalkTab === 'function'
        && document.getElementById('btn-talk').getClientRects().length > 0`), 'the ready page with its Talk button');
    }
    await run(page, server);
  } finally {
    server.releaseDocument();
    server.releaseModule();
    await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
    await server.close();
  }
}

// The trial's screen is listening, and nothing of the older talk ran or shows.
async function assertTrialListening(page) {
  // The older talk asking for its token settles the wait too, so a tap that reaches it fails an assertion.
  await until(() => page.evaluate(`${TRIAL_STATE} === 'listening' || window.__fake.tokens > 0`), 'a talk to start', 60000);
  await saveProofScreenshot(page);
  assert.equal(await page.evaluate(TRIAL_STATE), 'listening', 'the trial talk listens');
  assert.equal(await page.evaluate(TAB_TALK_HIDDEN), false, 'the Talk panel shown');
  assert.equal(await page.evaluate(`window.__fake.trialOpens`), 1, 'one trial relay');
  assert.equal(await page.evaluate(`window.__fake.micStreams.length`), 1, 'one microphone');
  assert.equal(await page.evaluate(`window.__fake.tokens`), 0, 'the older talk asks for no token');
  assert.equal(await page.evaluate(`document.getElementById('talk-toggle') !== null
    || document.body.textContent.includes('请说对')`), false, 'no older talk screen and no yes to say');
}

for (const size of SIZES) {
  for (const early of [false, true]) {
    test(`one ${early ? 'early ' : ''}tap from an ordinary session at ${size.name} reaches the trial's listening`, async () => {
      await withTrialPage(size, {holdDocument: early}, async (page, server) => {
        if (early) await waitForTalkButton(page);
        await tapSelector(page, '#btn-talk', size.touch);
        if (early) {
          await assertKeptTapHeld(page);
          server.releaseDocument();
        }
        await assertTrialListening(page);
        await until(() => page.evaluate(`SESSION_ID === '${TRIAL_SESSION}'
          && new URLSearchParams(location.search).get('talk') === '1'`), 'the trial session to open', 30000);
        // Back leaves the trial session and ends the talk.
        await page.evaluate(`history.back(); true`);
        await until(() => page.evaluate(`SESSION_ID === '${SESSION_ID}' && ${TAB_TALK_HIDDEN}
          && !document.getElementById('talk-trial').classList.contains('running')`), 'back to end the talk', 30000);
      });
    });
  }
}

test('the tap reaches listening while the trial session is still loading', async () => {
  await withTrialPage(SIZES[0], {holdBootstrap: true}, async (page) => {
    await tapSelector(page, '#btn-talk', false);
    await assertTrialListening(page);
    assert.equal(await page.evaluate('SESSION_ID'), SESSION_ID, 'the trial session has not opened');
  });
});

test('a ?talk=1 address on another session opens the trial screen with the microphone off', async () => {
  await withTrialPage(SIZES[0], {address: `/?session=${SESSION_ID}&talk=1`}, async (page) => {
    await until(() => page.evaluate(`SESSION_ID === '${TRIAL_SESSION}'
      && !document.getElementById('tab-talk').classList.contains('hidden')`), 'the trial screen', 30000);
    assert.equal(await page.evaluate(`window.__fake.micStreams.length + window.__fake.tokens`), 0);
  });
});

test('a tap on Chat while the trial talk loads leaves the microphone off', async () => {
  const holdModule = '/static/features/talk/talk-trial-client.js';
  await withTrialPage(SIZES[0], {holdModule}, async (page, server) => {
    await tapSelector(page, '#btn-talk', false);
    await server.moduleArrived;
    await tapSelector(page, '#btn-chat', false);
    server.releaseModule();
    await until(() => page.evaluate(`typeof createTalkTrialClient === 'function'
      && typeof talkEnter === 'function'`), 'the modules to load');
    await new Promise((resolve) => setTimeout(resolve, 300));
    assert.equal(await page.evaluate(`window.__fake.micStreams.length`), 0, 'the microphone never opened');
    assert.equal(await page.evaluate(TAB_TALK_HIDDEN), true);
  });
});

test('a blocked microphone shows the notice and the button', async () => {
  await withTrialPage(SIZES[0], {}, async (page) => {
    await page.evaluate(`window.__fake.micBlocked = true`);
    await tapSelector(page, '#btn-talk', false);
    await until(() => page.evaluate(`document.getElementById('talk-trial-notice')?.hidden === false`), 'the notice');
    assert.equal(await page.evaluate(`document.getElementById('talk-trial-toggle').textContent`), 'Start talking');
  });
});

const ANDROID = 'Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) '
  + 'Chrome/130.0.0.0 Mobile Safari/537.36';
const LIVE_STREAMS = `window.__fake.micStreams.filter((stream) => stream.getTracks()
  .some((track) => track.readyState === 'live')).length`;
const PHONE = SIZES.find((size) => size.touch);

test('on Android End releases the first stream while the second microphone request is pending', async () => {
  await withTrialPage(PHONE, {userAgent: ANDROID}, async (page) => {
    await page.evaluate(`(() => {
      const open = navigator.mediaDevices.getUserMedia;
      let requests = 0;
      navigator.mediaDevices.getUserMedia = async (constraints) => {
        if (++requests === 2) await new Promise((resolve) => { window.finishRequest = resolve; });
        return open(constraints);
      };
    })()`);
    await tapSelector(page, '#btn-talk', true);
    await until(() => page.evaluate('!!window.finishRequest'), 'the second microphone request');
    assert.equal(await page.evaluate(LIVE_STREAMS), 1);
    await tapSelector(page, '#talk-trial-toggle', true);
    assert.equal(await page.evaluate(LIVE_STREAMS), 0);
    await page.evaluate('window.finishRequest()');
    await until(() => page.evaluate(`window.__fake.micStreams.length === 2 && ${LIVE_STREAMS} === 0`),
      'the late stream to stop');
  });
});

test('on Android the microphone opens before any audio context, and the output closes with the talk', async () => {
  await withTrialPage(PHONE, {userAgent: ANDROID}, async (page) => {
    await tapSelector(page, '#btn-talk', true);
    await until(() => page.evaluate(`${TRIAL_STATE} === 'listening'`), 'the trial to listen', 60000);
    const order = await page.evaluate('window.__order');
    assert.equal(order[0], 'mic', `${order}`);
    await until(() => page.evaluate(`${LIVE_STREAMS} === 1`), 'one live microphone stream');
    await page.evaluate(`window.__output = window.talkAudioContext; true`);
    assert.equal(await page.evaluate('window.__output.state'), 'running');
    await tapSelector(page, '#talk-trial-toggle', true);
    await until(() => page.evaluate(`window.__output.state === 'closed'`), 'the output to close');
    assert.equal(await page.evaluate(LIVE_STREAMS), 0, 'every track stopped');
    assert.equal(await page.evaluate('window.talkAudioContext'), null);
  });
});

test('on Android a refused microphone shows the notice and the button, and a second start works', async () => {
  await withTrialPage(PHONE, {userAgent: ANDROID}, async (page) => {
    await page.evaluate(`window.__fake.micBlocked = true`);
    await tapSelector(page, '#btn-talk', true);
    await until(() => page.evaluate(`document.getElementById('talk-trial-notice')?.hidden === false`), 'the notice');
    assert.equal(await page.evaluate(`document.getElementById('talk-trial-toggle').textContent`), 'Start talking');
    assert.deepEqual(await page.evaluate('window.__order'), ['mic'], 'no audio context for a refused microphone');
    await page.evaluate(`window.__fake.micBlocked = false`);
    await tapSelector(page, '#talk-trial-toggle', true);
    await until(() => page.evaluate(`${TRIAL_STATE} === 'listening'`), 'the trial to listen', 60000);
    await until(() => page.evaluate(`${LIVE_STREAMS} === 1`), 'one live microphone stream');
  });
});

test('on Android without a trial, a second start reuses the first output context', async () => {
  const server = await startServer({parts: renderTalkParts()});
  const {page, targetId} = await openPage(chrome, server.base, PHONE,
    {url: `${server.base}/?session=${SESSION_ID}`, userAgent: ANDROID, sessions: sessions(), pageSession: SESSION_ID});
  try {
    await until(() => page.evaluate(`document.readyState !== 'loading' && typeof openTalkTab === 'function'
      && document.getElementById('btn-talk')?.getClientRects().length > 0`), 'the ready page with its Talk button');
    await tapSelector(page, '#btn-talk', true);
    await assertListening(page);
    await page.evaluate(`window.__output = window.talkAudioContext; true`);
    await tapSelector(page, '#talk-toggle', true);
    await until(() => page.evaluate(`document.getElementById('talk-main').hidden`), 'the talk to end');
    await tapSelector(page, '#talk-toggle', true);
    await until(() => page.evaluate(`!document.getElementById('talk-main').hidden`), 'the second talk');
    assert.equal(await page.evaluate('window.__output?.state'), 'running');
    assert.equal(await page.evaluate('window.__output === window.talkAudioContext'), true);
  } finally {
    await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
    await server.close();
  }
});

// The person says words for 0.6 s, stays quiet `pause` seconds and says 0.6 s more, half as loud so that the audio the
// front took tells the halves apart. Gives when the words really ended.
const sayTwoHalves = (pause) => `(() => {
  const {micGain, micContext} = window.__fake;
  const at = micContext.currentTime + 0.1;
  micGain.setValueAtTime(0.5, at);
  micGain.setValueAtTime(0, at + 0.6);
  micGain.setValueAtTime(0.25, at + 0.6 + ${pause});
  micGain.setValueAtTime(0, at + 1.2 + ${pause});
  return performance.now() + (1.3 + ${pause}) * 1000;
})()`;
// The seconds of each half in the audio sent to the front, by the level of each 10 ms: the tone's RMS is 0.35 in the
// first half and 0.18 in the second.
const SENT_HALVES = `(() => {
  const seconds = [0, 0];
  for (const frame of window.__fake.sent) {
    const data = frame.realtimeInput?.audio?.data;
    if (!data) continue;
    const pcm = new Int16Array(Uint8Array.from(atob(data), (c) => c.charCodeAt(0)).buffer);
    for (let from = 0; from + 160 <= pcm.length; from += 160) {
      const rms = Math.hypot(...pcm.subarray(from, from + 160)) / Math.sqrt(160) / 32768;
      if (rms > 0.1) seconds[rms > 0.27 ? 0 : 1] += 0.01;
    }
  }
  return seconds;
})()`;
const VOICE_LINES = `window.__fake.chat.flatMap((sent) => sent.body.content.split('\\n'))`;
const SCREEN_LOG = `document.getElementById('talk-trial-log').textContent`;

test('a pause up to 1.2 s brings no sound from the front, and both halves reach the lines whole', async (t) => {
  for (const pause of [0.5, 0.8, 1.2]) {
    await withTrialPage(SIZES[0], {}, async (page) => {
      await tapSelector(page, '#btn-talk', false);
      await assertTrialListening(page);
      // The detector learns the quiet room first.
      await new Promise((resolve) => setTimeout(resolve, 1500));
      const end = await page.evaluate(sayTwoHalves(pause));
      await until(() => page.evaluate(`window.__fake.playedAt.length > 0`), 'the answer', 15000);
      const played = await page.evaluate('window.__fake.playedAt');
      assert.ok(played[0] > end, `no front audio before the words ended (${pause} s pause)`);
      const delay = await page.evaluate('window.__fake.front.delayMs');
      t.diagnostic(`pause ${pause} s: first sound ${Math.round(played[0] - end)} ms after the words ended, `
        + `the fake front answering ${delay} ms after the end mark`);
      await until(() => page.evaluate(`${VOICE_LINES}.length >= 2`), 'the lines', 15000);
      // The page's end mark needs a quiet microphone chunk more than 0.4 s after the last loud one, so a slow machine
      // can hear a 0.5 s pause as part of one utterance, which is right for the person too.
      const utterances = await page.evaluate('window.__fake.front.utterances');
      assert.ok(utterances === 2 || (pause === 0.5 && utterances === 1), `${utterances} utterances (${pause} s pause)`);
      const parts = utterances === 2 ? 'part1 part2' : 'part1';
      assert.deepEqual(await page.evaluate(VOICE_LINES), [`User: ${parts}`, `Voice: answer${utterances}`]);
      if (utterances === 2) assert.doesNotMatch(await page.evaluate(SCREEN_LOG), /answer1/);
      const halves = await page.evaluate(SENT_HALVES);
      assert.ok(halves.every((seconds) => seconds > 0.4), `both halves reach the front: ${halves} s (${pause} s pause)`);
    });
  }
});

// The fake front's first message about an ended utterance comes `firstMs` after its end mark, and a start that
// lands before it is lost, as the real service's is. The page holds the next start until that message, so both
// halves are heard at every delay.
for (const firstMs of [30, 130, 400]) {
  test(`a pause inside a sentence is heard whole when the first message comes ${firstMs} ms after the end`, async () => {
    await withTrialPage(SIZES[0], {}, async (page) => {
      await tapSelector(page, '#btn-talk', false);
      await assertTrialListening(page);
      await page.evaluate(`window.__fake.front.firstMs = ${firstMs}`);
      // The detector learns the quiet room first.
      await new Promise((resolve) => setTimeout(resolve, 1500));
      await page.evaluate(sayTwoHalves(0.6));
      await until(() => page.evaluate(`window.__fake.playedAt.length > 0`), 'the answer', 15000);
      await until(() => page.evaluate(`${VOICE_LINES}.length >= 2`), 'the lines', 15000);
      const utterances = await page.evaluate('window.__fake.front.utterances');
      assert.equal(utterances, 2, `${utterances} utterances`);
      assert.deepEqual(await page.evaluate(VOICE_LINES), ['User: part1 part2', 'Voice: answer2']);
      const halves = await page.evaluate(SENT_HALVES);
      assert.ok(halves.every((seconds) => seconds > 0.4), `both halves reach the front: ${halves} s`);
    });
  });
}

// Holds the page's main thread for `ms`, from `afterMs` on.
const blockMain = (afterMs, ms) => `setTimeout(() => {
  const end = performance.now() + ${ms};
  while (performance.now() < end);
}, ${afterMs}); true`;

// Records, apart from the page's code, what the microphone delivers to the page: the samples of the page's own source
// node, by the audio clock. A starved browser hands every reader of a stream its own stretches of silence, so only
// this node's output says what the page was given.
const RECORD_MIC = `(() => {
  const recorder = URL.createObjectURL(new Blob([\`
    registerProcessor('mic-record', class extends AudioWorkletProcessor {
      process(inputs) {
        this.port.postMessage({frame: currentFrame, samples: inputs[0]?.[0]?.slice() ?? new Float32Array(128)});
        return true;
      }
    });\`], {type: 'application/javascript'}));
  const addModule = AudioWorklet.prototype.addModule;
  AudioWorklet.prototype.addModule = async function (url) {
    await addModule.call(this, url);
    await addModule.call(this, recorder);
  };
  const open = AudioContext.prototype.createMediaStreamSource;
  AudioContext.prototype.createMediaStreamSource = function (stream) {
    const source = open.call(this, stream);
    const mic = window.__mic = {rate: this.sampleRate, quanta: []};
    const node = new AudioWorkletNode(this, 'mic-record', {numberOfInputs: 1, numberOfOutputs: 0});
    node.port.onmessage = ({data}) => mic.quanta.push(data);
    source.connect(node);
    return source;
  };
})(); true`;
// Each utterance sent to the front as, per audio frame, the starts in the delivered audio whose 4096 samples make
// exactly that frame; `loud` holds the starts whose samples carry tone.
const SENT_AGAINST_MIC = `(() => {
  const {rate, quanta} = window.__mic;
  const first = quanta[0].frame;
  const delivered = new Float32Array(quanta.at(-1).frame - first + 128);
  for (const {frame, samples} of quanta) delivered.set(samples, frame - first);
  const starts = new Map();
  const loud = [];
  for (let at = 0; at + 4096 <= delivered.length; at += 128) {
    const block = delivered.subarray(at, at + 4096);
    const frame = talkFloatToPcm16Base64(talkResample(block, rate, TALK_MIC_RATE));
    if (!starts.has(frame)) starts.set(frame, []);
    starts.get(frame).push(at);
    if (Math.hypot(...block) / 64 > 0.01) loud.push(at);
  }
  const utterances = [];
  for (const {realtimeInput} of window.__fake.sent) {
    if (realtimeInput?.activityStart) utterances.push([]);
    const data = realtimeInput?.audio?.data;
    if (data) utterances.at(-1).push(starts.get(data) ?? []);
  }
  return {rate, loud, toneSamples: delivered.filter((x) => Math.abs(x) > 0.01).length, utterances};
})()`;

// Both halves whole, once and in order, and no front audio before the words ended. The front's frames are compared
// with the audio the microphone delivered, so silence the browser put into it passes, and a block that the page
// drops, repeats or reorders does not.
async function assertHeardWhole(page, end, label) {
  await until(() => page.evaluate(`window.__fake.playedAt.length > 0`), 'the answer', 20000);
  assert.ok((await page.evaluate('window.__fake.playedAt'))[0] > end, `no front audio before the words ended (${label})`);
  const {rate, loud, toneSamples, utterances} = await page.evaluate(SENT_AGAINST_MIC);
  assert.ok(toneSamples > 1.1 * rate, `the microphone delivered both halves: ${toneSamples / rate} s (${label})`);
  // The page cuts its blocks of 4096 samples from one point; a tone block matches at one start only and gives it.
  const unique = utterances.flat().find((at) => at.length === 1 && loud.includes(at[0]));
  assert.ok(unique, `a tone frame of the delivered audio reached the front (${label})`);
  const phase = unique[0] % 4096;
  const sent = [];
  for (const [n, frames] of utterances.entries()) {
    const anchor = frames.findIndex((at) => at.length === 1);
    assert.ok(anchor >= 0, `utterance ${n} carries delivered audio (${label})`);
    const from = frames[anchor][0] - anchor * 4096;
    frames.forEach((at, i) => {
      assert.ok(at.includes(from + i * 4096), `utterance ${n} frame ${i} is not the next delivered block (${label})`);
      sent.push(from + i * 4096);
    });
  }
  const tone = loud.filter((at) => at % 4096 === phase);
  assert.deepEqual(sent.filter((at) => tone.includes(at)), tone, `every tone block once and in order (${label})`);
}

// sayTwoHalves(0.8) starts its words 0.1 s after the call.
for (const [where, afterMs] of [['inside the words', 300], ['inside the pause', 850]]) {
  test(`a main thread busy for 1 s or 2 s ${where} loses no audio and brings no early answer`, async () => {
    for (const ms of [1000, 2000]) {
      await withTrialPage(SIZES[0], {}, async (page) => {
        await page.evaluate(RECORD_MIC);
        await tapSelector(page, '#btn-talk', false);
        await assertTrialListening(page);
        await new Promise((resolve) => setTimeout(resolve, 1500));
        const end = await page.evaluate(sayTwoHalves(0.8));
        await page.evaluate(blockMain(afterMs, ms));
        await assertHeardWhole(page, end, `${ms} ms ${where}`);
      });
    }
  });
}

test('a main thread busy right after the tap opened the microphone loses no audio', async () => {
  for (const ms of [1000, 2000]) {
    await withTrialPage(SIZES[0], {}, async (page) => {
      // The person speaks and the page gets busy as soon as the microphone is open.
      await page.evaluate(`(() => {
        const open = navigator.mediaDevices.getUserMedia;
        navigator.mediaDevices.getUserMedia = async (constraints) => {
          const stream = await open(constraints);
          window.__wordsEnd = ${sayTwoHalves(0.8)};
          ${blockMain(0, ms)};
          return stream;
        };
      })()`);
      await page.evaluate(RECORD_MIC);
      await tapSelector(page, '#btn-talk', false);
      await assertTrialListening(page);
      await assertHeardWhole(page, await page.evaluate('window.__wordsEnd'), `${ms} ms after the tap`);
    });
  }
});

// The person says words for 0.6 s, then a 0.25 s noise `gap` seconds after the words ended, then stays quiet.
const sayThenNoise = (gap) => `(() => {
  const {micGain, micContext} = window.__fake;
  const at = micContext.currentTime + 0.1;
  micGain.setValueAtTime(0.5, at);
  micGain.setValueAtTime(0, at + 0.6);
  setTimeout(() => window.__noise(250), (${0.7 + gap}) * 1000);
  return performance.now() + 700;
})()`;

test('a noise during the hold costs the answer nothing: it plays and shows whole', async (t) => {
  for (const gap of [0.6, 0.8, 1.0]) {
    await withTrialPage(SIZES[0], {}, async (page) => {
      await tapSelector(page, '#btn-talk', false);
      await assertTrialListening(page);
      // The detector learns the quiet room first.
      await new Promise((resolve) => setTimeout(resolve, 1500));
      await page.evaluate(`window.__fake.front.delayMs = 300; window.__fake.front.answerMs = 1200; true`);
      const wordsEnd = await page.evaluate(sayThenNoise(gap));
      // answerMs 1200 at 200 ms a part is six parts; all sent and all played means the whole answer was heard.
      await until(() => page.evaluate(`window.__fake.playedAt.length === 6
        && window.__fake.front.parts === 6`), 'the whole answer', 20000);
      const played = await page.evaluate('window.__fake.playedAt');
      const parts = await page.evaluate('window.__fake.front.parts');
      assert.equal(played.length, parts, `every answer part played (${gap} s)`);
      assert.ok(played[0] > wordsEnd, `no front audio before the words ended (${gap} s)`);
      t.diagnostic(`noise ${gap} s after the words: first sound ${Math.round(played[0] - wordsEnd)} ms `
        + `after they ended, ${parts} parts played`);
      await until(() => page.evaluate(`${VOICE_LINES}.length >= 2`), 'the lines', 15000);
      assert.deepEqual(await page.evaluate(VOICE_LINES), ['User: part1', 'Voice: answer1']);
      assert.match(await page.evaluate(SCREEN_LOG), /answer1/);
      assert.doesNotMatch(await page.evaluate(SCREEN_LOG), /answer2|part2/);
    });
  }
});

test('a browser that refuses the capture worklet still talks', async () => {
  await withTrialPage(SIZES[0], {}, async (page) => {
    await page.evaluate(`AudioWorklet.prototype.addModule = async () => { throw new Error('refused'); }; true`);
    await tapSelector(page, '#btn-talk', false);
    await assertTrialListening(page);
    await new Promise((resolve) => setTimeout(resolve, 1500));
    await page.evaluate(sayTwoHalves(0));
    await until(() => page.evaluate(`window.__fake.playedAt.length > 0`), 'the answer', 15000);
  });
});

test('an item stored during a talk reaches the back within 20 s, and its sentence is played at a pause', async () => {
  await withTrialPage(SIZES[0], {}, async (page) => {
    await tapSelector(page, '#btn-talk', false);
    await assertTrialListening(page);
    await until(() => page.evaluate('window.__fake.looks > 0'), 'the look of the talk\'s start');
    await page.evaluate(`window.__fake.news = {session: '${TRIAL_SESSION}', item: 'Portrait or landscape?',
      sentence: 'The drawing job asks: portrait or landscape?'}; true`);
    const stored = Date.now();
    // The person talks on while the item comes, so the sentence has to wait for the pause.
    await page.evaluate(`window.__fake.micGain.value = 0.5; true`);
    await until(() => page.evaluate('window.__fake.news === null'), 'the item to reach the back', 20000);
    assert.ok(Date.now() - stored <= 20000);
    await new Promise((resolve) => setTimeout(resolve, 2000));
    const results = `window.__fake.sent.filter((frame) => frame.realtimeInput?.text).map((f) => f.realtimeInput.text)`;
    assert.deepEqual(await page.evaluate(results), [], 'nothing is told while the person speaks');
    await page.evaluate(`window.__fake.micGain.value = 0; true`);
    await until(() => page.evaluate(`${results}.length === 1`), 'the sentence at the pause', 15000);
    assert.match((await page.evaluate(results))[0], /portrait or landscape/);
    await until(() => page.evaluate(`${VOICE_LINES}.some((line) => line.startsWith('Voice: The drawing job'))`),
      'the spoken line', 15000);
    // The session's user messages hold the talk's lines and nothing of the item's own text.
    const lines = await page.evaluate(VOICE_LINES);
    assert.ok(lines.every((line) => /^(User|Voice): /.test(line) && !line.includes('Portrait or landscape?')), `${lines}`);
  });
});

test('the front\'s own audio in the microphone at -20, -30 and -45 dB starts no utterance', async () => {
  for (const echoDb of [-20, -30, -45]) {
    await withTrialPage(SIZES[0], {}, async (page) => {
      await tapSelector(page, '#btn-talk', false);
      await assertTrialListening(page);
      await page.evaluate(`window.__fake.front.echoDb = ${echoDb}; window.__fake.front.answerMs = 2000; true`);
      await new Promise((resolve) => setTimeout(resolve, 1500));
      // No pause between the halves: a late chunk could turn even a short one into a second utterance.
      await page.evaluate(sayTwoHalves(0));
      await until(() => page.evaluate(`window.__fake.playedAt.length > 0`), 'the answer', 15000);
      await new Promise((resolve) => setTimeout(resolve, 3000));
      assert.equal(await page.evaluate(
        `window.__fake.sent.filter((frame) => frame.realtimeInput?.activityStart).length`), 1, `${echoDb} dB`);
    });
  }
});
