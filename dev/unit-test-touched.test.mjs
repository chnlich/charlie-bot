// The touched-test rule of check-unit-test-time.mjs: which tests a diff touches, for rust and node.
// The functions are pure,
// so these tests run no git and no build.
import assert from 'node:assert/strict';
import path from 'node:path';
import { test } from 'node:test';
import {
  changedLines,
  nodeDefinitions,
  packageName,
  packageOf,
  rustDefinitions,
  touchedTestKeys,
} from './unit-test-touched.mjs';

const lineOf = (text, needle) => text.split('\n').findIndex((line) => line.includes(needle)) + 1;

test('changedLines reads the new-side lines of each hunk and skips a content line that looks like a header', () => {
  const diff = [
    'diff --git a/a.rs b/a.rs',
    'index 1..2 100644',
    '--- a/a.rs',
    '+++ b/a.rs',
    '@@ -3 +3 @@',
    '-old',
    '+new',
    '@@ -10,2 +11,3 @@',
    '+x',
    '+++ not a header',
    '+y',
    '@@ -20,1 +19,0 @@',
    '-gone',
    'diff --git a/gone.rs b/gone.rs',
    '--- a/gone.rs',
    '+++ /dev/null',
    '@@ -1,2 +0,0 @@',
    '-a',
    '-b',
    'diff --git a/new.rs b/new.rs',
    '--- /dev/null',
    '+++ b/new.rs',
    '@@ -0,0 +1,2 @@',
    '+a',
    '+b',
  ].join('\n');
  const files = changedLines(diff);
  assert.deepEqual([...files.keys()], ['a.rs', 'new.rs']);
  assert.deepEqual([...files.get('a.rs')].sort((x, y) => x - y), [3, 11, 12, 13, 19]);
  assert.deepEqual([...files.get('new.rs')].sort((x, y) => x - y), [1, 2]);
});

test('packageName takes the name of the [package] table, not of another table', () => {
  const manifest = '[workspace]\nname = "not-this"\n\n[package]\nversion = "0.1.0"\nname = "charliebot-x"\n';
  assert.equal(packageName(manifest), 'charliebot-x');
  assert.equal(packageName('[workspace]\nmembers = []\n'), null);
});

test('packageOf walks up past a workspace manifest to the nearest package, and returns null above all packages', () => {
  const manifests = new Map([
    ['crates/a/Cargo.toml', '[package]\nname = "charliebot-a"\n'],
    ['rust/Cargo.toml', '[workspace]\nmembers = ["crates/a"]\n'],
  ]);
  const readOrNull = (rel) => manifests.get(rel) ?? null;
  assert.equal(packageOf('crates/a/src/deep/x.rs', readOrNull), 'charliebot-a');
  assert.equal(packageOf('rust/tests/x.rs', readOrNull), null);
});

const RUST = [
  '#[cfg(test)]',
  'mod tests {',
  '    use super::*;',
  '',
  '    /// Doc.',
  '    #[test]',
  '    #[ignore = "integration"]',
  '    fn first_case() {',
  '        assert!(true);',
  '    }',
  '',
  '    #[tokio::test]',
  '    async fn second_case(',
  '        x: u8,',
  '    ) {',
  '        let _ = x;',
  '    }',
  '',
  '    fn helper() -> u8 { 1 }',
  '',
  '    trait Shape {',
  '        fn decl(&self);',
  '    }',
  '}',
  '',
].join('\n');

test('rustDefinitions spans each fn from its attributes to its closing brace, one line or several', () => {
  const defs = rustDefinitions(RUST, 'a.rs');
  assert.deepEqual(defs.map((def) => def.name), ['first_case', 'second_case', 'helper', 'decl']);
  const lines = RUST.split('\n');
  assert.deepEqual(defs[0], { name: 'first_case', start: 5, end: 10 });
  assert.equal(lines[defs[0].start - 1], '    /// Doc.');
  assert.equal(lines[defs[0].end - 1], '    }');
  assert.equal(lines[defs[1].end - 1], '    }');
  assert.equal(defs[2].start, defs[2].end);
  assert.equal(defs[3].start, defs[3].end);
});

