// ---------------------------------------------------------------------------
// The talk tab in a headless Chrome, at phone size, against a running CharlieBot server on a synthetic home.
// The session page's own code runs; the voice endpoint, the live socket, the microphone and the sessions the page
// reads are fakes injected before the page loads (fake-voice.js). The run opens a real open session other than the
// configured default, with the talk tab's `?talk=1` entry — no `from`, so the start screen waits for the press. The
// entry switches to the configured default session. The run takes each state the approved plan's screens show, writes
// one screenshot per state, and asserts the sends and the reads the states imply: the sends and the pending store must
// name the configured default session.
//
// Usage: CHARLIEBOT_TEST_CHROME_BIN=<chrome> TALK_ACCESS_KEY=<the server home's access key> \
//   node dev/talk-page/browser-check.mjs <server-base-url> <out-dir>
// Exit 0 when every check passes. The results go to <out-dir>/results-<W>x<H>.json; the screenshots to <out-dir>, named
// by state and size. size-shots.sh runs it at each of the landing rules' window sizes.
// ---------------------------------------------------------------------------
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import {configuredSessionId, renderedPage} from './talk-session.mjs';

const require = createRequire(import.meta.url);
const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const {launchChrome, stopChrome} = require(path.join(repo, 'web/tests/lib/browser_driver.js'));
const {Page} = await import(path.join(repo, 'dev/poor-network/chrome.mjs'));
const FAKE = require('./fake-voice.js');

const [base, outDir] = process.argv.slice(2);
if (!base || !outDir) throw new Error('usage: browser-check.mjs <server-base-url> <out-dir>');
const ACCESS_KEY = process.env.TALK_ACCESS_KEY;
fs.mkdirSync(outDir, {recursive: true});

// The size of this run. The landing rules' six window sizes (dev/window-sizes.json) each get one run through
// size-shots.sh, which sets TALK_CHECK_SIZE and TALK_CHECK_TOUCH. Run alone, the check is at phone size, 411 by 830, touch.
const [VIEW_W, VIEW_H] = (process.env.TALK_CHECK_SIZE || '411x830').split('x').map(Number);
const VIEW = {width: VIEW_W, height: VIEW_H};
const TOUCH = (process.env.TALK_CHECK_TOUCH ?? '1') === '1';
const checks = [];
const shots = [];
const consoleErrors = [];
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const OLD = '2026-12-16T08:00:00.000Z';
// The session the check opens (the synthetic home's first open row other than the default) and the configured default
// session the Talk tab opens and sends to. Both come from the server: no check names a session of its own.
let OPEN_SESSION = null;
let CONFIGURED_SESSION = null;

