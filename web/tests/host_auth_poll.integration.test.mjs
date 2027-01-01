// ---------------------------------------------------------------------------
// The host-auth page's poll in a headless Chrome. The page is the template's own markup and script, rendered for the
// fixture rows with the page's shared head and base styles; the template's script runs as written. A stub server
// answers the row routes, counts the row polls, and holds a check open for `checkMs`.
//
// The checks run across poll cycles in which no fact changes: the paste input of an active login keeps its value,
// focus and selection, and its row's buttons keep their nodes; a poll that changes no fact touches no node of the
// table, and a selection in a row's output stays selected; a check keeps its row's controls in place and reads
// "Checking." on its button while it runs. The active login and a running check are also captured at the three window
// sizes the landing names, into web/target/host-auth-poll/, and each capture checks that the row's controls fit and do
// not overlap.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
// ---------------------------------------------------------------------------

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';

import windowSizes from '../../dev/window-sizes.json' with {type: 'json'};

const require = createRequire(import.meta.url);
const {openPage, until} = require('./session_page_fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {iconTable} = require('./lib/static_sources');

const WEB_DIR = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');
const TEMPLATES_DIR = path.join(WEB_DIR, 'templates');
const TEMPLATE = fs.readFileSync(path.join(WEB_DIR, 'features', 'host_auth', 'templates', 'host_auth.html'), 'utf8');
const SHOTS_DIR = path.join(WEB_DIR, 'target', 'host-auth-poll');
// The window sizes the landing captures, as `charliebot land --help` lists them.
const WINDOW_SIZES = windowSizes;
const INPUT_VALUE = 'https://github.com/callback?code=0f3c9a71b2d84e65&state=4f9e2c1b7a6d5e4f3a2b1c0d9e8f7a6b';

// ---------------------------------------------------------------------------
// The template rendered for a context. Only the tags the page uses are handled: includes of the shared head and base
// styles, comments and set tags, the row loop with its else, `if` blocks (nested ones first), `{{ }}` values whose
// expressions are dotted names, `not`, `and`, `or`, `==` and string literals, and the one icon call the page makes.
// ---------------------------------------------------------------------------
const INCLUDE = /{%-?\s*include\s+'([^']+)'\s*-?%}/g;
const COMMENT = /{#-?[\s\S]*?-?#}/g;
const SET_TAG = /{%-?\s*set\b[^%]*%}/g;
const ROW_LOOP = /{%-?\s*for row in rows\s*-?%}([\s\S]*?){%-?\s*else\s*-?%}([\s\S]*?){%-?\s*endfor\s*-?%}/;
const BACKEND_LOOP = /{%-?\s*for entry in debug_backends\s*-?%}([\s\S]*?){%-?\s*endfor\s*-?%}/g;
const IF_BLOCK = /{%-?\s*if\s+([^%]*?)\s*-?%}((?:(?!{%-?\s*if\s)[\s\S])*?){%-?\s*endif\s*-?%}/g;
const VARIABLE = /{{-?\s*([\s\S]*?)\s*-?}}/g;
const ICON_CALL = /^icon\('([^']+)',\s*(\d+),\s*'([^']*)'\)$/;
const ICONS = iconTable();

// The page's head and base styles come from their partials. The concurrency badge strip is left out: this change does
// not touch it, and its own poll needs routes the fixture does not serve. Any other include fails the render.
function inlineInclude(name) {
  if (name === 'partials/concurrency_badge.html') return '';
  if (name === 'partials/prologue.html' || name === 'partials/standalone_base_styles.html') {
    return fs.readFileSync(path.join(TEMPLATES_DIR, name), 'utf8');
  }
  if (name === 'js/host-auth-debug.js') return fs.readFileSync(path.join(WEB_DIR, 'static', name), 'utf8');
  throw new Error(`host_auth.html includes ${name}, which the fixture does not render`);
}

// An icon as the page's icon call draws it: the icon table's shapes in a Lucide frame of the given size and class.
function icon(name, size, cls) {
  const shape = ICONS[name];
  if (!shape) throw new Error(`the icon table has no ${name}`);
  const fill = shape.fill ? 'currentColor' : 'none';
  const frame = `xmlns="http://www.w3.org/2000/svg" width="${size}" height="${size}" viewBox="0 0 24 24"`;
  const stroke = 'stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"';
  return `<svg ${frame} fill="${fill}" ${stroke} class="${cls}" aria-hidden="true">${shape.shapes}</svg>`;
}

function escapeHtml(value) {
  const entities = {'&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;'};
  return String(value ?? '').replace(/[&<>"]/g, (ch) => entities[ch]);
}

// The expression in JavaScript: `not`, `and` and `or` outside string literals become `!`, `&&` and `||`.
function evaluate(expression, scope) {
  const toJs = (part) => part.replace(/\bnot\b/g, '!').replace(/\band\b/g, '&&').replace(/\bor\b/g, '||');
  const js = expression
    .split(/("[^"]*")/)
    .map((part, index) => (index % 2 ? part : toJs(part)))
    .join('');
  const names = Object.keys(scope);
  return new Function(...names, `return (${js});`)(...names.map((name) => scope[name]));
}

// The one filter the shared page head uses: `value|tojson` writes the value as a JSON literal.
function renderValue(expression, scope) {
  const call = expression.match(ICON_CALL);
  if (call) return icon(call[1], Number(call[2]), call[3]);
  const tojson = expression.match(/^(.*)\|\s*tojson\s*$/);
  if (tojson) return JSON.stringify(evaluate(tojson[1], scope));
  return escapeHtml(evaluate(expression, scope));
}

function renderBlock(text, scope) {
  let out = text;
  for (let previous = null; previous !== out; ) {
    previous = out;
    out = out.replace(IF_BLOCK, (_, condition, body) => (evaluate(condition, scope) ? body : ''));
  }
  return out.replace(VARIABLE, (_, expression) => renderValue(expression, scope));
}

function renderPage(context) {
  const loop = (_, rowBody, emptyBody) =>
    context.rows.length
      ? context.rows.map((row) => renderBlock(rowBody, {...context, row})).join('')
      : renderBlock(emptyBody, context);
  const backends = (_, body) =>
    context.debug_backends.map((entry) => renderBlock(body, {...context, entry})).join('');
  const markup = TEMPLATE.replace(INCLUDE, (_, name) => inlineInclude(name))
    .replace(COMMENT, '')
    .replace(SET_TAG, '')
    .replace(ROW_LOOP, loop)
    .replace(BACKEND_LOOP, backends);
  return renderBlock(markup, context);
}

// ---------------------------------------------------------------------------
// The fixture rows: each carries the fields the row route answers. The first login has an active attempt, with its
// paste input open and its last output; the second is an idle login that renews on its check.
// ---------------------------------------------------------------------------
function loginRow(id, fields) {
  return {
    id,
    kind: 'login',
    name: id,
    alias: null,
    hostname: null,
    label_name: id,
    label_note: '',
    state: 'ok',
    state_label: 'Renewed',
    detail: '',
    checked_text: 'Checked Nov 21, 2026 10:00',
    approved_text: '— no approval recorded',
    expires_text: '— no lifetime configured',
    expires_unix: null,
    expiry_soon: false,
    on_demand: false,
    position: 0,
    next: '',
    copy_command: '',
    live: false,
    live_text: '',
    live_link: '',
    input_open: false,
    input_prompt: '',
    last: false,
    last_text: '',
    last_output: '',
    busy: '',
    busy_text: '',
    check_url: `/api/host-auth/rows/${id}/check`,
    row_url: `/api/host-auth/rows/${id}`,
    start_url: `/api/host-auth/logins/${id}/start`,
    input_url: null,
    ...fields,
  };
}

// The text fields below are as long as the longest the live rows show, so the captures fill each view with
// the most content a row can carry. Each string's length is the live maximum: the label (name and note) 219,
// the detail and the output 300, the input prompt 92, the last attempt 61, and the next line 61 characters.
const ACTIVE_LOGIN = loginRow('gh', {
  label_name: 'GitHub SSH certificate for the build pipeline',
  label_note: 'issued by the internal certificate authority and ' +
    'renewed each morning before the working day begins so every job can clone the private ' +
    'repositories GitHub SSH certificate..',
  state: 'needs_user',
  state_label: 'Needs you',
  detail: 'The approval page opened in a new tab. Approve there, then paste the callback URL it shows, and ' +
    'the check reads the certificate back once the approval is recorded on the server. The approval ' +
    'page opened in a new tab. Approve there, then paste the callback URL it shows, and the check ' +
    'reads the.......',
  next: 'Start login, approve it in the new tab, and this row follows.',
  live: true,
  live_text: 'In progress: waiting for the callback URL. User code: not in the link yet.',
  live_link: 'https://github.com/login/device?user_code=ABCD-EFGH&client_id=0a1b2c3d4e5f60718293&state=4f9e2c1b7a6d',
  input_open: true,
  input_prompt: 'Callback URL from the approval page, copied whole, including the code and the state.........',
  last: true,
  last_text: 'Last attempt: failed, finished Nov 21, 2026 09:59, before the',
  last_output: 'readback: the certificate is not in the agent yet; the check exited with status 255 after 12 s, ' +
    'and the login helper reported that the approval has not reached the agent socket. readback: the ' +
    'certificate is not in the agent yet; the check exited with status 255 after 12 s, and the login ' +
    'helper......',
  busy: 'login',
  busy_text: 'A login is in progress.',
  input_url: '/api/host-auth/logins/gh/input',
});
// The name is 33 characters, the longest a live login name has. The id stays `aws`, which the stub and the tests key on.
const IDLE_LOGIN_NAME = 'gpu-cluster-sso-renewal-login-001';
const IDLE_LOGIN = loginRow('aws', {
  name: IDLE_LOGIN_NAME,
  label_name: 'AWS CLI SSO',
  position: 1,
  checked_text: 'Checked Nov 21, 2026 9:00 AM',
  approved_text: 'Nov 21, 2026 10:00\n0 min ago, live',
  expires_text: 'Nov 28, 2026 10:00\nin 6 d 23 h, renewal',
  expires_unix: 1796202000,
});
// An ssh host that no login renews. Its check answers 404 once the ssh config no longer names its alias.
const HOST_ID = 'host:gpu-login-node-03';
const HOST_ROW = loginRow(HOST_ID, {
  kind: 'host',
  name: 'gpu-login-node-03',
  alias: 'gpu-login-node-03',
  label_name: 'gpu-login-node-03',
  start_url: null,
});
const HOST_GONE = {status: 404, detail: 'host alias "gpu-login-node-03" is not in the ssh config'};
const LOGIN_GONE = {
  status: 409,
  detail: `browser login "${IDLE_LOGIN_NAME}": host alias "gpu-login-node-03" is not in the ssh config`,
};
const REFUSALS = {[HOST_ID]: HOST_GONE, aws: LOGIN_GONE};
// The last row starts below the first screen; its ampersand exercises HTML escaping in the fragment id.
const LINK_TARGET = 'idle&11';
const LINK_ROWS = [
  ACTIVE_LOGIN,
  ...Array.from({length: 10}, (_, index) =>
    loginRow(`idle-${index + 1}`, {label_name: `Idle login ${index + 1}`, position: index + 1})),
  loginRow(LINK_TARGET, {label_name: 'Idle login 11', position: 11}),
];

const SUDO_PENDING = {
  id: 'sudo-1',
  status: 'pending',
  host: 'gpu-login-node-03',
  command: 'journalctl -u review-queue',
  timeout_sec: 300,
  reason: 'Read the log.',
  rollback: 'Read only.',
  created_at: '2026-11-21T10:00:00Z',
  session_id: 'synthetic-session',
  sha256: 'abc',
};

// ---------------------------------------------------------------------------
// The stub server: the page, and the row routes. A check holds its row busy for `state.checkMs`, as the server does.
// `close` releases the server on every path: the check timers still pending, the responses still open and the
// listening socket.
// ---------------------------------------------------------------------------
function startServer(rows, checkMs, {dropChecks = false, refusals = {}, sudo = []} = {}) {
  const state = {
    rows: new Map(rows.map((row) => [row.id, row])),
    checking: new Set(),
    checks: 0,
    dropped: 0,
    polls: 0,
    checkMs,
    sudo,
  };
  const timers = new Set();
  const pageHtml = renderPage({
    rows,
    last_probe: 'Nov 21, 2026 09:30',
    interval_label: '27 min',
    backoff_label: '6 h',
    static_asset_version: 'test-asset-version',
    debug_backends: [{id: 'synthetic-a', label: 'Synthetic A'}, {id: 'synthetic-b', label: 'Synthetic B'}],
    debug_default_backend: 'synthetic-a',
  });
  const reply = (res, status, type, body) => {
    res.writeHead(status, {'Content-Type': type});
    res.end(body);
  };
  const answer = (res, id) => {
    const row = state.rows.get(id);
    const current = state.checking.has(id) ? {...row, busy: 'check', busy_text: ''} : row;
    reply(res, 200, 'application/json', JSON.stringify(current));
  };
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    if (req.method === 'GET' && url.pathname === '/') {
      reply(res, 200, 'text/html; charset=utf-8', pageHtml);
      return;
    }
    const check = url.pathname.match(/^\/api\/host-auth\/rows\/([^/]+)\/check$/);
    if (req.method === 'POST' && check) {
      if (dropChecks) {
        // A connection that the network drops before any answer: the page's request fails as a fetch error.
        state.dropped += 1;
        req.socket.destroy();
        return;
      }
      const id = check[1];
      const refusal = refusals[id];
      if (refusal) {
        // The table's answer to a check whose ssh alias the config no longer holds: a host row leaves the table, and a
        // login row stays listed. The refused check counts as answered, as a check that ran does.
        state.checks += 1;
        if (refusal.status === 404) state.rows.delete(id);
        reply(res, refusal.status, 'application/json', JSON.stringify({detail: refusal.detail}));
        return;
      }
      state.checking.add(id);
      const timer = setTimeout(() => {
        timers.delete(timer);
        state.checking.delete(id);
        state.checks += 1;
        answer(res, id);
      }, state.checkMs);
      timers.add(timer);
      return;
    }
    if (req.method === 'GET' && url.pathname === '/api/host-auth/sudo-requests') {
      reply(res, 200, 'application/json', JSON.stringify({requests: state.sudo}));
      return;
    }
    // An approved command that has ended, and failed, by the time the page reads the list again.
    if (req.method === 'POST' && url.pathname === `/api/host-auth/sudo-requests/${SUDO_PENDING.id}/approve`) {
      let body = '';
      req.on('data', chunk => { body += chunk; });
      req.on('end', () => { state.approval = JSON.parse(body); });
      state.sudo = [{...SUDO_PENDING, status: 'failed', exit_code: 1, output_summary: 'wrong password'}];
      reply(res, 202, 'application/json', JSON.stringify({...SUDO_PENDING, status: 'running'}));
      return;
    }
    const row = url.pathname.match(/^\/api\/host-auth\/rows\/([^/]+)$/);
    if (req.method === 'GET' && row && state.rows.has(row[1])) {
      state.polls += 1;
      answer(res, row[1]);
      return;
    }
    reply(res, 404, 'text/plain; charset=utf-8', 'not found');
  });
  const close = () => {
    for (const timer of timers) clearTimeout(timer);
    timers.clear();
    server.closeAllConnections();
    server.close();
  };
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      resolve({state, close, pageHtml, url: `http://127.0.0.1:${server.address().port}/`});
    });
  });
}