test('rustDefinitions fails on a fn with no closing line at its column', () => {
  assert.throws(() => rustDefinitions('fn a() {\n    let x = 1;\n', 'b.rs'), /b\.rs:1: no closing line at column 0/);
});

test('rustDefinitions starts a multi-line attribute at its first line, and skips a macro-generated fn', () => {
  const text = '#[test]\n#[allow(\n    clippy::x,\n)]\nfn allowed() {\n    let _ = 1;\n}\n\nfn $name() {\n    1;\n}\n';
  assert.deepEqual(rustDefinitions(text, 'c.rs'), [{ name: 'allowed', start: 1, end: 7 }]);
});

test('rustDefinitions ends a declaration without a body at the semicolon that closes its signature', () => {
  // A trait method whose parameters break across lines has no closing brace; the next fn is a body.
  const text = [
    'trait Driver {',
    '  fn contract(',
    '    meta: &Meta,',
    '  ) -> Result<Option<String>>;',
    '  fn next(&self) {',
    '    1;',
    '  }',
    '}',
  ].join('\n');
  assert.deepEqual(rustDefinitions(text, 'd.rs'), [
    { name: 'contract', start: 2, end: 4 },
    { name: 'next', start: 5, end: 7 },
  ]);
});

const NODE = [
  "test('first title', async () => {",
  '  await x();',
  '});',
  '',
  "it('second \\'quoted\\' title', () => {});",
  '',
  'test(',
  "  'third on the next line',",
  '  async () => {',
  '  },',
  ');',
  '',
  'test(name, () => {});',
  '',
].join('\n');

test('nodeDefinitions reads the title on the call line or on the line after a call that breaks', () => {
  const defs = nodeDefinitions(NODE, 'a.test.js');
  assert.deepEqual(defs.map((def) => def.name), ['first title', "second 'quoted' title", 'third on the next line']);
  assert.deepEqual([defs[0].start, defs[0].end], [1, 3]);
  assert.deepEqual([defs[2].start, defs[2].end], [7, 11]);
});

test('nodeDefinitions skips a regular expression whose quotes would otherwise open a string', () => {
  const text = [
    "test('regex with quotes', () => {",
    '  const m = s.match(/data-l="([^"]*)"/g);',
    '  assert.ok(m);',
    '});',
    '',
  ].join('\n');
  assert.deepEqual(nodeDefinitions(text, 'c.test.js'), [{ name: 'regex with quotes', start: 1, end: 4 }]);
});

test('nodeDefinitions ends a call at its closing parenthesis, whatever column that line starts at', () => {
  const text = "test('indented close', () => {\n  x();\n  });\nit('paren ) in a title', () => {\n});\n";
  assert.deepEqual(nodeDefinitions(text, 'b.test.js'), [
    { name: 'indented close', start: 1, end: 3 },
    { name: 'paren ) in a title', start: 4, end: 5 },
  ]);
});

test('touchedTestKeys names a rust test a change lies in, not a same-named test of another package', () => {
  const files = new Map([
    ['crates/x/Cargo.toml', '[package]\nname = "charliebot-x"\n'],
    ['crates/x/src/a.rs', RUST],
    ['crates/y/Cargo.toml', '[package]\nname = "charliebot-y"\n'],
  ]);
  const readOrNull = (rel) => files.get(rel) ?? null;
  const testcases = [
    { binaryId: 'charliebot-x', name: 'tests::first_case' },
    { binaryId: 'charliebot-x', name: 'tests::second_case' },
    { binaryId: 'charliebot-x::unit', name: 'first_case' },
    { binaryId: 'charliebot-y', name: 'tests::first_case' },
  ];
  const changed = new Map([['crates/x/src/a.rs', new Set([lineOf(RUST, 'assert!(true)')])]]);
  const keys = touchedTestKeys(testcases, { runner: 'rust', changed, readOrNull, root: '/repo' });
  assert.deepEqual([...keys], ['charliebot-x tests::first_case', 'charliebot-x::unit first_case']);
});

