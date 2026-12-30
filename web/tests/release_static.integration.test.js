// ---------------------------------------------------------------------------
// A page left open across a release, against a real server: the server restarts at a newer commit and the page, not
// reloaded, pastes a screenshot. The feature script it loads for that must be its own release's, its typed text must
// stay, and the update must still be offered. A paste while the server is down attaches once it is back.
//
// The server runs on a synthetic home over a copy of this checkout in a temporary git repository, so a release is a
// commit there. CHARLIEBOT_TEST_SERVER_BIN names a built charliebot-server, and the tests are skipped without it.
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome. RELEASE_STATIC_SHOTS_DIR, when set, takes each state's picture
// at every size of dev/window-sizes.json.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const {execFileSync, spawn} = require('node:child_process');
const fs = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');

const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {until} = require('./session_page_fixture');
const WINDOW_SIZES = require('../../dev/window-sizes.json');

const SERVER_BIN = process.env.CHARLIEBOT_TEST_SERVER_BIN;
const REPO = path.join(__dirname, '..', '..');
const KEY = 'trial-key-1';
const UPLOAD_MODULE = 'web/static/js/file-upload.js';
const TYPED = 'look at this screenshot';

const CONFIG = (port) => `server:
  host: 127.0.0.1
  port: ${port}
  min_free_disk_gib: 0
  session_memory_max_mb: 0
paths:
  workspace_dirs: []
backends:
  calls:
    new_session: charlie-code-stub
  options:
    - id: charlie-code-stub
      label: Stub
      type: charlie-code
      model: stub
      api_base: http://127.0.0.1:9/v1
      billing: payg
`;

function freePort() {
  return new Promise((resolve) => {
    const server = net.createServer();
    server.listen(0, '127.0.0.1', () => {
      const {port} = server.address();
      server.close(() => resolve(port));
    });
  });
}

function git(repo, ...args) {
  execFileSync('git', ['-C', repo, '-c', 'user.name=t', '-c', 'user.email=t@t', '-c', 'commit.gpgsign=false', ...args]);
}

function commit(repo, message) {
  git(repo, 'add', '-A');
  git(repo, 'commit', '-q', '--allow-empty', '-m', message);
}

async function world(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'release-static-'));
  const repo = path.join(dir, 'checkout');
  // The server starts only over a checkout that also holds its agent wrappers.
  for (const top of ['web', 'prompts', 'skills', 'configs', 'rust/crates/runtime/agents/gh_wrapper',
    'rust/crates/runtime/agents/ssh_guard']) {
    fs.cpSync(path.join(REPO, top), path.join(repo, top), {
      recursive: true, filter: (source) => !['node_modules', 'tests'].includes(path.basename(source)),
    });
  }
  git(dir, 'init', '-q', '-b', 'main', repo);
  commit(repo, 'first release');
  const port = await freePort();
  const home = path.join(dir, 'home');
  fs.mkdirSync(home);
  fs.writeFileSync(path.join(home, 'config.yaml'), CONFIG(port));
  fs.writeFileSync(path.join(home, 'credentials.yaml'), `charliebot:\n  access_key: ${KEY}\n`);
  const server = {child: null, origin: `http://127.0.0.1:${port}`};
  server.start = async () => {
    const logPath = path.join(dir, 'server.log');
    const logFd = fs.openSync(logPath, 'w');
    server.child = spawn(SERVER_BIN, [], {
      env: {PATH: process.env.PATH, HOME: dir, CHARLIEBOT_HOME: home, CHARLIEBOT_REPO_ROOT: repo},
      stdio: ['ignore', logFd, logFd],
    });
    fs.closeSync(logFd);
    await until(() => {
      assert.equal(server.child.exitCode, null, fs.readFileSync(logPath, 'utf8'));
      return fs.readFileSync(logPath, 'utf8').includes('server_ready');
    }, 'the trial server to start');
  };
  server.stop = async () => {
    if (server.child.exitCode !== null || server.child.signalCode !== null) return;
    const gone = new Promise((resolve) => server.child.once('exit', resolve));
    server.child.kill('SIGKILL');
    await gone;
  };
  await server.start();
  const chrome = await launchChrome(fs.mkdtempSync(path.join(dir, 'chrome-')), '1600,900');
  t.after(async () => {
    await stopChrome(chrome);
    await server.stop();
    fs.rmSync(dir, {recursive: true, force: true});
  });
  return {repo, server, chrome};
}

// The session page, logged in, with text typed and its socket open.
async function openSessionPage({server, chrome}) {
  const {Page} = await import('../../dev/poor-network/chrome.mjs');
  const {targetId} = await chrome.cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await chrome.cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const page = new Page(chrome.cdp, sessionId, targetId);
  await page.send('Page.enable');
  await page.send('Runtime.enable');
  const headers = {authorization: `Bearer ${KEY}`};
  const listed = JSON.stringify(await (await fetch(`${server.origin}/api/sessions/status?filter=all`, {headers})).json());
  const id = listed.match(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/)[0];
  await page.send('Page.navigate', {url: `${server.origin}/static/css/styles.css`});
  await until(() => page.evaluate(`location.origin === '${server.origin}'`), 'the origin');
  await page.evaluate(`localStorage.setItem('charliebot_access_key', '${KEY}');
    fetch('/api/auth/status', {headers: {Authorization: 'Bearer ${KEY}'}}).then((r) => r.status)`);
  await page.send('Page.navigate', {url: `${server.origin}/?session=${id}`});
  await until(() => page.evaluate(`typeof wsOpen !== 'undefined' && wsOpen && !!document.getElementById('msg-input')`),
    'the session page');
  // The page warms voice input when it is idle. A server stopped during that warm leaves its failure on screen.
  await page.evaluate('loadVoiceInput().then(() => true)');
  await page.evaluate(`window.uploadPosts = 0;
    const send = window.fetch;
    window.fetch = (url, options) => {
      if (String(url).endsWith('/upload') && options?.method === 'POST') window.uploadPosts += 1;
      return send(url, options);
    };
    const input = document.getElementById('msg-input');
    input.value = ${JSON.stringify(TYPED)};
    input.dispatchEvent(new Event('input', {bubbles: true}));`);
  return page;
}