// The page's load-time check of the idle login is over: the stub counted it past `after`, and the page applied the
// answer, so the row is no longer busy. The stub's count can come first, before the answer reaches the page.
async function awaitLoadCheck(page, state, after) {
  await until(
    async () => state.checks > after && state.checking.size === 0 &&
      (await page.evaluate(`document.querySelector('[data-row="aws"]')?.dataset.busy === ''`)),
    'the load-time check',
  );
}

// The stub server, a Chrome profile directory and Chrome, released together on every path: a launch that throws, a
// failed assertion and a passing run alike. A server or a profile directory that was made is always released.
async function withChrome(
  body,
  {checkMs = 50, rows = [ACTIVE_LOGIN, IDLE_LOGIN], dropChecks = false, refusals = {}, sudo = []} = {},
) {
  const fixture = await startServer(rows, checkMs, {dropChecks, refusals, sudo});
  let profileDir = null;
  let chrome = null;
  try {
    profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'host-auth-poll-'));
    chrome = await launchChrome(profileDir, '1280,900');
    await body(chrome, fixture);
  } finally {
    if (chrome) stopChrome(chrome);
    fixture.close();
    if (profileDir) fs.rmSync(profileDir, {recursive: true, force: true});
  }
}

// One page in Chrome at 1280x900, loaded from the stub, with the load-time check of the idle login finished.
async function withPage({checkMs = 50}, body) {
  await withChrome(async (chrome, fixture) => {
    const page = await openPage(chrome.cdp, fixture.url, {width: 1280, height: 900});
    await page.send('Emulation.setFocusEmulationEnabled', {enabled: true});
    await awaitLoadCheck(page, fixture.state, 0);
    await body(page, fixture.state);
  }, {checkMs});
}

