const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

const template = readFileSync(path.join(__dirname, '../features/host_auth/templates/host_auth.html'), 'utf8');
const rowsSource = readFileSync(path.join(__dirname, '../../rust/crates/features/host_auth/src/rows.rs'), 'utf8');
const pageSource = readFileSync(path.join(__dirname, '../../rust/crates/features/host_auth/src/page.rs'), 'utf8');

// The keys of the object `row_json` builds: each sits at the start of its line, as `"key": value,`.
function rowFields() {
  const body = rowsSource.slice(rowsSource.indexOf('fn row_json'), rowsSource.indexOf('fn code_or_none'));
  return new Set([...body.matchAll(/^\s*"([a-z_]+)":/gm)].map((match) => match[1]));
}

// The keys of the template context `page.rs` builds.
function contextKeys() {
  const body = pageSource.slice(pageSource.indexOf('fn context'), pageSource.indexOf('#[cfg(test)]'));
  return new Set([...body.matchAll(/^\s*"([a-z_]+)":/gm)].map((match) => match[1]));
}

test('host-auth draws one row loop of five labelled cells', () => {
  const row = template.match(/{% for row in rows %}\s*<tr\b[^>]*>([\s\S]*?)<\/tr>/)?.[1];
  assert.ok(row, 'the row loop exists');
  assert.deepEqual([...row.matchAll(/data-l="([^"]*)"/g)].map((match) => match[1]),
    ['Row', 'Status', 'Last approved', 'Approval expires', 'Next step']);
});

test('every field the template reads from a row is a field the row JSON carries', () => {
  const read = new Set([
    ...[...template.matchAll(/\brow\.([a-z_]+)/g)].map((match) => match[1]),
    ...[...template.matchAll(/data-(?:f|show|amber|href)="([a-z_]+)"/g)].map((match) => match[1]),
  ]);
  assert.ok(read.size > 0, 'the template reads row fields');
  const fields = rowFields();
  for (const field of read) {
    assert.ok(fields.has(field), `${field} is not a field of the row JSON`);
  }
});

