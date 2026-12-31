const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');
const { escapeHtml } = require('./lib/sandbox_globals');
const { OFFLINE_PANEL_MARK } = require('./session_context_stub');
const { createElement } = require('./lib/dom_vm');

const { readPackageStatic, loadScripts } = require('./lib/static_sources');

const { SESSIONS_ROOT } = require('./lib/sandbox_globals');

const { makePlan, makeVersion } = require('./plan_factories_stub');

const PLAN_PANEL_JS = readPackageStatic('features', 'artifacts', 'plan-panel.js');

function loadPlanPanelScript(opts = {}) {
  const noop = () => {};
  const document = opts.document || {
    readyState: 'loading',
    addEventListener: noop,
    getElementById: () => null,
    createElement: () => ({
      _listeners: {},
      addEventListener(ev, fn) { this._listeners[ev] = fn; },
      appendChild() {},
      set type(v) { this._type = v; },
      get type() { return this._type; },
    }),
  };
  const context = {
    SESSION_ID: opts.sessionId || 'test-session',
    SESSIONS_ROOT: opts.sessionsRoot || SESSIONS_ROOT,
    AbortController,
    AbortSignal,
    console: {error: noop, log: noop, warn: noop},
    document,
    window: {addEventListener() {}, SESSIONS_ROOT: opts.sessionsRoot || SESSIONS_ROOT},
    navigator: opts.navigator || {onLine: true},
    localStorage: {getItem: () => null, setItem: noop},
    fetch: opts.fetch || (async () => {
      throw new Error('fetch should not run during script load');
    }),
    escapeHtmlAttr: (value) => escapeHtml(value == null ? '' : String(value)),
    get OFFLINE_PANEL_LABEL() { return configLabel('OFFLINE_PANEL_LABEL'); },
    offlinePanelMark: () => OFFLINE_PANEL_MARK,
    // The core entries the panel registers with at load; web/tests/page_registries.test.js covers them.
    registerTab: noop,
    registerWsConnectHandler: noop,
    registerWsMessageHandler: noop,
  };
  vm.createContext(context);
  // The connection layer's request-abort registry: the page runs it before every chat and
  // sidebar module, and the panel's fetches take their signal from it.
  loadScripts(context, ['utils.js', 'view-requests.js']);
  vm.runInContext(PLAN_PANEL_JS, context, {filename: 'plan-panel.js'});
  const planPanel = vm.runInContext('planPanel', context);
  return {context, planPanel};
}

// A label constant config.js declares, read from the source on disk. The panel under test runs on the served form, and
// the expected label comes from the source, so the expectation does not depend on how the table serves config.js.
function configLabel(name) {
  const source = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'config.js'), 'utf8');
  return new RegExp(`^const ${name} = '([^']*)';`, 'm').exec(source)[1];
}

test('offline, the plan panel shows the offline label in place of its plans', () => {
  const elements = new Map(['tab-plans', 'plan-toolbar', 'plan-empty-state', 'plan-viewer', 'plan-offline-label']
      .map((id) => [id, createElement({id})]));
  const document = {
    readyState: 'loading',
    addEventListener() {},
    getElementById: (id) => elements.get(id) || null,
  };
  const {planPanel} = loadPlanPanelScript({document, navigator: {onLine: false}});

  planPanel.render();

  const label = elements.get('plan-offline-label');
  assert.match(label.innerHTML, new RegExp('aria-label="' + configLabel('OFFLINE_PANEL_LABEL') + '"'),
      'the mark is named by the label');
  assert.equal(label.style.display, '');
  assert.equal(elements.get('plan-viewer').style.display, 'none');
  assert.equal(elements.get('plan-empty-state').style.display, 'none');
});

test('a Plans tab first shown after an offline switch shows the offline label', async () => {
  const elements = makePanelElements();
  elements['plan-offline-label'] = createElement({id: 'plan-offline-label'});
  const {viewer} = makeRecordingViewer();
  elements['plan-viewer'] = viewer;
  const {planPanel} = loadPlanPanelScript({
    document: makePlanDocument(elements),
    navigator: {onLine: false},
    fetch: async () => { throw new Error('offline'); },
  });
  elements['tab-plans'].classList.add('hidden');
  await planPanel.onActiveSessionChanged();

  elements['tab-plans'].classList.remove('hidden');
  await planPanel.onTabShown();

  assert.equal(elements['plan-offline-label'].style.display, '');
  assert.equal(elements['plan-viewer'].style.display, 'none');
});

// ---------------------------------------------------------------------------
// selectDefaultLineage
// ---------------------------------------------------------------------------

test('selectDefaultLineage returns null for empty plans', () => {
  const {planPanel} = loadPlanPanelScript();
  assert.equal(planPanel.selectDefaultLineage([]), null);
  assert.equal(planPanel.selectDefaultLineage(null), null);
  assert.equal(planPanel.selectDefaultLineage({plans: []}), null);
});

test('selectDefaultLineage picks the newest not-closed not-approved lineage', () => {
  const {planPanel} = loadPlanPanelScript();
  const plans = [
    makePlan(1, [makeVersion(1)], {state: 'approved', takeoff: {v: 1, at: 'x'}}),
    makePlan(2, [makeVersion(1)], {state: 'superseded', closed: {as: 'superseded', at: 'x'}}),
    makePlan(3, [makeVersion(1)], {state: 'in flight'}),
    makePlan(4, [makeVersion(1)], {state: 'awaiting approval'}),
  ];
  const result = planPanel.selectDefaultLineage(plans);
  assert.equal(result.planId, 4);
  assert.equal(result.version, 1);
});

test('selectDefaultLineage falls back to the newest lineage when all are closed or approved', () => {
  const {planPanel} = loadPlanPanelScript();
  const plans = [
    makePlan(1, [makeVersion(1), makeVersion(2)], {state: 'approved', takeoff: {v: 2, at: 'x'}}),
    makePlan(2, [makeVersion(1)], {state: 'abandoned', closed: {as: 'abandoned', at: 'x'}}),
  ];
  const result = planPanel.selectDefaultLineage(plans);
  assert.equal(result.planId, 2);
  assert.equal(result.version, 1);
});

test('selectDefaultLineage selects the latest version of the chosen lineage', () => {
  const {planPanel} = loadPlanPanelScript();
  const plans = [
    makePlan(1, [makeVersion(1), makeVersion(2), makeVersion(3)], {state: 'in flight'}),
  ];
  const result = planPanel.selectDefaultLineage(plans);
  assert.equal(result.planId, 1);
  assert.equal(result.version, 3);
});

// ---------------------------------------------------------------------------
// isStaleVersion
// ---------------------------------------------------------------------------

test('isStaleVersion returns true when viewing a non-latest version', () => {
  const {planPanel} = loadPlanPanelScript();
  const plan = makePlan(1, [makeVersion(1), makeVersion(2), makeVersion(3)]);
  assert.equal(planPanel.isStaleVersion(plan, 1), true);
  assert.equal(planPanel.isStaleVersion(plan, 2), true);
  assert.equal(planPanel.isStaleVersion(plan, 3), false);
});