// The load-time checks are over: the stub counted `count` checks, each answer is applied, and no row is checking.
async function awaitLoadChecks(page, state, count) {
  const noneChecking = `(() => {
    const rows = document.querySelectorAll('tr[data-row]');
    return rows.length > 0 && [...rows].every((tr) => tr.dataset.busy !== 'check');
  })()`;
  await until(
    async () => state.checks >= count && state.checking.size === 0 && (await page.evaluate(noneChecking)),
    'the load-time checks',
  );
}

async function waitForPolls(state, count) {
  const target = state.polls + count;
  await until(async () => state.polls >= target, `${count} poll cycles`);
}

// The active row's controls and the check's: each is shown, inside the window, and none overlaps another.
const LAYOUT_PROBE = `(() => {
  const controls = [...document.querySelectorAll(
    '[data-row="gh"] form[data-input] input, [data-row="gh"] form[data-input] button, ' +
    '[data-row="gh"] form[data-start] button, [data-row="gh"] form[data-check] button')]
    .filter((el) => el.offsetParent !== null)
    .map((el) => ({label: el.textContent || el.name, box: el.getBoundingClientRect()}));
  const inside = controls.every((c) => c.box.left >= 0 && c.box.right <= innerWidth);
  const overlapping = [];
  for (let i = 0; i < controls.length; i++) {
    for (let j = i + 1; j < controls.length; j++) {
      const a = controls[i].box;
      const b = controls[j].box;
      if (a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom) {
        overlapping.push([controls[i].label, controls[j].label]);
      }
    }
  }
  return {
    controls: controls.length,
    inside,
    overlapping,
    noHorizontalScroll: document.documentElement.scrollWidth <= innerWidth,
  };
})()`;

