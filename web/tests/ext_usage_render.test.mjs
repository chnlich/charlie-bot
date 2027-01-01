import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import {
  makeStorage,
  loadExtUsageScript,
  _walk,
  _byAttr,
  _rowByKey,
  _field,
  _click,
  _iso,
  _claudePayload,
  _codexPayload,
  _quotaFixture,
  scopedClaudeFixture,
  MINUTE,
  HOUR,
  DAY,
} from './ext_usage_harness.mjs';

const require = createRequire(import.meta.url);
const { iconTable } = require('./lib/static_sources');

const ICON_TABLE = iconTable();

test('renderExtUsage shows business/unlimited Codex state with no quota bars', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'claude:main': _claudePayload(),
      'codex:main': _codexPayload({ windows: [], state_label: 'business / unlimited' }),
    },
  });

  assert.equal(strip.classList.contains('hidden'), false);
  const claudeRow = _rowByKey(strip, 'claude:main');
  assert.ok(claudeRow, 'claude:main row rendered');
  assert.equal(_field(claudeRow, '5h-pct').textContent, '42%');
  const claudeReset = _field(claudeRow, '5h-reset');
  assert.ok(claudeReset, 'claude 5h reset rendered');
  assert.ok(claudeReset.textContent.startsWith('(') && claudeReset.textContent.includes(' \u2013 '));

  const codexRow = _rowByKey(strip, 'codex:main');
  assert.ok(codexRow, 'codex:main row rendered');
  const stateBadge = _field(codexRow, 'state');
  assert.ok(stateBadge, 'state badge rendered');
  assert.equal(stateBadge.textContent, 'business / unlimited');
  assert.equal(_field(codexRow, 'no-cap').textContent, 'plan \u00b7 no cap');
  assert.equal(_field(codexRow, '5h-bar'), null, 'no invented 5h bar');
  assert.equal(_field(codexRow, '7d-bar'), null, 'no invented 7d bar');
});

test('renderExtUsage uses provider window names', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'opencode:main': {
        provider: 'opencode',
        provider_label: 'OpenCode Go',
        account: 'main',
        fetched_at: _iso(-1 * MINUTE),
        windows: [
          { window_minutes: 300, utilization: 8, resets_at: _iso(HOUR) },
          { window_minutes: 10080, utilization: 25, resets_at: _iso(DAY) },
          { window_name: '1mo', utilization: 97, resets_at: _iso(14 * DAY) },
        ],
      },
    },
  });

  // The fixed windows are named from their minutes; the calendar month keeps its own name.
  const opencodeRow = _rowByKey(strip, 'opencode:main');
  for (const label of ['5h:', '7d:']) {
    assert.ok(_walk(opencodeRow, (el) => el.textContent === label), `${label} labels a fixed window`);
  }
  assert.ok(_walk(opencodeRow, _byAttr('data-window-name', '1mo')), 'the month window keeps its name');
  assert.ok(_walk(opencodeRow, (el) => el.textContent === '1mo:'), 'the month window is labelled 1mo');
});

test('renderExtUsage names a one-day window 1d from its minutes', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'devin:main': {
        provider: 'devin',
        provider_label: 'Devin',
        account: 'main',
        fetched_at: _iso(-1 * MINUTE),
        windows: [
          { window_minutes: 1440, utilization: 18, resets_at: _iso(5 * HOUR) },
          { window_minutes: 10080, utilization: 0, resets_at: _iso(6 * DAY) },
        ],
      },
    },
  });

  const devinRow = _rowByKey(strip, 'devin:main');
  assert.ok(_walk(devinRow, (el) => el.textContent === '1d:'), 'the daily window is labelled 1d');
  assert.ok(_walk(devinRow, (el) => el.textContent === '7d:'), 'the weekly window is labelled 7d');
});

// Metered credits: the payload's credits reading (unlimited=false + balance)
// replaces the no-cap marker on an empty-windows row and reports itself in the
// collapsed summary as "cr <balance>". The real wire balance is a fractional
// decimal; the UI rounds to the unit and groups thousands.
test('renderExtUsage shows the credits balance in place of no-cap for a metered account', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'codex:main': _codexPayload({
        windows: [],
        credits: { unlimited: false, balance: 29779.358283042908 },
      }),
    },
  });

  const row = _rowByKey(strip, 'codex:main');
  assert.ok(_field(row, 'credits'), 'credits segment rendered');
  assert.equal(_field(row, 'credits-value').textContent, '29,779');
  assert.equal(_field(row, 'no-cap'), null, 'metered credits replaces the no-cap marker');
  assert.equal(_field(row, 'state'), null, 'a metered account carries no unlimited badge');

  const summarySeg = _walk(strip.children[0], _byAttr('data-summary-account', 'codex:main'));
  assert.equal(_field(summarySeg, 'summary-pct').textContent, 'cr 29,779');
});

// The plan type rides beside the credits reading: the row shows the string the
// event named, and the folded summary names it too. No plan name is
// special-cased, so a second plan string must render the same way.
test('renderExtUsage shows the plan type beside the credits and in the summary', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'codex:main': _codexPayload({
        windows: [],
        credits: { unlimited: false, balance: 786.2718309164047 },
        plan_type: 'ent26',
      }),
    },
  });

  const row = _rowByKey(strip, 'codex:main');
  assert.equal(_field(row, 'plan-value').textContent, 'ent26');
  const creditsIndex = row.children.findIndex((c) => c.getAttribute('data-field') === 'credits');
  const planIndex = row.children.findIndex((c) => c.getAttribute('data-field') === 'plan');
  assert.ok(creditsIndex >= 0 && planIndex >= 0, 'credits and plan segments rendered');
  assert.equal(planIndex, creditsIndex + 1, 'the plan segment sits beside the credits group');

  const summarySeg = _walk(strip.children[0], _byAttr('data-summary-account', 'codex:main'));
  assert.equal(_field(summarySeg, 'summary-pct').textContent, 'cr 786 · ent26');

  // A row with windows reports each plan string the same way.
  context.renderExtUsage({
    providers: { 'codex:main': _codexPayload({ plan_type: 'business' }) },
  });

  const windowedSummary = _walk(strip.children[0], _byAttr('data-summary-account', 'codex:main'));
  assert.equal(_field(windowedSummary, 'summary-pct').textContent, '96% · business');
  assert.equal(_field(_rowByKey(strip, 'codex:main'), 'plan-value').textContent, 'business');

  // A row with neither windows nor credits names its plan in the no-cap marker,
  // which already says "plan", instead of repeating the word in a second segment.
  context.renderExtUsage({
    providers: { 'codex:main': _codexPayload({ windows: [], plan_type: 'business' }) },
  });

  const noCapRow = _rowByKey(strip, 'codex:main');
  assert.equal(_field(noCapRow, 'no-cap').textContent, 'plan business · no cap');
  assert.equal(_field(noCapRow, 'plan'), null, 'the marker carries the only plan text');
  const noCapSummary = _walk(strip.children[0], _byAttr('data-summary-account', 'codex:main'));
  assert.equal(_field(noCapSummary, 'summary-pct').textContent, 'no cap · business');
});

