// ---------------------------------------------------------------------------
// External tool usage strip (multi-provider, multi-account).
// The strip DOM is built dynamically from the payload: one self-describing row
// per account, with a provider pill on each row. A quota bar is identified by
// the window length the provider reported, never by the position the limit
// arrived in. A provider that drops or adds a window then changes which bars
// appear, instead of relabelling the ones that remain.
// ---------------------------------------------------------------------------
// Per-row element refs + captured data, rebuilt on every render so the 60s
// client-side refresh can recompute labels without a server round-trip.
let _extUsageRows = [];
// The last payload's quota line (quota_line.rs), or null when the panel holds no Claude login.
let _extUsageQuota = null;

// ---------------------------------------------------------------------------
// Collapse state: one in-memory boolean that starts folded on every page load.
// A user toggle flips it for the rest of that page's life — the readings'
// refreshes keep the choice — and nothing is stored, so the next page load
// starts folded again whatever an older version left in the browser.
// ---------------------------------------------------------------------------
let _extUsageCollapsed = true;

// A user toggle updates the in-memory boolean and reapplies the collapsed
// class and chip glyph without rebuilding any rows: the strip's children never
// change on a toggle.
function _setExtUsageCollapsed(collapsed) {
  _extUsageCollapsed = collapsed;
  const strip = document.getElementById('ext-usage-strip');
  if (strip) _syncExtUsageChrome(strip);
}

// The collapsed class mirrors the in-memory boolean on every render, and the
// chip tracks the strip: hidden whenever the strip is, glyph disclosure
// collapsed / disclosure-open expanded. Called from renderExtUsage and from
// toggle clicks.
function _syncExtUsageChrome(strip) {
  strip.classList.toggle('collapsed', _extUsageCollapsed);
  const chip = document.getElementById('ext-usage-toggle');
  if (!chip) return;
  chip.classList.toggle('hidden', strip.classList.contains('hidden'));
  chip.innerHTML = cbIcon(_extUsageCollapsed ? 'disclosure' : 'disclosure-open', 12);
  chip.title = _extUsageCollapsed ? 'Show quota details' : 'Hide quota details';
}

function _parseTimestampMs(isoString) {
  if (!isoString) return NaN;
  return new Date(isoString).getTime();
}

// When a provider's numbers were sampled: the time of the event the reading
// came from (token_count_observed_at) when the payload carries one, otherwise
// the fetch time.
function _sampledAtMs(providerData) {
  const observed = _parseTimestampMs(providerData.token_count_observed_at);
  if (Number.isFinite(observed)) return observed;
  return _parseTimestampMs(providerData.fetched_at);
}

function _windowLabel(win) {
  if (typeof win.window_name === 'string' && win.window_name !== '') return win.window_name;
  return _windowLength(win.window_minutes);
}

function _windowLength(windowMinutes) {
  if (!Number.isFinite(windowMinutes) || windowMinutes <= 0) return '?';
  if (windowMinutes % 1440 === 0) return (windowMinutes / 1440) + 'd';
  if (windowMinutes % 60 === 0) return (windowMinutes / 60) + 'h';
  return windowMinutes + 'm';
}

// The server judges expiry at each emit for every provider: a window carries
// `expired: true` exactly when the shared backend predicate fired.
function _isExpiredReading(win) {
  return win.expired === true;
}

function _formatLocalHMS(ms) {
  const d = new Date(ms);
  const hh = String(d.getHours()).padStart(2, '0');
  const mm = String(d.getMinutes()).padStart(2, '0');
  const ss = String(d.getSeconds()).padStart(2, '0');
  return hh + ':' + mm + ':' + ss;
}

function _formatLocalHM(ms) {
  return _formatLocalHMS(ms).slice(0, 5);
}

function _formatAge(ms) {
  const elapsed = ms > 0 ? ms : 0;
  const minutes = Math.floor(elapsed / 60000);
  if (minutes < 60) return minutes + 'm';
  const hours = Math.floor(elapsed / 3600000);
  if (hours < 24) return hours + 'h';
  return Math.floor(elapsed / 86400000) + 'd';
}

function _asOfText(providerData) {
  const sampled = _sampledAtMs(providerData);
  if (!Number.isFinite(sampled)) return '';
  return 'as of ' + _formatAge(Date.now() - sampled) + ' ago';
}

// The as-of slot's full text: the reading age, then the stale reason when the server judged the reading stale. The
// repaint and the first render share this, so the reason survives each countdown refresh.
function _asOfLabel(providerData) {
  const text = _asOfText(providerData);
  if (!providerData.stale_reason) return text;
  return text + ' · ' + providerData.stale_reason;
}

// Short windows reset too often for a countdown to mean anything, so they show
// the sampled and reset clock times instead.
function _formatClockWindow(providerData, win) {
  const sampled = _sampledAtMs(providerData);
  const sampledHMS = Number.isFinite(sampled) ? _formatLocalHMS(sampled) : '?';
  return '(' + sampledHMS + ' – ' + _formatLocalHMS(_parseTimestampMs(win.resets_at)) + ')';
}