async function saveScreenshot(page, name) {
  const {data} = await page.send('Page.captureScreenshot', {format: 'png'});
  fs.mkdirSync(SHOTS_DIR, {recursive: true});
  fs.writeFileSync(path.join(SHOTS_DIR, name), Buffer.from(data, 'base64'));
}

test('a poll cycle keeps the paste input and the row buttons in place', async () => {
  await withPage({}, async (page, state) => {
    await page.evaluate(`(() => {
      const row = document.querySelector('[data-row="gh"]');
      const input = row.querySelector('form[data-input] input');
      input.focus();
      input.value = ${JSON.stringify(INPUT_VALUE)};
      input.setSelectionRange(8, 13);
      window.kept = {
        input,
        send: row.querySelector('form[data-input] button'),
        start: row.querySelector('form[data-start] button'),
        check: row.querySelector('form[data-check] button'),
      };
    })()`);

    await waitForPolls(state, 2);
    const kept = await page.evaluate(`(() => {
      const row = document.querySelector('[data-row="gh"]');
      const {input, send, start, check} = window.kept;
      return {
        inputSameNode: row.querySelector('form[data-input] input') === input,
        focused: document.activeElement === input,
        value: input.value,
        selection: [input.selectionStart, input.selectionEnd],
        sendSameNode: row.querySelector('form[data-input] button') === send,
        sendEnabled: !send.disabled,
        startSameNode: row.querySelector('form[data-start] button') === start,
        checkSameNode: row.querySelector('form[data-check] button') === check,
      };
    })()`);
    assert.deepEqual(kept, {
      inputSameNode: true,
      focused: true,
      value: INPUT_VALUE,
      selection: [8, 13],
      sendSameNode: true,
      sendEnabled: true,
      startSameNode: true,
      checkSameNode: true,
    });
  });
});

test('a poll that changes no fact touches no node of the table, and a selected output stays selected', async () => {
  await withPage({}, async (page, state) => {
    await page.evaluate(`(() => {
      const output = document.querySelector('[data-row="gh"] pre');
      const range = document.createRange();
      range.selectNodeContents(output);
      getSelection().removeAllRanges();
      getSelection().addRange(range);
      window.tableChanges = 0;
      new MutationObserver((changes) => {
        window.tableChanges += changes.length;
      }).observe(document.querySelector('tbody'), {childList: true, characterData: true, subtree: true});
    })()`);

    await waitForPolls(state, 2);
    const quiet = await page.evaluate(`({
      changes: window.tableChanges,
      selected: getSelection().toString(),
      output: document.querySelector('[data-row="gh"] pre').textContent,
    })`);
    assert.equal(quiet.changes, 0, 'a poll with no changed fact changes no node of the table');
    assert.ok(quiet.output.length > 0, 'the active row carries an output');
    assert.equal(quiet.selected, quiet.output, 'the selected output stays selected');

    state.rows.set('gh', {...state.rows.get('gh'), live_text: 'In progress: approved. User code: ABCD-1234.'});
    await until(
      () => page.evaluate(`document.querySelector('[data-row="gh"] [data-f="live_text"]')
        ?.textContent.includes('ABCD-1234')`),
      'the changed live text',
    );
  });
});

test('a check keeps its row controls in place and reads Checking. on its button while it runs', async () => {
  await withPage({checkMs: 1000}, async (page, state) => {
    await page.evaluate(`(() => {
      const row = document.querySelector('[data-row="aws"]');
      const button = row.querySelector('form[data-check] button');
      const start = row.querySelector('form[data-start] button');
      window.kept = {
        button,
        start,
        top: button.getBoundingClientRect().top,
        startTop: start.getBoundingClientRect().top,
      };
      button.click();
    })()`);
    await until(async () => state.checking.has('aws'), 'the check to start');

    const during = await page.evaluate(`(() => {
      const row = document.querySelector('[data-row="aws"]');
      const button = row.querySelector('form[data-check] button');
      const start = row.querySelector('form[data-start] button');
      return {
        checkSameNode: button === window.kept.button,
        checkTop: button.getBoundingClientRect().top,
        checkText: button.textContent,
        checkDisabled: button.disabled,
        startSameNode: start === window.kept.start,
        startTop: start.getBoundingClientRect().top,
        startDisabled: start.disabled,
        busy: row.dataset.busy,
        keptTop: window.kept.top,
        keptStartTop: window.kept.startTop,
      };
    })()`);
    assert.equal(during.checkSameNode, true, 'the check button is the same node');
    assert.equal(during.checkTop, during.keptTop, 'the check button keeps its place while the check runs');
    assert.equal(during.checkText, 'Checking.');
    assert.equal(during.checkDisabled, true);
    assert.equal(during.startSameNode, true, 'the start button is the same node');
    assert.equal(during.startTop, during.keptStartTop, 'the start button keeps its place while the check runs');
    assert.equal(during.startDisabled, true);
    assert.equal(during.busy, 'check');

    await until(
      () => page.evaluate(`document.querySelector('[data-row="aws"] form[data-check] button')
        ?.textContent === 'Check now'`),
      'the check to end',
    );
    const after = await page.evaluate(`(() => {
      const button = document.querySelector('[data-row="aws"] form[data-check] button');
      return {
        sameNode: button === window.kept.button,
        top: button.getBoundingClientRect().top,
        disabled: button.disabled,
        keptTop: window.kept.top,
      };
    })()`);
    assert.equal(after.sameNode, true, 'the check button is the same node after the check');
    assert.equal(after.top, after.keptTop, 'the check button keeps its place after the check');
    assert.equal(after.disabled, false);
  });
});

