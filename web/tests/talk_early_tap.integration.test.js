// ---------------------------------------------------------------------------
// The Talk tab's entries and its talk in a headless Chrome. The fixture serves the session page with the talk feature's page
// parts rendered in (chat_page.fixture.js's `parts`) and can hold the document open right after the header's paint,
// so the Talk button is on screen while document.readyState stays 'loading', the window the
// lost tap lived in. The talk's routes, its live socket and the microphone are the dev/talk-page fakes.
//
// A kept tap must reach listening on the trial session at 1920x955 with a mouse and at 411x830 with touch,
// with its audio context made inside the tap itself; several early taps must open Talk once; a tap on another tab
// before the entry lands must leave that tab with the microphone off. A ?talk=1 address opens the screen with the
// microphone off. One tap from an ordinary session must reach the trial's listening,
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
const TRIAL_SESSION = 'session-trial';
const SIZES = [
  {name: '1920x955 mouse', width: 1920, height: 955, touch: false},
  {name: '411x830 touch', width: 411, height: 830, touch: true},
];

// The talk feature's three page parts rendered for the fixture, with the server's value where the template puts it.
function renderTalkParts() {
  const json = (value) => JSON.stringify(value).replace(/</g, '\\u003c');
  const resolve = (name) => renderJinja(readPackageStatic('features', 'talk', name)
    .replace(/\{\{-?\s*talk_trial\(\)\s*\|\s*tojson\s*-?\}\}/g, () => json(TRIAL_SESSION)));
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
// file named in `holdModule` (a module or a stylesheet) has its requests held the same way, so a test can act while
// the entry's files load; moduleArrived resolves on its first held request and releaseModule frees them all.
async function startServer(
  {parts, sessionId = SESSION_ID, holdDocument = false, holdModule = null, holdBootstrap = false} = {}) {
  const store = createChatStore(sessionId);
  // With the sidebar's session list in place, app.js reaches initPage, which installs the back button's handler.
  const html = chatPageHtml(store, parts).replace('<div id="sidebar" style="display:none"></div>',
    '<div id="sidebar" style="display:none"><div id="session-list"></div></div>');
  const documentGate = deferred();
  const moduleGate = deferred();
  let moduleAsked = false;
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
      moduleAsked = true;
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
    // A lost tap never asks for the module, so the wait for it is bounded and names what did not happen.
    moduleArrived: () => until(() => moduleAsked, 'the page to ask for the held module'),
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
// sessions whose events the fake answers; the reads of any other session pass through to the server.
async function openPage(chrome, base, size, {url, sessions = [], userAgent = null, seed: extra = ''} = {}) {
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
  }`;
  await page.send('Page.addScriptToEvaluateOnNewDocument', {source: FAKE_VOICE + seed + extra});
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

// Nothing of Talk ran: no relay, no socket, no microphone, the panel hidden and the button idle.
async function assertNoTalk(page) {
  assert.equal(await page.evaluate(`window.__fake.trialOpens`), 0, 'no relay request');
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

const TRIAL_STATE = `document.getElementById('talk-trial')?.dataset.key`;

// A page on an ordinary session. `run(page, server)` gets it before any tap.
async function withTrialPage(size, {address = `/?session=${SESSION_ID}`, userAgent, seed, ...serverOptions}, run) {
  const server = await startServer({parts: renderTalkParts(), ...serverOptions});
  // A server left listening keeps the test file's process alive after its last test, so a failure to open the page
  // closes it too.
  let targetId = null;
  try {
    const opened = await openPage(chrome, server.base, size,
      {url: server.base + address, userAgent, seed,
        sessions: [{id: TRIAL_SESSION, name: 'Trial', unread: false, messages: []}]});
    targetId = opened.targetId;
    const {page} = opened;
    if (!serverOptions.holdDocument) {
      await until(() => page.evaluate(`document.readyState === 'complete' && typeof openTalkTab === 'function'
        && document.getElementById('btn-talk').getClientRects().length > 0`), 'the ready page with its Talk button');
    }
    await run(page, server);
  } finally {
    server.releaseDocument();
    server.releaseModule();
    if (targetId !== null) await chrome.cdp.send('Target.closeTarget', {targetId}).catch(() => {});
    await server.close();
  }
}

// The talk's screen is listening, on one relay and one microphone.
async function assertTrialListening(page) {
  await until(() => page.evaluate(`${TRIAL_STATE} === 'listening'`), 'the talk to listen', 60000);
  await saveProofScreenshot(page);
  assert.equal(await page.evaluate(TAB_TALK_HIDDEN), false, 'the Talk panel shown');
  assert.equal(await page.evaluate(`window.__fake.sockets`), 1, 'one trial relay');
  assert.equal(await page.evaluate(`window.__fake.micStreams.length`), 1, 'one microphone');
}

for (const size of SIZES) {
  test(`several early taps on Talk at ${size.name} open it once`, async () => {
    await withTrialPage(size, {holdDocument: true}, async (page, server) => {
      await waitForTalkButton(page);
      for (let i = 0; i < 3; i++) await tapSelector(page, '#btn-talk', size.touch);
      await assertKeptTapHeld(page);
      server.releaseDocument();
      await assertTrialListening(page);
    });
  });

  test(`an early Talk tap then an early Chat tap at ${size.name} leaves Chat with the microphone off`, async () => {
    await withTrialPage(size, {holdDocument: true}, async (page, server) => {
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
    });
  });

  test(`an early Talk tap then a Chat tap while its modules load at ${size.name} leaves Chat with the microphone off`,
    async () => {
      const holdModule = '/static/features/talk/talk-trial-client.js';
      await withTrialPage(size, {holdDocument: true, holdModule}, async (page, server) => {
        await waitForTalkButton(page);
        await tapSelector(page, '#btn-talk', size.touch);
        await assertKeptTapHeld(page);
        server.releaseDocument();
        // The kept entry fires at the boot pass and its modules load; the client's fetch is held, so the entry is
        // still in flight when the Chat tap lands.
        await server.moduleArrived();
        await tapSelector(page, '#btn-chat', size.touch);
        server.releaseModule();
        await until(() => page.evaluate(`document.readyState === 'complete'`), 'the document to finish', 30000);
        await new Promise((resolve) => setTimeout(resolve, 500));
        await assertNoTalk(page);
        assert.equal(await page.evaluate(`document.getElementById('tab-chat')?.classList.contains('hidden')`), false,
          'the Chat panel shown');
      });
    });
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

test('a ?talk=1 address on another session opens the screen with the microphone off, and Start reaches listening',
  async () => {
  await withTrialPage(SIZES[0], {address: `/?session=${SESSION_ID}&talk=1`}, async (page) => {
    await until(() => page.evaluate(`SESSION_ID === '${TRIAL_SESSION}'
      && !document.getElementById('tab-talk').classList.contains('hidden')`), 'the trial screen', 30000);
    assert.equal(await page.evaluate(`window.__fake.micStreams.length + window.__fake.trialOpens`), 0);
    await tapSelector(page, '#talk-trial-toggle', false);
    await assertTrialListening(page);
  });
});

const TRIAL_STYLES = '/static/features/talk/talk-trial.css';
const SCRIPTS_LOADED = `typeof createTalkTrialClient === 'function' && typeof talkEnter === 'function'`;

for (const holdModule of ['/static/features/talk/talk-trial-client.js', TRIAL_STYLES]) {
  test(`a tap on Chat while ${path.basename(holdModule)} loads leaves the microphone off`, async () => {
    await withTrialPage(SIZES[0], {holdModule}, async (page, server) => {
      await tapSelector(page, '#btn-talk', false);
      await server.moduleArrived();
      // With the stylesheet held, it alone is outstanding.
      if (holdModule === TRIAL_STYLES) await until(() => page.evaluate(SCRIPTS_LOADED), 'the modules to load');
      await tapSelector(page, '#btn-chat', false);
      server.releaseModule();
      await until(() => page.evaluate(SCRIPTS_LOADED), 'the modules to load');
      await new Promise((resolve) => setTimeout(resolve, 300));
      assert.equal(await page.evaluate(`window.__fake.micStreams.length`), 0, 'the microphone never opened');
      assert.equal(await page.evaluate(TAB_TALK_HIDDEN), true);
    });
  });
}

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

test('on Android the Talk tab stays unshown until its stylesheet applies, and one tap then starts the talk', async () => {
  await withTrialPage(PHONE, {userAgent: ANDROID, holdModule: TRIAL_STYLES}, async (page, server) => {
    await page.evaluate(`window.__fake.micBlocked = true`);
    await tapSelector(page, '#btn-talk', true);
    await server.moduleArrived();
    await until(() => page.evaluate(SCRIPTS_LOADED), 'the modules to load');
    // Time for a tab that does not wait for the stylesheet to show.
    await new Promise((resolve) => setTimeout(resolve, 500));
    await saveProofScreenshot(page);
    assert.equal(await page.evaluate(TAB_TALK_HIDDEN), true, 'the Talk panel stays hidden without its stylesheet');
    server.releaseModule();
    await until(() => page.evaluate(`document.getElementById('talk-trial-notice')?.hidden === false`), 'the notice');
    await page.evaluate(`window.__fake.micBlocked = false`);
    await tapSelector(page, '#talk-trial-toggle', true);
    await until(() => page.evaluate(`${TRIAL_STATE} === 'listening'`), 'the trial to listen', 60000);
  });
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
// Each utterance sent to the front as, per audio frame, the starts in the delivered audio whose capture block of samples makes
// exactly that frame; `loud` holds the starts whose samples carry tone.
const SENT_AGAINST_MIC = `(() => {
  const {rate, quanta} = window.__mic;
  const size = TALK_CAPTURE_BLOCK;
  const first = quanta[0].frame;
  const delivered = new Float32Array(quanta.at(-1).frame - first + 128);
  for (const {frame, samples} of quanta) delivered.set(samples, frame - first);
  const starts = new Map();
  const loud = [];
  for (let at = 0; at + size <= delivered.length; at += 128) {
    const block = delivered.subarray(at, at + size);
    const frame = talkFloatToPcm16Base64(talkResample(block, rate, TALK_MIC_RATE));
    if (!starts.has(frame)) starts.set(frame, []);
    starts.get(frame).push(at);
    if (Math.hypot(...block) / Math.sqrt(size) > 0.01) loud.push(at);
  }
  const utterances = [];
  for (const {realtimeInput} of window.__fake.sent) {
    if (realtimeInput?.activityStart) utterances.push([]);
    const data = realtimeInput?.audio?.data;
    if (data) utterances.at(-1).push(starts.get(data) ?? []);
  }
  return {rate, size, loud, toneSamples: delivered.filter((x) => Math.abs(x) > 0.01).length, utterances};
})()`;

// Both halves whole, once and in order, and no front audio before the words ended. The front's frames are compared
// with the audio the microphone delivered, so silence the browser put into it passes, and a block that the page
// drops, repeats or reorders does not.
async function assertHeardWhole(page, end, label) {
  await until(() => page.evaluate(`window.__fake.playedAt.length > 0`), 'the answer', 20000);
  assert.ok((await page.evaluate('window.__fake.playedAt'))[0] > end, `no front audio before the words ended (${label})`);
  const {rate, size, loud, toneSamples, utterances} = await page.evaluate(SENT_AGAINST_MIC);
  assert.ok(toneSamples > 1.1 * rate, `the microphone delivered both halves: ${toneSamples / rate} s (${label})`);
  // The page cuts its capture blocks from one point; a tone block matches at one start only and gives it.
  const unique = utterances.flat().find((at) => at.length === 1 && loud.includes(at[0]));
  assert.ok(unique, `a tone frame of the delivered audio reached the front (${label})`);
  const phase = unique[0] % size;
  const sent = [];
  for (const [n, frames] of utterances.entries()) {
    const anchor = frames.findIndex((at) => at.length === 1);
    assert.ok(anchor >= 0, `utterance ${n} carries delivered audio (${label})`);
    const from = frames[anchor][0] - anchor * size;
    frames.forEach((at, i) => {
      assert.ok(at.includes(from + i * size), `utterance ${n} frame ${i} is not the next delivered block (${label})`);
      sent.push(from + i * size);
    });
  }
  const tone = loud.filter((at) => at % size === phase);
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

test('after a dropped utterance the page goes on listening, and the next utterance is answered', async () => {
  await withTrialPage(SIZES[0], {}, async (page) => {
    await tapSelector(page, '#btn-talk', false);
    await assertTrialListening(page);
    // The detector learns the quiet room first.
    await new Promise((resolve) => setTimeout(resolve, 1500));
    await page.evaluate(`window.__fake.front.dropNext = true; true`);
    await page.evaluate(sayTwoHalves(0));
    await until(() => page.evaluate(`window.__fake.front.dropNext === false`), 'the dropped utterance', 15000);
    await new Promise((resolve) => setTimeout(resolve, 1500));
    assert.equal(await page.evaluate(TRIAL_STATE), 'listening');
    assert.equal(await page.evaluate(`window.__fake.playedAt.length`), 0, 'no answer to the dropped one');
    await page.evaluate(sayTwoHalves(0));
    await until(() => page.evaluate(`${VOICE_LINES}.length >= 2`), 'the answer to the person', 15000);
    assert.deepEqual(await page.evaluate(VOICE_LINES), ['User: part1', 'Voice: answer1']);
    await saveProofScreenshot(page);
  });
});

test('an utterance dropped just before the connection is lost is not sent again after the reconnect', async () => {
  await withTrialPage(SIZES[0], {}, async (page) => {
    await tapSelector(page, '#btn-talk', false);
    await assertTrialListening(page);
    // The detector learns the quiet room first.
    await new Promise((resolve) => setTimeout(resolve, 1500));
    // The third audio frame of the utterance.
    await page.evaluate(`window.__fake.front.dropAndLose = 3; true`);
    await page.evaluate(sayTwoHalves(0));
    await until(() => page.evaluate(`window.__fake.sockets === 2`), 'the reconnect', 15000);
    await new Promise((resolve) => setTimeout(resolve, 3000));
    assert.deepEqual(await page.evaluate(`window.__fake.socket.frames.filter((frame) => frame.realtimeInput)`), []);
    await page.evaluate(sayTwoHalves(0));
    await until(() => page.evaluate(`${VOICE_LINES}.length >= 2`), 'the answer to the person', 15000);
    assert.deepEqual(await page.evaluate(VOICE_LINES), ['User: part1', 'Voice: answer1']);
  });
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

const RESULTS = `window.__fake.sent.map((frame) => frame.realtimeInput?.text).filter((text) => text?.startsWith('[回音]'))`;

// The opening note, a page of facts that changes while the front speaks, and one marked text of the back, in one talk.
test('a new talk opens with a note, sends a changed page while the front speaks, and hands over a marked text once',
  async () => {
    await withTrialPage(SIZES[0], {}, async (page) => {
      await page.evaluate(`window.__fake.instruction = 'rules'; window.__fake.front.answerMs = 6000; true`);
      await tapSelector(page, '#btn-talk', false);
      await assertTrialListening(page);
      const texts = `window.__fake.sent.map((frame) => frame.realtimeInput?.text).filter(Boolean)`;
      const updates = `window.__fake.sent.map((frame) => frame.contextUpdate?.systemInstruction.parts[0].text)
        .filter(Boolean)`;
      await until(() => page.evaluate(`${texts}.length === 1`), 'the opening note');
      await page.evaluate(`window.__fake.instruction = 'rules\\n\\nfacts two'; true`);
      await until(() => page.evaluate(`${updates}.length === 1`), 'the update', 15000);
      await new Promise((resolve) => setTimeout(resolve, 4000));
      assert.deepEqual(await page.evaluate(updates), ['rules\n\nfacts two']);
      // He speaks, and the back finishes one unmarked and one marked text.
      await page.evaluate(`window.__fake.front.answerMs = 1000; window.__fake.micGain.value = 0.5; true`);
      await new Promise((resolve) => setTimeout(resolve, 1000));
      await page.evaluate(`(() => {
        window.__fake.micGain.value = 0;
        const session = window.__fake.sessions.find((s) => s.id === '${TRIAL_SESSION}');
        for (const content of ['The glaze is picked.', 'TELL: The kiln is hot.']) {
          session.messages.push({role: 'assistant', content, answer: content, event_index: session.messages.length + 1,
            timestamp: new Date(Date.now() + session.messages.length).toISOString()},
          {role: 'separator', event_index: session.messages.length + 2});
        }
        return true;
      })()`);
      await until(() => page.evaluate(`${RESULTS}.length === 1`), 'the marked text', 20000);
      await new Promise((resolve) => setTimeout(resolve, 6000));
      assert.deepEqual(await page.evaluate(RESULTS), ['[回音]The kiln is hot.']);
      assert.equal(await page.evaluate(`${texts}.filter((text) => text === '[开场]').length`), 1);
      await saveProofScreenshot(page);
    });
  });

test('an item stored during a talk reaches the back within 20 s, and its sentence is played at a pause', async () => {
  await withTrialPage(SIZES[0], {}, async (page) => {
    await tapSelector(page, '#btn-talk', false);
    await assertTrialListening(page);
    await until(() => page.evaluate('window.__fake.looks > 0'), 'the look of the talk\'s start');
    await page.evaluate(`window.__fake.news = {session: '${TRIAL_SESSION}', item: 'Portrait or landscape?',
      sentence: 'TELL: The drawing job asks: portrait or landscape?'}; true`);
    const stored = Date.now();
    // The person talks on while the item comes, so the sentence has to wait for the pause.
    await page.evaluate(`window.__fake.micGain.value = 0.5; true`);
    await until(() => page.evaluate('window.__fake.news === null'), 'the item to reach the back', 20000);
    assert.ok(Date.now() - stored <= 20000);
    await new Promise((resolve) => setTimeout(resolve, 2000));
    const results = RESULTS;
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


// A picture-in-picture window the test can refuse, close and watch, and a page it can hide. `__order` takes the
// request beside RECORD_ORDER's microphone and context entries.
const FAKE_WINDOW = `if (location.href.startsWith('http')) {
  const fake = window.__window = {element: null, requests: 0, refuse: false};
  Object.defineProperty(document, 'pictureInPictureEnabled', {get: () => true});
  HTMLVideoElement.prototype.requestPictureInPicture = function () {
    fake.requests += 1;
    window.__order?.push('window');
    if (fake.refuse || !navigator.userActivation.isActive) {
      return Promise.reject(new DOMException('the synthetic window is refused', 'NotAllowedError'));
    }
    fake.element = this;
    return Promise.resolve({});
  };
  document.exitPictureInPicture = () => {
    const video = fake.element;
    fake.element = null;
    video.dispatchEvent(new Event('leavepictureinpicture'));
    return Promise.resolve();
  };
  fake.see = (state) => {
    Object.defineProperty(document, 'visibilityState', {configurable: true, get: () => state});
    document.dispatchEvent(new Event('visibilitychange'));
    return true;
  };
}`;

const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const RUNNING = `document.getElementById('talk-trial').classList.contains('running')`;
const LIVE_TRACKS = `window.__fake.micStreams.flatMap((s) => s.getTracks()).filter((t) => t.readyState === 'live').length`;

// An Android phone's talk, listening, with a tone in its microphone, its notes and polls counted.
async function withAndroidTalk({refuse = false} = {}, run) {
  const size = SIZES[1];
  await withTrialPage(size, {userAgent: ANDROID, seed: FAKE_WINDOW}, async (page) => {
    await page.evaluate(`window.__window.refuse = ${refuse}; true`);
    await tapSelector(page, '#btn-talk', size.touch);
    await until(() => page.evaluate(`${TRIAL_STATE} === 'listening'`), 'the talk to listen', 60000);
    await page.evaluate(`(() => {
      window.__fake.micGain.value = 0.3;
      window.__notes = [];
      const notes = window.talkNotes;
      window.talkNotes = (pitches) => { window.__notes.push(pitches); notes(pitches); };
      window.__polls = 0;
      const faked = window.fetch;
      window.fetch = (path, init) => {
        if (String(path).includes('/events')) window.__polls += 1;
        return faked(path, init);
      };
      return true;
    })()`);
    await run(page, size);
  });
}

test('with the window open a hidden page keeps its talk, and stopping the talk closes the window', async () => {
  await withAndroidTalk({}, async (page, size) => {
    const order = await page.evaluate('window.__order');
    assert.ok(order.indexOf('window') < order.indexOf('mic'), `the window is asked for first: ${order}`);
    await until(() => page.evaluate('window.__window.element !== null'), 'the window to open');
    // Quiet, then speech that starts behind the other app: its blocks go to the front.
    await page.evaluate('window.__fake.micGain.value = 0.001; true');
    await pause(2000);
    await page.evaluate(`window.__window.see('hidden')`);
    const counts = () => page.evaluate('[window.__fake.sent.length, window.__polls]');
    const [sent, polls] = await counts();
    await page.evaluate('window.__fake.micGain.value = 0.3; true');
    await until(async () => {
      const now = await counts();
      return now[0] > sent + 5 && now[1] > polls + 1;
    }, 'microphone blocks and polls behind another app', 15000);
    assert.equal(await page.evaluate(RUNNING), true, 'the talk goes on');
    assert.equal(await page.evaluate('window.__fake.socket.readyState'), 1, 'the connection stays');
    await page.evaluate(`window.__window.see('visible')`);
    await tapSelector(page, '#talk-trial-toggle', size.touch);
    await until(() => page.evaluate(`!${RUNNING} && window.__window.element === null`), 'the window to close');
    assert.equal(await page.evaluate(LIVE_TRACKS), 0, 'no microphone stays open');
    assert.deepEqual(await page.evaluate('window.__notes'), []);
  });
});

// Each note of a sound the page played, as 'falling' or 'rising' after the one before.
const shapes = (sounds) => sounds.map((pitches) => [pitches.length,
  pitches.every((pitch, i) => i === 0 || pitch < pitches[i - 1]) ? 'falling' : 'rising']);
const heardNotes = async (page) => shapes(await page.evaluate('window.__notes'));

test('a closed window ends the talk with three falling notes, and a lost connection sounds two', async () => {
  await withAndroidTalk({}, async (page) => {
    // The talk's own output carries the connection's notes: 120 ms each.
    await page.evaluate(`(() => {
      window.__connectionNotes = [];
      const start = AudioBufferSourceNode.prototype.start;
      AudioBufferSourceNode.prototype.start = function (...args) {
        if (this.buffer) window.__connectionNotes.push(Math.round(this.buffer.duration / 0.12 * 100) / 100);
        return start.apply(this, args);
      };
      const faked = window.fetch;
      window.fetch = (path, init) => (String(path) === '/api/voice/talk/trial'
        ? Promise.reject(new Error('no network')) : faked(path, init));
      window.__fake.socket.onclose({reason: 'the connection dropped'});
      return true;
    })()`);
    await until(() => page.evaluate('window.__connectionNotes.length > 0'), 'the notes for a lost connection', 15000);
    await pause(1000);
    assert.deepEqual(await page.evaluate('window.__connectionNotes'), [2]);
    assert.equal(await page.evaluate(RUNNING), true, 'the talk still tries');
    assert.deepEqual(await heardNotes(page), []);
  });
  await withAndroidTalk({}, async (page) => {
    await until(() => page.evaluate('window.__window.element !== null'), 'the window to open');
    await page.evaluate('document.exitPictureInPicture(); true');
    await pause(1500);
    assert.equal(await page.evaluate(RUNNING), true, 'closed in front: the talk goes on');
  });
  await withAndroidTalk({}, async (page) => {
    await until(() => page.evaluate('window.__window.element !== null'), 'the window to open');
    await page.evaluate(`window.__window.see('hidden') && (document.exitPictureInPicture(), true)`);
    await until(() => page.evaluate(`!${RUNNING}`), 'the talk to end', 15000);
    await until(() => page.evaluate('window.__fake.socket.readyState === 3'), 'the connection to close');
    await pause(500);
    assert.deepEqual(await heardNotes(page), [[3, 'falling']]);
    assert.equal(await page.evaluate(LIVE_TRACKS), 0, 'no microphone stays open');
  });
});

test('a refused window leaves a hidden page ending its talk as a desktop one does', async () => {
  await withAndroidTalk({refuse: true}, async (page) => {
    await page.evaluate(`window.__window.see('hidden')`);
    await until(() => page.evaluate(`!${RUNNING}`), 'the talk to end');
    assert.equal(await page.evaluate(LIVE_TRACKS), 0, 'no microphone stays open');
    assert.deepEqual(await heardNotes(page), [[3, 'falling']]);
    await page.evaluate(`window.__window.see('visible')`);
    await until(() => page.evaluate(`${TRIAL_STATE} === 'listening'`), 'the talk to start again', 30000);
  });
});

test('an ended or silenced microphone is opened again', async () => {
  await withAndroidTalk({}, async (page) => {
    await until(() => page.evaluate('window.__window.element !== null'), 'the window to open');
    const streams = () => page.evaluate('window.__fake.micStreams.length');
    const before = await streams();
    await page.evaluate(`window.__fake.micStreams.at(-1).getTracks()[0].dispatchEvent(new Event('ended')); true`);
    await until(async () => await streams() === before + 1, 'another microphone');
    assert.equal(await page.evaluate(RUNNING), true);
    // The fake microphone gives zeros at no gain.
    await page.evaluate(`window.__fake.micGain.value = 0; window.__window.see('hidden')`);
    await until(() => page.evaluate('window.__notes.length === 1'), 'the notes for a silent microphone', 15000);
    await page.evaluate(`window.__window.see('visible')`);
    await until(async () => await streams() === before + 2, 'the microphone after the silent one');
    await page.evaluate('window.__fake.micGain.value = 0.3; true');
    await until(() => page.evaluate('window.__notes.length === 2'), 'the notes for the microphone back', 15000);
    assert.deepEqual(await heardNotes(page), [[2, 'falling'], [2, 'rising']]);
    assert.equal(await page.evaluate(RUNNING), true);
    assert.equal(await page.evaluate(LIVE_TRACKS), 1, 'one microphone is open');
  });
});