function _formatCountdown(win) {
  let diff = _parseTimestampMs(win.resets_at) - Date.now();
  if (!Number.isFinite(diff)) return '—';
  if (diff < 0) return 'reset overdue';
  const days = Math.floor(diff / 86400000);
  diff -= days * 86400000;
  const hours = Math.floor(diff / 3600000);
  diff -= hours * 3600000;
  const minutes = Math.floor(diff / 60000);
  if (days > 0) return 'resets in ' + days + 'd ' + hours + 'h';
  if (hours > 0) return 'resets in ' + hours + 'h ' + minutes + 'm';
  return 'resets in ' + minutes + 'm';
}

function _formatWindowReset(providerData, win) {
  if (!win.resets_at) return '—';
  if (Number.isFinite(win.window_minutes) && win.window_minutes < 1440) {
    return _formatClockWindow(providerData, win);
  }
  return _formatCountdown(win);
}

// The server's bar_tone is the one colour source: it judges each window once, and these two maps only name the
// classes that paint each tone, the bar fill and the percentage text. An unknown tone fails the render.
const _TONE_BAR_CLASS = {
  ok: 'bg-emerald-500',
  warn: 'bg-yellow-500',
  near_full: 'bg-red-500',
  imminent_reset: 'bar-imminent-reset',
};
const _TONE_TEXT_CLASS = {
  ok: 'text-green-400',
  warn: 'text-yellow-400',
  near_full: 'text-red-400',
  imminent_reset: 'text-imminent-reset',
};

function _toneClass(map, tone) {
  if (!Object.hasOwn(map, tone)) throw new Error('ext_usage: unknown bar_tone ' + tone);
  return map[tone];
}

function _formatSpendUsd(value) {
  if (typeof value !== 'number' || !Number.isFinite(value)) return '—';
  return '$' + value.toFixed(2);
}

function _el(tag, className) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  return node;
}

// The pill colour rule .provider-<provider> lives in the provider's backend package.
function _providerPill(providerData) {
  const pill = _el('span', 'provider-pill provider-' + providerData.provider);
  pill.textContent = providerData.provider_label;
  return pill;
}

function _blankBar(bar) {
  bar.style.width = '0.0%';
  bar.className = PROGRESS_BAR_FILL_CLASS + ' bg-slate-600';
}

// Precedence: expired beats unknown beats a live number. Neither of the first
// two reaches the colour thresholds, because neither is a quota reading.
function _paintBucket(refs, win, providerData) {
  if (_isExpiredReading(win)) {
    _blankBar(refs.bar);
    refs.pctEl.textContent = '—';
    if (refs.resetEl) refs.resetEl.textContent = 'window reset — reading expired';
    return;
  }
  if (typeof win.utilization !== 'number' || !Number.isFinite(win.utilization)) {
    _blankBar(refs.bar);
    refs.pctEl.textContent = '?';
    if (refs.resetEl) refs.resetEl.textContent = _formatWindowReset(providerData, win);
    return;
  }
  const pct = win.utilization;
  refs.bar.style.width = Math.min(pct, 100).toFixed(1) + '%';
  refs.bar.className = PROGRESS_BAR_FILL_CLASS + ' ' + _toneClass(_TONE_BAR_CLASS, win.bar_tone);
  refs.pctEl.className = _toneClass(_TONE_TEXT_CLASS, win.bar_tone);
  refs.pctEl.textContent = Math.round(pct) + '%';
  if (refs.resetEl) refs.resetEl.textContent = _formatWindowReset(providerData, win);
  if (refs.soonEl) refs.soonEl.textContent = 'resets ' + _minutesUntilReset(win) + 'm';
}

// Whole minutes until the window resets, for the imminent-reset chip. The chip never shows a negative count.
function _minutesUntilReset(win) {
  const diff = _parseTimestampMs(win.resets_at) - Date.now();
  return Math.max(0, Math.floor(diff / 60000));
}

function _bucketFieldPrefix(displayLabel) {
  return displayLabel.slice(0, -1).toLowerCase().replace(/[^a-z0-9]+/g, '-');
}

function _windowGroups(windows) {
  const groups = new Map();
  for (const win of windows) {
    const length = _windowLength(win.window_minutes);
    if (length === '?' || typeof win.window_name !== 'string' || !win.window_name.startsWith(length + ' ')) return null;
    const name = win.window_name.slice(length.length + 1).trim();
    if (!name) return null;
    if (!groups.has(name)) groups.set(name, []);
    groups.get(name).push(win);
  }
  return groups;
}