test('renderExtUsage renders a row without a plan type unchanged', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'codex:main': _codexPayload({
        windows: [],
        credits: { unlimited: false, balance: 786.2718309164047 },
      }),
    },
  });

  const row = _rowByKey(strip, 'codex:main');
  assert.equal(_field(row, 'plan'), null, 'a planless row renders no plan segment');
  const summarySeg = _walk(strip.children[0], _byAttr('data-summary-account', 'codex:main'));
  assert.equal(_field(summarySeg, 'summary-pct').textContent, 'cr 786');
});

test('renderExtUsage shows a dash for metered credits without a balance', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'codex:main': _codexPayload({
        windows: [],
        credits: { unlimited: false },
      }),
    },
  });

  const row = _rowByKey(strip, 'codex:main');
  assert.equal(_field(row, 'credits-value').textContent, '\u2014');

  const summarySeg = _walk(strip.children[0], _byAttr('data-summary-account', 'codex:main'));
  assert.equal(_field(summarySeg, 'summary-pct').textContent, 'cr \u2014');
});

// A Teams login reports its overage balance in USD and no quota windows: the
// row keeps the balance's cents, and the collapsed summary carries it too.
test('renderExtUsage shows a USD balance with its cents for a Teams login', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'devin:main': _codexPayload({
        provider: 'devin',
        provider_label: 'Devin',
        windows: [],
        plan_type: 'Teams',
        credits: { unlimited: false, balance: 8437.507289, currency: 'USD' },
      }),
    },
  });

  const row = _rowByKey(strip, 'devin:main');
  assert.equal(_field(row, 'credits-value').textContent, '$8,437.51');
  assert.equal(_field(row, 'no-cap'), null, 'a balance replaces the no-cap marker');

  const summarySeg = _walk(strip.children[0], _byAttr('data-summary-account', 'devin:main'));
  assert.equal(_field(summarySeg, 'summary-pct').textContent, 'cr $8,437.51 \u00b7 Teams');
});

// The collapsed summary merges one segment per provider. The account with the
// highest percentage keeps the segment and \u00d7N counts the accounts it stands
// for; segments run tightest percentage first, then readings without one.
test('renderExtUsage merges the collapsed summary into one segment per provider', () => {
  const { context, strip } = loadExtUsageScript();
  const fiveHour = (utilization) => [{ window_minutes: 300, utilization: utilization, resets_at: _iso(HOUR) }];

  context.renderExtUsage({
    providers: {
      // Payload order is deliberately not the reading order.
      'claude:main': _claudePayload({ account: 'main', windows: fiveHour(62.0) }),
      'devin:main': {
        provider: 'devin', provider_label: 'Devin', account: 'main', plan_type: 'Pro',
        windows: [{ window_minutes: 1440, utilization: 0, resets_at: _iso(HOUR) }],
      },
      'claude:ext-2': _claudePayload({ account: 'ext-2', windows: fiveHour(60.0) }),
      'codex:main': _codexPayload({ windows: [], credits: { unlimited: false, balance: 692 }, plan_type: 'ent26' }),
      'claude:ext-1': _claudePayload({ account: 'ext-1', windows: fiveHour(71.0) }),
      'opencode:main': {
        provider: 'opencode', provider_label: 'OpenCode Go', account: 'main', error: 'credentials not found',
      },
    },
  });

  const summary = strip.children[0];
  const segments = summary.children.filter((c) => c.getAttribute('data-summary-account') !== null);
  assert.deepEqual(segments.map((c) => c.getAttribute('data-summary-account')),
      ['claude:pool', 'devin:main', 'codex:main', 'opencode:main'],
      'segments run by percentage, tightest first, then the readings without a percentage');

  const [claude, devin, codex, opencode] = segments;
  assert.match(_field(claude, 'summary-quota').title,
      /^62% left until \d\d:\d\d, when alpha, beta reset\.$/,
      'the Claude logins fold into the quota bar, which states the server\'s overall reading');
  assert.equal(_field(claude, 'summary-count'), null, 'the quota bar stands for every Claude login, with no \u00d7N');
  assert.equal(_field(devin, 'summary-count'), null, 'a single-account segment carries no count');
  assert.equal(_field(devin, 'summary-pct').textContent, '0% \u00b7 Pro', 'a 0% reading is still a percentage');
  assert.equal(_field(codex, 'summary-pct').textContent, 'cr 692 \u00b7 ent26', 'credits follow the percentages');
  assert.equal(_field(opencode, 'summary-pct').textContent, 'error', 'an error state follows the percentages');

  // Every account keeps its own row in the opened strip.
  for (const key of ['claude:main', 'claude:ext-1', 'claude:ext-2', 'devin:main', 'codex:main', 'opencode:main']) {
    assert.ok(_rowByKey(strip, key), key + ' keeps its own detail row');
  }
});

// A tie keeps payload order, and a provider whose accounts all lack a
// percentage keeps the payload's first account.
test('renderExtUsage keeps payload order on ties and for providers without a percentage', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'claude:second': _claudePayload({ account: 'second' }),
      'claude:first': _claudePayload({ account: 'first' }),
      'devin:main': {
        provider: 'devin', provider_label: 'Devin', account: 'main',
        windows: [{ window_minutes: 1440, utilization: 50.0, resets_at: _iso(HOUR) }],
      },
      'codex:b': _codexPayload({ account: 'b', windows: [] }),
      'codex:a': _codexPayload({ account: 'a', windows: [] }),
    },
    // 50% left is a tightness of 50, the same as Devin's 50% used.
    quota: _quotaFixture({ percent: 50, tone: 'warn' }),
  });

  const summary = strip.children[0];
  const segments = summary.children.filter((c) => c.getAttribute('data-summary-account') !== null);
  assert.deepEqual(segments.map((c) => c.getAttribute('data-summary-account')),
      ['claude:pool', 'devin:main', 'codex:b'],
      'equal percentages keep payload order; the no-percentage provider follows them');
  assert.match(_field(segments[0], 'summary-quota').title, /^50% left until /,
      'the quota bar at 50% left ties with Devin and keeps its payload place');
  assert.equal(_field(segments[2], 'summary-pct').textContent, 'no cap');
  assert.equal(_field(segments[2], 'summary-count').textContent, '\u00d72',
      'the first Codex account stands for both');
});