test('touchedTestKeys counts an attribute line above a test as the test, and a line outside every test as none', () => {
  const files = new Map([
    ['crates/x/Cargo.toml', '[package]\nname = "charliebot-x"\n'],
    ['crates/x/src/a.rs', RUST],
  ]);
  const readOrNull = (rel) => files.get(rel) ?? null;
  const testcases = [{ binaryId: 'charliebot-x', name: 'tests::first_case' }];
  const attribute = new Map([['crates/x/src/a.rs', new Set([lineOf(RUST, '#[ignore')])]]);
  const outside = new Map([['crates/x/src/a.rs', new Set([lineOf(RUST, 'use super')])]]);
  assert.equal(touchedTestKeys(testcases, { runner: 'rust', changed: attribute, readOrNull, root: '/repo' }).size, 1);
  assert.equal(touchedTestKeys(testcases, { runner: 'rust', changed: outside, readOrNull, root: '/repo' }).size, 0);
});

test('touchedTestKeys names a node test by its file and title', () => {
  const root = '/repo';
  const readOrNull = (rel) => (rel === 'web/tests/a.test.js' ? NODE : null);
  const testcases = [
    { binaryId: path.join(root, 'web/tests/a.test.js'), name: 'first title' },
    { binaryId: path.join(root, 'web/tests/a.test.js'), name: 'third on the next line' },
    { binaryId: path.join(root, 'web/tests/b.test.js'), name: 'first title' },
  ];
  const changed = new Map([['web/tests/a.test.js', new Set([lineOf(NODE, 'await x()')])]]);
  const keys = touchedTestKeys(testcases, { runner: 'node', changed, readOrNull, root });
  assert.deepEqual([...keys], [`${path.join(root, 'web/tests/a.test.js')} first title`]);
});

test('touchedTestKeys fails on a reported file that the head does not hold', () => {
  const changed = new Map([['crates/x/src/gone.rs', new Set([1])]]);
  const readOrNull = (rel) => (rel === 'crates/x/Cargo.toml' ? '[package]\nname = "charliebot-x"\n' : null);
  const testcases = [{ binaryId: 'charliebot-x', name: 'tests::t' }];
  assert.throws(
    () => touchedTestKeys(testcases, { runner: 'rust', changed, readOrNull, root: '/repo' }),
    /changed file crates\/x\/src\/gone\.rs is missing from the head/
  );
});

test('touchedTestKeys reads only the files the report names: other packages and workspace files are not parsed', () => {
  const files = new Map([
    ['crates/y/Cargo.toml', '[package]\nname = "charliebot-y"\n'],
    ['crates/y/tests/broken.rs', 'fn broken() {\n'],
    ['rust/tests/root.rs', 'fn root() {\n'],
  ]);
  const readOrNull = (rel) => files.get(rel) ?? null;
  const changed = new Map([
    ['crates/y/tests/broken.rs', new Set([1])],
    ['rust/tests/root.rs', new Set([1])],
  ]);
  const testcases = [{ binaryId: 'charliebot-x', name: 'tests::t' }];
  assert.equal(touchedTestKeys(testcases, { runner: 'rust', changed, readOrNull, root: '/repo' }).size, 0);
});

test('touchedTestKeys fails on a node report that names no file under the repo root', () => {
  const testcases = [{ binaryId: '/elsewhere/web/tests/a.test.js', name: 'first title' }];
  assert.throws(
    () => touchedTestKeys(testcases, { runner: 'node', changed: new Map(), readOrNull: () => null, root: '/repo' }),
    /not under the repo root/
  );
});