function _tightestWindow(windows) {
  const pct = win => _isExpiredReading(win) || !Number.isFinite(win.utilization)
    ? -Infinity : Math.round(win.utilization);
  const reset = win => Number.isFinite(_parseTimestampMs(win.resets_at)) ? _parseTimestampMs(win.resets_at) : -Infinity;
  return windows.reduce((best, win) => {
    if (pct(win) === pct(best)) return reset(win) > reset(best) ? win : best;
    return pct(win) > pct(best) ? win : best;
  });
}

function _groupReset(win) {
  const at = _parseTimestampMs(win.resets_at);
  if (_isExpiredReading(win) || !Number.isFinite(at)) return '';
  if (win.window_minutes < 1440) return 'until ' + _formatLocalHM(at);
  return _formatCountdown(win).replace('reset overdue', 'overdue');
}

function _buildGroupedBuckets(row, groups, providerData) {
  const box = _el('span', 'quota-groups');
  box.setAttribute('role', 'img');
  row.appendChild(box);
  const readings = [];
  for (const [name, windows] of groups) {
    const shown = _tightestWindow(windows);
    const refs = _buildBucket(box, shown, providerData, name);
    readings.push({name, windows, shown, refs});
  }
  return () => {
    const statements = readings.map(({name, windows, shown, refs}) => {
      _paintBucket(refs, shown, providerData);
      const details = windows.map(win => {
        const reset = _groupReset(win);
        const expired = _isExpiredReading(win);
        const pct = Number.isFinite(win.utilization) ? Math.round(win.utilization) + '%' : 'unknown';
        const value = expired ? 'reading expired' : pct;
        const selected = win === shown;
        if (selected && !refs.soonEl) {
          const left = expired ? 'expired' : reset.replace(/^resets in /, '');
          refs.leftEl.textContent = left ? '· ' + left : '';
        }
        return _windowLength(win.window_minutes) + ' ' + value + (reset ? ', ' + reset : '')
          + (selected && windows.length > 1 ? ' (shown)' : '');
      });
      return name + ': ' + details.join('; ');
    });
    box.title = statements.join('. ') + '.';
    box.setAttribute('aria-label', box.title);
  };
}

function _buildBucket(row, win, providerData, groupName) {
  const label = _windowLabel(win);
  const scopeLabel = win.scope_label;
  const scoped = typeof scopeLabel === 'string' && scopeLabel !== '';
  const displayLabel = label + (scoped ? ' ' + scopeLabel : '') + ':';
  const fieldPrefix = (groupName ? 'group-' : '') + _bucketFieldPrefix(displayLabel);
  const group = _el('div', 'flex items-center gap-1.5');
  const lbl = _el('span', '');
  if (typeof win.window_name === 'string' && win.window_name !== '') {
    lbl.setAttribute('data-window-name', win.window_name);
  }
  if (groupName) {
    group.classList.add('quota-group');
    lbl.className = 'text-slate-300';
    lbl.textContent = / models$/i.test(groupName) ? groupName.slice(0, -7).replace(/ and /g, '/') : groupName;
  } else {
    lbl.textContent = displayLabel;
  }
  group.appendChild(lbl);
  const barWrap = _el('div', 'w-24 h-1.5 bg-slate-700 rounded-full overflow-hidden');
  const bar = _el('div', PROGRESS_BAR_FILL_CLASS);
  bar.setAttribute('data-field', fieldPrefix + '-bar');
  barWrap.appendChild(bar);
  group.appendChild(barWrap);
  const pctEl = _el('span', '');
  pctEl.setAttribute('data-field', fieldPrefix + '-pct');
  group.appendChild(pctEl);
  let resetEl = null;
  if (!scoped && !groupName) {
    resetEl = _el('span', 'text-slate-500');
    resetEl.setAttribute('data-field', fieldPrefix + '-reset');
    group.appendChild(resetEl);
  }
  // A window about to reset shows a countdown chip after its reading. The field name avoids the "-reset" suffix,
  // which the narrow layout hides, so the countdown stays on small screens.
  let soonEl = null;
  let leftEl = null;
  if (win.bar_tone === 'imminent_reset' && (!groupName || (_groupReset(win) && Number.isFinite(win.utilization)))) {
    soonEl = _el('span', 'reset-soon-chip');
    soonEl.setAttribute('data-field', fieldPrefix + '-soon');
    group.appendChild(soonEl);
  } else if (groupName) {
    leftEl = _el('span', 'quota-left');
    group.appendChild(leftEl);
  }
  row.appendChild(group);

  return {bar, pctEl, resetEl, soonEl, leftEl};
}

// The words a row uses for its plan: "plan <name>" when the provider named one,
// and the bare word when it did not. The no-cap marker and the plan segment
// share this text, so no plan name is special-cased.
function _planLabel(plan) {
  return plan ? 'plan ' + plan : 'plan';
}

function _buildNoCapMarker(row, plan) {
  const marker = _el('span', 'text-slate-500');
  marker.setAttribute('data-field', 'no-cap');
  marker.textContent = _planLabel(plan) + ' · no cap';
  row.appendChild(marker);
}