test('renderExtUsage keeps the unlimited badge and no-cap marker for unlimited credits', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'codex:main': _codexPayload({
        windows: [],
        credits: { unlimited: true },
        state_label: 'business / unlimited',
      }),
    },
  });

  const row = _rowByKey(strip, 'codex:main');
  assert.equal(_field(row, 'state').textContent, 'business / unlimited');
  assert.equal(_field(row, 'credits'), null, 'unlimited credits renders no credits segment');
  assert.equal(_field(row, 'no-cap').textContent, 'plan \u00b7 no cap');
});

test('renderExtUsage appends the credits segment after the window buckets', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'codex:main': _codexPayload({ credits: { unlimited: false, balance: 1234.5 } }),
    },
  });

  const row = _rowByKey(strip, 'codex:main');
  assert.equal(_field(row, 'credits-value').textContent, '1,235');
  const bucketIndex = row.children.findIndex((c) => _field(c, '7d-pct'));
  const creditsIndex = row.children.findIndex((c) => c.getAttribute('data-field') === 'credits');
  assert.ok(bucketIndex >= 0, 'window bucket rendered');
  assert.equal(creditsIndex, bucketIndex + 1, 'credits group directly follows the window buckets');
});

test('renderExtUsage renders only the windows the provider reported', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'claude:main': _claudePayload(),
      'codex:personal': _codexPayload({ account: 'personal' }),
    },
  });

  // Codex now reports a weekly window only: one 7d bar, and no 5h bar at all.
  const codexRow = _rowByKey(strip, 'codex:personal');
  assert.equal(_field(codexRow, '7d-pct').textContent, '96%');
  assert.match(_field(codexRow, '7d-reset').textContent, /^resets in /);
  assert.equal(_field(codexRow, '5h-bar'), null, 'weekly-only codex row has no 5h bar');
  assert.equal(_field(codexRow, '5h-pct'), null);

  // Claude still reports both, so both bars stay.
  const claudeRow = _rowByKey(strip, 'claude:main');
  assert.ok(_field(claudeRow, '5h-bar'), 'claude keeps its 5h bar');
  assert.equal(_field(claudeRow, '7d-pct').textContent, '10%');
});

test('renderExtUsage labels a window by its reported length, not its position', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'codex:main': _codexPayload({
        windows: [
          { window_minutes: 60, utilization: 5.0, resets_at: _iso(30 * MINUTE) },
          { window_minutes: 43200, utilization: 20.0, resets_at: _iso(10 * DAY) },
        ],
      }),
    },
  });

  const row = _rowByKey(strip, 'codex:main');
  assert.equal(_field(row, '1h-pct').textContent, '5%');
  assert.equal(_field(row, '30d-pct').textContent, '20%');
});

test('renderExtUsage shows unknown utilization as ? instead of 0%', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'codex:main': _codexPayload({
        windows: [{ window_minutes: 10080, utilization: null, resets_at: _iso(2 * DAY) }],
      }),
    },
  });

  const row = _rowByKey(strip, 'codex:main');
  assert.equal(_field(row, '7d-pct').textContent, '?');
  assert.equal(_field(row, '7d-bar').style.width, '0.0%');
  assert.ok(_field(row, '7d-bar').classList.contains('bg-slate-600'), 'unknown bar is grey, not green');
});

// Sampled 9 days ago, the 7d window has certainly rolled over; the server's
// annotation, not the browser's clock math, expires it.
test('renderExtUsage expires a codex window only on the server annotation', () => {
  const { context, strip } = loadExtUsageScript();
  const stalePayload = (extra) => _codexPayload({
    token_count_observed_at: _iso(-9 * DAY),
    windows: [{ window_minutes: 10080, utilization: 96.0, resets_at: _iso(2 * DAY), ...extra }],
  });

  context.renderExtUsage({ providers: { 'codex:main': stalePayload({}) } });
  assert.equal(_field(_rowByKey(strip, 'codex:main'), '7d-pct').textContent, '96%');

  context.renderExtUsage({ providers: { 'codex:main': stalePayload({ expired: true }) } });

  const row = _rowByKey(strip, 'codex:main');
  assert.equal(_field(row, '7d-pct').textContent, '\u2014');
  assert.equal(_field(row, '7d-reset').textContent, 'window reset \u2014 reading expired');
  assert.ok(_field(row, '7d-bar').classList.contains('bg-slate-600'));
});

// The expiry judgement for claude is the server's: one frozen reading renders
// live or expired exactly when the emitted window carries `expired: true`.
// Neither fetched_at age alone nor the browser's own clock math expires it.
test('renderExtUsage expires a claude window only on the server annotation', () => {
  const { context, strip } = loadExtUsageScript();

  const stalePayload = (windows) => ({
    provider: 'claude',
    provider_label: 'Claude',
    account: 'main',
    windows,
    // Stale enough to fail every codex rule: sampled 2d ago, reset passed 1h ago.
    fetched_at: _iso(-2 * DAY),
  });
  const staleWindow = (extra) => Object.assign(
    { window_minutes: 300, utilization: 91.0, resets_at: _iso(-1 * HOUR) }, extra);

  context.renderExtUsage({ providers: { 'claude:main': stalePayload([staleWindow()]) } });
  let row = _rowByKey(strip, 'claude:main');
  assert.equal(_field(row, '5h-pct').textContent, '91%', 'no key: the stale reading still renders its number');

  context.renderExtUsage({ providers: { 'claude:main': stalePayload([staleWindow({ expired: true })]) } });
  row = _rowByKey(strip, 'claude:main');
  assert.equal(_field(row, '5h-pct').textContent, '\u2014');
  assert.equal(_field(row, '5h-reset').textContent, 'window reset \u2014 reading expired');
  assert.ok(_field(row, '5h-bar').classList.contains('bg-slate-600'));

  // The collapsed summary's Claude value is the server's quota, which already left out the expired window: the
  // summary paints the quota it was sent, whatever the row shows.
  context.renderExtUsage({
    providers: { 'claude:main': stalePayload([staleWindow({ expired: true })]) },
    quota: _quotaFixture({ percent: 30, tone: 'warn', next: null }),
  });
  assert.match(_field(strip.children[0], 'summary-quota').title, /^30% left\.$/);
});

test('renderExtUsage shows reading age and spend only on rows that carry them', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'claude:main': _claudePayload(),
      'codex:main': _codexPayload({ token_count_observed_at: _iso(-5 * DAY) }),
    },
  });

  assert.equal(_field(_rowByKey(strip, 'codex:main'), 'as-of').textContent, 'as of 5d ago');
  assert.equal(_field(_rowByKey(strip, 'claude:main'), 'as-of'), null, 'live Claude query carries no age');
  assert.equal(_field(_rowByKey(strip, 'claude:main'), 'spend-24h'), null, 'Claude payload carries no spend');
});