// A check that leaves a row available with a later expiry moves that row below the idle login, which expires sooner.
test('a checked row moves to its place in the table order when its state and expiry change', async () => {
  await withPage({checkMs: 50}, async (page, state) => {
    const rowOrder = () => page.evaluate(`[...document.querySelectorAll('tbody tr[data-row]')].map((tr) => tr.dataset.row)`);
    assert.deepEqual(await rowOrder(), ['gh', 'aws'], 'the page starts in the server order');
    state.rows.set('gh', {
      ...ACTIVE_LOGIN,
      state: 'ok',
      state_label: 'Available',
      live: false,
      input_open: false,
      busy: '',
      busy_text: '',
      expires_text: 'Dec 10, 2026 10:00\nin 6 d 23 h',
      expires_unix: 1796290000,
    });
    await page.evaluate(`document.querySelector('[data-row="gh"] form[data-check] button').click()`);
    await until(
      () => page.evaluate(`document.querySelector('[data-row="gh"]')?.dataset.state === 'ok'`),
      'the check to apply',
    );
    assert.deepEqual(await rowOrder(), ['aws', 'gh'], 'the checked row moves below the sooner expiry');
  });
});

test('the active login and a running check fit each window size the landing captures', async () => {
  await withChrome(async (chrome, fixture) => {
    for (const size of WINDOW_SIZES) {
      const label = `${size.width}x${size.height}`;
      const loadChecks = fixture.state.checks;
      const page = await openPage(chrome.cdp, fixture.url, size);
      await page.send('Emulation.setFocusEmulationEnabled', {enabled: true});
      await awaitLoadCheck(page, fixture.state, loadChecks);

      await page.evaluate(`(() => {
        const input = document.querySelector('[data-row="gh"] form[data-input] input');
        input.value = ${JSON.stringify(INPUT_VALUE)};
        input.focus();
      })()`);
      const active = await page.evaluate(LAYOUT_PROBE);
      assert.ok(active.controls >= 4, `${label}: the active row shows its input, send, start and check`);
      assert.deepEqual(active.overlapping, [], `${label}: no control of the active row overlaps another`);
      assert.equal(active.inside, true, `${label}: every control of the active row is inside the window`);
      assert.equal(active.noHorizontalScroll, true, `${label}: the page does not scroll sideways`);
      await saveScreenshot(page, `active-${label}.png`);

      fixture.state.checkMs = 4000;
      await page.evaluate(`document.querySelector('[data-row="aws"] form[data-check] button').click()`);
      await until(async () => fixture.state.checking.has('aws'), `${label}: the check to start`);
      // The idle row's check is the state this capture shows, so its button is brought into the window.
      await page.evaluate(`document.querySelector('[data-row="aws"] form[data-check] button')
        .scrollIntoView({block: 'center'})`);
      const checking = await page.evaluate(LAYOUT_PROBE);
      assert.deepEqual(
        checking.overlapping,
        [],
        `${label}: no control of the active row overlaps another while a check runs`,
      );
      await saveScreenshot(page, `checking-${label}.png`);
      await until(async () => fixture.state.checking.size === 0, `${label}: the check to end`);
      fixture.state.checkMs = 50;
    }
  });
});

test('a link to a login row opens the page with that row in view at each window size', async () => {
  await withChrome(async (chrome, fixture) => {
    assert.ok(fixture.pageHtml.includes('id="login:idle&amp;11"'), 'the ampersand is escaped in the HTML id');
    const idleRows = LINK_ROWS.filter((row) => row.busy === '').length;
    for (const size of WINDOW_SIZES) {
      const label = `${size.width}x${size.height}`;
      const loadChecks = fixture.state.checks;
      const page = await openPage(chrome.cdp, `${fixture.url}#login:${LINK_TARGET}`, size);
      await page.send('Emulation.setFocusEmulationEnabled', {enabled: true});
      await awaitLoadChecks(page, fixture.state, loadChecks + idleRows);
      await until(() => page.evaluate(`document.readyState === 'complete'`), `${label}: the page to finish loading`);

      const link = await page.evaluate(`(() => {
        const tr = document.getElementById('login:${LINK_TARGET}');
        if (!tr) return null;
        const box = tr.getBoundingClientRect();
        return {
          row: tr.dataset.row,
          top: box.top,
          bottom: box.bottom,
          documentTop: box.top + scrollY,
          height: innerHeight,
        };
      })()`);
      assert.ok(link, `${label}: the row carries the id that the link names`);
      assert.equal(link.row, LINK_TARGET, `${label}: the id is on the login's row`);
      assert.ok(link.documentTop > link.height, `${label}: the row starts below the first screen`);
      assert.ok(
        link.top >= 0 && link.bottom <= link.height,
        `${label}: the link opens the page with the row in view`,
      );
      await saveScreenshot(page, `link-${label}.png`);
    }
  }, {rows: LINK_ROWS});
});

