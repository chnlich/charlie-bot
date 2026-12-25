// The release update click path: the stored new-version page switches in once its background warm lands, the
// button holds a preparing state meanwhile, and every failure falls back to today's reload.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const UPDATE_SOURCE = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'release-update.js'), 'utf8');
const RELOAD_SOURCE = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'release-reload.js'), 'utf8');

const settled = () => new Promise((resolve) => setImmediate(resolve));

// One page harness: the real release-reload.js and release-update.js over stubbed page globals. warmReleaseShell
// answers from a queue the test settles, so a warm's timing is the test's to choose, and setTimeout records each
// armed timer so the test fires the wait's limit itself. The version the server last reported is websocket.js's
// state; the stub mirrors its note/read pair.
function buildPage({sw = true, href = 'http://localhost:8000/?session=session-a'} = {}) {
  const warmCalls = [];
  const warmSettles = [];
  const replaced = [];
  const reloaded = [];
  const drafts = [];
  const listeners = new Map();
  const elements = new Map();
  const fields = [];
  const frames = [];
  const timers = [];
  let reportedVersion = null;
  const context = {
    STATIC_ASSET_VERSION: 'v1',
    SESSION_ID: 'session-a',
    URL,
    URLSearchParams,
    CustomEvent,
    console,
    location: {href, replace: (url) => replaced.push(url)},
    history: {replaceState: () => {}},
    navigator: sw ? {serviceWorker: {}} : {},
    setTimeout: (fn, ms) => {
      const timer = {fn, ms, cleared: false};
      timers.push(timer);
      return timer;
    },
    clearTimeout: (timer) => {
      if (timer) timer.cleared = true;
    },
    window: {addEventListener: () => {}},
    document: {
      getElementById: (id) => elements.get(id) ?? null,
      querySelectorAll: (selector) => (selector === 'iframe' ? frames : fields),
      addEventListener: (type, listener) => listeners.set(type, [...(listeners.get(type) || []), listener]),
      dispatchEvent: (event) => {
        for (const listener of listeners.get(event.type) || []) listener(event);
        return true;
      },
    },
    offlineShellSupported: () => sw,
    warmReleaseShell: (version) => {
      warmCalls.push(version);
      return new Promise((resolve, reject) => warmSettles.push({version, resolve, reject}));
    },
    saveDraftNow: () => drafts.push('save'),
    sessionStorage: (() => {
      const data = new Map();
      return {
        getItem: (key) => data.get(key) ?? null,
        setItem: (key, value) => data.set(key, String(value)),
        removeItem: (key) => data.delete(key),
      };
    })(),
    noteServerAssetVersion: (version) => {
      if (typeof version === 'string' && version !== '') reportedVersion = version;
    },
    lastServerAssetVersion: () => reportedVersion,
  };
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(RELOAD_SOURCE, context, {filename: 'release-reload.js'});
  vm.runInContext(UPDATE_SOURCE, context, {filename: 'release-update.js'});
  // The reload path is recorded, not run: its service-worker dance is offline_shell_page.test.js's coverage.
  context.reloadPastStoredShell = () => reloaded.push('reload');
  const fireMismatch = (peerVersion, kind = 'stale_asset') => context.document.dispatchEvent(
      new CustomEvent('charliebot:version-mismatch', {detail: {cause: kind, peer_version: peerVersion}}));
  const settleWarm = async (index, reply) => {
    const settle = warmSettles[index];
    if (reply instanceof Error) settle.reject(reply);
    else settle.resolve(reply);
    await settled();
    await settled();
  };
  // Fires every armed timer once, as the page's clock would at each deadline; a cleared timer never fires.
  const fireTimers = () => {
    for (const timer of timers) {
      if (timer.cleared) continue;
      timer.cleared = true;
      timer.fn();
    }
  };
  return {context, warmCalls, warmSettles, replaced, reloaded, drafts, elements, fields, frames, timers, fireMismatch,
    settleWarm, fireTimers};
}

function updateButton() {
  return {disabled: false, textContent: 'Update now', style: {}};
}

test('a version mismatch warms the peer shell once however many checks report it', async () => {
  const page = buildPage();
  page.fireMismatch('v2');
  page.fireMismatch('v2');
  page.fireMismatch('v3');
  await settled();

  assert.deepEqual(page.warmCalls, ['v2', 'v3']);
});

