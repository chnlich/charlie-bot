const assert = require('node:assert/strict');
const test = require('node:test');

const {loadGroupsWithCron, row, modelSpan} = require('./sidebar_groups_context_stub');

// The model element must be a sibling of .session-time, never inside it.
// updateRelativeTimes() (web/static/js/utils.js) rewrites .session-time's
// markup on every tick and would erase any model text nested in it.
// The time span holds the date and a clock span, so its own closing tag follows the clock's.
function sessionTimeInnerHtml(html) {
  const open = html.match(/<span class="session-time[^"]*"[^>]*>/);
  assert.ok(open, 'row is missing a .session-time span');
  const start = html.indexOf(open[0]) + open[0].length;
  const end = html.indexOf('</span></span>', start);
  assert.ok(end > -1, '.session-time span is unterminated');
  return html.slice(start, end + '</span>'.length);
}

test('row shows the backend label without its family prefix, next to the time', () => {
  const html = row({backend: 'claude-opus-5'});
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  assert.equal(model[3], 'Opus 5');
  assert.equal(model[2], 'CC · Opus 5');
  // model text follows the time in document order
  assert.ok(html.indexOf('session-time') < html.indexOf('session-backend'));
});

test('long labels keep the truncate class so the 320px sidebar clips them', () => {
  const model = modelSpan(row({backend: 'codex-gpt-5.3-codex-spark'}));
  assert.equal(model[3], 'GPT-5.3 Codex Spark xHigh (personal)');
  assert.match(model[1], /\btruncate\b/);
});

test('an Auto session row shows the Auto label and its current member', () => {
  const model = modelSpan(row({backend: 'auto', pool_member: 'claude-opus-5'}));
  assert.equal(model[2], 'Auto → CC · Opus 5');
  assert.equal(model[3], 'Auto → Opus 5');
});

test('an Auto session row names the recorded model after the member', () => {
  const model = modelSpan(row({backend: 'auto', pool_member: 'claude-opus-5', native_model: 'claude-opus-5-5'}));
  assert.equal(model[2], 'Auto → CC · Opus 5 · claude-opus-5-5');
  assert.equal(model[3], 'Auto → Opus 5');
});

test('an Auto row with no recorded member shows the Auto label alone', () => {
  const model = modelSpan(row({backend: 'auto'}));
  assert.equal(model[2], 'Auto');
  assert.equal(model[3], 'Auto');
});

test('a session without a backend renders no model element', () => {
  assert.equal(modelSpan(row({backend: ''})), null);
  assert.equal(modelSpan(row({})), null);
});

test('.session-time holds only the timestamp, so the time refresh cannot erase the model', () => {
  const html = row({backend: 'claude-opus-5'});
  assert.equal(sessionTimeInnerHtml(html), '<span class="session-date">Jul 29</span><span class="session-clock">, 5:12 PM</span>');
});

test('a bound node row shows its cron lines in place of the time line, in every view', () => {
  const html = row({backend: 'claude-opus-5', schedule_cron: '0 9 * * *', schedule_timezone: 'PT'});
  const bound = loadGroupsWithCron().Sidebar.renderSessionItem(
    {id: 's1', name: 'demo', updated_at: '2026-07-29T17:12:00Z', backend: 'claude-opus-5',
     schedule_task: 'nightly', schedule_cron: '0 9 * * *', schedule_timezone: 'PT',
     schedule_enabled: true, schedule_next_run: '2026-07-30T09:00:00Z'},
    'all'
  );
  assert.ok(html.includes('session-backend'), 'an unbound row should show the model');
  assert.ok(bound.includes('0 9 * * *'));
  // The schedule line names the bound session's backend, whether or not the task has run.
  assert.equal(modelSpan(bound)[3], 'Opus 5');
  // The same bound row form rides the Later and Archive views.
  assert.equal(modelSpan(loadGroupsWithCron().Sidebar.renderSessionItem(
    {id: 's1', name: 'demo', updated_at: '2026-07-29T17:12:00Z',
     schedule_task: 'nightly', schedule_cron: '0 9 * * *', schedule_timezone: 'PT',
     schedule_enabled: true, schedule_next_run: '2026-07-30T09:00:00Z'}, 'starred')), null);
});

test('a bound row whose last scheduled run failed shows the failed icon on its title line, before the name', () => {
  const bound = (slot, extra = {}) => loadGroupsWithCron().Sidebar.renderSessionItem(
    {id: 's1', name: 'nightly demo', updated_at: '2026-07-29T17:12:00Z', backend: 'claude-opus-5',
     schedule_task: 'nightly', schedule_cron: '0 9 * * *', schedule_timezone: 'PT',
     schedule_enabled: true, schedule_next_run: '2026-07-30T09:00:00Z', ...extra,
     task_schedule_slots: {nightly: slot}},
    'all'
  );
  const failed = bound({last_run_status: 'failed', last_scheduled_run: '2026-07-29T16:00:00Z'});
  const iconAt = failed.indexOf('title="Last scheduled run failed"');
  const nameAt = failed.indexOf('class="truncate flex-1 min-w-0 session-name"');
  const lineAt = failed.indexOf('text-xs text-blue-300');
  assert.ok(iconAt !== -1 && iconAt < nameAt, 'the failed icon sits before the name on the title line');
  assert.ok(nameAt < lineAt, 'the schedule line stays below the title line');
  assert.match(failed, /class="cb-icon flex-shrink-0 text-red-400"[^>]*title="Last scheduled run failed"/);
  assert.match(bound({last_run_status: 'failed'}, {schedule_allow_failure: true}),
    /class="cb-icon flex-shrink-0 text-amber-400"[^>]*title="Last scheduled run failed \(review needed\)"/);
  assert.equal(bound({last_run_status: 'success'}).includes('Last scheduled run failed'), false);
});