// A USD balance (a team's overage balance) keeps its cents; any other balance
// is a whole credit count, rounded and thousands-grouped.
function _formatCreditsBalance(credits) {
  const balance = credits.balance;
  if (typeof balance !== 'number' || !Number.isFinite(balance)) return '—';
  if (credits.currency === 'USD') {
    return new Intl.NumberFormat('en-US', {style: 'currency', currency: 'USD'}).format(balance);
  }
  return Math.round(balance).toLocaleString('en-US');
}

// The metered-credits segment: label + the remaining balance. Empty windows
// give it the no-cap marker's place. Windows present put it after the buckets
// and before the state badge.
function _buildCreditsGroup(row, credits) {
  const group = _el('div', 'flex items-center gap-1.5 text-slate-400');
  group.setAttribute('data-field', 'credits');
  const label = _el('span', '');
  label.textContent = 'credits';
  group.appendChild(label);
  const value = _el('span', '');
  value.setAttribute('data-field', 'credits-value');
  value.textContent = _formatCreditsBalance(credits);
  group.appendChild(value);
  row.appendChild(group);
}

// The plan segment: label + the plan string the provider named. It follows the
// credits group and the window buckets. The no-cap marker names the plan itself
// when it takes that place.
function _buildPlanGroup(row, plan) {
  const group = _el('div', 'flex items-center gap-1.5 text-slate-400');
  group.setAttribute('data-field', 'plan');
  const label = _el('span', '');
  label.textContent = 'plan';
  group.appendChild(label);
  const value = _el('span', '');
  value.setAttribute('data-field', 'plan-value');
  value.textContent = plan;
  group.appendChild(value);
  row.appendChild(group);
}

// A row that names an account without reporting a quota: not yet read, or read
// and failed. Both must short-circuit the quota path, where an empty windows list
// renders as "plan · no cap" — an uncapped-plan claim about an unknown quota.
//
// The row's words stay muted at opacity-60, but they must stay readable. On the
// strip's slate-800 background the note at slate-300 renders 4.7:1 and the
// account name at slate-200 renders 5.4:1. Both sit above the 4.5:1 a 12px line
// needs.
// The provider pill keeps full opacity. A dimmed Claude pill drops to 3.4:1 and
// a dimmed Codex pill to 3.7:1, under the 4.5:1 floor. At full opacity the same
// pill reads 6.4:1 and 6.5:1.
function _buildStatusRow(key, providerData, field, text) {
  const row = _el('div', 'flex items-center gap-1.5 text-slate-300');
  row.setAttribute('data-key', key);
  row.appendChild(_providerPill(providerData));
  const label = _el('span', 'text-slate-200 font-medium opacity-60');
  label.textContent = providerData.account || key;
  row.appendChild(label);
  const note = _el('span', 'italic opacity-60');
  note.setAttribute('data-field', field);
  note.textContent = text;
  row.appendChild(note);
  return {row: row, buckets: [], asOfEl: null};
}

// The status rows a provider's entry carries under its row. Antigravity sends one
// error row, whose message names a configured model that matched no quota group.
function _buildStatusRows(key, providerData) {
  if (!Array.isArray(providerData.status_rows)) return [];
  return providerData.status_rows.map((status, index) => {
    const row = _el('div', 'flex items-center gap-1.5 pl-4 text-slate-300');
    row.setAttribute('data-key', key + ':status:' + index);
    row.setAttribute('data-state', status.state);
    const label = _el('span', 'text-slate-200 font-medium');
    label.setAttribute('data-field', 'member-name');
    label.textContent = status.name;
    row.appendChild(label);
    const note = _el('span', 'text-slate-400');
    note.setAttribute('data-field', 'member-state');
    note.textContent = status.message;
    row.appendChild(note);
    return row;
  });
}

function _cooldowns(providerData) {
  return Array.isArray(providerData.cooldowns) ? providerData.cooldowns : [];
}

// A limit hold on the login, shown as the clock it lifts at. The whole login reads "cooldown"; one model family reads
// "<scope> cooldown".
function _buildCooldownChip(cooldown) {
  const chip = _el('span', 'cooldown-chip');
  chip.setAttribute('data-field', 'cooldown');
  const name = cooldown.scope === '*' ? 'cooldown' : cooldown.scope + ' cooldown';
  chip.textContent = name + ' → ' + _formatLocalHM(_parseTimestampMs(cooldown.until));
  return chip;
}

// The as-of slot. A reading the server judged stale shows a chip: the generic "stale" marker is muted, and a named
// refresh failure is amber. A reading that is not stale keeps the muted text.
function _buildAsOfEl(providerData, text) {
  const reason = providerData.stale_reason;
  let className = 'text-slate-500';
  if (reason) className = reason === 'stale' ? 'stale-chip' : 'stale-chip warn';
  const el = _el('span', className);
  el.setAttribute('data-field', 'as-of');
  el.textContent = text;
  return el;
}