const paste = (page) => page.evaluate(`(() => {
  const data = new DataTransfer();
  data.items.add(new File([new Uint8Array([137, 80, 78, 71])], 'image.png', {type: 'image/png'}));
  document.getElementById('msg-input').dispatchEvent(
    new ClipboardEvent('paste', {clipboardData: data, bubbles: true, cancelable: true}));
})()`);

const STATE = `({
  chips: [...document.querySelectorAll('#file-chips .file-chip')].map((chip) => chip.textContent.trim()),
  text: document.getElementById('msg-input').value,
  sendDisabled: document.getElementById('send-btn').disabled,
  posts: window.uploadPosts,
  updateOffered: document.getElementById('release-update-mark')?.style.visibility === 'visible'
    || !!document.getElementById('charliebot-release-notice'),
})`;

async function pictures(page, name) {
  const directory = process.env.RELEASE_STATIC_SHOTS_DIR;
  if (!directory) return;
  fs.mkdirSync(directory, {recursive: true});
  for (const {width, height, touch} of WINDOW_SIZES) {
    await page.send('Emulation.setDeviceMetricsOverride', {width, height, deviceScaleFactor: 1, mobile: touch});
    await page.send('Emulation.setTouchEmulationEnabled', {enabled: touch, maxTouchPoints: 5});
    await new Promise((resolve) => setTimeout(resolve, 300));
    const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
    fs.writeFileSync(path.join(directory, `${name}-${width}x${height}.png`), Buffer.from(data, 'base64'));
  }
}

const chipCount = async (page) => (await page.evaluate(STATE)).chips.length;
// A wait that runs out leaves the assertions to name what is missing.
const settled = (check) => until(check, 'the page to settle', 8000).catch(() => {});

for (const [name, change] of [['changed', true], ['same', false]]) {
  test(`a page open across a release with ${name} web files pastes a screenshot`, {skip: !SERVER_BIN, timeout: 120000},
    async (t) => {
      const trial = await world(t);
      const page = await openSessionPage(trial);
      const module = path.join(trial.repo, UPLOAD_MODULE);
      const before = fs.readFileSync(module, 'utf8');
      await trial.server.stop();
      if (change) fs.appendFileSync(module, '\n// the next release\n');
      commit(trial.repo, 'second release');
      await trial.server.start();
      await until(() => page.evaluate('wsOpen'), 'the socket to come back');

      await paste(page);
      await settled(async () => (await chipCount(page)) === 1);
      await saveProofScreenshot(page);
      const state = await page.evaluate(STATE);
      assert.equal(state.chips.length, 1, 'the screenshot is attached');
      assert.match(state.chips[0], /screenshot-/);
      assert.equal(state.text, TYPED);
      await settled(async () => (await page.evaluate(STATE)).updateOffered);
      assert.equal((await page.evaluate(STATE)).updateOffered, true, 'the update is still offered');
      assert.equal(await page.evaluate(`fetch(pageAssetUrl('/static/js/file-upload.js')).then((r) => r.text())`),
        before, 'the page runs its own release\'s script');
      await pictures(page, `attached-${name}`);
    });
}

test('a screenshot pasted while the server is down attaches once it is back', {skip: !SERVER_BIN, timeout: 120000},
  async (t) => {
    const trial = await world(t);
    const page = await openSessionPage(trial);
    await trial.server.stop();
    await paste(page);
    await settled(async () => page.evaluate(`document.body.textContent.includes('waiting for the connection')`));
    assert.equal(await page.evaluate('blockIfUploadsInFlight()'), true, 'the send waits for the attachment');
    assert.equal(await page.evaluate('composerUpdateWouldLoseState()'), true);
    await pictures(page, 'waiting');
    await trial.server.start();
    await settled(async () => (await chipCount(page)) === 1 && !(await page.evaluate(STATE)).sendDisabled);
    await new Promise((resolve) => setTimeout(resolve, 2000));
    const state = await page.evaluate(STATE);
    assert.deepEqual([state.chips.length, state.posts, state.text, state.sendDisabled], [1, 1, TYPED, false]);
  });

test('a release whose history lacks the page\'s commit gets no script run, and the file stays held',
  {skip: !SERVER_BIN, timeout: 120000}, async (t) => {
    const trial = await world(t);
    const page = await openSessionPage(trial);
    await trial.server.stop();
    fs.appendFileSync(path.join(trial.repo, UPLOAD_MODULE), '\n// another history\n');
    git(trial.repo, 'add', '-A');
    git(trial.repo, 'commit', '-q', '--amend', '-m', 'rewritten release');
    await trial.server.start();
    await until(() => page.evaluate('wsOpen'), 'the socket to come back');

    await paste(page);
    await until(() => page.evaluate(`document.body.innerText.includes('goes without it')`), 'the refusal toast');
    await pictures(page, 'refused');
    assert.deepEqual(await page.evaluate(`({
      module: typeof uploadPastedImages === 'function',
      held: heldAttachmentCount(), blocked: blockIfUploadsInFlight(),
      text: document.getElementById('msg-input').value,
    })`), {module: false, held: 1, blocked: false, text: TYPED});
  });