test('renderExtUsage formats Codex spend values and dashes a null reading', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'codex:main': _codexPayload({ spend: { last_24h_usd: 4.85, last_7d_usd: 13.2 } }),
    },
  });

  const row = _rowByKey(strip, 'codex:main');
  assert.equal(_field(row, 'spend-24h').textContent, '$4.85');
  assert.equal(_field(row, 'spend-7d').textContent, '$13.20');

  context.renderExtUsage({ providers: { 'codex:main': _codexPayload() } });

  const refreshed = _rowByKey(strip, 'codex:main');
  assert.equal(_field(refreshed, 'spend-24h').textContent, '\u2014');
  assert.equal(_field(refreshed, 'spend-7d').textContent, '\u2014');
});

test('renderExtUsage clears the Codex business/unlimited state when caps return', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'codex:main': _codexPayload({ windows: [], state_label: 'business / unlimited' }),
    },
  });

  assert.ok(_field(_rowByKey(strip, 'codex:main'), 'state'));

  context.renderExtUsage({ providers: { 'codex:main': _codexPayload() } });

  const row = _rowByKey(strip, 'codex:main');
  assert.equal(_field(row, 'state'), null);
  assert.equal(_field(row, 'no-cap'), null);
  assert.equal(_field(row, '7d-pct').textContent, '96%');
});

test('renderExtUsage renders error rows greyed with the error text', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'claude:invite-1': {
        provider: 'claude',
        provider_label: 'Claude',
        account: 'invite-1',
        error: 'credentials not found',
      },
    },
  });

  const row = _rowByKey(strip, 'claude:invite-1');
  assert.ok(row);
  assert.equal(row.classList.contains('opacity-60'), false, 'the provider pill keeps full contrast');
  // The muted words keep their readability: the note inherits slate-300, which
  // clears 4.5:1 at opacity-60, while a dimmed tinted pill would not.
  assert.ok(row.classList.contains('text-slate-300'), 'status words stay above 4.5:1');
  assert.equal(_field(row, 'error').classList.contains('opacity-60'), true, 'the words stay muted');
  assert.equal(_field(row, 'error').textContent, 'credentials not found');
  const errPill = row.children.find((c) => c.classList.contains('provider-pill'));
  assert.ok(errPill, 'error row carries a provider pill');
  assert.equal(errPill.textContent, 'Claude');
});

test('renderExtUsage renders a provider pill on every account row', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'claude:main': _claudePayload({ account: 'main' }),
      'claude:invite-1': _claudePayload({
        account: 'invite-1',
        windows: [{ window_minutes: 300, utilization: 7.0, resets_at: '' }],
      }),
      'codex:main': _codexPayload(),
    },
  });

  // The old strip-level group-label spans and \u2502 separators are still gone.
  // Apart from the collapse summary row (data-field="summary"), which leads
  // the strip, every strip child is an account row carrying a data-key.
  assert.ok(strip.children.length > 0, 'strip rendered rows');
  assert.equal(strip.children[0].getAttribute('data-field'), 'summary',
    'the summary row leads the strip');
  const detailRows = strip.children.filter((c) => c.getAttribute('data-field') !== 'summary');
  assert.ok(detailRows.length > 0, 'detail rows rendered');
  for (const child of detailRows) {
    assert.ok(child.getAttribute('data-key'), 'strip detail row is an account row with a data-key');
  }

  const expected = {
    'claude:main': {label: 'Claude', cls: 'provider-claude'},
    'claude:invite-1': {label: 'Claude', cls: 'provider-claude'},
    'codex:main': {label: 'Codex', cls: 'provider-codex'},
  };
  for (const [key, want] of Object.entries(expected)) {
    const row = _rowByKey(strip, key);
    assert.ok(row, key + ' row rendered');
    const pill = row.children.find((c) => c.classList.contains('provider-pill'));
    assert.ok(pill, key + ' row has a provider pill');
    assert.equal(pill.textContent, want.label);
    assert.ok(pill.classList.contains(want.cls), key + ' pill has ' + want.cls);
  }
});

// A rule that keys off an attribute the renderer no longer sets is dead CSS that
// no rendering test can see. Cross-check the two against each other.
test('renderExtUsage renders a not-yet-read account as loading, never as no-cap', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'claude:main': _claudePayload(),
      'codex:personal': { provider: 'codex', provider_label: 'Codex', account: 'personal', pending: true },
    },
  });

  const row = _rowByKey(strip, 'codex:personal');
  assert.ok(row, 'pending row rendered');
  assert.equal(row.classList.contains('opacity-60'), false, 'the provider pill keeps full contrast');
  assert.equal(_field(row, 'pending').classList.contains('opacity-60'), true, 'the words stay muted');
  assert.equal(_field(row, 'pending').textContent, 'loading');
  // The dangerous wrong answer: an empty windows list on the quota path renders
  // "plan / no cap", which would claim an uncapped plan for an unread account.
  assert.equal(_field(row, 'no-cap'), null, 'pending row must not claim no cap');
  assert.equal(_field(row, 'spend-7d'), null, 'pending row invents no spend figures');
  const pill = row.children.find((c) => c.classList.contains('provider-pill'));
  assert.ok(pill, 'pending row carries a provider pill');
  assert.equal(pill.textContent, 'Codex');
});

// ---------------------------------------------------------------------------
// Scoped (per-model) weekly windows: one more 7d bar per row, labelled by the
// model. The scope_label rides in the window so both weekly bars coexist, and
// the group div holding the scoped bar is matched by the narrow-screen rule
// `div:has(> [data-field^="7d-"])`.
// ---------------------------------------------------------------------------

test('renderExtUsage binds each scoped reading to its own label and percent', () => {
  const { context, strip } = loadExtUsageScript();

  // Distinct percents per window, and a model name (Nimbus) absent from the
  // source, so a swapped or hardcoded implementation cannot fake this output.
  context.renderExtUsage({
    providers: {
      'claude:main': {
        provider: 'claude',
        provider_label: 'Claude',
        account: 'main',
        windows: [
          { window_minutes: 10080, utilization: 22.0, resets_at: _iso(3 * DAY) },
          { window_minutes: 10080, utilization: 33.0, resets_at: _iso(3 * DAY), scope_label: 'Nimbus' },
        ],
        fetched_at: _iso(-1 * MINUTE),
      },
    },
  });

  const row = _rowByKey(strip, 'claude:main');
  assert.equal(_field(row, '7d-pct').textContent, '22%');
  assert.equal(_field(row, '7d-nimbus-pct').textContent, '33%');
});

test('every data-field within a scoped row is unique', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'claude:main': scopedClaudeFixture(),
    },
  });

  const row = _rowByKey(strip, 'claude:main');
  const fields = [];
  const collect = (node) => {
    const field = node.getAttribute('data-field');
    if (field) fields.push(field);
    for (const child of node.children) collect(child);
  };
  collect(row);
  assert.equal(new Set(fields).size, fields.length,
      'data-fields must be unique within a row: ' + fields.join(', '));
});