test('a host row shows its copy button only while its state asks for the command', async () => {
  await withChrome(async (chrome, fixture) => {
    const page = await openPage(chrome.cdp, fixture.url, {width: 1280, height: 900});
    await awaitLoadCheck(page, fixture.state, 0);
    const button = `document.querySelector('[data-row="${HOST_ID}"] [data-copy]')`;
    const check = `document.querySelector('[data-row="${HOST_ID}"] form[data-check] button').click()`;
    assert.equal(await page.evaluate(`${button}.hidden`), true, 'an available host offers no command');

    fixture.state.rows.set(HOST_ID, {...HOST_ROW, state: 'needs_user', copy_command: 'ssh gpu-login-node-03 true'});
    await page.evaluate(check);
    await until(() => page.evaluate(`${button}?.hidden === false`), 'the button to appear');
    assert.equal(await page.evaluate(`${button}.dataset.copy`), 'ssh gpu-login-node-03 true');

    // A refused clipboard write shows under the row, and a copy that then succeeds clears it.
    const rowError = `document.querySelector('[data-row="${HOST_ID}"] .row-error')?.textContent ?? ''`;
    await page.evaluate(`navigator.clipboard.writeText = () => Promise.reject(new Error('clipboard refused'))`);
    await page.evaluate(`${button}.click()`);
    await until(async () => (await page.evaluate(rowError)) === 'clipboard refused', 'the copy failure');
    await page.evaluate(`navigator.clipboard.writeText = () => Promise.resolve()`);
    await page.evaluate(`${button}.click()`);
    await until(async () => (await page.evaluate(`${button}.textContent`)) === 'Copied.', 'the retried copy');
    assert.equal(await page.evaluate(rowError), '', 'the failure line is gone');

    fixture.state.rows.set(HOST_ID, HOST_ROW);
    await until(() => page.evaluate(`document.querySelector('[data-row="${HOST_ID}"] form[data-check] button')
      ?.disabled === false`), 'the first check to end');
    await page.evaluate(check);
    await until(() => page.evaluate(`${button}?.hidden`), 'the button to disappear');
  }, {rows: [ACTIVE_LOGIN, IDLE_LOGIN, HOST_ROW]});
});

test('a login row keeps its id when a check or a poll updates it', async () => {
  await withPage({checkMs: 50}, async (page, state) => {
    const rowIds = () => page.evaluate(
      `Object.fromEntries([...document.querySelectorAll('tbody tr[data-row]')].map((tr) => [tr.dataset.row, tr.id]))`,
    );
    const ids = {gh: 'login:gh', aws: `login:${IDLE_LOGIN_NAME}`};
    assert.deepEqual(await rowIds(), ids, 'each login row carries its id');

    await waitForPolls(state, 2);
    assert.deepEqual(await rowIds(), ids, 'a poll keeps the ids');

    const checks = state.checks;
    await page.evaluate(`document.querySelector('[data-row="aws"] form[data-check] button').click()`);
    await awaitLoadCheck(page, state, checks);
    assert.deepEqual(await rowIds(), ids, 'a check keeps the ids');

    // Only a busy row is polled until it applies a change: an idle row's follower ends at its first idle poll, so a
    // change to an idle row can land after that poll and never apply. The gh row stays busy on the server, so its
    // follower polls it, and the change to its expiry moves it below the aws row.
    state.rows.set('gh', {
      ...state.rows.get('gh'),
      state: 'ok',
      state_label: 'Renewed',
      expires_unix: 1796300000,
      expires_text: 'Dec 4, 2026 10:00\nin 18 d',
    });
    const order = `[...document.querySelectorAll('tbody tr[data-row]')].map((tr) => tr.dataset.row).join()`;
    await until(async () => (await page.evaluate(order)) === 'aws,gh', 'the poll to move the gh row below aws');
    assert.deepEqual(await rowIds(), ids, 'a row update that moves the row keeps the ids');
    assert.equal(
      await page.evaluate(`document.querySelectorAll('[id^="login:"]').length`),
      2,
      'each login id is on one element',
    );
  });
});

// Two available rows gain an end inside the renewal limit while the gh row is polled: they move up, turn amber and are
// named in the header line.
test('a poll that turns available rows into Renew soon moves, marks and names them', async () => {
  const row = (id, position, fields = {}) =>
    loginRow(id, {label_name: id, position, state_label: 'Available', ...fields});
  const busy = {live: false, busy: 'login'};
  const rows = [
    row('needs', 0, {state: 'needs_user', state_label: 'Needs you'}),
    row('broken', 1, {state: 'broken', state_label: 'Broken'}),
    row('unchecked', 2, {state: 'unchecked', state_label: 'Not checked yet'}),
    row('plain', 3),
    row('later', 4, busy),
    row('sooner', 5, busy),
  ];
  await withChrome(async (chrome, fixture) => {
    const page = await openPage(chrome.cdp, fixture.url, {width: 1280, height: 900});
    const header = () => page.evaluate(`document.getElementById('header-line')?.textContent`);
    await until(async () => (await header())?.includes('Broken (1)'), 'the header line');
    assert.equal(await header(), 'Needs you (1): needs. Broken (1): broken.');

    for (const [id, expires] of [['later', 1796300000], ['sooner', 1796200000]]) {
      fixture.state.rows.set(id, {
        ...fixture.state.rows.get(id),
        state_label: 'Renew soon',
        expires_unix: expires,
        expiry_soon: true,
        expires_text: 'Dec 4, 2026 10:00\nin 2 d 3 h',
        busy: '',
      });
    }
    await until(
      () => page.evaluate(`['later', 'sooner'].every((id) =>
        document.querySelector('[data-row="' + id + '"] [data-f="expires_text"]')?.textContent.includes('in 2 d 3 h'))`),
      'the polled expiries',
    );
    await saveProofScreenshot(page);

    assert.equal(await header(), 'Needs you (1): needs. Broken (1): broken. Renew soon (2): sooner, later.');
    const shown = await page.evaluate(`(() => {
      const rows = [...document.querySelectorAll('tbody tr[data-row]')];
      const tr = (id) => document.querySelector('[data-row="' + id + '"]');
      const color = (id, selector) => getComputedStyle(tr(id).querySelector(selector)).color;
      const amber = color('needs', '.st');
      return {
        order: rows.map((row) => row.dataset.row),
        amber: ['.st', '.dot', '[data-f="expires_text"]'].map((selector) => color('sooner', selector) === amber),
        edge: getComputedStyle(tr('sooner')).borderLeftWidth,
        plainTop: getComputedStyle(tr('plain')).borderTopWidth,
      };
    })()`);
    assert.deepEqual(shown, {
      order: ['needs', 'broken', 'sooner', 'later', 'unchecked', 'plain'],
      amber: [true, true, true],
      edge: '5px',
      plainTop: '1px',
    });
  }, {rows});
});

