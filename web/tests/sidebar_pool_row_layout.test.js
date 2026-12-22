const assert = require('node:assert/strict');
const test = require('node:test');

const {loadGroups, modelSpan} = require('./sidebar_groups_context_stub');

// The page's label table for the synthetic pools.
const SYNTHETIC_POOLS = [
  {id: 'pool-a', label: 'Pool A'},
  {id: 'pool-c', label: 'Pool C'},
];
const SYNTHETIC_LABELS = {
  'pool-a': {'': ['Pool A', 'Pool A'], 'member-a': ['Pool A → Fam · Member A', 'Pool A → Member A']},
  'pool-c': {'': ['Pool C', 'Pool C'], 'member-c': ['Other label', 'Other']},
  'single-a': {'': ['Fam · Single A', 'Single A']},
};

function syntheticContext() {
  const context = loadGroups();
  context.BACKEND_POOLS = SYNTHETIC_POOLS;
  context.BACKEND_LABELS = SYNTHETIC_LABELS;
  return context;
}

function renderWithSyntheticBackends(session) {
  return syntheticContext().Sidebar.renderSessionItem(
    {id: 's1', name: 'demo session', updated_at: '2026-07-29T17:12:00Z', ...session},
    'all'
  );
}

// The date line is the wrapper that holds the .session-time span. Every row's date line is one flex row, so the model
// label sits beside the date on that line. A label's full text is the title attribute.
function dateLineClass(html) {
  const wrapper = html.match(/<span class="([^"]*)"><span class="session-time/);
  assert.ok(wrapper, 'row is missing its date line');
  return wrapper[1];
}

test('a pool row shows the pool, the arrow and the compact member, the full label in its title', () => {
  const html = renderWithSyntheticBackends({
    backend: 'pool-a',
    pool_member: 'member-a',
    native_model: 'model-a',
  });
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  assert.doesNotMatch(model[1], /\bblock\b/);
  assert.match(dateLineClass(html), /\bflex\b/);
  assert.ok(html.indexOf('session-time') < html.indexOf('session-backend'));
  assert.equal(model[2], 'Pool A → Fam · Member A · model-a');
  assert.equal(model[3], 'Pool A → Member A');
});

test('a pool worker row with a pool field shows the same form', () => {
  const html = renderWithSyntheticBackends({
    backend: 'member-a',
    pool: 'pool-a',
    pool_member: 'member-a',
    native_model: 'model-a',
  });
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  assert.equal(model[2], 'Pool A → Fam · Member A · model-a');
  assert.equal(model[3], 'Pool A → Member A');
});

test('a pool label that is the pool name alone shows that name, with no arrow', () => {
  const html = renderWithSyntheticBackends({backend: 'pool-a'});
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  assert.doesNotMatch(html, /session-backend-arrow|session-backend-member/);
  assert.equal(model[2], 'Pool A');
  assert.equal(model[3], 'Pool A');
});

test('a pool label whose member lacks the pool name throws instead of guessing the member', () => {
  assert.throws(
    () => syntheticContext().Sidebar.sessionBackendLabel({backend: 'pool-c', pool_member: 'member-c'}),
    /does not begin with/
  );
});

test('a single-option row keeps its label beside the date on one line', () => {
  const html = renderWithSyntheticBackends({backend: 'single-a'});
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  assert.doesNotMatch(model[1], /\bblock\b/);
  assert.match(dateLineClass(html), /\bflex\b/);
});