test('a click while the warm runs prepares the button and switches by itself when it lands', async () => {
  const page = buildPage();
  page.fireMismatch('v2');
  const button = updateButton();

  page.context.releaseUpdateNow('update', button);

  assert.equal(button.disabled, true);
  assert.equal(button.textContent, 'Preparing…');
  assert.deepEqual(page.replaced, [], 'no navigation before the shell is ready');
  assert.deepEqual(page.drafts, ['save'], 'the draft is saved at the click');
  assert.equal(page.timers.length, 1, 'the wait arms its limit timer');
  assert.equal(page.timers[0].ms, 30000);

  await page.settleWarm(0, {stored: true, version: 'v2'});

  assert.deepEqual(page.replaced, ['http://localhost:8000/?session=session-a&update=v2']);
  assert.deepEqual(page.drafts, ['save', 'save'], 'the draft is saved again at the switch');
  assert.equal(page.timers[0].cleared, true, 'the answered wait clears its limit timer');

  page.fireTimers();
  assert.deepEqual(page.replaced, ['http://localhost:8000/?session=session-a&update=v2'],
      'the cleared limit timer never fires');
});

test('a warm that never answers gives the button back at the limit and the next click reloads', async () => {
  const page = buildPage();
  page.fireMismatch('v2');
  const button = updateButton();

  page.context.releaseUpdateNow('update', button);
  assert.equal(button.disabled, true);

  page.fireTimers();

  assert.equal(button.disabled, false, 'the button is Update now again once the wait runs out');
  assert.equal(button.textContent, 'Update now');
  assert.deepEqual(page.replaced, [], 'no navigation while the warm is unanswered');

  page.context.releaseUpdateNow('update', button);

  assert.deepEqual(page.reloaded, ['reload'], 'the click after the wait took today reload path');
  assert.deepEqual(page.replaced, [], 'a still-warming prepare never navigates to the stored page');
});

test('a warm that lands after the wait does not switch by itself; a later click takes the stored page', async () => {
  const page = buildPage();
  page.fireMismatch('v2');
  const button = updateButton();

  page.context.releaseUpdateNow('update', button);
  page.fireTimers();
  assert.equal(button.disabled, false);

  await page.settleWarm(0, {stored: true, version: 'v2'});

  assert.deepEqual(page.replaced, [], 'the late warm never switches without a click');
  assert.equal(button.disabled, false);

  page.context.releaseUpdateNow('update', button);

  assert.deepEqual(page.replaced, ['http://localhost:8000/?session=session-a&update=v2'],
      'the click after the download took the stored page');
  assert.deepEqual(page.reloaded, [], 'the stored page served the update, not the reload');
});

test('a click after the warm landed switches at once', async () => {
  const page = buildPage();
  page.fireMismatch('v2');
  await page.settleWarm(0, {stored: true, version: 'v2'});
  const button = updateButton();

  page.context.releaseUpdateNow('update', button);

  assert.deepEqual(page.replaced, ['http://localhost:8000/?session=session-a&update=v2']);
  assert.equal(button.disabled, false, 'the button never entered the preparing state');
});

test('a failed warm restores the button and the next click takes today reload path', async () => {
  const page = buildPage();
  page.fireMismatch('v2');
  const button = updateButton();
  page.context.releaseUpdateNow('update', button);
  assert.equal(button.disabled, true);

  await page.settleWarm(0, new Error('the worker is gone'));

  assert.equal(button.disabled, false);
  assert.equal(button.textContent, 'Update now');
  assert.deepEqual(page.replaced, []);

  page.context.releaseUpdateNow('update', button);

  assert.deepEqual(page.reloaded, ['reload'], 'the click after a failure reloads past the shell');
  assert.deepEqual(page.replaced, [], 'the failed warm never navigates to the stored page');
  assert.deepEqual(page.warmCalls, ['v2'], 'the failed prepare is not retried by the click');
});

test('lossy page state holds the automatic switch and the user click completes it', async () => {
  const page = buildPage();
  page.context.uploadedFiles = [{id: 1, filename: 'a.png', status: 'uploaded'}];
  page.fireMismatch('v2');
  const button = updateButton();
  page.context.releaseUpdateNow('update', button);

  await page.settleWarm(0, {stored: true, version: 'v2'});

  assert.deepEqual(page.replaced, [], 'chosen unsent attachments block the switch by itself');
  assert.equal(button.disabled, false);
  assert.equal(button.textContent, 'Update now');

  page.context.releaseUpdateNow('update', button);

  assert.deepEqual(page.replaced, ['http://localhost:8000/?session=session-a&update=v2'],
      'the explicit click takes the stored page even with the attachment chosen');
});