// The scheduled-task view: the bound node's schedule lines name the member
// the session's records carry — `backend_from_pool: false` gates nothing.
// The fixture mirrors the speedup-h2-wake records: backend cheap, pool_member and
// native_backend codex-gpt-luna, native_model gpt-6-luna, backend_from_pool false.
function boundPoolRow(extra) {
  return loadGroupsWithCron().Sidebar.renderSessionItem(
    {id: 's1', name: 'h2 实现提速循环（Opus）', updated_at: '2026-07-29T17:12:00Z',
     backend: 'cheap', pool_member: 'codex-gpt-luna', native_backend: 'codex-gpt-luna', native_model: 'gpt-6-luna',
     backend_from_pool: false, scheduled_task: 'speedup-h2-wake',
     schedule_task: 'speedup-h2-wake', schedule_cron: '17 */4 * * *', schedule_timezone: 'America/Los_Angeles',
     schedule_enabled: true, schedule_next_run: '2026-07-30T01:00:00Z',
     task_schedule_slots: {'speedup-h2-wake': {last_run_status: 'success'}},
     ...extra},
    'all'
  );
}

test('a pool-bound task row shows the pool and its recorded member', () => {
  const html = boundPoolRow({});
  const model = modelSpan(html);
  assert.ok(model, 'bound row is missing its backend line');
  assert.equal(model[3], 'Cheap → Codex GPT Luna');
  assert.equal(model[2], 'Cheap → Codex GPT Luna · gpt-6-luna');
  assert.ok(html.includes('17 */4 * * *'), 'the cron text stays in the row title');
  assert.ok(html.includes('Last: success'), 'the Last status stays in the row title');
});

test('a scheduled row puts its Next run and its backend label on one flex line', () => {
  const html = boundPoolRow({});
  assert.match(html, /<span class="session-line flex items-center text-xs text-blue-300"/);
  assert.match(html, /<span class="session-date">Next: /);
  // The pool name, the arrow and the member are their own spans, so the line can cut one and keep another.
  assert.match(html, /<span class="session-backend-pool">Cheap<\/span><span class="session-backend-arrow">/);
  assert.match(html, /<span class="session-backend-member truncate">Codex GPT Luna<\/span>/);
  assert.doesNotMatch(html, /class="block /);
});

test('a pool-bound task that has not run shows the pool label alone', () => {
  const html = boundPoolRow({pool_member: undefined, native_model: undefined, task_schedule_slots: undefined});
  const model = modelSpan(html);
  assert.ok(model, 'a pool-bound row keeps its pool label');
  assert.equal(model[3], 'Cheap');
});

test('a plain-bound task row shows its backend option label, not the recorded model id', () => {
  const html = loadGroupsWithCron().Sidebar.renderSessionItem(
    {id: 's1', name: 'demo', updated_at: '2026-07-29T17:12:00Z', backend: 'claude-opus-5',
     native_model: 'claude-opus-5-5',
     schedule_task: 'nightly', schedule_cron: '0 9 * * *', schedule_timezone: 'PT',
     schedule_enabled: true, schedule_next_run: '2026-07-30T09:00:00Z'},
    'all'
  );
  const model = modelSpan(html);
  assert.ok(model, 'a plain-bound row names its backend');
  assert.equal(model[3], 'Opus 5');
});

test('a pool worker row shows its pool and member, with the recorded model in its title', () => {
  // The worker's backend is the member its run uses; `pool` names the pool that row belongs to.
  const html = row({backend: 'claude-opus-5', pool: 'auto', pool_member: 'claude-opus-5', native_model: 'claude-opus-5-5'});
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  assert.equal(model[3], 'Auto → Opus 5');
  assert.equal(model[2], 'Auto → CC · Opus 5 · claude-opus-5-5');
});

test('a worker switched from a pool to one option shows that option alone, whatever member it still records', () => {
  const html = row({backend: 'claude-opus-5', pool_member: 'claude-opus-5', native_model: 'claude-opus-5-5'});
  const model = modelSpan(html);
  assert.ok(model, 'row is missing a .session-backend span');
  assert.equal(model[3], 'Opus 5');
  assert.equal(model[2], 'CC · Opus 5');
});

test('a backend id the label table no longer holds shows a readable name, with the id in its title', () => {
  for (const [id, name] of [
    ['codex-gpt-5.6-sol', 'GPT 5.6 Sol'],
    ['claude-opus-4.8', 'Opus 4.8'],
    ['oc-kimi-k3', 'Kimi K3'],
    ['claude-aigw-deepseek-flash', 'DeepSeek Flash'],
  ]) {
    const model = modelSpan(row({backend: id}));
    assert.ok(model, `${id}: row is missing a .session-backend span`);
    assert.equal(model[3], name);
    assert.equal(model[2], id);
  }
});