function _buildRow(key, providerData) {
  if (providerData.pending) return _buildStatusRow(key, providerData, 'pending', 'loading');
  if (providerData.error) return _buildStatusRow(key, providerData, 'error', providerData.error);

  const row = _el('div', 'flex items-center gap-1.5');
  row.setAttribute('data-key', key);
  row.appendChild(_providerPill(providerData));
  const label = _el('span', 'text-slate-300 font-medium');
  label.textContent = providerData.account || key;
  row.appendChild(label);
  if (providerData.login_required) {
    // The account pool flagged this login: its credential store is absent or
    // holds no access token, or its authentication was refused. A quota hold
    // does not set this flag. The chat notice names no account, so the
    // directory shows here.
    const note = _el('span', 'italic text-amber-400');
    note.setAttribute('data-field', 'login-required');
    note.textContent = 're-login needed: ' + providerData.login_required;
    row.appendChild(note);
  }
  for (const cooldown of _cooldowns(providerData)) {
    row.appendChild(_buildCooldownChip(cooldown));
  }

  const windows = Array.isArray(providerData.windows) ? providerData.windows : [];
  const creditsMetered = !!providerData.credits && providerData.credits.unlimited === false;
  const buckets = [];
  const groups = _windowGroups(windows);
  const noCap = windows.length === 0 && !creditsMetered;
  if (windows.length === 0) {
    if (noCap) _buildNoCapMarker(row, providerData.plan_type);
  } else if (groups) {
    buckets.push(_buildGroupedBuckets(row, groups, providerData));
  } else {
    for (const win of windows) {
      const refs = _buildBucket(row, win, providerData);
      buckets.push(() => _paintBucket(refs, win, providerData));
    }
  }
  for (const paint of buckets) paint();
  if (creditsMetered) {
    _buildCreditsGroup(row, providerData.credits);
  }
  // The no-cap marker already names the plan when it shows. Every other row
  // carries the plan in its own segment.
  if (providerData.plan_type && !noCap) {
    _buildPlanGroup(row, providerData.plan_type);
  }

  // The state badge, the reading age and the spend each show when the payload
  // carries their field.
  let asOfEl = null;
  if (providerData.state_label) {
    const badge = _el('span', 'px-1.5 py-0.5 rounded bg-slate-700 text-[10px] font-medium text-slate-300');
    badge.setAttribute('data-field', 'state');
    badge.textContent = providerData.state_label;
    row.appendChild(badge);
  }
  if ('token_count_observed_at' in providerData || providerData.stale_reason) {
    const asOf = _asOfLabel(providerData);
    if (asOf) {
      asOfEl = _buildAsOfEl(providerData, asOf);
      row.appendChild(asOfEl);
    }
  }
  if ('spend' in providerData) {
    const spend = providerData.spend || {};
    const spendGroup = _el('div', 'flex items-center gap-1.5 text-slate-400');
    const l24 = _el('span', '');
    l24.textContent = '24h:';
    const s24 = _el('span', '');
    s24.setAttribute('data-field', 'spend-24h');
    s24.textContent = _formatSpendUsd(spend.last_24h_usd);
    // The separator is a glyph the reader sees: slate-400 renders 6.0:1 on the strip.
    // slate-700's 1.48:1 leaves the 24h and 7d readings without a boundary.
    const dot = _el('span', 'text-slate-400');
    dot.textContent = '·';
    const l7 = _el('span', '');
    l7.textContent = '7d:';
    const s7 = _el('span', '');
    s7.setAttribute('data-field', 'spend-7d');
    s7.textContent = _formatSpendUsd(spend.last_7d_usd);
    spendGroup.appendChild(l24);
    spendGroup.appendChild(s24);
    spendGroup.appendChild(dot);
    spendGroup.appendChild(l7);
    spendGroup.appendChild(s7);
    row.appendChild(spendGroup);
  }
  return {row: row, buckets: buckets, asOfEl: asOfEl};
}

// The collapsed summary's worst reading per account: the maximum utilization
// across every window the provider reported — scoped windows included — with
// expired and unknown readings excluded. An account whose readings all lose to
// those filters shows "—". The account-level states mirror _buildRow's
// short-circuits: pending → loading, error → error, no windows → no cap. A
// reported plan type follows the reading, so a plan change is visible in the
// folded strip.
function _summaryReading(providerData) {
  if (providerData.pending) return { text: 'loading', pct: null };
  if (providerData.error) return { text: 'error', pct: null };
  const plan = providerData.plan_type ? ' · ' + providerData.plan_type : '';
  const windows = Array.isArray(providerData.windows) ? providerData.windows : [];
  if (windows.length === 0) {
    if (providerData.credits && providerData.credits.unlimited === false) {
      return { text: 'cr ' + _formatCreditsBalance(providerData.credits) + plan, pct: null };
    }
    return { text: 'no cap' + plan, pct: null };
  }
  let worst = null;
  for (const win of windows) {
    if (_isExpiredReading(win)) continue;
    if (typeof win.utilization !== 'number' || !Number.isFinite(win.utilization)) continue;
    if (worst === null || win.utilization > worst.utilization) worst = win;
  }
  if (worst === null) return { text: '—' + plan, pct: null };
  const pct = Math.round(worst.utilization);
  return { text: pct + '%' + plan, pct: pct, tone: worst.bar_tone };
}