test('isStaleVersion returns false for the latest version', () => {
  const {planPanel} = loadPlanPanelScript();
  const plan = makePlan(1, [makeVersion(1)]);
  assert.equal(planPanel.isStaleVersion(plan, 1), false);
});

test('isStaleVersion returns false for a plan with no versions', () => {
  const {planPanel} = loadPlanPanelScript();
  assert.equal(planPanel.isStaleVersion({versions: []}, 1), false);
  assert.equal(planPanel.isStaleVersion(null, 1), false);
});

test('render shows the stale notice when an older version is selected', async () => {
  const elements = {};
  for (const id of ['tab-plans', 'plan-empty-state', 'plan-empty-text', 'plan-viewer', 'plan-selector',
    'plan-version-selector', 'plan-stale-notice']) {
    const classes = new Set(id === 'plan-stale-notice' ? ['hidden'] : []);
    elements[id] = {
      style: {},
      innerHTML: '',
      src: '',
      classList: {
        add(name) { classes.add(name); },
        toggle(name, force) {
          if (force) classes.add(name);
          else classes.delete(name);
        },
        contains(name) { return classes.has(name); },
      },
    };
  }
  elements['tab-plans'].classList.toggle = () => {};
  const document = {
    readyState: 'loading',
    addEventListener: () => {},
    getElementById: (id) => elements[id] || null,
    createElement: () => ({
      _listeners: {},
      addEventListener(ev, fn) { this._listeners[ev] = fn; },
      appendChild() {},
    }),
  };
  const fetch = async () => ({
    ok: true,
    json: async () => ({plans: [makePlan(1, [makeVersion(1), makeVersion(2)])]}),
    text: async () => '',
  });
  const {planPanel} = loadPlanPanelScript({document, fetch});

  await planPanel.refresh();
  assert.equal(elements['plan-stale-notice'].classList.contains('hidden'), true);
  planPanel.selectVersion('1');
  assert.equal(elements['plan-stale-notice'].classList.contains('hidden'), false);
});

// ---------------------------------------------------------------------------
// detectNewPlanOrVersion
// ---------------------------------------------------------------------------

test('detectNewPlanOrVersion returns null when nothing changed', () => {
  const {planPanel} = loadPlanPanelScript();
  const snap = {plans: [makePlan(1, [makeVersion(1)])]};
  assert.equal(planPanel.detectNewPlanOrVersion(snap, snap), null);
});

test('detectNewPlanOrVersion detects a new lineage', () => {
  const {planPanel} = loadPlanPanelScript();
  const prev = {plans: [makePlan(1, [makeVersion(1)])]};
  const next = {
    plans: [
      makePlan(1, [makeVersion(1)]),
      makePlan(2, [makeVersion(1)]),
    ],
  };
  const result = planPanel.detectNewPlanOrVersion(prev, next);
  assert.equal(result.planId, 2);
  assert.equal(result.version, 1);
});

test('detectNewPlanOrVersion detects a new version in an existing lineage', () => {
  const {planPanel} = loadPlanPanelScript();
  const prev = {plans: [makePlan(1, [makeVersion(1)])]};
  const next = {plans: [makePlan(1, [makeVersion(1), makeVersion(2)])]};
  const result = planPanel.detectNewPlanOrVersion(prev, next);
  assert.equal(result.planId, 1);
  assert.equal(result.version, 2);
});

test('detectNewPlanOrVersion returns null when only state changed (no new lineage or version)', () => {
  const {planPanel} = loadPlanPanelScript();
  const prev = {
    plans: [makePlan(1, [makeVersion(1)], {state: 'in flight'})],
  };
  const next = {
    plans: [makePlan(1, [makeVersion(1)], {state: 'awaiting approval'})],
  };
  const result = planPanel.detectNewPlanOrVersion(prev, next);
  assert.equal(result, null);
});

test('detectNewPlanOrVersion returns null when going from plans to empty', () => {
  const {planPanel} = loadPlanPanelScript();
  const prev = {plans: [makePlan(1, [makeVersion(1)])]};
  const next = {plans: []};
  assert.equal(planPanel.detectNewPlanOrVersion(prev, next), null);
});

// ---------------------------------------------------------------------------
// buildIframeUrl
// ---------------------------------------------------------------------------

test('buildIframeUrl builds a real /absolute_filepath URL with cbsession and cbpanel marker', () => {
  const {planPanel} = loadPlanPanelScript({sessionId: 'sess-42', sessionsRoot: '/home/alice/.charliebot/sessions'});
  const url = planPanel.buildIframeUrl('artifacts/plan_01.html', 'sess-42', '/home/alice/.charliebot/sessions');
  const expectedPath = '/absolute_filepath/home/alice/.charliebot/sessions/sess-42/artifacts/plan_01.html';
  assert.ok(url.startsWith(expectedPath), 'URL starts with the real /absolute_filepath path');
  assert.ok(url.indexOf('#cbsession=sess-42') !== -1, 'URL carries the cbsession fragment');
  assert.ok(url.indexOf('&cbpanel=1') !== -1, 'URL carries the cbpanel=1 marker');
});

test('buildIframeUrlFromVersion resolves the correct version file', () => {
  const {planPanel} = loadPlanPanelScript({sessionId: 's1', sessionsRoot: '/home/u/.charliebot/sessions'});
  const plan = makePlan(1, [
    makeVersion(1, 'artifacts/plan_01.html'),
    makeVersion(2, 'artifacts/plan_02.html'),
  ]);
  const url = planPanel.buildIframeUrlFromVersion(plan, 2, 's1', '/home/u/.charliebot/sessions');
  assert.ok(url.indexOf('artifacts/plan_02.html') !== -1, 'URL points to v2 file');
  assert.ok(url.indexOf('&cbpanel=1') !== -1, 'URL carries the panel marker');
});

test('buildIframeUrlFromVersion returns null for unknown version', () => {
  const {planPanel} = loadPlanPanelScript();
  const plan = makePlan(1, [makeVersion(1)]);
  assert.equal(planPanel.buildIframeUrlFromVersion(plan, 99, 's1', '/home/u/.charliebot/sessions'), null);
  assert.equal(planPanel.buildIframeUrlFromVersion(null, 1, 's1', '/home/u/.charliebot/sessions'), null);
});

// ---------------------------------------------------------------------------
// buildStandaloneUrl / buildStandaloneUrlFromVersion (Open in tab path)
// ---------------------------------------------------------------------------

test('buildStandaloneUrl builds a real /absolute_filepath URL with cbsession and NO cbpanel marker', () => {
  const {planPanel} = loadPlanPanelScript({sessionId: 'sess-42', sessionsRoot: '/home/alice/.charliebot/sessions'});
  const url = planPanel.buildStandaloneUrl('artifacts/plan_01.html', 'sess-42', '/home/alice/.charliebot/sessions');
  const expectedPath = '/absolute_filepath/home/alice/.charliebot/sessions/sess-42/artifacts/plan_01.html';
  assert.ok(url.startsWith(expectedPath), 'URL starts with the real /absolute_filepath path');
  assert.ok(url.indexOf('#cbsession=sess-42') !== -1, 'URL carries the cbsession fragment');
  assert.equal(url.indexOf('cbpanel'), -1, 'standalone URL must NOT carry the cbpanel marker');
});