// An available row on demand stands last. A poll that ends its approval moves it above the available rows and raises no
// amber edge and no header name; a poll that makes it available again moves it back.
test('a row on demand moves above the available rows when it ends and asks for nothing', async () => {
  const row = (id, position, fields = {}) =>
    loginRow(id, {label_name: id, position, state_label: 'Available', ...fields});
  const rows = [
    row('plain-a', 1),
    row('plain-b', 2),
    row('demand', 0, {on_demand: true, state_label: 'Available · on demand', busy: 'login'}),
  ];
  await withChrome(async (chrome, fixture) => {
    const page = await openPage(chrome.cdp, fixture.url, {width: 1280, height: 900});
    const header = () => page.evaluate(`document.getElementById('header-line').textContent`);
    const shown = () => page.evaluate(`(() => {
      const tr = document.querySelector('[data-row="demand"]');
      if (!tr) return null;
      const style = getComputedStyle(tr);
      return {
        order: [...document.querySelectorAll('tbody tr[data-row]')].map((row) => row.dataset.row),
        word: tr.querySelector('[data-f="state_label"]')?.textContent,
        edge: style.borderLeftWidth,
        top: style.borderTopWidth,
      };
    })()`);
    const poll = async (state, stateLabel) => {
      // A busy row is the one the page polls.
      fixture.state.rows.set('demand', {...fixture.state.rows.get('demand'), state, state_label: stateLabel});
      await until(async () => (await shown())?.word === stateLabel, `the poll to read ${stateLabel}`);
    };
    await awaitLoadChecks(page, fixture.state, 2);
    const available = {order: ['plain-a', 'plain-b', 'demand'], word: 'Available · on demand', edge: '1px', top: '0px'};
    assert.deepEqual(await shown(), available);

    await poll('needs_user', 'Ended · on demand');
    await saveProofScreenshot(page);
    assert.deepEqual(await shown(),
      {order: ['demand', 'plain-a', 'plain-b'], word: 'Ended · on demand', edge: '1px', top: '1px'});
    assert.equal(await header(), 'Needs you (0): none. Broken (0): none.');

    await poll('ok', 'Available · on demand');
    assert.deepEqual(await shown(), available);
  }, {rows});
});

// The page's poll is 1500 ms: a wait past it lets a due poll of a removed row run.
const PAGE_POLL_WAIT_MS = 2000;

function clickCheck(page, id) {
  return page.evaluate(`document.querySelector('[data-row="${id}"] form[data-check] button').click()`);
}

// The page's answer to a refused login check: the stub counted one more answer past `before`, and the row is idle.
async function awaitLoginRefusal(page, state, before) {
  await until(
    async () =>
      state.checks > before &&
      (await page.evaluate(`document.querySelector('[data-row="aws"]')?.dataset.busy === ''`)) &&
      (await page.evaluate(`document.querySelector('[data-row="aws"] .row-error')?.textContent`)) === LOGIN_GONE.detail,
    'the login refusal',
  );
}

function rowCount(page, id) {
  return page.evaluate(`document.querySelectorAll('[data-row="${id}"]').length`);
}

// The error line's text, or '' while the line is hidden.
function errorLine(page) {
  return page.evaluate(`(() => {
    const line = document.getElementById('page-error');
    return !line || line.hidden ? '' : line.textContent;
  })()`);
}

test('a check that the server refuses for a host row removes the row and shows why', async () => {
  await withChrome(async (chrome, fixture) => {
    const page = await openPage(chrome.cdp, fixture.url, {width: 1280, height: 900});
    await page.send('Emulation.setFocusEmulationEnabled', {enabled: true});
    await awaitLoadCheck(page, fixture.state, 0);
    const before = fixture.state.checks;
    await clickCheck(page, HOST_ID);
    await until(
      async () => fixture.state.checks > before && (await rowCount(page, HOST_ID)) === 0,
      'the host row to leave the page',
    );
    assert.equal(await errorLine(page), HOST_GONE.detail);
    await new Promise((resolve) => setTimeout(resolve, PAGE_POLL_WAIT_MS));
    assert.equal(await rowCount(page, HOST_ID), 0, 'the removed row stays off the page');
    assert.equal(await errorLine(page), HOST_GONE.detail, 'the poll of the removed row adds no error');
  }, {rows: [ACTIVE_LOGIN, IDLE_LOGIN, HOST_ROW], refusals: REFUSALS});
});

test('a check that the server refuses for a login row keeps the row idle and shows why', async () => {
  await withChrome(async (chrome, fixture) => {
    const page = await openPage(chrome.cdp, fixture.url, {width: 1280, height: 900});
    await page.send('Emulation.setFocusEmulationEnabled', {enabled: true});
    await awaitLoadCheck(page, fixture.state, 0);
    const before = fixture.state.checks;
    await clickCheck(page, 'aws');
    await awaitLoginRefusal(page, fixture.state, before);
    const shown = await page.evaluate(`(() => {
      const line = document.querySelector('[data-row="aws"] .row-error');
      const box = line?.getBoundingClientRect();
      return line && {text: line.textContent, inView: box.top >= 0 && box.bottom <= innerHeight};
    })()`);
    assert.deepEqual(shown, {text: LOGIN_GONE.detail, inView: true}, 'the refusal shows in the row, on screen');
    assert.equal(await rowCount(page, 'aws'), 1, 'the configured login stays listed');
    const row = await page.evaluate(`(() => {
      const tr = document.querySelector('[data-row="aws"]');
      return {busy: tr.dataset.busy, disabled: tr.querySelector('form[data-check] button').disabled};
    })()`);
    assert.deepEqual(row, {busy: '', disabled: false}, 'the row is idle again');
    assert.equal(fixture.state.checking.has('aws'), false, 'the refused check ran no probe');
  }, {refusals: REFUSALS});
});