test('renderExtUsage scoped bucket carries no reset element', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'claude:main': _claudePayload({
        windows: [
          { window_minutes: 10080, utilization: 10.0, resets_at: _iso(3 * DAY) },
          { window_minutes: 10080, utilization: 51.0, resets_at: _iso(3 * DAY), scope_label: 'Fable' },
        ],
      }),
    },
  });

  const row = _rowByKey(strip, 'claude:main');
  assert.equal(_field(row, '7d-fable-reset'), null, 'scoped bucket renders no -reset element');
  assert.ok(_field(row, '7d-reset'), 'unscoped bucket keeps its reset element');
  assert.ok(_field(row, '7d-fable-bar'), 'scoped bucket renders its bar');
});

test('scoped and plan-wide weekly bars share the threshold colour function', () => {
  const { context, strip } = loadExtUsageScript();
  // Which colour 85% maps to is the server's bar_tone rule, not this test's; only that
  // both bars land on the same one, given equal percents and tones, matters here.
  const pct = 85.0;

  context.renderExtUsage({
    providers: {
      'claude:main': _claudePayload({
        windows: [
          { window_minutes: 10080, utilization: pct, resets_at: _iso(3 * DAY) },
          { window_minutes: 10080, utilization: pct, resets_at: _iso(3 * DAY), scope_label: 'Fable' },
        ],
      }),
    },
  });

  const row = _rowByKey(strip, 'claude:main');
  const plan = _field(row, '7d-bar');
  const scoped = _field(row, '7d-fable-bar');
  assert.ok(plan && scoped, 'both weekly bars rendered');

  const THRESHOLD_CLASSES = ['bg-red-500', 'bg-yellow-500', 'bg-emerald-500'];
  const planColor = THRESHOLD_CLASSES.find((c) => plan.classList.contains(c));
  const scopedColor = THRESHOLD_CLASSES.find((c) => scoped.classList.contains(c));
  assert.ok(planColor, 'plan-wide bar carries one of the known threshold colours');
  assert.equal(scopedColor, planColor,
    'scoped bar shares the same threshold colour as the plan-wide bar for an equal percent');
});

// The existing selector-coverage test above only proves *some* emitted field
// matches the 7d- rule. It does not use a scoped fixture, so it cannot tell
// whether the scoped bucket's own field is one of the fields that rule sweeps
// up. Assert that directly, so the narrow-screen coupling covers the scoped
// bar too, not just the plan-wide one it happens to share a row with.
// ---------------------------------------------------------------------------
// Quota-strip collapse. The strip starts folded on every page load and keeps
// the choice in memory only: a click opens it for the rest of that page's
// life, the readings' refreshes keep it, and the next page load starts folded
// again — localStorage is never touched, so a value an older version stored is
// ignored, not migrated or cleaned up. COLLAPSE_STORAGE_KEY names that legacy
// value for the fixture below. In the fake DOM there is no CSS engine, so
// "visibility" is asserted as the class contract the two collapse rules
// implement. The rules' presence in usage.css is pinned separately.
// ---------------------------------------------------------------------------
const COLLAPSE_STORAGE_KEY = 'ext_usage_strip_collapsed_v1';
test('every page load starts folded, whatever an older version stored', () => {
  const cases = [
    { name: 'no stored value, mobile', initial: {}, isMobile: true },
    { name: 'no stored value, desktop', initial: {}, isMobile: false },
    { name: 'no stored value, no platform', initial: {}, isMobile: undefined },
    { name: 'stored expanded, mobile', initial: { [COLLAPSE_STORAGE_KEY]: '0' }, isMobile: true },
    { name: 'stored expanded, desktop', initial: { [COLLAPSE_STORAGE_KEY]: '0' }, isMobile: false },
    { name: 'stored collapsed, desktop', initial: { [COLLAPSE_STORAGE_KEY]: '1' }, isMobile: false },
    { name: 'stored garbage, desktop', initial: { [COLLAPSE_STORAGE_KEY]: 'definitely-not-a-flag' },
      isMobile: false },
  ];
  for (const c of cases) {
    const storage = makeStorage(c.initial);
    const options = { storage };
    if (c.isMobile !== undefined) options.platform = { isMobile: c.isMobile };
    const harness = loadExtUsageScript(options);
    harness.fireDOMContentLoaded();

    assert.equal(harness.isCollapsed(), true, c.name + ': the strip starts folded');
    assert.equal(storage.calls.get, 0, c.name + ': the module never reads storage');
    assert.equal(storage.calls.set, 0, c.name + ': the module never writes storage');
    assert.equal(harness.chip.classList.contains('hidden'), true,
        c.name + ': chip starts hidden with the strip');

    assert.equal(_click(harness.chip), 1, c.name + ': the chip opens the strip');
    assert.equal(harness.isCollapsed(), false, c.name + ': one click expands');
    assert.equal(storage.calls.set, 0, c.name + ': the toggle writes nothing');
  }
});

test('the open state lasts for the page\'s life: refreshes keep it, the next load folds it, storage stays empty', () => {
  const storage = makeStorage({ [COLLAPSE_STORAGE_KEY]: '0' });
  const harness = loadExtUsageScript({ storage, platform: { isMobile: false } });
  const { context, chip } = harness;
  harness.fireDOMContentLoaded();

  assert.equal(harness.isCollapsed(), true, 'a stored "0" does not reopen the strip');
  const payload = { providers: { 'claude:main': _claudePayload(), 'codex:main': _codexPayload() } };
  context.renderExtUsage(payload);

  assert.equal(_click(chip), 1);
  assert.equal(harness.isCollapsed(), false, 'the click opens the strip');
  context.renderExtUsage(payload);
  assert.equal(harness.isCollapsed(), false, 'a repaint of the readings keeps it open');
  context._refreshResetTimers();
  assert.equal(harness.isCollapsed(), false, 'the countdown refresh keeps it open');

  assert.equal(storage.calls.get, 0, 'the module never reads storage');
  assert.equal(storage.calls.set, 0, 'the module never writes storage');

  // The same browser loads the page again: the stored "0" an older version
  // left is still all localStorage holds, and the strip starts folded.
  const nextLoad = loadExtUsageScript({ storage, platform: { isMobile: false } });
  nextLoad.fireDOMContentLoaded();
  assert.equal(nextLoad.isCollapsed(), true, 'the next page load starts folded again');
  assert.equal(storage.calls.set, 0, 'still nothing written');
});

test('a module that lands after the document starts the strip without a page event', () => {
  const storage = makeStorage({ [COLLAPSE_STORAGE_KEY]: '0' });
  const harness = loadExtUsageScript({ readyState: 'complete', storage });

  assert.equal(harness.isCollapsed(), true, 'the strip starts folded without waiting for a page event');
  assert.equal(storage.calls.get, 0, 'the module never reads storage');
  assert.equal(storage.calls.set, 0, 'the module never writes storage');
});