function _hasWindows(providerData) {
  return Array.isArray(providerData.windows) && providerData.windows.length > 0;
}

// The live 5-hour window of a login: a 300-minute window with a number that has not expired. Null when there is none.
const FIVE_HOUR_WINDOW_MINUTES = 300;

function _fiveHourWindow(providerData) {
  const windows = Array.isArray(providerData.windows) ? providerData.windows : [];
  return windows.find(win => win.window_minutes === FIVE_HOUR_WINDOW_MINUTES && !_isExpiredReading(win)
    && typeof win.utilization === 'number' && Number.isFinite(win.utilization)) || null;
}

// A login is healthy when the server reports a live reading that no refusal, whole-login cooldown, near-full window
// or 5-hour-plus-reserved share has taken out of service. These are the routing tiers' rules, applied to the fields the
// server emits: the pool's N/M ok counts the healthy logins.
function _isHealthyLogin(providerData) {
  if (providerData.pending || providerData.error || providerData.login_required) return false;
  if (_cooldowns(providerData).some(cooldown => cooldown.scope === '*')) return false;
  const windows = Array.isArray(providerData.windows) ? providerData.windows : [];
  if (windows.some(win => win.bar_tone === 'near_full')) return false;
  const fiveHour = _fiveHourWindow(providerData);
  const fiveHourPct = fiveHour ? fiveHour.utilization : null;
  return (fiveHourPct ?? 0) + (providerData.reserved_pct ?? 0) < 100;
}

// The folded reading of a multi-account provider: how many of its logins are healthy out of all of them, and the
// healthy login with the lowest raw 5-hour use, with that window and the login's label.
function _poolReading(accounts) {
  const healthy = accounts.filter(account => _isHealthyLogin(account.providerData));
  let lowest = null;
  for (const account of healthy) {
    const fiveHour = _fiveHourWindow(account.providerData);
    if (fiveHour && (lowest === null || fiveHour.utilization < lowest.win.utilization)) {
      lowest = {win: fiveHour, label: account.providerData.account || account.key};
    }
  }
  return {healthy: healthy.length, total: accounts.length, lowest: lowest};
}

// The pool's sort key: an empty pool is the tightest, and otherwise its lowest healthy 5-hour use stands for it.
function _poolSortPct(pool) {
  if (pool.healthy === 0) return 100;
  return pool.lowest ? Math.round(pool.lowest.win.utilization) : null;
}

// One segment per provider for the collapsed summary. The Claude logins fold into the quota line, whose value the server
// computed (`quota`). A multi-account provider with windows folds into its pool reading. Any other provider's account
// with the highest _summaryReading percentage keeps the segment, and a provider without a percentage keeps its first
// account's credit or state reading. Segments run tightest percentage first, then the readings without a percentage in
// payload order. A segment standing for several accounts carries ×N after its name.
function _summarySegments(providers, quota) {
  const groups = new Map();
  for (const [key, providerData] of Object.entries(providers)) {
    const provider = providerData.provider || key;
    if (!groups.has(provider)) groups.set(provider, []);
    groups.get(provider).push({key: key, providerData: providerData, reading: _summaryReading(providerData)});
  }
  const segments = [];
  for (const [provider, accounts] of groups) {
    if (provider === 'claude') {
      segments.push({
        summaryKey: 'claude:pool',
        providerData: accounts[0].providerData,
        quota: quota,
        // The sort key is the tightness of the quota: the percentage used, which is 100 less the quota left.
        reading: {pct: quota.percent === null ? null : 100 - quota.percent},
      });
      continue;
    }
    if (accounts.length > 1 && accounts.some(account => _hasWindows(account.providerData))) {
      const pool = _poolReading(accounts);
      segments.push({
        summaryKey: provider + ':pool',
        providerData: accounts[0].providerData,
        pool: pool,
        reading: {pct: _poolSortPct(pool)},
      });
      continue;
    }
    let kept = accounts[0];
    for (const account of accounts) {
      if (account.reading.pct === null) continue;
      if (kept.reading.pct === null || account.reading.pct > kept.reading.pct) kept = account;
    }
    segments.push({
      summaryKey: kept.key,
      providerData: kept.providerData,
      reading: kept.reading,
      count: accounts.length,
    });
  }
  // Array#sort is stable, so a tie and the state segments keep payload order.
  segments.sort((a, b) => {
    if (a.reading.pct === null && b.reading.pct === null) return 0;
    if (a.reading.pct === null) return 1;
    if (b.reading.pct === null) return -1;
    return b.reading.pct - a.reading.pct;
  });
  return segments;
}