test('buildStandaloneUrlFromVersion resolves the version file without cbpanel', () => {
  const {planPanel} = loadPlanPanelScript({sessionId: 's1', sessionsRoot: '/home/u/.charliebot/sessions'});
  const plan = makePlan(1, [
    makeVersion(1, 'artifacts/plan_01.html'),
    makeVersion(2, 'artifacts/plan_02.html'),
  ]);
  const url = planPanel.buildStandaloneUrlFromVersion(plan, 2, 's1', '/home/u/.charliebot/sessions');
  assert.ok(url.indexOf('artifacts/plan_02.html') !== -1, 'URL points to v2 file');
  assert.ok(url.indexOf('#cbsession=s1') !== -1, 'URL carries the cbsession fragment');
  assert.equal(url.indexOf('cbpanel'), -1, 'standalone URL must NOT carry the cbpanel marker');
});

test('buildStandaloneUrlFromVersion returns null for unknown version', () => {
  const {planPanel} = loadPlanPanelScript();
  const plan = makePlan(1, [makeVersion(1)]);
  assert.equal(planPanel.buildStandaloneUrlFromVersion(plan, 99, 's1', '/home/u/.charliebot/sessions'), null);
  assert.equal(planPanel.buildStandaloneUrlFromVersion(null, 1, 's1', '/home/u/.charliebot/sessions'), null);
});

// ---------------------------------------------------------------------------
// Compare with previous diff toggle: version predecessor, ?diff= query, viewer reload key
// ---------------------------------------------------------------------------

test('hasPredecessor: false for a single-version lineage, true from version 2 on', () => {
  const {planPanel} = loadPlanPanelScript();
  const single = makePlan(1, [makeVersion(1)]);
  assert.equal(planPanel.hasPredecessor(single, 1), false);
  const two = makePlan(1, [makeVersion(1), makeVersion(2)]);
  assert.equal(planPanel.hasPredecessor(two, 1), false);
  assert.equal(planPanel.hasPredecessor(two, 2), true);
});

test('predecessorVersion resolves the lineage version immediately before the selected one', () => {
  const {planPanel} = loadPlanPanelScript();
  const plan = makePlan(1, [makeVersion(1, 'a1.html'), makeVersion(2, 'a2.html'), makeVersion(3, 'a3.html')]);
  assert.equal(planPanel.predecessorVersion(plan, 3).file, 'a2.html');
  assert.equal(planPanel.predecessorVersion(plan, 2).file, 'a1.html');
  assert.equal(planPanel.predecessorVersion(plan, 1), null);
});

test('buildIframeUrlFromVersion with diff on adds ?diff= before the fragment; off and v1 omit it', () => {
  const {planPanel} = loadPlanPanelScript({sessionId: 's1', sessionsRoot: '/home/u/.charliebot/sessions'});
  const plan = makePlan(1, [
    makeVersion(1, 'artifacts/plan_01_v1.html'),
    makeVersion(2, 'artifacts/plan_02_v2.html'),
  ]);
  const on = planPanel.buildIframeUrlFromVersion(plan, 2, 's1', '/home/u/.charliebot/sessions', true);
  assert.ok(on.indexOf('?diff=artifacts/plan_01_v1.html') !== -1, 'on carries ?diff=<predecessor file>');
  assert.ok(on.indexOf('#cbsession=s1') > on.indexOf('?diff='), 'the cbsession fragment stays last');
  const off = planPanel.buildIframeUrlFromVersion(plan, 2, 's1', '/home/u/.charliebot/sessions', false);
  assert.equal(off.indexOf('?diff='), -1, 'off drops the query');
  const v1 = planPanel.buildIframeUrlFromVersion(plan, 1, 's1', '/home/u/.charliebot/sessions', true);
  assert.equal(v1.indexOf('?diff='), -1, 'version 1 has no predecessor to diff against');
});

test('buildStandaloneUrlFromVersion carries the same query when diff is on', () => {
  const {planPanel} = loadPlanPanelScript({sessionId: 's1', sessionsRoot: '/home/u/.charliebot/sessions'});
  const plan = makePlan(1, [
    makeVersion(1, 'artifacts/plan_01_v1.html'),
    makeVersion(2, 'artifacts/plan_02_v2.html'),
  ]);
  const on = planPanel.buildStandaloneUrlFromVersion(plan, 2, 's1', '/home/u/.charliebot/sessions', true);
  assert.ok(on.indexOf('?diff=artifacts/plan_01_v1.html') !== -1, 'on carries ?diff=<predecessor file>');
  assert.ok(on.indexOf('#cbsession=s1') > on.indexOf('?diff='), 'the cbsession fragment stays last');
  assert.equal(on.indexOf('cbpanel'), -1, 'standalone URL still carries no cbpanel marker');
  const off = planPanel.buildStandaloneUrlFromVersion(plan, 2, 's1', '/home/u/.charliebot/sessions', false);
  assert.equal(off.indexOf('?diff='), -1, 'off drops the query');
});

function makeToggleElements() {
  const classes = new Set(['hidden']);
  return {
    wrap: {
      classList: {
        add: (name) => classes.add(name),
        toggle: (name, force) => { if (force) classes.add(name); else classes.delete(name); },
        contains: (name) => classes.has(name),
      },
    },
    box: {checked: false},
  };
}

function makeTwoVersionRegistry() {
  return {plans: [makePlan(1, [
    makeVersion(1, 'artifacts/plan_01_v1.html'),
    makeVersion(2, 'artifacts/plan_02_v2.html'),
  ])]};
}

// Fetch stub answering the plans registry on /api/sessions/ and empty text for every
// other URL. Pass a zero-arg function to have the registry read at call time, so a
// test can swap it between fetches.
function makeRegistryFetch(registry) {
  return async (url) => {
    if (String(url).indexOf('/api/sessions/') !== -1)
      return {ok: true, json: async () => (typeof registry === 'function' ? registry() : registry)};
    return {ok: true, text: async () => ''};
  };
}

function makeTogglePanelHarness(elements, toggle) {
  elements['plan-diff-toggle-wrap'] = toggle.wrap;
  elements['plan-diff-toggle'] = toggle.box;
  const {viewer, writes} = makeRecordingViewer();
  elements['plan-viewer'] = viewer;
  return {viewer, writes};
}