test('repeated renders are structurally identical and click handlers never accumulate', () => {
  const harness = loadExtUsageScript({ platform: { isMobile: false } });
  const { context, strip, chip } = harness;
  harness.fireDOMContentLoaded();
  const payload = {
    providers: {
      'claude:main': scopedClaudeFixture(),
      'codex:main': _codexPayload(),
    },
  };

  // Time-derived labels (countdowns, clock windows, as-of ages) legitimately
  // drift between two renders — the 60s repaint exists for them — so the
  // structural signature normalizes them out. Everything else must be stable.
  const stableText = (text) => String(text)
      .replace(/^resets in .+$/, '<countdown>')
      .replace(/^as of .+ ago$/, '<age>')
      .replace(/^\(\d{2}:\d{2}:\d{2} .+\)$/, '<clock window>');
  const signature = (node) => ({
    tag: node.tagName,
    cls: node.className,
    text: stableText(node.textContent),
    field: node.getAttribute('data-field'),
    key: node.getAttribute('data-key'),
    acct: node.getAttribute('data-summary-account'),
    children: node.children.map(signature),
  });

  context.renderExtUsage(payload);
  const first = signature(strip);
  context.renderExtUsage(payload);
  assert.deepEqual(signature(strip), first, 'same payload renders the same structure twice');

  const summary = strip.children[0];
  assert.equal(summary._listeners.click.length, 1, 'fresh summary row holds exactly one listener');
  assert.equal(chip._listeners.click.length, 1, 're-rendering never re-registers the chip listener');

  const rowsBefore = [...strip.children];
  const collapsedBefore = harness.isCollapsed();
  assert.equal(_click(chip), 1, 'exactly one chip handler answers a click');
  assert.equal(harness.isCollapsed(), !collapsedBefore, 'one click flips the boolean exactly once');
  assert.equal(strip.children.length, rowsBefore.length, 'toggle rebuilds no children');
  rowsBefore.forEach((row, i) => {
    assert.ok(strip.children[i] === row, 'toggle keeps row element identity (child ' + i + ')');
  });
});

test('renderExtUsage marks a pool account that needs a new login with its directory', () => {
  const { context, strip } = loadExtUsageScript();

  context.renderExtUsage({
    providers: {
      'claude:main': _claudePayload(),
      'claude:ext-2': _claudePayload({ account: 'ext-2', login_required: '~/.claude-ext-2' }),
    },
  });

  const flagged = _rowByKey(strip, 'claude:ext-2');
  assert.ok(flagged);
  assert.equal(_field(flagged, 'login-required').textContent, 're-login needed: ~/.claude-ext-2');
  const healthy = _rowByKey(strip, 'claude:main');
  assert.equal(_field(healthy, 'login-required'), null, 'a healthy account carries no login note');
});

test('a quota group error is shown beside the retained reading', () => {
  const { context, strip } = loadExtUsageScript();
  context.renderExtUsage({ providers: { 'antigravity:main': {
    provider: 'antigravity', provider_label: 'Antigravity', account: 'main', windows: [],
    status_rows: [{ name: 'Antigravity', state: 'error', message: 'model matched no quota group' }],
  } } });
  const row = _rowByKey(strip, 'antigravity:main:status:0');
  assert.equal(_field(row, 'member-state').textContent, 'model matched no quota group');
});

// One login's 5-hour window with a utilization and a reset, for the row and quota-bar tests.
function _fiveHourWindow(utilization, resetsAt = _iso(2 * HOUR)) {
  return [{ window_minutes: 300, utilization: utilization, resets_at: resetsAt }];
}

function _hhmm(iso) {
  const d = new Date(iso);
  return String(d.getHours()).padStart(2, '0') + ':' + String(d.getMinutes()).padStart(2, '0');
}

test('the Claude quota bar paints the server quota: fill, tone, percent, earliest reset clock and the unread logins', () => {
  const { context, strip } = loadExtUsageScript();
  context.renderExtUsage({
    providers: { 'claude:ext-4': _claudePayload({ account: 'ext-4' }) },
    quota: _quotaFixture({
      percent: 34,
      tone: 'warn',
      next: { at_ms: Date.now() + HOUR, who: ['ext-4', 'ext-3'] },
      unread: ['ext-7'],
    }),
  });

  const bar = _field(strip.children[0], 'summary-quota');
  assert.equal(bar.getAttribute('aria-label'), bar.title, 'the hover text and the accessible label carry one statement');
  assert.match(bar.title, /^34% left until \d\d:\d\d, when ext-4, ext-3 reset; ext-7 unread\.$/);
  const part = (cls) => bar.children.find((c) => c.classList.contains(cls));
  assert.ok(part('quota-fill').classList.contains('quota-warn'), 'more than 10 and at most 50 left is the warn tone');
  assert.equal(part('quota-fill').style.width, '34%');
  assert.equal(part('quota-pct').textContent, '34% left');
  assert.match(part('quota-at').textContent, /^\d\d:\d\d$/, 'the earliest reset is a sure time, with no \u2248');
  assert.equal(part('quota-add'), undefined, 'the bar draws no reset share');
});

test('the quota bar paints 0% with its reset clock, and 100% with no known reset', () => {
  const { context, strip } = loadExtUsageScript();
  const part = (bar, cls) => bar.children.find((c) => c.classList.contains(cls));

  context.renderExtUsage({
    providers: { 'claude:ext-1': _claudePayload({ account: 'ext-1' }) },
    quota: _quotaFixture({
      percent: 0,
      tone: 'critical',
      next: { at_ms: Date.now() + HOUR, who: ['ext-1'] },
    }),
  });
  let bar = _field(strip.children[0], 'summary-quota');
  assert.ok(part(bar, 'quota-fill').classList.contains('quota-critical'), 'at most 10 left is the critical tone');
  assert.equal(part(bar, 'quota-fill').style.width, '0%');
  assert.equal(part(bar, 'quota-pct').textContent, '0% left');
  assert.match(part(bar, 'quota-at').textContent, /^\d\d:\d\d$/);
  assert.match(bar.title, /^0% left until \d\d:\d\d, when ext-1 resets\.$/);

  context.renderExtUsage({
    providers: { 'claude:ext-1': _claudePayload({ account: 'ext-1' }) },
    quota: _quotaFixture({ percent: 100, tone: 'ok', next: null }),
  });
  bar = _field(strip.children[0], 'summary-quota');
  assert.equal(bar.title, '100% left.', 'no known reset: the statement names only the percent');
  assert.equal(part(bar, 'quota-at'), undefined, 'no clock without a known reset');
});

