const assert = require('node:assert/strict');
const test = require('node:test');

const {loadGroups} = require('./sidebar_groups_context_stub');

function renderWithSyntheticBackends(session) {
  const context = loadGroups();
  context.BACKEND_POOLS = [{id: 'pool-a', label: 'Pool A'}];
  context.BACKEND_OPTIONS = {
    'member-a': 'Fam · Member A',
    'single-a': 'Fam · Single A',
  };
  return context.Sidebar.renderSessionItem(
    {id: 's1', name: 'demo session', updated_at: '2026-07-29T17:12:00Z', ...session},
    'all'
  );
}

function modelSpan(html) {
  // The model label as [markup, classes, title, text]. A pool label's pool name and member text are two spans, and its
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

test('a pool-session row shows its whole label beside the date, cut at its end', () => {
  const html = renderWithSyntheticBackends({
    backend: 'pool-a',
    pool_member: 'member-a',
    native_model: 'model-a',
  });
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  // The pool name is the part that cuts; the member text is its own span beside it.
  assert.match(html, /<span class="session-backend-pool truncate">/);
  assert.doesNotMatch(model[1], /\bblock\b/);
  assert.match(dateLineClass(html), /\bflex\b/);
  assert.ok(html.indexOf('session-time') < html.indexOf('session-backend'));
  // The shown text is the whole label, so the title carries the same text.
  assert.equal(model[2], model[3]);
});

test('a pool worker row with a pool field shows its whole label beside the date, cut at its end', () => {
  const html = renderWithSyntheticBackends({
    backend: 'member-a',
    pool: 'pool-a',
    pool_member: 'member-a',
    native_model: 'model-a',
  });
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  // The pool name is the part that cuts; the member text is its own span beside it.
  assert.match(html, /<span class="session-backend-pool truncate">/);
  assert.doesNotMatch(model[1], /\bblock\b/);
  assert.match(dateLineClass(html), /\bflex\b/);
  assert.equal(model[2], model[3]);
});

test('a single-option row keeps its label beside the date on one line', () => {
  const html = renderWithSyntheticBackends({backend: 'single-a'});
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  assert.doesNotMatch(model[1], /\bblock\b/);
  assert.match(dateLineClass(html), /\bflex\b/);
});