function check(name, ok, detail = '') {
  checks.push({name, ok: Boolean(ok), detail});
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? ` (${detail})` : ''}`);
}

async function waitFor(page, expression, what, ms = 20000) {
  const deadline = Date.now() + ms;
  for (;;) {
    if (await page.evaluate(expression)) return;
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await sleep(100);
  }
}

async function shot(page, name) {
  const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
  const file = path.join(outDir, `${name}-${VIEW.width}x${VIEW.height}.png`);
  fs.writeFileSync(file, Buffer.from(data, 'base64'));
  shots.push(name);
}

async function click(page, selector) {
  const at = await page.evaluate(`(() => {
    const r = document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect();
    return {x: r.x + r.width / 2, y: r.y + r.height / 2};
  })()`);
  await page.send('Input.dispatchMouseEvent', {type: 'mouseMoved', x: at.x, y: at.y, button: 'none', buttons: 0});
  await page.send('Input.dispatchMouseEvent', {type: 'mousePressed', x: at.x, y: at.y, button: 'left', buttons: 1, clickCount: 1});
  await page.send('Input.dispatchMouseEvent', {type: 'mouseReleased', x: at.x, y: at.y, button: 'left', buttons: 0, clickCount: 1});
}

// The state line's key, as the page sets it on the screen.
const stateKey = `document.getElementById('talk-state').dataset.key`;

// The sessions the page's talk reads: the open session itself (its events are faked empty, so the chat column stays
// quiet) and one session that gets a new reply after the page starts.
function sessions() {
  return [
    {id: OPEN_SESSION, name: 'Open session', unread: false, messages: []},
    {id: CONFIGURED_SESSION, name: 'Default session', unread: false, messages: []},
    {id: 'bench-1', name: 'Benchmark', unread: false,
      messages: [{event_index: 1, role: 'web_reply', content: 'Earlier run finished.', timestamp: OLD}]},
  ];
}

const frame = (object) => JSON.stringify(object);
// One utterance as the voice service sends it: its start, one final delta per word or two, then its stop. A string is
// cut after each word or run of spaces; an array names the pieces.
const transcript = (id, source, said) => [
  {event_type: 'output.transcript.start', transcript_id: id, source},
  ...(Array.isArray(said) ? said : said.match(/\s*[^\s]+/g))
    .map((text) => ({event_type: 'output.transcript.delta', transcript_id: id, transcription_type: 'final', text})),
  {event_type: 'output.transcript.stop', transcript_id: id},
];

async function say(page, id, source, said) {
  // What the person says reaches the microphone first, which is how the voice service comes to hear it.
  if (source === 'user') await page.evaluate('window.__voice().then(() => true)');
  for (const f of transcript(id, source, said)) await page.evaluate(`window.__emit(${JSON.stringify(f)}); true`);
}
// Audible model audio: silence is not speech, so a reply is read to its end only on audible output.
const SPEECH_CHUNK = Buffer.from(Int16Array.from({length: 480}, (_, i) => (i % 2 ? 3000 : -3000)).buffer).toString('base64');

// The first open session of the synthetic home other than the configured default, through the server's own tree route
// with the login cookie. The page opens it; the Talk tab's sends must still reach the configured default session.
async function openSessionId() {
  if (!ACCESS_KEY) throw new Error('TALK_ACCESS_KEY must hold the access key of the server home');
  const response = await fetch(`${base}/api/sessions/tree?limit=200`,
    {headers: {cookie: `charliebot_access_key=${ACCESS_KEY}`}});
  if (!response.ok) throw new Error(`the session tree answered ${response.status}`);
  const body = await response.json();
  const row = body.items.find((item) => item.task_state === 'open' && item.id !== CONFIGURED_SESSION);
  if (!row) throw new Error('the synthetic home lists no open session other than the configured default');
  return row.id;
}

// The session page with the talk tab open on its start screen: `?talk=1` without a `from` is an entry that never
// auto-starts, so every run presses the toggle itself.
async function openTalk(chrome, tokenFails) {
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(chrome.cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  // The server's login is its access key, sent as the login cookie. The key is read from the environment, not the code.
  if (!ACCESS_KEY) throw new Error('TALK_ACCESS_KEY must hold the access key of the server home');
  await page.send('Network.setCookie', {name: 'charliebot_access_key', value: ACCESS_KEY, url: base});
  await page.send('Emulation.setDeviceMetricsOverride', {...VIEW, deviceScaleFactor: 1, mobile: TOUCH});
  await page.send('Emulation.setTouchEmulationEnabled', {enabled: TOUCH});
  // The seed is set before the page's scripts run, so the session list and the page's first poll see these sessions.
  // The page's fetch wrapper and socket read the key from localStorage; the cookie serves the navigation only, and
  // without the stored key the auth overlay covers the tab and takes every click.
  const seed = `if (location.href.startsWith('http')) {
    localStorage.setItem('charliebot_access_key', ${JSON.stringify(ACCESS_KEY)});
    window.__fake.sessions = ${JSON.stringify(sessions())}; window.__fake.tokenFails = ${tokenFails};
    window.__fake.pageSession = ${JSON.stringify(CONFIGURED_SESSION)};
  }`;
  await page.send('Page.addScriptToEvaluateOnNewDocument', {source: FAKE + seed});
  await page.send('Page.navigate',
    {url: `${base}/?session=${encodeURIComponent(OPEN_SESSION)}&talk=1`});
  await waitFor(page, `document.getElementById('tab-talk')
    && !document.getElementById('tab-talk').classList.contains('hidden')
    && document.getElementById('talk-toggle').textContent.length > 0`,
    'the talk tab to open on its start screen');
  return page;
}

// The home page at this size: the talk card is there, and its href is the session page's talk entry.
async function runHome(chrome) {
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(chrome.cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  await page.send('Network.setCookie', {name: 'charliebot_access_key', value: ACCESS_KEY, url: base});
  await page.send('Emulation.setDeviceMetricsOverride', {...VIEW, deviceScaleFactor: 1, mobile: TOUCH});
  await page.send('Emulation.setTouchEmulationEnabled', {enabled: TOUCH});
  // The home page's own auth overlay reads the same stored key; without it the card shot would show the lock screen.
  await page.send('Page.addScriptToEvaluateOnNewDocument', {source:
    `if (location.href.startsWith('http')) localStorage.setItem('charliebot_access_key', ${JSON.stringify(ACCESS_KEY)});`});
  await page.send('Page.navigate', {url: `${base}/home`});
  await waitFor(page, `document.readyState === 'complete' && document.querySelectorAll('a[href*="talk=1"]').length >= 1`,
    'the home page with its talk card');
  check('the home page shows the talk card, which opens the session page in talk mode', await page.evaluate(
    `document.querySelector('a[href*="talk=1"]').getAttribute('href').includes('talk=1')`));
  await page.evaluate(`document.querySelector('a[href*="talk=1"]').scrollIntoView({block: 'center'}); true`);
  await sleep(200);
  await shot(page, 'home');
  await page.send('Page.navigate', {url: 'about:blank'});
}

async function runPageA(chrome) {
  const page = await openTalk(chrome, 0);
  await shot(page, 'start');

  await click(page, '#talk-toggle');
  await waitFor(page, `window.__fake.socket !== null && window.__fake.sent.some((f) => f.event_type === 'interaction.connect')`,
    'the live socket to send its connect frame');
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);
  await waitFor(page, `${stateKey} === 'listening'`, 'the listening state');
  check('the running screen keeps the parked line in view', await page.evaluate(
    `document.getElementById('talk-parked-note').getClientRects().length > 0`
      + ` && document.getElementById('talk-parked-note').textContent.includes('parked')`));
  check('a press on the start button opens one live session with text and context only',
    await page.evaluate(`JSON.stringify(Object.keys(window.__fake.lastTalkBody).sort()) === '["context","text"]' && window.__fake.tokens === 1`));
  await shot(page, 'listening');

  // The model proposes the person's words through its call. The page says them back itself; the model's own words are
  // neither played nor logged.
  const said = 'Re-run last night benchmark on another machine.';
  const readback = 'The benchmark has passed. Say yes to send it.';
  await say(page, 'u1', 'user', said);
  await say(page, 'm1', 'model', readback);
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'function_call', name: 'send_to_chief',
    arguments: {text: said}, call_id: 'c1'})}); true`);
  await waitFor(page, `${stateKey} === 'waiting'`, 'the waiting state');
  const spokenLine = await page.evaluate(
    `window.TALK_TABLE.sentences.lead + ${JSON.stringify(said)} + ' ' + window.TALK_TABLE.sentences.confirm`);
  const logged = `[...document.querySelectorAll('#talk-log li')].map((li) => li.lastElementChild.textContent)`;
  await waitFor(page, `${logged}.includes(${JSON.stringify(spokenLine)})`, 'the speech of the waiting message');
  check('the page asks for the speech of the exact proposed text and logs what it said, not the model\'s words',
    await page.evaluate(`window.__fake.spoken.join() === ${JSON.stringify(said)}
      && !${logged}.includes(${JSON.stringify(readback)})`));
  check('a said-back text waits for the yes: nothing reaches the chief yet',
    await page.evaluate(`window.__fake.chat.length === 0`));
  await shot(page, 'saying-back');

  // The yes sends the text once, with the two sentences the page adds.
  await say(page, 'u2', 'user', 'Yes.');
  await waitFor(page, `window.__fake.chat.length === 1`, 'the one chief message');
  const body = await page.evaluate(`window.__fake.chat[0]`);
  const voiceSentence = await page.evaluate(`window.TALK_TABLE.sentences.voice`);
  check('the yes sends one chief message holding the words and the voice sentence',
    body.session === CONFIGURED_SESSION && body.body.content.startsWith(said) && body.body.content.includes(voiceSentence)
      && body.body.input_mode === 'voice' && /^[0-9a-f]{16}$/.test(body.body.request_id), JSON.stringify(body.body.content));
  await say(page, 'u3', 'user', 'Yes.');
  await sleep(300);
  check('a second yes sends nothing more', await page.evaluate(`window.__fake.chat.length === 1`));

  // A proposal with an approval word never reaches the chief, whatever the model proposes.
  const risky = 'Take off the plan now.';
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'function_call', name: 'send_to_chief',
    arguments: {text: risky}, call_id: 'c2'})}); true`);
  await waitFor(page, `${stateKey} === 'refused'`, 'the refused state');
  await say(page, 'u4', 'user', 'Yes.');
  await sleep(300);
  check('an approval word is refused on the page and never reaches the chief',
    await page.evaluate(`window.__fake.chat.length === 1`));

  // A yes the network cannot carry stays on the phone under its request id. The recovered send carries that same id
  // once, and the store is cleared only then.
  const queued = 'Ask for the queue length.';
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'function_call', name: 'send_to_chief',
    arguments: {text: queued}, call_id: 'c3'})}); true`);
  await waitFor(page, `${stateKey} === 'waiting'`, 'the waiting state for the queued send');
  await waitFor(page, `window.__fake.spoken.includes(${JSON.stringify(queued)})`, 'the speech of the queued message');
  const sentBefore = await page.evaluate(`window.__fake.chat.length`);
  await page.evaluate(`window.__fake.chatDown = true; true`);
  await say(page, 'u5', 'user', 'Yes.');
  const storeOf = `readPendingSends(${JSON.stringify(CONFIGURED_SESSION)})`;
  await waitFor(page, `${storeOf}.length === 1`, 'the stored send while the network is down');
  const storedId = await page.evaluate(`${storeOf}[0].request_id`);
  check('a yes the network cannot carry stays on the phone and reaches no one yet',
    /^[0-9a-f]{16}$/.test(storedId) && await page.evaluate(`window.__fake.chat.length === ${sentBefore}`), storedId);
  await page.evaluate(`window.__fake.chatDown = false; true`);
  await waitFor(page, `window.__fake.chat.length === ${sentBefore + 1} && ${storeOf}.length === 0`,
    'the recovered send and the cleared store', 40000);
  const recovered = await page.evaluate(`window.__fake.chat.slice(${sentBefore})`);
  check('the recovered send carries the stored request id once, as a voice message, and clears the store',
    recovered.length === 1 && recovered[0].body.request_id === storedId && recovered[0].body.input_mode === 'voice',
    JSON.stringify(recovered.map((c) => c.body.request_id)));

  // The chat tab hides the talk: its microphone stops at once. The talk tab shows it again on a visible page, and the
  // microphone starts again on a new stream.
  const liveMic = `window.__fake.micStreams[window.__fake.micStreams.length - 1].getAudioTracks()[0].readyState`;
  await click(page, '#btn-chat');
  await waitFor(page, `${stateKey} === 'paused'`, 'the paused state once the chat tab shows');
  check('the chat tab pauses the talk and stops its microphone', await page.evaluate(`${liveMic} === 'ended'`));
  await click(page, '#btn-talk');
  await waitFor(page, `${stateKey} === 'listening'`, 'the listening state once the talk tab shows again');
  check('the talk tab resumes the talk and opens the microphone again', await page.evaluate(`${liveMic} === 'live'`));
  // The resumed listening connection connects like the first one; the reads below need it ready.
  await waitFor(page, `window.__fake.socket !== null && window.__fake.socket.frames.some((f) => f.event_type === 'interaction.connect')`,
    'the resumed connection to send its connect frame');
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);

  // A new reply from the benchmark session arrives while listening; the page reads it, then marks it read.
  const socketsBefore = await page.evaluate(`window.__fake.sockets`);
  await page.evaluate(`window.__fake.sessions.find((s) => s.id === 'bench-1').messages.push({event_index: 2, role: 'web_reply',
    content: 'Benchmark finished. It took 38 minutes.', timestamp: new Date().toISOString()});
    window.__fake.sessions.find((s) => s.id === 'bench-1').unread = true; true`);
  // The reading opens a new socket. A quiet listening connection can reopen first (it is closed after its quiet
  // time), so each new socket is answered in turn until the page shows the reading.
  let answered = socketsBefore;
  const readingDeadline = Date.now() + 30000;
  while ((await page.evaluate(stateKey)) !== 'reading') {
    if (Date.now() > readingDeadline) throw new Error('timed out waiting for the reading state after its connection');
    const sockets = await page.evaluate(`window.__fake.sockets`);
    const connects = sockets > answered
      && await page.evaluate(`window.__fake.socket.frames.some((f) => f.event_type === 'interaction.connect')`);
    if (connects) {
      answered = sockets;
      await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);
    }
    await sleep(100);
  }
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'output.audio.append', data: SPEECH_CHUNK})}); true`);
  const reading = await page.evaluate(`window.__fake.lastTalkBody`);
  check('a reply is read with its session name first, and the context holds the recent talk',
    reading.text.startsWith('Benchmark: Benchmark finished') && reading.context.length > 0, reading.text.slice(0, 60));
  check('the refusal notice is gone once the reply is read', await page.evaluate(
    `document.getElementById('talk-notice').hidden === true`));
  await waitFor(page, `window.__fake.reads.includes('bench-1')`, 'the reply to be marked read', 30000);
  check('the session is marked read only after its reply was spoken', await page.evaluate(`window.__fake.reads.join() === 'bench-1'`));

  await click(page, '#talk-toggle');
  await waitFor(page, `${stateKey} === 'idle'`, 'the idle state after the end');
  await page.send('Page.navigate', {url: 'about:blank'});
}

// A yes that sends nothing says so: with nothing waiting, and with a message that appeared after the yes had begun,
// which stays waiting.
async function runYesSentNothing(chrome) {
  const page = await openTalk(chrome, 0);
  await click(page, '#talk-toggle');
  await waitFor(page, `window.__fake.socket !== null && window.__fake.sent.some((f) => f.event_type === 'interaction.connect')`,
    'the live socket to send its connect frame');
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);
  await waitFor(page, `${stateKey} === 'listening'`, 'the listening state');
  const noticeIs = (key) => `document.getElementById('talk-notice').hidden === false
    && document.getElementById('talk-notice').textContent === TALK_SCREEN.notice.${key}`;
  await say(page, 'u1', 'user', 'Yes.');
  await waitFor(page, noticeIs('yesSentNothing'), 'the sent-nothing line');
  check('a yes with nothing waiting says it sent nothing', await page.evaluate(`window.__fake.chat.length === 0`));
  await shot(page, 'yes-sent-nothing');

  const [start, delta, stop] = transcript('u2', 'user', ['Yes.']);
  for (const f of [start, delta, {event_type: 'function_call', name: 'send_to_chief',
    arguments: {text: 'Re-run last night benchmark on another machine.'}, call_id: 'c1'}, stop]) {
    await page.evaluate(`window.__emit(${JSON.stringify(f)}); true`);
  }
  await waitFor(page, noticeIs('yesStillWaiting'), 'the still-waiting line');
  check('a yes begun before the message appeared sends nothing and leaves it waiting',
    await page.evaluate(`window.__fake.chat.length === 0 && ${stateKey} === 'waiting'`));
  await shot(page, 'yes-still-waiting');
  await page.send('Page.navigate', {url: 'about:blank'});
}

// The yes is judged on the whole utterance: split words that only start like a yes send nothing.
async function runYesFragments(chrome) {
  const cases = [['对'], ['对，先别发'], ['对', '，', '先别发'], ['对,', ' 先', ' 别发'], ['不', ' 对'], ['不对'], ['对', '不起'],
    ['yes', ' but not now']];
  for (const [n, parts] of cases.entries()) {
    const page = await openTalk(chrome, 0);
    await click(page, '#talk-toggle');
    await waitFor(page, `window.__fake.socket !== null && window.__fake.sent.some((f) => f.event_type === 'interaction.connect')`,
      'the live socket to send its connect frame');
    await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);
    await waitFor(page, `${stateKey} === 'listening'`, 'the listening state');
    await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'function_call', name: 'send_to_chief',
      arguments: {text: 'Re-run last night benchmark on another machine.'}, call_id: 'c1'})}); true`);
    await waitFor(page, `${stateKey} === 'waiting'`, 'the waiting state');
    await waitFor(page, `document.querySelectorAll('#talk-log li').length === 1`, 'the speech of the waiting message');
    await say(page, `u${n}`, 'user', parts);
    await sleep(300);
    const sent = await page.evaluate('window.__fake.chat.length');
    const spoken = await page.evaluate(`[...document.querySelectorAll('#talk-log li')]
      .filter((li) => li.querySelector('.who').textContent === 'You').map((li) => li.lastElementChild.textContent)`);
    const want = parts.length === 1 && parts[0] === '对' ? 1 : 0;
    check(`the words ${JSON.stringify(parts)} send ${want} and make one log line`,
      sent === want && spoken.length === 1 && spoken[0] === parts.join('').trim(), `sent ${sent}; ${JSON.stringify(spoken)}`);
    await page.send('Page.navigate', {url: 'about:blank'});
  }
}