test('a Claude group with no readable login shows no data and names the unread logins', () => {
  const { context, strip } = loadExtUsageScript();
  context.renderExtUsage({
    providers: {
      'claude:ext-1': _claudePayload({ account: 'ext-1', error: 'usage endpoint 500' }),
      'claude:ext-2': _claudePayload({ account: 'ext-2', error: 'credentials not found' }),
    },
    quota: _quotaFixture({ percent: null, tone: null, next: null, unread: ['ext-1', 'ext-2'] }),
  });

  const none = _field(strip.children[0], 'summary-pct');
  assert.equal(none.textContent, 'no data', 'no bar without a reading');
  assert.equal(none.title, 'no data; ext-1, ext-2 unread.');
  assert.equal(_field(strip.children[0], 'summary-quota'), null);
});

// The shared quota-bar cases (web/tests/quota_bar_parity.json). The first paint reads the same file, so the client and
// the server draw each case's percent, clock and hover from one set of data.
const QUOTA_BAR_CASES = JSON.parse(fs.readFileSync(
  path.join(path.dirname(fileURLToPath(import.meta.url)), 'quota_bar_parity.json'), 'utf8')).cases;

// Runs `body` in the Pacific zone that the fixture's clock times are written in, then restores the zone.
function _inPacificZone(body) {
  const saved = process.env.TZ;
  process.env.TZ = 'America/Los_Angeles';
  try {
    body();
  } finally {
    if (saved === undefined) delete process.env.TZ;
    else process.env.TZ = saved;
  }
}

const _quotaPart = (bar, cls) => bar.children.find((c) => c.classList.contains(cls)) || null;

test('the client paints each shared quota-bar case with the percent, clock and hover the first paint gives', () => {
  _inPacificZone(() => {
    const { context, strip } = loadExtUsageScript();
    for (const kase of QUOTA_BAR_CASES) {
      // The clock's weekday depends on how far ahead the reset lies, so each case is painted at its own moment.
      context.Date = class extends Date {
        static now() {
          return Date.parse(kase.now);
        }
      };
      context.renderExtUsage({ providers: kase.providers, quota: kase.quota });
      const bar = _field(strip.children[0], 'summary-quota');
      assert.equal(_quotaPart(bar, 'quota-pct').textContent, kase.bar.pct, `${kase.name}: percent`);
      const at = _quotaPart(bar, 'quota-at');
      assert.equal(at === null ? null : at.textContent, kase.bar.clock, `${kase.name}: clock`);
      assert.equal(bar.title, kase.bar.hover, `${kase.name}: hover`);
      assert.equal(bar.getAttribute('aria-label'), kase.bar.hover, `${kase.name}: label`);
    }
  });
});

test('a login that runs out before its reset leaves the bar the percent left and the earliest reset, no forecast', () => {
  _inPacificZone(() => {
    const { context, strip } = loadExtUsageScript();
    const reported = QUOTA_BAR_CASES.find((kase) => kase.name.startsWith('a run-out forecast'));
    context.renderExtUsage({ providers: reported.providers, quota: reported.quota });
    const bar = _field(strip.children[0], 'summary-quota');
    assert.equal(_quotaPart(bar, 'quota-pct').textContent, '26% left', 'the overall percent left now');
    assert.equal(_quotaPart(bar, 'quota-at').textContent, '19:00', 'the earliest reset, as an exact time');
    assert.ok(!bar.title.includes('\u2248'), 'the hover carries no forecast mark');
    assert.match(bar.title, /when ext-4 resets\.$/, 'the hover names the login that resets');
  });
});

test('the quota line asks the server again once its earliest reset has passed', () => {
  const { context, fetched } = loadExtUsageScript();
  const providers = { 'claude:main': _claudePayload() };
  const next = (atMs) => ({ at_ms: atMs, who: ['main'] });

  context.renderExtUsage({ providers, quota: _quotaFixture({ next: next(Date.now() + HOUR) }) });
  context._refreshResetTimers();
  assert.deepEqual(fetched, [], 'a change still ahead keeps the reading on the page');

  context.renderExtUsage({ providers, quota: _quotaFixture({ next: next(Date.now() - MINUTE) }) });
  context._refreshResetTimers();
  assert.deepEqual(fetched, ['/api/ext-usage'], 'a change that has passed asks the server for the new reading');
});

test('a Codex row keeps its cr, spend and as-of layout, and its 85% bar takes the warn tone', () => {
  const { context, strip } = loadExtUsageScript();
  context.renderExtUsage({
    providers: {
      'codex:main': _codexPayload({
        windows: [{ window_minutes: 10080, utilization: 85.0, resets_at: _iso(2 * HOUR) }],
        spend: { last_24h_usd: 0.16, last_7d_usd: 32.1 },
      }),
    },
  });

  const row = _rowByKey(strip, 'codex:main');
  assert.ok(_field(row, '7d-bar').classList.contains('bg-yellow-500'), 'the bar takes the warn fill');
  assert.ok(_field(row, '7d-pct').classList.contains('text-yellow-400'), 'the percentage takes the warn text');
  assert.equal(_field(row, 'spend-24h').textContent, '$0.16');
  assert.equal(_field(row, 'spend-7d').textContent, '$32.10');
  assert.ok(_field(row, 'as-of').textContent.startsWith('as of '), 'the as-of slot is kept for Codex');
  assert.ok(_field(row, 'as-of').classList.contains('text-slate-500'),
    'a reading that is not stale keeps its muted text');
});

test('cooldown chips name the whole login or one model family, with the clock the hold lifts at', () => {
  const { context, strip } = loadExtUsageScript();
  const until = _iso(3 * HOUR);
  context.renderExtUsage({
    providers: {
      'claude:ext-1': _claudePayload({
        account: 'ext-1',
        cooldowns: [{ scope: '*', until: until }, { scope: 'opus', until: until }],
      }),
      'claude:ext-2': _claudePayload({ account: 'ext-2', login_required: '/home/u/.claude-ext-2' }),
    },
  });

  const row = _rowByKey(strip, 'claude:ext-1');
  const chips = _walk(row, (el) => el.classList.contains('cooldown-chip'));
  assert.ok(chips, 'the cooldown renders as a chip');
  const texts = [];
  _walk(row, (el) => {
    if (el.classList.contains('cooldown-chip')) texts.push(el.textContent);
    return false;
  });
  assert.deepEqual(texts, ['cooldown → ' + _hhmm(until), 'opus cooldown → ' + _hhmm(until)]);
  assert.equal(_field(row, 'login-required'), null, 'a quota hold shows no re-login note');

  const relogin = _rowByKey(strip, 'claude:ext-2');
  assert.equal(_field(relogin, 'login-required').textContent, 're-login needed: /home/u/.claude-ext-2');
});

