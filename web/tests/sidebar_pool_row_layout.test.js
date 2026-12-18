const assert = require('node:assert/strict');
const test = require('node:test');

const {loadGroups} = require('./sidebar_groups_context_stub');

// The page's label table for the synthetic pools. pool-b's member label begins with its pool's name, as a server member
// label does ("CC · Opus → CC · Opus · games"); pool-a's and human-communication's members do not.
const SYNTHETIC_POOLS = [
  {id: 'pool-a', label: 'Pool A'},
  {id: 'pool-b', label: 'CC · Opus'},
  {id: 'pool-c', label: 'Pool C'},
  {id: 'human-communication', label: 'Human communication'},
];
const SYNTHETIC_LABELS = {
  'pool-a': {'': ['Pool A', 'Pool A'], 'member-a': ['Pool A → Fam · Member A', 'Pool A → Member A']},
  'pool-b': {'': ['CC · Opus', 'CC · Opus'], 'member-b': ['CC · Opus → CC · Opus · games', 'CC · Opus → games']},
  'pool-c': {'': ['Pool C', 'Pool C'], 'member-c': ['Other label', 'Other']},
  'human-communication': {
    '': ['Human communication', 'Human communication'],
    'member-d': ['Human communication → CC · Opus · invite-1', 'Human communication → invite-1'],
  },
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

function modelSpan(html) {
  // The model label as [markup, classes, title, text]. A pool label's stub, arrow and member text are spans, and its
  // text reads with a space between them.
  const match = html.match(/<span class="session-backend([^"]*)" title="([^"]*)">((?:<span class="[^"]*">[^<]*<\/span>)+|[^<]*)<\/span>/);
  if (!match) return null;
  const parts = [...match[3].matchAll(/<span class="[^"]*">([^<]*)<\/span>/g)].map((part) => part[1]);
  return [match[0], match[1], match[2], parts.length ? parts.filter(Boolean).join(' ') : match[3]];
}

// The date line is the wrapper that holds the .session-time span. Every row's date line is one flex row, so the model
// label sits beside the date on that line. A pool label is cut at its end like any other label; its full text is the
// title attribute.
function dateLineClass(html) {
  const wrapper = html.match(/<span class="([^"]*)"><span class="session-time/);
  assert.ok(wrapper, 'row is missing its date line');
  return wrapper[1];
}

test('a pool label whose member does not begin with the pool name shows the stub, the arrow and the member', () => {
  const html = renderWithSyntheticBackends({
    backend: 'pool-a',
    pool_member: 'member-a',
    native_model: 'model-a',
  });
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  assert.match(html, /<span class="session-backend-pool">Pool…<\/span><span class="session-backend-arrow">→<\/span>/);
  assert.doesNotMatch(model[1], /\bblock\b/);
  assert.match(dateLineClass(html), /\bflex\b/);
  assert.ok(html.indexOf('session-time') < html.indexOf('session-backend'));
  // The shown text is the stub form; the title carries the whole label.
  assert.equal(model[2], 'Pool A → Fam · Member A · model-a');
  assert.equal(model[3], 'Pool… → Fam · Member A · model-a');
});

test('a pool worker row with a pool field shows the stub form beside the date, the full label in its title', () => {
  const html = renderWithSyntheticBackends({
    backend: 'member-a',
    pool: 'pool-a',
    pool_member: 'member-a',
    native_model: 'model-a',
  });
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  assert.match(html, /<span class="session-backend-pool">Pool…<\/span>/);
  assert.doesNotMatch(model[1], /\bblock\b/);
  assert.match(dateLineClass(html), /\bflex\b/);
  assert.equal(model[2], 'Pool A → Fam · Member A · model-a');
  assert.equal(model[3], 'Pool… → Fam · Member A · model-a');
});

test('a pool label whose member begins with the pool name shows the member alone, the pool as its prefix', () => {
  const html = renderWithSyntheticBackends({
    backend: 'pool-b',
    pool_member: 'member-b',
    native_model: 'claude-opus-5-5',
  });
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  assert.doesNotMatch(html, /session-backend-pool|session-backend-arrow/);
  assert.equal(model[2], 'CC · Opus → CC · Opus · games · claude-opus-5-5');
  assert.equal(model[3], 'CC · Opus · games · claude-opus-5-5');
});

test('a pool label that is the pool name alone shows that name, with no stub or arrow', () => {
  const html = renderWithSyntheticBackends({backend: 'pool-a'});
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  assert.doesNotMatch(html, /session-backend-pool|session-backend-arrow/);
  assert.equal(model[2], 'Pool A');
  assert.equal(model[3], 'Pool A');
});

test('a pool name of several words cuts to its first word and an ellipsis in the stub', () => {
  const label = syntheticContext().Sidebar.sessionBackendLabel({
    backend: 'human-communication',
    pool_member: 'member-d',
    native_model: 'claude-opus-5-5',
  });
  assert.equal(label.full, 'Human communication → CC · Opus · invite-1 · claude-opus-5-5');
  const html = syntheticContext().Sidebar.renderBackendLabel(label);
  assert.match(html, /<span class="session-backend-pool">Human…<\/span>/);
  assert.match(html, /<span class="session-backend-member truncate">CC · Opus · invite-1 · claude-opus-5-5<\/span>/);
});

test('a pool label whose member lacks the pool name throws instead of guessing a stub', () => {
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
