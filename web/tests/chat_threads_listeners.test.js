// ---------------------------------------------------------------------------
// The session listener controls (chat_threads/listeners.js): the Save request that attaches a place and moves it from
// the session that holds it, the Listening line a row draws from its listener overlay, and the transcript line of a
// place that moved to another session, which links to that session. Each value comes from the server's fields, so the
// script reads no event text. The harness loads the script into a vm context with the page helpers it calls.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readPackageStatic} = require('./lib/static_sources');
const {createElement} = require('./lib/dom_vm');
const {jsonResponse} = require('./lib/fetch_mock');

const LISTENERS_JS = readPackageStatic('features', 'chat_threads', 'listeners.js');

function buildContext() {
  const elements = new Map();
  for (const id of ['listener-modal', 'listener-modal-title', 'listener-modal-session', 'listener-current',
    'listener-label-add', 'listener-label-edit', 'listener-link', 'listener-error', 'listener-remove-btn']) {
    elements.set(id, createElement());
  }
  const session = createElement();
  session.id = 'session-s1';
  session.querySelector = () => ({textContent: 'Synthetic session'});
  elements.set('session-s1', session);
  const requests = [];
  const registrations = {notes: [], menus: [], roles: {}};
  const context = {
    console,
    document: {getElementById: (id) => elements.get(id) || null},
    escapeHtml: (value) => String(value).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;'),
    escapeHtmlAttr: (value) => String(value).replace(/"/g, '&quot;'),
    formatBubbleTime: (iso) => `at ${iso}`,
    JSON_HEADERS: {'Content-Type': 'application/json'},
    refusalDetail: async (res, label) => `${label}: ${res.status}`,
    refetchSessionList: () => {},
    Sidebar: {invalidateWorkspaceMemory: () => {}},
    registerSessionRowNote: (render) => registrations.notes.push(render),
    registerSessionMenuItems: (source) => registrations.menus.push(source),
    Chat: {
      registerMessageRoleRenderer: (role, render) => { registrations.roles[role] = render; },
      openMessageWrapper: (layout) => `<div class="${layout}">`,
    },
    fetch: async (url, options) => {
      requests.push({url, options});
      return jsonResponse({});
    },
  };
  vm.createContext(context);
  vm.runInContext(LISTENERS_JS, context, {filename: 'listeners.js'});
  return {context, elements, requests, registrations};
}

test('Save sends the link with move set, so a place another session holds moves here', async () => {
  const {context, elements, requests} = buildContext();
  context.openListenerDialog('s1', null);
  elements.get('listener-link').value = ' https://example.slack.com/archives/C0SYNTH ';
  await context.saveListenerDialog();
  assert.equal(requests.length, 1);
  assert.equal(requests[0].url, '/api/sessions/s1/listener');
  assert.equal(requests[0].options.method, 'PUT');
  assert.deepEqual(JSON.parse(requests[0].options.body), {link: 'https://example.slack.com/archives/C0SYNTH', move: true});
});

test('a row that listens draws its label and scope under its time line; a row that does not draws nothing', () => {
  const {registrations} = buildContext();
  const [listeningLine] = registrations.notes;
  assert.equal(listeningLine({listener: null}), '');
  const html = listeningLine({listener: {label: 'Slack #alerts', scope: 'channel'}});
  assert.match(html, /Listening · Slack #alerts · channel/);
});

test('a moved-away event links to the session the place went to and names it', () => {
  const {registrations} = buildContext();
  const html = registrations.roles.listener({
    kind: 'moved_away', label: 'Slack #alerts 2026-11-30 01:55', scope: 'thread', count: 0,
    other_session_id: 's2', other_session_name: 'Synthetic session B', timestamp: '2026-12-03T18:52:00Z',
  });
  assert.match(html, /href="\/\?session=s2"/);
  assert.match(html, />Synthetic session B</);
  assert.match(html, /0 waiting messages moved with it/);
});