test('every top-level name the template reads is a key of the page context', () => {
  // `row` and `loop` belong to the row loop, and `entry` to the Debug dropdown's loop; `icon` is the icon module's template
  // function, not a context key.
  const loopNames = new Set(['row', 'loop', 'entry', 'icon']);
  const read = new Set([
    ...[...template.matchAll(/{{-?\s*([a-z_]+)/g)].map((match) => match[1]),
    ...[...template.matchAll(/{%-?\s*(?:if|elif|for)\s+(?:not\s+)?([a-z_]+)/g)].map((match) => match[1]),
    ...[...template.matchAll(/{%-?\s*for\s+[a-z_]+\s+in\s+([a-z_]+)/g)].map((match) => match[1]),
  ]);
  const keys = contextKeys();
  for (const name of read) {
    if (!loopNames.has(name)) {
      assert.ok(keys.has(name), `${name} is not a key of the page context`);
    }
  }
});

test('the page refreshes login rows one at a time and follows active rows', () => {
  assert.match(template, /data-kind="\{\{ row\.kind \}\}"/);
  assert.match(template, /async function refreshRows\(rows\)[\s\S]*?await checkRow\(tr, fail\)/);
  assert.match(template, /tr\.dataset\.kind === "login"/);
  assert.match(template, /if \(tr\.dataset\.busy\)\s*\{\s*follow\(tr, 0\)/);
  assert.match(template, /setTimeout\(tick, POLL_MS\)/);
});

test('row updates keep the status order', () => {
  assert.match(template, /function reorderRows\(\)/);
  assert.match(template, /\[\.\.\.body\.querySelectorAll\("tr\[data-row\]"\)\]\.sort\(compareRows\)/);
});

test('the page orders rows as the server does, needs_user ahead of a not-checked row first in config', () => {
  const start = template.indexOf('  function orderOf(');
  const end = template.indexOf('  // A row moves only when');
  assert.ok(start > 0 && end > start, 'the order rule is in the template');
  const compareRows = vm.runInNewContext(`${template.slice(start, end)}\ncompareRows`);
  const row = (name, state, position, expires = '', soon, onDemand) =>
    ({name, dataset: {state, position: String(position), expires, soon, onDemand}});
  const sorted = [
    row('unchecked', 'unchecked', 0),
    row('ok-none', 'ok', 1),
    row('ok-late', 'ok', 2, '200'),
    row('broken', 'broken', 3),
    row('needs', 'needs_user', 4),
    row('ok-early', 'ok', 5, '100'),
    row('unreachable', 'unreachable', 6),
    row('soon-late', 'ok', 7, '60', ''),
    row('soon-early', 'ok', 8, '50', ''),
    row('demand-ended', 'needs_user', 10, '10', undefined, ''),
    row('demand-ended-first', 'needs_user', 9, '', undefined, ''),
    row('demand-broken', 'broken', 9, '', undefined, ''),
    row('demand-unreachable', 'unreachable', 10, '', undefined, ''),
    row('demand-unchecked', 'unchecked', 11, '', undefined, ''),
    row('demand-ok', 'ok', 0, '10', undefined, ''),
  ].sort(compareRows);
  assert.deepEqual(sorted.map((tr) => tr.name),
    ['needs', 'broken', 'unreachable', 'demand-broken', 'demand-unreachable', 'soon-early', 'soon-late',
      'demand-ended-first', 'demand-ended', 'unchecked', 'demand-unchecked', 'ok-early', 'ok-late', 'ok-none',
      'demand-ok']);

  // One available and two ended rows on demand, in config order: the ended rows stand first.
  const recorded = [row('available', 'ok', 0, '', undefined, ''), row('ended-a', 'needs_user', 1, '', undefined, ''),
    row('ended-b', 'needs_user', 2, '', undefined, '')].sort(compareRows);
  assert.deepEqual(recorded.map((tr) => tr.name), ['ended-a', 'ended-b', 'available']);
});

// The sudo section's functions, evaluated against a stub document that records each element's children and text.
function renderSudoCard(record) {
  const start = template.indexOf('  const SUDO_LABEL');
  const end = template.indexOf('  function historyCard(');
  assert.ok(start > 0 && end > start, 'the sudo section is in the template');
  const makeElement = (tag) => ({
    tagName: tag, className: '', textContent: '', children: [], dataset: {}, id: '', value: '',
    append(...nodes) { this.children.push(...nodes); },
    setAttribute() {}, addEventListener() {},
  });
  const context = {
    document: { createElement: makeElement },
    request: () => Promise.resolve({}),
    loadSudo: () => Promise.resolve({}),
    fail: () => {},
    POLL_MS: 1500,
  };
  const sudo = vm.runInNewContext(`${template.slice(start, end)}\n({ sudoCard })`, context);
  return sudo.sudoCard(record);
}

function allText(node) {
  // append() takes plain strings as text, as the DOM does.
  if (typeof node === 'string') {
    return node;
  }
  return [node.textContent, ...node.children.map(allText)].join('\n');
}

test('the pending sudo card shows its facts and no Expires row, with the decision controls', () => {
  const card = renderSudoCard({
    id: 'sr_0123456789ab',
    session_id: 'session-1',
    host: 'host-a',
    command: 'journalctl --since "1 hour ago" --no-pager -u review-queue',
    sha256: 'a'.repeat(64),
    reason: 'read the queue log',
    rollback: 'read only',
    change_ticket: null,
    timeout_sec: 300,
    status: 'pending',
    created_at: '2026-12-01T00:00:00Z',
  });
  const dl = card.children.find((node) => node.className === 'facts-list');
  const labels = dl.children.filter((node) => node.tagName === 'dt').map((node) => node.textContent);
  assert.deepEqual(labels, ['Timeout', 'Reason', 'Rollback', 'Requested', 'Session']);
  assert.ok(!allText(card).includes('Expires'), 'the card names no expiry');
  const controls = allText(card);
  assert.match(controls, /Approve & Run/);
  assert.match(controls, /Reject/);
});