test('an imminent reset shows a chip that reads only the minutes left, with no ok suffix', () => {
  const { context, strip } = loadExtUsageScript();
  context.renderExtUsage({
    providers: {
      'claude:invite-1': _claudePayload({
        account: 'invite-1',
        windows: _fiveHourWindow(95.0, _iso(24 * MINUTE + 30000)),
      }),
    },
  });

  const row = _rowByKey(strip, 'claude:invite-1');
  const chip = _field(row, '5h-soon');
  assert.ok(chip.classList.contains('reset-soon-chip'));
  assert.equal(chip.textContent, 'resets 24m', 'the chip names the minutes left and nothing more');
  assert.ok(_field(row, '5h-pct').classList.contains('text-imminent-reset'), 'the percentage takes the imminent text');
  assert.ok(_field(row, '5h-bar').classList.contains('bar-imminent-reset'), 'the bar takes the imminent fill');
});

test('a stale row keeps its reason across the countdown repaint', () => {
  const { context, strip } = loadExtUsageScript();
  context.renderExtUsage({
    providers: {
      'claude:ext-3': _claudePayload({
        account: 'ext-3',
        windows: _fiveHourWindow(40.0),
        fetched_at: _iso(-9 * HOUR),
        stale_reason: 'refresh 429',
      }),
    },
  });

  const row = _rowByKey(strip, 'claude:ext-3');
  const asOf = _field(row, 'as-of');
  assert.equal(asOf.textContent, 'as of 9h ago · refresh 429');
  assert.ok(asOf.classList.contains('stale-chip') && asOf.classList.contains('warn'),
    'a named refresh failure is amber');
  assert.equal(_field(row, '5h-pct').textContent, '40%', 'the prior reading stays visible');

  context._refreshResetTimers();
  assert.equal(asOf.textContent, 'as of 9h ago · refresh 429', 'the repaint keeps the stale reason');
});

test('a generic stale reading is a muted stale chip', () => {
  const { context, strip } = loadExtUsageScript();
  context.renderExtUsage({
    providers: {
      'claude:ext-4': _claudePayload({ account: 'ext-4', fetched_at: _iso(-15 * MINUTE), stale_reason: 'stale' }),
    },
  });

  const asOf = _field(_rowByKey(strip, 'claude:ext-4'), 'as-of');
  assert.equal(asOf.textContent, 'as of 15m ago · stale');
  assert.ok(asOf.classList.contains('stale-chip') && !asOf.classList.contains('warn'));
});

test('each bar tone paints its own fill and percentage text', () => {
  const { context, strip } = loadExtUsageScript();
  context.renderExtUsage({
    providers: {
      'claude:ok': _claudePayload({ account: 'ok', windows: _fiveHourWindow(10.0) }),
      'claude:warn': _claudePayload({ account: 'warn', windows: _fiveHourWindow(60.0) }),
      'claude:near': _claudePayload({ account: 'near', windows: _fiveHourWindow(97.0, _iso(2 * HOUR)) }),
      'claude:imminent': _claudePayload({ account: 'imminent', windows: _fiveHourWindow(95.0, _iso(20 * MINUTE)) }),
    },
  });

  const expected = [
    ['claude:ok', 'bg-emerald-500', 'text-green-400'],
    ['claude:warn', 'bg-yellow-500', 'text-yellow-400'],
    ['claude:near', 'bg-red-500', 'text-red-400'],
    ['claude:imminent', 'bar-imminent-reset', 'text-imminent-reset'],
  ];
  for (const [key, barClass, textClass] of expected) {
    const row = _rowByKey(strip, key);
    assert.ok(_field(row, '5h-bar').classList.contains(barClass), key + ' fill is ' + barClass);
    assert.ok(_field(row, '5h-pct').classList.contains(textClass), key + ' text is ' + textClass);
  }
});

test('group readings show the highest rounded use and describe every window on refresh', () => {
  const {context, strip} = loadExtUsageScript();
  let now = Date.UTC(2026, 1, 2, 12);
  context.Date = class extends Date {
    static now() { return now; }
  };
  const reset = (delay) => new Date(now + delay).toISOString();
  const clock = context._formatLocalHM(now + HOUR);
  const short = (pct, extra) => ({
    window_name: '5h A and B models', window_minutes: 300, utilization: pct, bar_tone: 'ok', ...extra,
  });
  const long = (pct, extra) => ({
    window_name: '7d A and B models', window_minutes: 10080, utilization: pct, bar_tone: 'ok', ...extra,
  });
  function render(windows) {
    context.renderExtUsage({providers: {sample: _codexPayload({windows})}});
    return _walk(_rowByKey(strip, 'sample'), _byAttr('role', 'img'));
  }
  function check(box, readings, statement) {
    assert.ok(box);
    assert.deepEqual(box.children.map(group => group.children.map(el => el.textContent).filter(Boolean)), readings);
    assert.equal(box.title, statement);
    assert.equal(box.getAttribute('aria-label'), statement);
  }
  check(render([short(30), long(40)]), [['A/B', '40%']], 'A and B models: 5h 30%; 7d 40% (shown).');
  check(render([short(100, {resets_at: reset(HOUR)}), long(99.8, {resets_at: reset(DAY)})]),
    [['A/B', '100%', '· 1d 0h']],
    'A and B models: 5h 100%, until ' + clock + '; 7d 100%, resets in 1d 0h (shown).');
  check(render([long(0), short(0, {resets_at: reset(HOUR)})]), [['A/B', '0%', '· until ' + clock]],
    'A and B models: 7d 0%; 5h 0%, until ' + clock + ' (shown).');
  const expired = long(99, {expired: true});
  check(render([expired, short(12)]), [['A/B', '12%']],
    'A and B models: 7d reading expired; 5h 12% (shown).');
  check(render([expired]), [['A/B', '—', '· expired']], 'A and B models: 7d reading expired.');
  check(render([long(null)]), [['A/B', '?']], 'A and B models: 7d unknown.');
  const box = render([long(null), short(80, {bar_tone: 'imminent_reset', resets_at: reset(40 * MINUTE)}),
    long(20, {window_name: '7d Series 1', resets_at: reset(43 * MINUTE)})]);
  const prefix = 'A and B models: 7d unknown; 5h 80%, until ' + context._formatLocalHM(now + 40 * MINUTE)
    + ' (shown). Series 1: 7d 20%, resets in ';
  check(box, [['A/B', '80%', 'resets 40m'], ['Series 1', '20%', '· 43m']], prefix + '43m.');
  now += MINUTE;
  context._refreshResetTimers();
  check(box, [['A/B', '80%', 'resets 39m'], ['Series 1', '20%', '· 42m']], prefix + '42m.');
  for (const window_name of ['7d', '7d ', '1mo', '5h Other']) {
    assert.equal(render([short(30), long(40, {window_name})]), null);
  }
});