// Each state the switch would lose, one at a time: the automatic switch must wait for every one of them.
const LOSSY_STATES = [
  ['a voice run', (context) => { context.activeVoiceRun = {phase: 'record'}; }],
  ['a busy voice input', (context) => { context.voiceInputBusy = true; }],
  ['a pending voice start', (context) => { context.voiceInputStartPending = {}; }],
  ['an upload in flight', (context) => { context.uploadsInFlight = 1; }],
  ['input work in flight', (context) => { context.inputWorkInFlight = new Map([['wait', 1]]); }],
  ['a chosen attachment', (context) => { context.uploadedFiles = [{id: 1}]; }],
  ['a held composer action', (context) => { context.heldComposerActions = [{}]; }],
  ['a send awaiting its echo', (context) => { context.pendingUserRequestIds = new Set(['req-1']); }],
  ['a session switch in flight', (context) => { context.switching = true; }],
  ['a side question awaiting its answer', (context) => { context.sideQuestionWaiting = () => true; }],
  ['unsent diff comments in a side-pane frame', (context, elements, frames) => {
    frames.push({contentDocument: {querySelectorAll: () => []}, contentWindow: {__cbdcHasPending: () => true}});
  }],
  ['a status reply of any session', (context) => {
    context.StatusShortcuts = {holdsReplyText: () => true};
  }],
  ['a live talk', (context, elements) => { elements.set('talk-main', {hidden: false}); }],
  ['a live trial talk', (context, elements) => {
    elements.set('talk-trial', {classList: {contains: (name) => name === 'running'}});
  }],
];

for (const [name, arm] of LOSSY_STATES) {
  test(`lossy state blocks the automatic switch: ${name}`, async () => {
    const page = buildPage();
    arm(page.context, page.elements, page.frames);
    page.fireMismatch('v2');
    const button = updateButton();
    page.context.releaseUpdateNow('update', button);

    await page.settleWarm(0, {stored: true, version: 'v2'});

    assert.deepEqual(page.replaced, [], `${name} must hold the switch that runs by itself`);
    assert.equal(button.disabled, false);
    assert.equal(button.textContent, 'Update now');
  });
}

test('a newer received version keeps the wait; the older stored shell never opens in its place', async () => {
  const page = buildPage();
  page.fireMismatch('v2');
  const button = updateButton();
  page.context.releaseUpdateNow('update', button);

  // The server reports v3 before v2's warm settles: the switch must follow v3, not the ready v2 shell.
  page.fireMismatch('v3');
  await page.settleWarm(0, {stored: true, version: 'v2'});

  assert.deepEqual(page.replaced, [], 'the v2 shell is not opened once v3 was received');
  assert.equal(button.disabled, true, 'the button still prepares the newer version');

  await page.settleWarm(1, {stored: true, version: 'v3'});

  assert.deepEqual(page.replaced, ['http://localhost:8000/?session=session-a&update=v3']);
});

test('a server back on the page own version returns the button without switching', async () => {
  const page = buildPage();
  page.fireMismatch('v2');
  const button = updateButton();
  page.context.releaseUpdateNow('update', button);

  page.context.noteServerAssetVersion('v1');
  await page.settleWarm(0, {stored: true, version: 'v2'});

  assert.deepEqual(page.replaced, [], 'the stored v2 shell is not opened for a v1 server');
  assert.equal(button.disabled, false);
  assert.equal(button.textContent, 'Update now');
});

test('the protocol notice keeps today reload path and starts no warm', async () => {
  const page = buildPage();
  const button = updateButton();

  page.context.releaseUpdateNow('protocol', button);

  assert.deepEqual(page.reloaded, ['reload']);
  assert.deepEqual(page.warmCalls, []);
  assert.equal(button.disabled, false);
});

test('a page without service workers takes today reload path', async () => {
  const page = buildPage({sw: false});
  page.fireMismatch('v2');
  const button = updateButton();

  page.context.releaseUpdateNow('update', button);

  assert.deepEqual(page.reloaded, ['reload']);
  assert.deepEqual(page.replaced, []);
});

test('no reported server version takes today reload path', async () => {
  const page = buildPage();
  const button = updateButton();

  page.context.releaseUpdateNow('update', button);

  assert.deepEqual(page.reloaded, ['reload']);
  assert.deepEqual(page.warmCalls, []);
});

test('the feature notice kind takes the stored page path too', async () => {
  const page = buildPage();
  page.fireMismatch('v2', 'feature_version');
  const button = updateButton();

  page.context.releaseUpdateNow('feature', button);
  assert.equal(button.disabled, true);

  await page.settleWarm(0, {stored: true, version: 'v2'});

  assert.deepEqual(page.replaced, ['http://localhost:8000/?session=session-a&update=v2']);
});