// A log of several long Chinese utterances, then a message that waits: the screen the driver sees mid-talk.
async function runLongLog(chrome) {
  const page = await openTalk(chrome, 0);
  await click(page, '#talk-toggle');
  await waitFor(page, `window.__fake.socket !== null && window.__fake.sent.some((f) => f.event_type === 'interaction.connect')`,
    'the live socket to send its connect frame');
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);
  await waitFor(page, `${stateKey} === 'listening'`, 'the listening state');
  const asked = '帮我看一下昨晚的测速跑完了没有，如果跑完了就把结果整理成一张表，再和上周的数字对比一下，变慢超过百分之五的那几项单独列出来。';
  const answered = '好的。昨晚的测速已经跑完，一共十二项，其中两项比上周慢了百分之七左右，原因还在查，我可以让它换一台机器重跑一遍确认。';
  const pieces = (text) => text.match(/.{1,3}/g);
  for (const n of [1, 2]) {
    await say(page, `u${n}`, 'user', pieces(asked));
    await say(page, `m${n}`, 'model', pieces(answered));
  }
  check('each long utterance is one line of the log, and the model\'s words enter none', await page.evaluate(
    `document.querySelectorAll('#talk-log li').length === 2`));
  await shot(page, 'long-log');
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'function_call', name: 'send_to_chief',
    arguments: {text: asked}, call_id: 'c5'})}); true`);
  await waitFor(page, `${stateKey} === 'waiting'`, 'the waiting state');
  await shot(page, 'long-log-waiting');
  await page.send('Page.navigate', {url: 'about:blank'});
}

// One session's read fails when the page starts: the notice names that session and the cause, and the page goes on
// with the other sessions.
async function runPageC(chrome) {
  const page = await openTalk(chrome, 0);
  await page.evaluate(`window.__fake.eventsFail = 'bench-1'; true`);
  await click(page, '#talk-toggle');
  await waitFor(page, `document.getElementById('talk-notice').hidden === false`, 'the notice of the failed read', 30000);
  check('a failed read names its session and its cause on the screen', await page.evaluate(
    `document.getElementById('talk-notice').textContent.includes('Benchmark') && document.getElementById('talk-notice').textContent.includes('synthetic read failure')`));
  await shot(page, 'read-failed');
  await page.send('Page.navigate', {url: 'about:blank'});
}

async function runPageB(chrome) {
  const page = await openTalk(chrome, 1);
  await click(page, '#talk-toggle');
  await waitFor(page, `${stateKey} === 'offline'`, 'the offline state after a failed token');
  check('a failed token shows a line on the screen with a retry', await page.evaluate(
    `document.getElementById('talk-notice').hidden === false && document.getElementById('talk-retry').hidden === false`));
  await shot(page, 'offline');
  const socketsBefore = await page.evaluate(`window.__fake.sockets`);
  await click(page, '#talk-retry');
  await waitFor(page, `window.__fake.sockets > ${socketsBefore} && window.__fake.socket.frames.some((f) => f.event_type === 'interaction.connect')`,
    'the retried connection to send its connect frame', 30000);
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);
  await waitFor(page, `${stateKey} === 'listening'`, 'the listening state after the retry', 30000);
  check('the retry opens the session again', await page.evaluate(`window.__fake.tokens === 2`));
  await page.send('Page.navigate', {url: 'about:blank'});
}

// The voice service refuses the first connection while the person speaks: the page connects again by itself, and the one
// sentence is read back without a second utterance.
async function runRefusedFirst(chrome) {
  const page = await openTalk(chrome, 0);
  await click(page, '#talk-toggle');
  await waitFor(page, `window.__fake.socket !== null && window.__fake.sent.some((f) => f.event_type === 'interaction.connect')`,
    'the live socket to send its connect frame');
  // The page hears a second of quiet before the sentence.
  await sleep(1000);
  await page.evaluate('window.__voice().then(() => true)');
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'error', error: {message: 'synthetic refusal'}})}); true`);
  await waitFor(page, `${stateKey} === 'connecting'`, 'the connecting state after the refusal');
  check('a refused first connection shows connecting with no notice', await page.evaluate(
    `document.getElementById('talk-notice').hidden === true`));
  await shot(page, 'connecting');
  await waitFor(page, `window.__fake.sockets === 2 && window.__fake.socket.frames.some((f) => f.event_type === 'interaction.connect')`,
    'the second connection to send its connect frame');
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);
  const loud = await page.evaluate(`window.__fake.socket.frames.filter((f) => f.event_type === 'input.audio.append'
    && [...atob(f.data)].some((c) => c.charCodeAt(0) !== 0)).length`);
  check('the second connection gets the audio of the sentence', loud > 0, `${loud} frames with sound`);
  const said = 'Re-run last night benchmark on another machine.';
  for (const f of transcript('u1', 'user', said)) await page.evaluate(`window.__emit(${JSON.stringify(f)}); true`);
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'function_call', name: 'send_to_chief',
    arguments: {text: said}, call_id: 'c1'})}); true`);
  await waitFor(page, `window.__fake.spoken.includes(${JSON.stringify(said)}) && ${stateKey} === 'waiting'`,
    'the sentence to be read back');
  check('after a refused first connection the sentence is read back without a second utterance', true);
  await page.send('Page.navigate', {url: 'about:blank'});
}

// A fresh page with one reply: the reading state is shown with nothing earlier in the log.
async function runCleanReading(chrome) {
  const page = await openTalk(chrome, 0);
  await click(page, '#talk-toggle');
  await waitFor(page, `window.__fake.socket !== null && window.__fake.sent.some((f) => f.event_type === 'interaction.connect')`,
    'the live socket to send its connect frame');
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);
  await waitFor(page, `${stateKey} === 'listening'`, 'the listening state');
  const socketsBefore = await page.evaluate(`window.__fake.sockets`);
  await page.evaluate(`window.__fake.sessions.find((s) => s.id === 'bench-1').messages.push({event_index: 2, role: 'web_reply',
    content: 'Benchmark finished. It took 38 minutes.', timestamp: new Date().toISOString()});
    window.__fake.sessions.find((s) => s.id === 'bench-1').unread = true; true`);
  await waitFor(page, `window.__fake.sockets > ${socketsBefore} && window.__fake.socket.frames.some((f) => f.event_type === 'interaction.connect')`,
    'the reading connection to open and send its connect frame');
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);
  await waitFor(page, `${stateKey} === 'reading'`, 'the reading state after its connection');
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'output.audio.append', data: SPEECH_CHUNK})}); true`);
  await sleep(300);
  check('the clean reading shows the reading state with the reply in the log', await page.evaluate(
    `${stateKey} === 'reading' && document.getElementById('talk-log').children.length === 1`));
  await shot(page, 'reading');
  await click(page, '#talk-toggle');
  await waitFor(page, `${stateKey} === 'idle'`, 'the idle state after the end');
  await page.send('Page.navigate', {url: 'about:blank'});
}

