// ---------------------------------------------------------------------------
// The shortcut table (web/static/js/reply_shortcuts.js). Each sentence is pinned by its SHA-256, not by its text,
// so the sentence lives only in the table file: seven sentences from the approved plan and three that the comment
// tray shipped before the table existed. A changed word changes the digest and fails the test.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const test = require('node:test');
const vm = require('node:vm');

const {readStatic} = require('./lib/static_sources');

const sha256 = (text) => crypto.createHash('sha256').update(text, 'utf8').digest('hex');
// The table's arrays come from the vm context's realm; a plain copy compares equal to a literal under deepEqual.
const plain = (value) => JSON.parse(JSON.stringify(value));

// The sentence each (kind, target) pair holds, by digest. The table's row order is the order of this list.
const SENTENCE_DIGESTS = [
  ['improve', 'page', '14bb9a327e3fdf374a5845c3181866389243a80ccf82ffa65181bd76ac6ae99e'],
  ['shorten', 'page', '9215b0886f4068409bf9152d20a1075337da16f1faf41c3ea02135e8d150a0c0'],
  ['verify', 'page', 'a8ce51a7009b11673663a14535ea89cdf6ef4c3717820a2947f68d89e6f90fdf'],
  ['rewrite', 'item', 'b8eb093183618d0ae5ede6b2a8a729dabf615fd3bb35dbfcc4d9f8f4e5b96e6a'],
  ['rewrite', 'page', '7246281d295e1ed69334e1d3e33b97faf90a896d1bcea58b10215e212751cb69'],
  ['explain', 'item', '8160d3cf7218bfc0e85aabab8dd4dd0ff721bf7566f3e79da60d4f6e35b24ad5'],
  ['explain', 'page', '2272ba71fa3d102fae817e8acc22993910d506d19369ef943c5fe7adacdfc387'],
  ['consolidate', 'list', 'b2ab22625a42a743eed85da260e6e0a260adaf277d85720f4621e3a1ad05ffcc'],
  ['consolidate', 'page', '0b1181c6623ec8a5c5f16518cf54aa08ef3c49f451c1845c98db897e9b97de20'],
  ['update', 'status', '430edd35e75725ba05ab432bc3be773d2a234932824ca99bebad381ae684ad96'],
];

// Loads the table file as the page does: a classic script whose top-level names are its globals.
function loadTable() {
  const context = {};
  vm.runInNewContext(readStatic('reply_shortcuts.js'), context, {filename: 'reply_shortcuts.js'});
  return context;
}

test('each table sentence is the approved wording, word for word', () => {
  const {REPLY_SHORTCUTS} = loadTable();
  for (const [kind, target, digest] of SENTENCE_DIGESTS) {
    const row = REPLY_SHORTCUTS.find((candidate) => candidate.kind === kind);
    assert.ok(row, `the table has a ${kind} row`);
    assert.equal(sha256(row[target]), digest, `${kind} on ${target} keeps its approved wording`);
  }
});

test('each row names a sentence for exactly the targets its button appears on, and no others', () => {
  const {REPLY_SHORTCUTS} = loadTable();
  const named = REPLY_SHORTCUTS.map((row) => ({
    kind: row.kind,
    targets: Object.keys(row).filter((key) => !['kind', 'label'].includes(key)),
  }));
  assert.deepEqual(plain(named), [
    {kind: 'improve', targets: ['page']},
    {kind: 'shorten', targets: ['page']},
    {kind: 'verify', targets: ['page']},
    {kind: 'rewrite', targets: ['item', 'page']},
    {kind: 'explain', targets: ['item', 'page']},
    {kind: 'consolidate', targets: ['list', 'page']},
    {kind: 'update', targets: ['status']},
  ]);
});

test('the table holds the three old buttons under their old labels, and no take off row yet', () => {
  const {REPLY_SHORTCUTS} = loadTable();
  const labels = REPLY_SHORTCUTS.map((row) => `${row.kind}:${row.label}`);
  assert.deepEqual(plain(labels), [
    'improve:Improve', 'shorten:Shorten', 'verify:Verify', 'rewrite:Rewrite', 'explain:Explain',
    'consolidate:Consolidate', 'update:Update',
  ]);
  assert.equal(REPLY_SHORTCUTS.some((row) => row.kind === 'takeoff'), false);
});

test('replyShortcutsFor lists the rows that name a sentence for one target, in table order', () => {
  const {replyShortcutsFor} = loadTable();
  const kinds = (target) => plain(replyShortcutsFor(target).map((row) => row.kind));
  assert.deepEqual(kinds('page'), ['improve', 'shorten', 'verify', 'rewrite', 'explain', 'consolidate']);
  assert.deepEqual(kinds('item'), ['rewrite', 'explain']);
  assert.deepEqual(kinds('list'), ['consolidate']);
  assert.deepEqual(kinds('status'), ['update']);
});