test('diff toggle renders: absent for a single-version lineage, visible and on from version 2', async () => {
  const elements = makePanelElements();
  const toggle = makeToggleElements();
  const {viewer} = makeTogglePanelHarness(elements, toggle);
  const fetch = makeRegistryFetch({plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01_v1.html')])]});
  const {planPanel} = loadPlanPanelScript({document: makePlanDocument(elements), fetch});
  await planPanel.refresh();
  assert.equal(toggle.wrap.classList.contains('hidden'), true, 'v1 lineage: the toggle is absent');

  const elements2 = makePanelElements();
  const toggle2 = makeToggleElements();
  const {viewer: viewer2} = makeTogglePanelHarness(elements2, toggle2);
  const fetch2 = makeRegistryFetch(makeTwoVersionRegistry);
  const {planPanel: pp2} = loadPlanPanelScript({document: makePlanDocument(elements2), fetch: fetch2});
  await pp2.refresh();
  assert.equal(toggle2.wrap.classList.contains('hidden'), false, 'version 2: the toggle is present');
  assert.equal(toggle2.box.checked, true, 'version 2: the toggle starts on');
  assert.ok(viewer2.src.indexOf('?diff=artifacts/plan_01_v1.html') !== -1,
    'the iframe URL carries ?diff=<predecessor file>');
  assert.ok(viewer2.src.indexOf('#cbsession=') > viewer2.src.indexOf('?diff='), 'the cbsession fragment stays last');
});

test('turning the toggle off drops the query and reloads the iframe; on restores it', async () => {
  const elements = makePanelElements();
  const toggle = makeToggleElements();
  const {viewer, writes} = makeTogglePanelHarness(elements, toggle);
  const fetch = makeRegistryFetch(makeTwoVersionRegistry);
  const {planPanel} = loadPlanPanelScript({document: makePlanDocument(elements), fetch});
  await planPanel.refresh();
  assert.ok(viewer.src.indexOf('?diff=artifacts/plan_01_v1.html') !== -1, 'loaded with the diff query');
  const writesAfterOn = writes.length;

  planPanel.setDiffEnabled(false);
  assert.equal(writes.length, writesAfterOn + 1, 'flipping the toggle changes the reload key: the iframe reloads');
  assert.equal(viewer.src.indexOf('?diff='), -1, 'off state drops the ?diff= query');
  assert.ok(viewer.src.indexOf('#cbsession=') !== -1, 'the clean URL keeps the cbsession fragment');
  assert.equal(toggle.box.checked, false, 'the checkbox reflects the off state');

  planPanel.setDiffEnabled(true);
  assert.equal(writes.length, writesAfterOn + 2, 'flipping back on reloads again');
  assert.ok(viewer.src.indexOf('?diff=artifacts/plan_01_v1.html') !== -1, 'on state restores the query');
  assert.equal(toggle.box.checked, true, 'the checkbox reflects the on state');
});

test('openPlan defaults a pre-registry version to diff after the registry resolves', async () => {
  const elements = makePanelElements();
  const toggle = makeToggleElements();
  const {viewer} = makeTogglePanelHarness(elements, toggle);
  let resolveRegistry;
  const fetch = async (url) => {
    if (String(url).indexOf('/api/sessions/') !== -1) {
      return new Promise((resolve) => { resolveRegistry = resolve; });
    }
    return {ok: true, text: async () => ''};
  };
  const {context, planPanel} = loadPlanPanelScript({document: makePlanDocument(elements), fetch});
  let tabPromise;
  context.switchTab = () => { tabPromise = planPanel.onTabShown(); };

  planPanel.openPlan(1, 2);
  resolveRegistry({ok: true, json: async () => makeTwoVersionRegistry()});
  await tabPromise;

  assert.equal(toggle.box.checked, true, 'the selected v2 defaults to diff after the registry resolves');
  assert.ok(viewer.src.indexOf('?diff=artifacts/plan_01_v1.html') !== -1,
    'the resolved v2 viewer URL carries the predecessor diff');
});

test('selecting another version resets the toggle to the new version default', async () => {
  const elements = makePanelElements();
  const toggle = makeToggleElements();
  const {viewer} = makeTogglePanelHarness(elements, toggle);
  const fetch = makeRegistryFetch(makeTwoVersionRegistry);
  const {planPanel} = loadPlanPanelScript({document: makePlanDocument(elements), fetch});
  await planPanel.refresh();
  assert.equal(toggle.box.checked, true, 'v2 selected by default, toggle on');

  planPanel.setDiffEnabled(false);
  assert.equal(toggle.box.checked, false, 'user turned the toggle off');

  planPanel.selectVersion('1');
  assert.equal(toggle.wrap.classList.contains('hidden'), true, 'v1: the toggle is absent');
  planPanel.selectVersion('2');
  assert.equal(toggle.wrap.classList.contains('hidden'), false, 'back on v2: the toggle is present');
  assert.equal(toggle.box.checked, true, 'a version change restarts the toggle from the on default');
  assert.ok(viewer.src.indexOf('?diff=artifacts/plan_01_v1.html') !== -1, 'the diff query is back');
});

// ---------------------------------------------------------------------------
// ensureLoaded / ready — session-keyed load (SPA switch safety)
// ---------------------------------------------------------------------------

function makeSessionFetch(registries) {
  return async (url) => {
    const m = String(url).match(/\/api\/sessions\/([^/]+)\/plans/);
    const sid = m ? decodeURIComponent(m[1]) : null;
    return {ok: true, json: async () => registries[sid] || {plans: []}};
  };
}

test('ready() reloads the registry for the current session after an SPA session switch', async () => {
  const registries = {
    A: {plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')], {title: 'Plan A'})]},
    B: {plans: [makePlan(9, [makeVersion(1, 'artifacts/plan_01.html')], {title: 'Plan B'})]},
  };
  const {context, planPanel} = loadPlanPanelScript({sessionId: 'A', fetch: makeSessionFetch(registries)});

  await planPanel.ready();
  assert.equal(planPanel.getRegistrySnapshot().plans[0].id, 1, 'loads the current (A) session registry');

  // Session switching is an in-place SPA swap: SESSION_ID changes with no reload.
  context.SESSION_ID = 'B';
  await planPanel.ready();
  const snap = planPanel.getRegistrySnapshot();
  assert.equal(snap.plans[0].id, 9, 'ready() re-fetches session B, not the stale session A snapshot');
  assert.equal(snap.plans[0].title, 'Plan B');
});

test('ensureLoaded issues a single fetch per session across repeated ready() calls', async () => {
  let calls = 0;
  const fetch = async (url) => {
    calls += 1;
    return {ok: true, json: async () => ({plans: [makePlan(1, [makeVersion(1)])]})};
  };
  const {planPanel} = loadPlanPanelScript({sessionId: 'A', fetch});
  await Promise.all([planPanel.ready(), planPanel.ready(), planPanel.ready()]);
  assert.equal(calls, 1, 'no polling / no per-call refetch for the same session');
});

// ---------------------------------------------------------------------------
// Item 1: single session-checked commit point — stale session / generation
// ---------------------------------------------------------------------------

test('_commitRegistry discards a stale-session write (session switched mid-flight)', async () => {
  let resolveApi;
  const fetch = async (url) => {
    if (String(url).indexOf('/api/sessions/') !== -1) {
      return new Promise((resolve) => { resolveApi = resolve; });
    }
    return {ok: true, text: async () => ''};
  };
  const {context, planPanel} = loadPlanPanelScript({sessionId: 'A', fetch});
  const readyPromise = planPanel.ready();
  // Session switches before the fetch completes.
  context.SESSION_ID = 'B';
  resolveApi({ok: true, json: async () => ({plans: [makePlan(1, [makeVersion(1)], {title: 'A plan'})]})});
  await readyPromise;
  const snap = planPanel.getRegistrySnapshot();
  assert.equal(snap.plans.length, 0, 'stale session-A write discarded after switch to B');
});

test('_commitRegistry discards a stale-generation write (newer fetch supersedes older)', async () => {
  const queue = [];
  let calls = 0;
  const fetch = async (url) => {
    if (String(url).indexOf('/api/sessions/') !== -1) {
      calls += 1;
      const myCall = calls;
      return new Promise((resolve) => { queue.push({myCall, resolve}); });
    }
    return {ok: true, text: async () => ''};
  };
  const {planPanel} = loadPlanPanelScript({sessionId: 'A', fetch});
  const r1 = planPanel.refresh();
  const r2 = planPanel.refresh();
  assert.equal(queue.length, 2, 'two /api fetches in flight');
  // Resolve the newer (r2, generation 2) first.
  queue[1].resolve({ok: true, json: async () => ({plans: [makePlan(2, [makeVersion(1)], {title: 'newer'})]})});
  await r2;
  // Then resolve the older (r1, generation 1); its commit must be discarded.
  queue[0].resolve({ok: true, json: async () => ({plans: [makePlan(1, [makeVersion(1)], {title: 'older'})]})});
  await r1;
  const snap = planPanel.getRegistrySnapshot();
  assert.equal(snap.plans.length, 1);
  assert.equal(snap.plans[0].id, 2, 'newer generation wins; older stale write discarded');
});

test('_commitRegistry warns and renders normally when the response carries a non-empty errors array', async () => {
  const warnings = [];
  const fetch = makeRegistryFetch({plans: [makePlan(1, [makeVersion(1)])], errors: ['boom']});
  const {context, planPanel} = loadPlanPanelScript({sessionId: 's1', fetch});
  context.console.warn = (...args) => { warnings.push(args); };
  await planPanel.refresh();
  assert.equal(warnings.length, 1, 'non-empty errors array is warned once');
  assert.equal(planPanel.getRegistrySnapshot().plans.length, 1, 'registry still rendered normally');
});

// ---------------------------------------------------------------------------
// Item 2: navigation invariant — same-selection render keeps src untouched
// ---------------------------------------------------------------------------

function makePanelElements() {
  const elements = {};
  for (const id of ['tab-plans', 'plan-toolbar', 'plan-empty-state', 'plan-empty-text', 'plan-selector',
    'plan-version-selector', 'plan-stale-notice']) {
    const classes = new Set();
    elements[id] = {
      style: {},
      innerHTML: '',
      classList: {
        add(name) { classes.add(name); },
        remove(name) { classes.delete(name); },
        toggle(name, force) {
          if (force) classes.add(name);
          else classes.delete(name);
        },
        contains(name) { return classes.has(name); },
      },
    };
  }
  return elements;
}

test('_renderViewer leaves iframe.src untouched when selection is unchanged', async () => {
  const elements = makePanelElements();
  let srcVal = '';
  const srcWrites = [];
  const viewer = {
    style: {},
    addEventListener: () => {},
    classList: {add() {}, toggle() {}, contains() { return false; }},
  };
  Object.defineProperty(viewer, 'src', {
    get() { return srcVal; },
    set(v) { srcWrites.push(v); srcVal = v; },
    configurable: true, enumerable: true,
  });
  elements['plan-viewer'] = viewer;
  const document = {
    readyState: 'loading',
    addEventListener: () => {},
    getElementById: (id) => elements[id] || null,
    createElement: () => ({addEventListener() {}, appendChild() {}}),
  };
  const fetch = makeRegistryFetch({plans: [makePlan(1, [makeVersion(1), makeVersion(2)])]});
  const {planPanel} = loadPlanPanelScript({document, fetch});
  await planPanel.refresh();
  const writesAfterRefresh = srcWrites.length;
  assert.ok(writesAfterRefresh >= 1, 'initial render navigates the iframe');
  // Re-render with the same selection → no new src write.
  planPanel.render();
  assert.equal(srcWrites.length, writesAfterRefresh, 'same selection does not reload the iframe');
  // A selection jump navigates → a new src write.
  planPanel.selectVersion('1');
  assert.ok(srcWrites.length > writesAfterRefresh, 'a selection jump reloads the iframe');
});

// ---------------------------------------------------------------------------
// Item 3: no forced tab switch on plan update
// ---------------------------------------------------------------------------

test('onPlanUpdated keeps the badge + selection jump but does not force a tab switch', async () => {
  let registryResponse = {plans: [makePlan(1, [makeVersion(1)])]};
  const fetch = makeRegistryFetch(() => registryResponse);
  const switchCalls = [];
  const {context, planPanel} = loadPlanPanelScript({sessionId: 's1', fetch});
  context.switchTab = (t) => { switchCalls.push(t); };
  await planPanel.onPlanUpdated(1);
  assert.deepEqual(switchCalls, [], 'no switch on first plan appearance');
  registryResponse = {plans: [makePlan(1, [makeVersion(1), makeVersion(2)])]};
  await planPanel.onPlanUpdated(1);
  assert.deepEqual(switchCalls, [], 'no switch even when a new version appears');
});

// ---------------------------------------------------------------------------
// Item 4: formatPlanStateLabel variants + selector label use
// ---------------------------------------------------------------------------

test('formatPlanStateLabel: plain state, takeoff-qualified approved, and selector use', async () => {
  const {planPanel} = loadPlanPanelScript();
  assert.equal(planPanel.formatPlanStateLabel(null), '');
  assert.equal(planPanel.formatPlanStateLabel({state: 'in flight'}), 'in flight');
  assert.equal(planPanel.formatPlanStateLabel({state: 'awaiting approval'}), 'awaiting approval');
  assert.equal(planPanel.formatPlanStateLabel({state: 'approved', takeoff: {v: 3}}), 'approved \u00B7 v3');
  assert.equal(planPanel.formatPlanStateLabel({state: 'in flight', takeoff: {v: 3}}), 'in flight');
  assert.equal(planPanel.formatPlanStateLabel({state: 'approved'}), 'approved');
  assert.equal(planPanel.formatPlanStateLabel({}), '');

  // The plan-selector label uses formatPlanStateLabel (takeoff-qualified when approved).
  const elements = makePanelElements();
  const sel = {innerHTML: '', style: {}, classList: {add() {}, toggle() {}, contains() { return false; }}};
  elements['plan-selector'] = sel;
  elements['plan-viewer'] = {style: {}, src: '', addEventListener: () => {}, classList: {add() {}, toggle() {}, contains() { return false; }}};
  const document = {
    readyState: 'loading', addEventListener: () => {},
    getElementById: (id) => elements[id] || null,
    createElement: () => ({addEventListener() {}, appendChild() {}}),
  };
  const fetch =
      makeRegistryFetch({plans: [makePlan(1, [makeVersion(1)], {state: 'approved', takeoff: {v: 1, at: 'x'}})]});
  const {planPanel: pp} = loadPlanPanelScript({document, fetch});
  await pp.refresh();
  assert.ok(sel.innerHTML.indexOf('approved \u00B7 v1') !== -1, 'selector label is takeoff-qualified');
});

// ---------------------------------------------------------------------------
// Session-change resync: the viewer reloads on a session switch even when
// (planId, version) is unchanged; onActiveSessionChanged() blanks the iframe
// synchronously and re-fetches; a plain reconnect only marks stale.
// ---------------------------------------------------------------------------

function makeRecordingViewer() {
  const writes = [];
  let srcVal = '';
  const viewer = {
    style: {},
    addEventListener: () => {},
    classList: {add() {}, toggle() {}, contains() { return false; }},
  };
  Object.defineProperty(viewer, 'src', {
    get() { return srcVal; },
    set(v) { writes.push(v); srcVal = v; },
    configurable: true, enumerable: true,
  });
  return {viewer, writes};
}

function makePlanDocument(elements) {
  return {
    readyState: 'loading',
    addEventListener: () => {},
    getElementById: (id) => elements[id] || null,
    createElement: () => ({addEventListener() {}, appendChild() {}}),
  };
}

// Loads the panel with a recording viewer installed as #plan-viewer. Every
// switch/blank test needs the same three pieces: the element stubs, the
// recorded src writes, and the live context whose SESSION_ID it mutates. Each
// needs them captured before the panel's constructor reads the DOM.
function loadPanelWithViewer({fetch, sessionId = 'A', elements = makePanelElements()}) {
  const {viewer, writes} = makeRecordingViewer();
  elements['plan-viewer'] = viewer;
  const {context, planPanel} = loadPlanPanelScript({
    document: makePlanDocument(elements),
    fetch,
    sessionId,
  });
  return {elements, viewer, writes, context, planPanel};
}

function makeSessionFetchWithFiles(registries) {
  const plansFetch = makeSessionFetch(registries);
  return async (url) => {
    if (String(url).indexOf('/api/sessions/') !== -1) return plansFetch(url);
    return {ok: true, text: async () => ''};
  };
}

test('a plan painted before the network drops stays on the next Plans show', async () => {
  const elements = makePanelElements();
  elements['plan-offline-label'] = createElement({id: 'plan-offline-label'});
  const {viewer} = makeRecordingViewer();
  elements['plan-viewer'] = viewer;
  const navigator = {onLine: true};
  const {planPanel} = loadPlanPanelScript({
    document: makePlanDocument(elements),
    navigator,
    fetch: makeSessionFetchWithFiles({A: {plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')])]}}),
    sessionId: 'A',
  });
  await planPanel.onTabShown();
  const painted = viewer.src;
  assert.notEqual(painted, '');

  navigator.onLine = false;
  await planPanel.onTabShown();

  assert.equal(viewer.src, painted);
  assert.notEqual(viewer.style.display, 'none');
});

test('a shown tab loads the committed plan page before a stale registry read returns', async () => {
  const elements = makePanelElements();
  const registry = {plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')])]};
  let held = false;
  const {viewer, planPanel} = loadPanelWithViewer({elements,
    fetch: async () => held ? new Promise(() => {}) : {ok: true, json: async () => registry}});
  elements['tab-plans'].classList.add('hidden');
  await planPanel.onActiveSessionChanged();
  assert.equal(viewer.src, '');

  held = true;
  planPanel.invalidate();
  elements['tab-plans'].classList.remove('hidden');
  planPanel.onTabShown();

  assert.ok(viewer.src.indexOf('plan_01.html') !== -1, viewer.src);
});

test('a plan address assigned offline is assigned again back online', async () => {
  const navigator = {onLine: true};
  const {viewer} = makeRecordingViewer();
  const elements = makePanelElements();
  elements['plan-offline-label'] = createElement({id: 'plan-offline-label'});
  elements['plan-viewer'] = viewer;
  const writes = [];
  const assigned = Object.getOwnPropertyDescriptor(viewer, 'src');
  Object.defineProperty(viewer, 'src', {get: assigned.get, set(v) { writes.push(v); assigned.set(v); }});
  const {planPanel} = loadPlanPanelScript({document: makePlanDocument(elements), navigator, sessionId: 'A',
    fetch: makeSessionFetchWithFiles({A: {plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')])]}})});
  elements['tab-plans'].classList.add('hidden');
  await planPanel.onActiveSessionChanged();

  navigator.onLine = false;
  elements['tab-plans'].classList.remove('hidden');
  planPanel.openPlan(1, 1);
  const offlineWrites = writes.length;
  navigator.onLine = true;
  await planPanel.onTabShown();

  assert.ok(writes.length > offlineWrites, 'the online paint assigns the address again');
});

test('viewer reloads on a session change even when (planId, version) is unchanged across sessions', async () => {
  const registries = {
    A: {plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')])]},
    B: {plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')])]},
  };
  const {elements, viewer, writes, context, planPanel} =
    loadPanelWithViewer({fetch: makeSessionFetchWithFiles(registries)});

  await planPanel.refresh();
  const writesAfterA = writes.length;
  assert.ok(writesAfterA >= 1, 'initial render loads the iframe for session A');
  assert.ok(viewer.src.indexOf('sessions/A/') !== -1, 'iframe URL targets session A');

  // SPA session switch: same (planId, version) in B, but the session differs.
  context.SESSION_ID = 'B';
  await planPanel.onActiveSessionChanged();
  assert.ok(writes.length > writesAfterA, 'viewer reloads on session change even with same planId/version');
  assert.ok(viewer.src.indexOf('sessions/B/') !== -1, 'new iframe URL targets session B');
  assert.ok(viewer.src.indexOf('sessions/A/') === -1, 'new iframe URL no longer targets session A');
});

test('onActiveSessionChanged blanks iframe.src synchronously before the new registry fetch resolves', async () => {
  const fetchQueue = [];
  const fetch = async (url) => {
    if (String(url).indexOf('/api/sessions/') !== -1) {
      return new Promise((resolve) => { fetchQueue.push({url, resolve}); });
    }
    return {ok: true, text: async () => ''};
  };
  const {viewer, writes, context, planPanel} = loadPanelWithViewer({fetch});

  // Load session A with a plan so the viewer has content to blank.
  const refreshA = planPanel.refresh();
  assert.equal(fetchQueue.length, 1, 'refresh fetched A registry');
  fetchQueue[0].resolve({ok: true, json: async () => ({plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')])]})});
  await refreshA;
  assert.ok(viewer.src.indexOf('sessions/A/') !== -1, 'viewer loaded session A');
  const writesAfterA = writes.length;

  // SPA session switch to B. onActiveSessionChanged blanks the iframe
  // synchronously, then starts an async refresh for B's registry.
  context.SESSION_ID = 'B';
  const pendingChange = planPanel.onActiveSessionChanged();
  // Synchronous assertion: the iframe is blanked before B's fetch resolves.
  assert.equal(viewer.src, '', 'iframe.src is blanked synchronously before the fetch resolves');
  assert.ok(writes.length > writesAfterA, 'a blank src write happened synchronously');

  // Now resolve B's registry (also has a plan) and await.
  assert.equal(fetchQueue.length, 2, 'refresh fetched B registry');
  fetchQueue[1].resolve({ok: true, json: async () => ({plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')])]})});
  await pendingChange;
  assert.ok(viewer.src.indexOf('sessions/B/') !== -1, 'viewer reloaded with session B URL after fetch resolved');
});

test('a committed load unstales the registry; only invalidate() (a network loss) makes onTabShown refetch', async () => {
  const fetchCalls = [];
  const fetch = async (url) => {
    if (String(url).indexOf('/api/sessions/') !== -1) {
      fetchCalls.push(url);
      return {ok: true, json: async () => ({plans: [makePlan(1, [makeVersion(1), makeVersion(2)])]})};
    }
    return {ok: true, text: async () => ''};
  };
  const {elements, planPanel} = loadPanelWithViewer({fetch});

  await planPanel.refresh();
  // The commit unstales the registry: a page-driven reconnect (a switch) must
  // not make the next tab open refetch what the switch just loaded.
  const callsAfterLoad = fetchCalls.length;
  await planPanel.onTabShown();
  assert.equal(fetchCalls.length, callsAfterLoad, 'onTabShown after a committed load issues no fetch');

  // Select an older version so selection state is populated and observable.
  planPanel.selectVersion('1');
  planPanel.render();
  const vsel = elements['plan-version-selector'];
  assert.ok(vsel.innerHTML.indexOf('value="1" selected') !== -1, 'v1 is selected');

  // A network loss stales the registry: the next tab open refetches once.
  planPanel.invalidate();
  await planPanel.onTabShown();
  assert.ok(fetchCalls.length > callsAfterLoad, 'invalidate made onTabShown refresh');
  planPanel.render();
  assert.ok(vsel.innerHTML.indexOf('value="1" selected') !== -1, 'selection survives the refetch');
});

test('a registry loaded before the first tab show hides the empty toolbar of a plan-less session', async () => {
  const {elements, planPanel} = loadPanelWithViewer({fetch: makeSessionFetchWithFiles({A: {plans: []}})});
  // The chat's artifact cards load the registry at page load; no show has painted the panel yet.
  elements['tab-plans'].classList.add('hidden');   // as the template has it before a show
  await planPanel.ready();
  assert.equal(elements['plan-toolbar'].classList.contains('hidden'), false, 'template default keeps the toolbar');

  elements['tab-plans'].classList.remove('hidden');   // onShow unhides the tab before it calls the panel
  await planPanel.onTabShown();
  assert.equal(elements['plan-toolbar'].classList.contains('hidden'), true, 'the first show hides the empty toolbar');
  assert.equal(elements['plan-empty-state'].style.display, '', 'the empty state stays');
});

test('a registry loaded before the first tab show paints the session plans on that show', async () => {
  let calls = 0;
  const fetch = async (url) => {
    if (String(url).indexOf('/api/sessions/') !== -1) {
      calls += 1;
      return {ok: true, json: async () => ({plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')], {title: 'Plan A'})]})};
    }
    return {ok: true, text: async () => ''};
  };
  const {elements, planPanel} = loadPanelWithViewer({fetch});
  await planPanel.ready();
  const callsAfterLoad = calls;

  await planPanel.onTabShown();
  assert.equal(calls, callsAfterLoad, 'the first show paints the committed registry without a second fetch');
  assert.equal(elements['plan-toolbar'].classList.contains('hidden'), false, 'the toolbar shows for a session with plans');
  assert.equal(elements['plan-empty-state'].style.display, 'none', 'the empty-state note hides');
  assert.ok(elements['plan-selector'].innerHTML.indexOf('Plan A') !== -1, 'the plan is in the selector');
});

test('onActiveSessionChanged renders the empty state and clears the iframe when the new session has no plans', async () => {
  const registries = {
    A: {plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')])]},
    B: {plans: []},
  };
  const {elements, viewer, context, planPanel} =
    loadPanelWithViewer({fetch: makeSessionFetchWithFiles(registries)});

  await planPanel.refresh();
  assert.ok(viewer.src.indexOf('sessions/A/') !== -1, 'viewer loaded for session A');
  assert.equal(elements['plan-empty-state'].style.display, 'none', 'empty state hidden when A has plans');
  assert.equal(elements['plan-toolbar'].classList.contains('hidden'), false, 'toolbar shown when A has plans');

  context.SESSION_ID = 'B';
  await planPanel.onActiveSessionChanged();
  assert.equal(elements['plan-empty-state'].style.display, '', 'empty state is shown for the plan-less session B');
  assert.equal(elements['plan-toolbar'].classList.contains('hidden'), true, 'toolbar hidden for the plan-less session B');
  assert.equal(viewer.src, '', 'iframe src is cleared');
  assert.equal(elements['plan-viewer'].style.display, 'none', 'viewer is hidden');
});

// ---------------------------------------------------------------------------
// Session-switch residue: a session switch must leave no visible trace of the
// previous session's plans in the panel (empty state + cleared selectors +
// cleared tab dot). The next tab-open retries until the new session loads.
// P1–P4 pin the new behavior; P5 guards the same-session fast path.
// ---------------------------------------------------------------------------

test('P1: hook refresh fails on switch, then onTabShown shows empty state before re-fetch and new plans after', async () => {
  const fetchQueue = [];
  const fetch = async (url) => {
    if (String(url).indexOf('/api/sessions/') !== -1) {
      return new Promise((resolve, reject) => { fetchQueue.push({url, resolve, reject}); });
    }
    return {ok: true, text: async () => ''};
  };
  const {elements, viewer, context, planPanel} = loadPanelWithViewer({fetch});

  // Load session A with a plan so the registry has content to clear.
  const refreshA = planPanel.refresh();
  assert.equal(fetchQueue.length, 1, 'refresh fetched A registry');
  fetchQueue[0].resolve({ok: true, json: async () => ({plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')], {title: 'Plan A'})]})});
  await refreshA;
  assert.ok(elements['plan-selector'].innerHTML.indexOf('Plan A') !== -1, 'A rendered in the selector');

  // SPA switch to B; the switch's registry load fails.
  context.SESSION_ID = 'B';
  const hookPromise = planPanel.onActiveSessionChanged();
  assert.equal(fetchQueue.length, 2, 'the switch fetched B registry');
  fetchQueue[1].reject(new Error('boom'));
  await hookPromise;
  // The failed load committed an empty registry for B, so no row of A remains.
  assert.equal(planPanel.getRegistrySnapshot().plans.length, 0, 'failed load left an empty registry for the new session');

  // Open the plans tab: onTabShown resets first (empty state), then re-fetches.
  const tabPromise = planPanel.onTabShown();
  assert.equal(planPanel.getRegistrySnapshot().plans.length, 0, 'panel reset to empty state before the re-fetch resolves');
  assert.equal(elements['plan-empty-state'].style.display, '', 'empty state shown before the re-fetch resolves');
  assert.equal(elements['plan-selector'].innerHTML, '', 'selector cleared before the re-fetch resolves');
  assert.equal(fetchQueue.length, 3, 'onTabShown re-fetched the new session registry');
  fetchQueue[2].resolve({ok: true, json: async () => ({plans: [makePlan(9, [makeVersion(1, 'artifacts/plan_01.html')], {title: 'Plan B'})]})});
  await tabPromise;
  const snap = planPanel.getRegistrySnapshot();
  assert.equal(snap.plans.length, 1, 'new session plans rendered after the re-fetch');
  assert.equal(snap.plans[0].id, 9, 'the new session plan is shown, not the previous session');
});

test('P2: SESSION_ID = null then onTabShown clears plan-selector and issues no fetch', async () => {
  const registries = {
    A: {plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')], {title: 'Plan A'})]},
  };
  const fetchCalls = [];
  const fetch = async (url) => {
    fetchCalls.push(url);
    if (String(url).indexOf('/api/sessions/') !== -1) {
      const plansFetch = makeSessionFetch(registries);
      return plansFetch(url);
    }
    return {ok: true, text: async () => ''};
  };
  const {elements, viewer, context, planPanel} = loadPanelWithViewer({fetch});

  await planPanel.refresh();
  assert.ok(elements['plan-selector'].innerHTML.indexOf('Plan A') !== -1, 'plan-selector populated for A');
  const callsBefore = fetchCalls.length;

  // Session deleted: SESSION_ID goes null. Opening the plans tab must show the
  // empty state, clear the selector, and issue no HTTP request.
  context.SESSION_ID = null;
  await planPanel.onTabShown();
  assert.equal(planPanel.getRegistrySnapshot().plans.length, 0, 'empty registry after session deletion');
  assert.equal(elements['plan-selector'].innerHTML, '', 'plan-selector cleared');
  assert.equal(elements['plan-empty-state'].style.display, '', 'empty state shown');
  assert.equal(fetchCalls.length, callsBefore, 'onTabShown issued no fetch when SESSION_ID is null');
});

test('P3: switch to a session with no plans clears #plan-selector', async () => {
  const registries = {
    A: {plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')], {title: 'Plan A'})]},
    B: {plans: []},
  };
  const {elements, viewer, context, planPanel} =
    loadPanelWithViewer({fetch: makeSessionFetchWithFiles(registries)});

  await planPanel.refresh();
  assert.ok(elements['plan-selector'].innerHTML.indexOf('Plan A') !== -1, 'plan-selector populated for A');

  context.SESSION_ID = 'B';
  await planPanel.onActiveSessionChanged();
  assert.equal(planPanel.getRegistrySnapshot().plans.length, 0, 'empty registry for plan-less B');
  assert.equal(elements['plan-empty-state'].style.display, '', 'empty state shown for B');
  assert.equal(elements['plan-selector'].innerHTML, '', 'plan-selector cleared for plan-less B');
});

test('P4: tab dot cleared on a session change (hook-success via Edit 2 and hook-skipped via Edit 1 fallback)', async () => {
  const dot = {style: {display: ''}, className: ''};
  const elements = makePanelElements();
  elements['btn-chat-plans'] = {
    querySelector: () => dot,
    appendChild() {},
  };

  const registries = {
    A: {plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')], {title: 'Plan A'})]},
    B: {plans: [makePlan(9, [makeVersion(1, 'artifacts/plan_01.html')], {title: 'Plan B'})]},
  };

  // --- Part A: hook succeeds — Edit 2 clears the dot ---
  dot.style.display = '';
  const {context, planPanel} =
    loadPanelWithViewer({fetch: makeSessionFetchWithFiles(registries), elements});
  await planPanel.refresh();
  context.SESSION_ID = 'B';
  await planPanel.onActiveSessionChanged();
  assert.equal(dot.style.display, 'none', 'hook-success path clears the dot (Edit 2)');

  // --- Part B: a path that skips the hook — Edit 1 fallback clears the dot ---
  dot.style.display = '';
  const fetchQueue = [];
  const fetchB = async (url) => {
    if (String(url).indexOf('/api/sessions/') !== -1) {
      return new Promise((resolve, reject) => { fetchQueue.push({url, resolve, reject}); });
    }
    return {ok: true, text: async () => ''};
  };
  const {context: ctxB, planPanel: ppB} = loadPanelWithViewer({fetch: fetchB, elements});
  // The session changes but onActiveSessionChanged is NOT called (a path that
  // skips the hook). onTabShown detects the mismatch and resets.
  ctxB.SESSION_ID = 'B';
  const tabPromise = ppB.onTabShown();
  assert.equal(dot.style.display, 'none', 'hook-skipped path clears the dot via onTabShown (Edit 1 fallback)');
  assert.equal(fetchQueue.length, 1, 'onTabShown re-fetches after the reset');
  fetchQueue[0].resolve({ok: true, json: async () => ({plans: [makePlan(9, [makeVersion(1, 'artifacts/plan_01.html')], {title: 'Plan B'})]})});
  await tabPromise;
});

test('P5: same session, onTabShown twice — the second call issues no fetch', async () => {
  const fetchCalls = [];
  const fetch = async (url) => {
    fetchCalls.push(url);
    if (String(url).indexOf('/api/sessions/') !== -1) {
      return {ok: true, json: async () => ({plans: [makePlan(1, [makeVersion(1, 'artifacts/plan_01.html')])]})};
    }
    return {ok: true, text: async () => ''};
  };
  const {elements, viewer, planPanel} = loadPanelWithViewer({fetch});

  // Load A so _loadedSessionId === 'A' (no session mismatch on later tab shows).
  await planPanel.refresh();
  const callsAfterLoad = fetchCalls.length;

  // First onTabShown: the load committed, so the registry is current — no fetch.
  await planPanel.onTabShown();
  assert.equal(fetchCalls.length, callsAfterLoad, 'onTabShown after a committed load issues no fetch');

  // A network loss stales the registry: the next tab open re-fetches once.
  planPanel.invalidate();
  await planPanel.onTabShown();
  assert.ok(fetchCalls.length > callsAfterLoad, 'invalidate made onTabShown refresh');

  // Second onTabShown: _stale now false, same session → fast path, no fetch.
  const callsAfterFirst = fetchCalls.length;
  await planPanel.onTabShown();
  assert.equal(fetchCalls.length, callsAfterFirst, 'second onTabShown issues no fetch (stale fast path survives)');
});