// A fresh page where the model proposes a text with an approval word: the refused state, with nothing earlier in the log.
async function runCleanRefused(chrome) {
  const page = await openTalk(chrome, 0);
  await click(page, '#talk-toggle');
  await waitFor(page, `window.__fake.socket !== null && window.__fake.sent.some((f) => f.event_type === 'interaction.connect')`,
    'the live socket to send its connect frame');
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);
  await waitFor(page, `${stateKey} === 'listening'`, 'the listening state');
  const risky = 'Take off the plan now.';
  await say(page, 'm1', 'model', `${risky} Say yes to send it.`);
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'function_call', name: 'send_to_chief',
    arguments: {text: risky}, call_id: 'c3'})}); true`);
  await waitFor(page, `${stateKey} === 'refused'`, 'the refused state');
  check('the clean refusal sends nothing to the chief', await page.evaluate(`window.__fake.chat.length === 0`));
  await shot(page, 'refused');
  await click(page, '#talk-toggle');
  await waitFor(page, `${stateKey} === 'idle'`, 'the idle state after the end');
  await page.send('Page.navigate', {url: 'about:blank'});
}

// A proposal waits, and the connection then stays quiet: the page closes it, the waiting label
// goes, and the screen says the words were not sent. The sent count stays at zero, so a later
// yes has no proposal to send.
async function runNotSent(chrome) {
  const page = await openTalk(chrome, 0);
  await click(page, '#talk-toggle');
  await waitFor(page,
    `window.__fake.socket !== null && window.__fake.sent.some((f) => f.event_type === 'interaction.connect')`,
    'the live socket to send its connect frame');
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'interaction.connected'})}); true`);
  await waitFor(page, `${stateKey} === 'listening'`, 'the listening state');
  const said = 'Move the benchmark to another machine.';
  await say(page, 'm1', 'model', `${said} Say yes to send it.`);
  await page.evaluate(`window.__emit(${JSON.stringify({event_type: 'function_call', name: 'send_to_chief',
    arguments: {text: said}, call_id: 'c4'})}); true`);
  await waitFor(page, `${stateKey} === 'waiting'`, 'the waiting state');
  // No speech follows, so the page closes the quiet connection after its quiet time.
  await waitFor(page, `${stateKey} === 'listening' && document.getElementById('talk-notice').hidden === false`,
    'the listening state with the not-sent line after the quiet close', 30000);
  check('a quiet close takes the waiting label off and shows the not-sent line', await page.evaluate(
    `${stateKey} === 'listening' && document.getElementById('talk-notice').textContent.length > 0`));
  check('a quiet close sends nothing to the chief', await page.evaluate(`window.__fake.chat.length === 0`));
  await shot(page, 'not-sent');
  await page.send('Page.navigate', {url: 'about:blank'});
}