test('a refused check fits each window size the landing captures', async () => {
  await withChrome(async (chrome, fixture) => {
    for (const size of WINDOW_SIZES) {
      const label = `${size.width}x${size.height}`;
      const loadChecks = fixture.state.checks;
      const page = await openPage(chrome.cdp, fixture.url, size);
      await page.send('Emulation.setFocusEmulationEnabled', {enabled: true});
      await awaitLoadCheck(page, fixture.state, loadChecks);

      const hostBefore = fixture.state.checks;
      await clickCheck(page, HOST_ID);
      await until(
        async () => fixture.state.checks > hostBefore && (await rowCount(page, HOST_ID)) === 0,
        `${label}: the host row to leave`,
      );
      const removed = await page.evaluate(LAYOUT_PROBE);
      assert.deepEqual(removed.overlapping, [], `${label}: no control overlaps once the host row leaves`);
      assert.equal(removed.inside, true, `${label}: every control is inside the window`);
      assert.equal(removed.noHorizontalScroll, true, `${label}: the page does not scroll sideways`);
      await saveScreenshot(page, `refused-host-${label}.png`);

      const loginBefore = fixture.state.checks;
      await clickCheck(page, 'aws');
      await awaitLoginRefusal(page, fixture.state, loginBefore);
      const refused = await page.evaluate(LAYOUT_PROBE);
      assert.deepEqual(refused.overlapping, [], `${label}: no control overlaps under the refusal line`);
      assert.equal(refused.inside, true, `${label}: every control is inside the window`);
      assert.equal(refused.noHorizontalScroll, true, `${label}: the page does not scroll sideways`);
      await saveScreenshot(page, `refused-login-${label}.png`);
    }
  }, {rows: [ACTIVE_LOGIN, IDLE_LOGIN, HOST_ROW], refusals: REFUSALS});
});

// The page's error line is hidden when the load-time checks answer and the sudo list loads, so a normal session shows
// no error above the sudo requests.
test('a normal session shows no error line once the load-time check answers and the sudo list loads', async () => {
  await withPage({}, async (page) => {
    await until(async () => page.evaluate(`document.getElementById('sudo-empty')?.hidden === false`), 'the sudo list');
    assert.equal(await page.evaluate(`document.getElementById('page-error').hidden`), true);
  });
});

// A load-time check whose connection the network drops is a real failure: the page shows the fetch error to the user.
test('a load-time check that the network drops shows its fetch error in the error line', async () => {
  await withChrome(async (chrome, fixture) => {
    const page = await openPage(chrome.cdp, fixture.url, {width: 1280, height: 900});
    await until(async () => fixture.state.dropped >= 1, 'the dropped check');
    await until(
      async () => page.evaluate(`document.getElementById('page-error')?.hidden === false`),
      'the error line',
    );
    assert.match(await page.evaluate(`document.getElementById('page-error').textContent`), /Failed to fetch/);
  }, {dropChecks: true});
});

// The finished card moves into the history disclosure, so a closed one would hide how the approved command ended.
test('a passwordless sudo request needs only operator approval', async () => {
  await withChrome(async (chrome, fixture) => {
    const page = await openPage(chrome.cdp, fixture.url, {width: 1280, height: 900});
    await until(async () => page.evaluate(`Boolean(document.querySelector('#sudo-list form'))`), 'the request');
    await saveProofScreenshot(page);
    assert.equal(await page.evaluate(`document.querySelectorAll('#sudo-list input').length`), 0);
    await page.evaluate(`document.querySelector('#sudo-list button[type="submit"]').click()`);
    await until(async () => Boolean(fixture.state.approval), 'the approval');
    assert.deepEqual(fixture.state.approval, {password: '', expected_sha256: SUDO_PENDING.sha256});
  }, {rows: [], sudo: [{...SUDO_PENDING, passwordless: true}]});
});

test('an approved sudo request that ends shows its result', async () => {
  await withChrome(async (chrome, fixture) => {
    const page = await openPage(chrome.cdp, fixture.url, {width: 1280, height: 900});
    await until(async () => page.evaluate(`Boolean(document.querySelector('#sudo-list input'))`), 'the request');
    // The user approves what the card shows, so the word-by-word layout must keep the command's text.
    assert.equal(await page.evaluate(`document.querySelector('#sudo-list pre.cmd').textContent`), SUDO_PENDING.command);
    await page.evaluate(`(() => {
      const form = document.querySelector('#sudo-list form');
      if (!form.elements.password.required) throw new Error('missing password constraint');
      form.elements.password.value = 'secret';
      form.querySelector('button[type="submit"]').click();
    })()`);
    await until(async () => page.evaluate(`document.querySelector('#sudo-list')?.childElementCount === 0`),
      'the finished request');
    assert.equal(await page.evaluate(`document.querySelector('#sudo-history-list pre').checkVisibility()`), true);
  }, {sudo: [SUDO_PENDING]});
});

test('the longest status clears the check time at the narrowest desktop layout', async () => {
  const host = {...HOST_ROW, state: 'unchecked', state_label: 'Not checked yet',
    checked_text: 'Checked 2026-12-28 06:43 PST'};
  await withChrome(async (chrome, fixture) => {
    const page = await openPage(chrome.cdp, fixture.url, {width: 1200, height: 900});
    // The navigation returns before the page is parsed. A login check leaves the host row as served.
    await until(
      () => page.evaluate(`document.readyState === 'complete' &&
        document.querySelector('[data-row="${HOST_ID}"] .st')?.textContent.trim() === '${host.state_label}'`),
      'the unchecked host row',
    );
    const gap = await page.evaluate(`(() => {
      const row = document.querySelector('[data-row="${HOST_ID}"]');
      return row.querySelector('.at').getBoundingClientRect().left -
        row.querySelector('.st').getBoundingClientRect().right;
    })()`);
    assert.ok(gap > 0, `status and check time need a gap, got ${gap}px`);
  }, {rows: [ACTIVE_LOGIN, IDLE_LOGIN, host]});
});