// The pool's folded reading: "N/M ok" in the tone of the lowest healthy login, red when no login is healthy.
// Then, when a healthy login has a 5-hour window, "· lowest U%" in that tone and the login's label.
function _appendPoolReading(seg, pool) {
  const healthyEl = _el('span', '');
  healthyEl.setAttribute('data-field', 'summary-pct');
  healthyEl.textContent = pool.healthy + '/' + pool.total + ' ok';
  seg.appendChild(healthyEl);
  if (pool.healthy === 0) {
    healthyEl.className = 'text-red-400';
    return;
  }
  const tone = pool.lowest ? pool.lowest.win.bar_tone : 'ok';
  const toneClass = _toneClass(_TONE_TEXT_CLASS, tone);
  healthyEl.className = toneClass;
  if (!pool.lowest) return;
  const sep = _el('span', 'text-slate-400');
  sep.textContent = '· lowest';
  seg.appendChild(sep);
  const lowestEl = _el('span', toneClass);
  lowestEl.setAttribute('data-field', 'summary-lowest');
  lowestEl.textContent = Math.round(pool.lowest.win.utilization) + '%';
  seg.appendChild(lowestEl);
  const label = _el('span', 'text-slate-500');
  label.setAttribute('data-field', 'summary-label');
  label.textContent = '(' + pool.lowest.label + ')';
  seg.appendChild(label);
}

// The earliest reset's clock time in the browser's zone. A reset 24 hours or more ahead is preceded by its weekday,
// since a bare clock reads as today.
function _formatResetClock(ms) {
  const clock = _formatLocalHM(ms);
  if (ms - Date.now() < 86400000) return clock;
  return new Date(ms).toLocaleDateString('en-US', {weekday: 'short'}) + ' ' + clock;
}

// The bar's statement in English, the words its hover text and label carry. The server's first paint writes the same.
function _quotaStatement(quota) {
  let statement = quota.percent === null ? 'no data' : quota.percent + '% left';
  if (quota.next) {
    const next = quota.next;
    const verb = next.who.length > 1 ? 'reset' : 'resets';
    statement += ' until ' + _formatResetClock(next.at_ms) + ', when ' + next.who.join(', ') + ' ' + verb;
  }
  if (quota.unread.length > 0) statement += '; ' + quota.unread.join(', ') + ' unread';
  return statement + '.';
}

// The Claude quota bar: the overall percent left on the fill's left end, and the earliest reset's clock time on its
// right end. The bar paints the server's quota value and computes nothing. Without a reading the segment shows
// "no data" in place of the bar.
function _appendQuotaBar(seg, quota) {
  const statement = _quotaStatement(quota);
  if (quota.percent === null) {
    const none = _el('span', 'text-slate-400');
    none.setAttribute('data-field', 'summary-pct');
    none.title = statement;
    none.textContent = 'no data';
    seg.appendChild(none);
    return;
  }
  const bar = _el('span', 'quota-bar');
  bar.setAttribute('role', 'img');
  bar.setAttribute('aria-label', statement);
  bar.setAttribute('data-field', 'summary-quota');
  bar.title = statement;
  const fill = _el('span', 'quota-fill quota-' + quota.tone);
  fill.style.width = quota.percent + '%';
  bar.appendChild(fill);
  const pct = _el('span', 'quota-pct');
  pct.textContent = quota.percent + '% left';
  bar.appendChild(pct);
  if (quota.next) {
    const at = _el('span', 'quota-at');
    at.textContent = _formatResetClock(quota.next.at_ms);
    bar.appendChild(at);
  }
  seg.appendChild(bar);
}