const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'talk-page-check-'));
let chrome = null;
try {
  CONFIGURED_SESSION = configuredSessionId(await renderedPage(base, ACCESS_KEY, '/'));
  OPEN_SESSION = await openSessionId();
  chrome = await launchChrome(profileDir, `${VIEW.width},${VIEW.height}`);
  const errorListener = (message) => {
    if (message.method === 'Runtime.exceptionThrown') {
      consoleErrors.push(`exception: ${message.params.exceptionDetails.exception?.description ?? message.params.exceptionDetails.text}`);
    }
    if (message.method === 'Runtime.consoleAPICalled' && message.params.type === 'error') {
      consoleErrors.push(`console.error: ${message.params.args.map((a) => a.value ?? a.description).join(' ')}`);
    }
  };
  chrome.cdp.onMessage(errorListener);
  await runHome(chrome);
  await runPageA(chrome);
  await runPageB(chrome);
  await runPageC(chrome);
  await runRefusedFirst(chrome);
  await runCleanReading(chrome);
  await runCleanRefused(chrome);
  await runNotSent(chrome);
  await runYesSentNothing(chrome);
  await runYesFragments(chrome);
  await runLongLog(chrome);
} finally {
  if (chrome) await stopChrome(chrome);
  fs.rmSync(profileDir, {recursive: true, force: true});
}
// The failures are injected on purpose, and the page logs them as errors; any other error fails the run.
const SYNTHETIC = ['synthetic token failure', 'synthetic read failure', 'synthetic refusal'];
const injected = consoleErrors.filter((line) => SYNTHETIC.some((text) => line.includes(text)));
const unexpected = consoleErrors.filter((line) => !SYNTHETIC.some((text) => line.includes(text)));
check('no uncaught exception or console error on the page, other than the injected failures', unexpected.length === 0,
  unexpected.join(' | '));
fs.writeFileSync(path.join(outDir, `results-${VIEW.width}x${VIEW.height}.json`),
  JSON.stringify({base, view: VIEW, touch: TOUCH, shots, checks, consoleErrors: unexpected,
    injectedConsoleErrors: injected.length}, null, 2));
const failed = checks.filter((c) => !c.ok);
console.log(`${checks.length - failed.length} of ${checks.length} checks passed; screenshots: ${shots.join(', ')}`);
process.exit(failed.length ? 1 : 0);