test('a second click while preparing does nothing', async () => {
  const page = buildPage();
  page.fireMismatch('v2');
  const button = updateButton();
  page.context.releaseUpdateNow('update', button);
  page.context.releaseUpdateNow('update', button);

  assert.deepEqual(page.drafts, ['save'], 'the held click saves nothing twice');
  await page.settleWarm(0, {stored: true, version: 'v2'});
  assert.deepEqual(page.replaced, ['http://localhost:8000/?session=session-a&update=v2']);
});

test('a notice rebuilt during the wait keeps the preparing state on its new button', async () => {
  const page = buildPage();
  page.fireMismatch('v2');
  page.context.releaseUpdateNow('update', updateButton());
  const rebuilt = updateButton();

  page.context.adoptPreparingUpdateButton('update', rebuilt);

  assert.equal(rebuilt.disabled, true);
  assert.equal(rebuilt.textContent, 'Preparing…');

  await page.settleWarm(0, new Error('the worker is gone'));

  assert.equal(rebuilt.disabled, false, 'the failure restores the button the page shows');
  assert.equal(rebuilt.textContent, 'Update now');
});

test('text typed in a side-pane frame or another field holds the automatic switch', async () => {
  const typed = {id: '', readOnly: false, value: 'a comment', defaultValue: '', getClientRects: () => [{}]};
  const inFrame = {contentWindow: {},
    contentDocument: {querySelectorAll: (selector) => (selector === 'iframe' ? [] : [typed])}};
  for (const hold of [(page) => page.fields.push(typed), (page) => page.frames.push(inFrame)]) {
    const page = buildPage();
    page.fireMismatch('v2');
    const button = updateButton();
    page.context.releaseUpdateNow('update', button);
    hold(page);

    await page.settleWarm(0, {stored: true, version: 'v2'});

    assert.deepEqual(page.replaced, []);
    assert.equal(button.disabled, false);
  }
});

// The stored-shell switch carries the reader's place the way it carries the draft: the engine's reading place is
// recorded for the next open of the same session, which takes it once as its mount place.
test('the stored-shell switch records the reading place and the next open of the session takes it once', async () => {
  const page = buildPage();
  const place = {pinned: false, readingAnchor: {kind: 'message', id: 'm-7', offset: 12}};
  page.context.Chat = {activeTurnEngineFor: () => ({sessionId: 'session-a', readingPlace: () => place})};
  page.elements.set('messages', {});
  page.fireMismatch('v2');
  await page.settleWarm(0, {stored: true, version: 'v2'});
  page.context.releaseUpdateNow('update', updateButton());
  assert.deepEqual(page.replaced, ['http://localhost:8000/?session=session-a&update=v2']);

  const saved = JSON.parse(page.context.sessionStorage.getItem('charliebot-release-scroll-place'));
  assert.equal(saved.sessionId, 'session-a');
  assert.deepEqual(saved.place, place);

  const take = (sessionId) => JSON.parse(JSON.stringify(page.context.takeReleaseScrollPlace(sessionId)));
  assert.deepEqual(take('session-a').options,
    {pinned: false, readingAnchor: {kind: 'message', id: 'm-7', offset: 12}, scrollToNewSince: false},
    'the open restores the recorded place and keeps the new-since scroll off it');
  assert.equal(take('session-a'), null, 'the record is consumed on the take');
});

test('a pinned reading place restores the bottom pin without the new-since scroll', () => {
  const page = buildPage();
  page.context.sessionStorage.setItem('charliebot-release-scroll-place', JSON.stringify({
    sessionId: 'session-a', place: {pinned: true, readingAnchor: null}, at: Date.now(),
  }));

  const taken = JSON.parse(JSON.stringify(page.context.takeReleaseScrollPlace('session-a')));
  assert.deepEqual(taken.options, {pinned: true, readingAnchor: null, scrollToNewSince: false});
});

test('the reading place record serves only its own session and only while fresh', () => {
  const page = buildPage();
  const key = 'charliebot-release-scroll-place';
  page.context.sessionStorage.setItem(key, JSON.stringify({
    sessionId: 'session-b', place: {pinned: false, readingAnchor: null}, at: Date.now(),
  }));
  assert.equal(page.context.takeReleaseScrollPlace('session-a'), null,
    'another session\'s open takes nothing — and consumes the record');
  assert.equal(page.context.sessionStorage.getItem(key), null);

  page.context.sessionStorage.setItem(key, JSON.stringify({
    sessionId: 'session-a', place: {pinned: false, readingAnchor: null}, at: Date.now() - 121000,
  }));
  assert.equal(page.context.takeReleaseScrollPlace('session-a'), null, 'a stale record restores nothing');

  page.context.sessionStorage.setItem(key, 'not json');
  assert.equal(page.context.takeReleaseScrollPlace('session-a'), null, 'a corrupt record restores nothing');
});