// Summary row: the strip's first child on every render with providers, shown
// only in collapsed state (CSS keys off the strip's .collapsed class). One
// segment per provider — provider pill + the kept account name + ×N when the
// segment stands for several accounts + its reading. The floating collapse chip
// carries the strip's one disclosure glyph, so the row ends at its last reading
// rather than repeating a second arrow beside the chip. Clicking anywhere on
// the row expands the strip.
function _buildSummaryRow(providers, quota) {
  const row = _el('div', 'flex items-center gap-1.5');
  row.setAttribute('data-field', 'summary');
  row.addEventListener('click', () => {
    if (_extUsageCollapsed) _setExtUsageCollapsed(false);
  });
  let first = true;
  for (const segment of _summarySegments(providers, quota)) {
    if (!first) {
      // The account boundary in the collapsed summary. slate-400 renders 6.0:1 on the
      // strip. slate-700's 1.48:1 hides the dot and runs two accounts into one phrase.
      const sep = _el('span', 'text-slate-400');
      sep.textContent = '·';
      row.appendChild(sep);
    }
    first = false;
    const seg = _el('span', 'inline-flex items-center gap-1.5');
    seg.setAttribute('data-summary-account', segment.summaryKey);
    seg.appendChild(_providerPill(segment.providerData));
    if (segment.quota) {
      _appendQuotaBar(seg, segment.quota);
      row.appendChild(seg);
      continue;
    }
    if (segment.pool) {
      _appendPoolReading(seg, segment.pool);
      row.appendChild(seg);
      continue;
    }
    const name = _el('span', 'text-slate-300 font-medium');
    name.textContent = segment.providerData.account || segment.summaryKey;
    seg.appendChild(name);
    if (segment.count > 1) {
      const countEl = _el('span', 'text-slate-400');
      countEl.setAttribute('data-field', 'summary-count');
      countEl.textContent = '×' + segment.count;
      seg.appendChild(countEl);
    }
    const reading = segment.reading;
    // A reading without a percentage is text, not a demoted number. The state words
    // ("loading", "error"), "no cap", a credit balance and the unknown-credit dash
    // all take this branch. On the strip, slate-400 renders 6.0:1, where slate-500
    // rendered 3.1:1.
    const pctEl = _el('span', reading.pct === null ? 'text-slate-400' : _toneClass(_TONE_TEXT_CLASS, reading.tone));
    pctEl.setAttribute('data-field', 'summary-pct');
    pctEl.textContent = reading.text;
    seg.appendChild(pctEl);
    row.appendChild(seg);
  }
  return row;
}

function renderExtUsage(data) {
  const strip = document.getElementById('ext-usage-strip');
  if (!strip) return;

  const providers = (data && data.providers) || {};
  const quota = (data && data.quota) || null;
  _extUsageQuota = quota;
  const nodes = [];
  const rows = [];
  if (Object.keys(providers).length > 0) {
    nodes.push(_buildSummaryRow(providers, quota));
  }
  for (const [key, providerData] of Object.entries(providers)) {
    const built = _buildRow(key, providerData);
    nodes.push(built.row);
    nodes.push(..._buildStatusRows(key, providerData));
    if (built.buckets.length > 0 || built.asOfEl) {
      rows.push({providerData: providerData, buckets: built.buckets, asOfEl: built.asOfEl});
    }
  }

  strip.replaceChildren(...nodes);
  _extUsageRows = rows;
  strip.classList.toggle('hidden', nodes.length === 0);
  _syncExtUsageChrome(strip);
}

registerWsMessageHandler('ext_usage', renderExtUsage, {advancesCursor: true, sidebar: true});

// The 60s repaint recomputes each countdown and reading age from the clock. An
// expiry change arrives with the server's next emit. The quota line's next reset
// does not wait for an emit: once its moment has passed, the strip fetches the
// reading that follows it.
function _refreshResetTimers() {
  for (const entry of _extUsageRows) {
    for (const paint of entry.buckets) paint();
    if (entry.asOfEl) {
      entry.asOfEl.textContent = _asOfLabel(entry.providerData);
    }
  }
  if (_extUsageQuota && _extUsageQuota.next && Date.now() >= _extUsageQuota.next.at_ms) {
    _fetchExtUsage();
  }
}

// Fetches the panel and paints it.
function _fetchExtUsage() {
  fetch('/api/ext-usage')
    .then(r => r.json())
    .then(data => renderExtUsage(data))
    .catch(err => console.warn('ext-usage fetch failed:', err));
}

// The payload the server inlined with the strip (`#ext-usage-initial`), or null when the page carries none.
function _readInitialPayload() {
  const node = document.getElementById('ext-usage-initial');
  return node ? JSON.parse(node.textContent) : null;
}

function startExtUsage() {
  const chip = document.getElementById('ext-usage-toggle');
  if (chip) {
    chip.addEventListener('click', () => _setExtUsageCollapsed(!_extUsageCollapsed));
  }

  // The server inlined the readings it painted the strip from, so the first paint needs no round trip. The fetch below
  // still runs: an offline shell stores this page with the readings of its warm, and the fetch replaces them with live
  // ones once the network answers. A page without the payload (a fixture) renders from the fetch alone.
  const initial = _readInitialPayload();
  if (initial !== null) renderExtUsage(initial);
  _fetchExtUsage();

  // Refresh countdown timers every 60s (client-side only)
  startPageTimer('ext-usage-reset-timers', _refreshResetTimers, 60000);

  // Re-fetch usage data every 10 minutes
  startPageTimer('ext-usage-poll', () => deferDuringCatchup('ext-usage-poll', _fetchExtUsage), 600000);
}

// The page fetches this module after the document, so the strip starts as soon as the module lands: at the document's
// DOMContentLoaded when it is still parsing, and at once when that event has already fired.
if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', startExtUsage, {once: true});
} else {
  startExtUsage();
}
