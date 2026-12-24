// Tests of the Rust production scan: its two modes, its file set (the `.rs` files that git tracks) and its git errors.
// The fixture tree holds one case of each test element that the scanner's header comment lists. A fixture line that
// starts with `@` is test code, and the marker is not part of the file. The default mode must print the unmarked lines,
// the test mode the marked ones, and the two share no line.

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import { fileURLToPath } from 'node:url';

const SCAN = path.join(path.dirname(fileURLToPath(import.meta.url)), 'rust-production-scan.mjs');
const ROOT = fs.mkdtempSync(path.join(os.tmpdir(), 'rust-production-scan-'));
const TREE = path.join(ROOT, 'tree');

after(() => {
  fs.rmSync(ROOT, { recursive: true, force: true });
});

// Runs git in `cwd` and fails the test when git fails.
function git(cwd, args) {
  const run = spawnSync('git', args, { cwd, encoding: 'utf8' });
  assert.equal(run.status, 0, `git ${args.join(' ')}: ${run.stderr}`);
}

// The fixture files in the order the scan walks them.
const FIXTURES = [
  {
    path: 'src/elsewhere/by_path.rs',
    marked: '@pub fn by_path() {}\n',
  },
  {
    path: 'src/fixtures.rs',
    marked: '@#![cfg(test)]\n@pub fn fixture() -> u8 {\n@  1\n@}\n',
  },
  {
    path: 'src/helpers/deeper.rs',
    marked: '@pub fn deep() {}\n',
  },
  {
    path: 'src/helpers.rs',
    marked: '@pub fn helper() -> u8 {\n@  1\n@}\n\n@mod deeper;\n',
  },
  {
    path: 'src/lib.rs',
    marked: `pub struct Counter {
@  #[cfg(test)]
@  builds: u8,
  kept: u8,
}
@#[cfg(test)]
@impl Counter {
@  fn total(&self) -> u8 {
@    self.kept
@  }
@}
pub enum Mode {
  Plain,
@  #[cfg(test)]
@  Traced,
}
pub fn choose(value: u8) -> u8 {
@  #[cfg(test)]
@  let _ = value;
  match value {
@    #[cfg(test)]
@    0 => 9,
    _ => value,
  }
}
@#[cfg(test)]
@mod tests {
@  #[test]
@  fn chooses() {
@    assert_eq!(choose(1), 1);
@  }
@}
@#[tokio::test(flavor = "multi_thread")]
@async fn outside_a_module() {}
mod fixtures;
mod real;
pub fn after() -> u8 {
  2
}
@#[cfg(test)]
@#[path = "elsewhere/by_path.rs"]
@mod by_path;
@#[cfg(test)]
@mod helpers;
`,
  },
  {
    path: 'src/real.rs',
    marked: 'pub fn real() -> u8 {\n  3\n}\n',
  },
  {
    path: 'tests/integration.rs',
    marked: '@pub fn it_works() {}\n',
  },
];

// The text of a marked fixture, with the test flag of each of its lines.
function unmark(marked) {
  const lines = marked.split('\n');
  if (lines.at(-1) === '') lines.pop();
  return lines.map((line) =>
    line.startsWith('@') ? { text: line.slice(1), test: true } : { text: line, test: false },
  );
}

// Writes the fixture tree under TREE, tracks it in a git repository, and returns the `path:line:text` rows that each
// mode must print.
function buildTree() {
  const expected = { production: [], test: [], all: [] };
  for (const { path: file, marked } of FIXTURES) {
    const lines = unmark(marked);
    fs.mkdirSync(path.dirname(path.join(TREE, file)), { recursive: true });
    fs.writeFileSync(path.join(TREE, file), `${lines.map((line) => line.text).join('\n')}\n`);
    lines.forEach((line, index) => {
      if (line.text.trim() === '') return;
      const row = `${file}:${index + 1}:${line.text}`;
      expected.all.push(row);
      (line.test ? expected.test : expected.production).push(row);
    });
  }
  git(TREE, ['init', '-q']);
  git(TREE, ['add', '--all']);
  return expected;
}

// Runs the scan on `paths` (default `.`) from `cwd` in the given mode, and returns its status, its stdout lines and its
// stderr. blankComments adds --blank-comments to the arguments.
function scanDirectory(mode, cwd = TREE, paths = ['.'], blankComments = false) {
  const args = [
    ...(mode === 'test' ? ['--test'] : []),
    ...(blankComments ? ['--blank-comments'] : []),
    ...paths,
  ];
  const run = spawnSync(process.execPath, [SCAN, ...args], { cwd, encoding: 'utf8' });
  return { status: run.status, stdout: run.stdout.split('\n').filter((line) => line !== ''), stderr: run.stderr };
}

test('the test mode prints exactly the lines the default mode leaves out, for each test-element kind', () => {
  const expected = buildTree();
  const production = scanDirectory('default');
  const testMode = scanDirectory('test');
  assert.equal(production.status, 0, production.stderr);
  assert.equal(testMode.status, 0, testMode.stderr);
  assert.deepEqual(production.stdout, expected.production);
  assert.deepEqual(testMode.stdout, expected.test);
  assert.deepEqual(
    production.stdout.filter((line) => testMode.stdout.includes(line)),
    [],
    'a line printed by both modes',
  );
  assert.deepEqual([...production.stdout, ...testMode.stdout].sort(), [...expected.all].sort());
  assert.match(production.stderr, /^rust-production-scan [0-9a-f]{12} production: /);
  assert.match(testMode.stderr, /^rust-production-scan [0-9a-f]{12} --test: /);
});

test('the test mode fails on a file it cannot parse, as the default mode does', () => {
  const broken = path.join(ROOT, 'broken');
  fs.mkdirSync(path.join(broken, 'src'), { recursive: true });
  fs.writeFileSync(path.join(broken, 'src/bad.rs'), 'pub fn f() {\n  1\n');
  git(broken, ['init', '-q']);
  git(broken, ['add', '--all']);
  for (const mode of ['default', 'test']) {
    const run = scanDirectory(mode, broken);
    assert.equal(run.status, 1, mode);
    assert.deepEqual(run.stdout, [], mode);
    assert.match(run.stderr, /src\/bad\.rs:1: /, mode);
  }
});

test('the scan reads only the .rs files that git tracks, in both modes', () => {
  const repo = path.join(ROOT, 'tracked');
  fs.mkdirSync(path.join(repo, 'src'), { recursive: true });
  fs.mkdirSync(path.join(repo, 'target'), { recursive: true });
  fs.writeFileSync(path.join(repo, '.gitignore'), 'target/\n');
  fs.writeFileSync(path.join(repo, 'src/lib.rs'), 'pub fn f() -> u8 {\n  1\n}\n\n#[cfg(test)]\nmod tests {\n}\n');
  fs.writeFileSync(path.join(repo, 'target/gen.rs'), 'pub fn g() {\n  for i in 0..3 {\n    let _ = i;\n  }\n}\n');
  git(repo, ['init', '-q']);
  git(repo, ['add', '--all']);
  fs.writeFileSync(path.join(repo, 'src/untracked.rs'), 'pub fn h() {}\n');

  const production = scanDirectory('default', repo);
  const testMode = scanDirectory('test', repo);
  assert.equal(production.status, 0, production.stderr);
  assert.equal(testMode.status, 0, testMode.stderr);
  assert.deepEqual(production.stdout, ['src/lib.rs:1:pub fn f() -> u8 {', 'src/lib.rs:2:  1', 'src/lib.rs:3:}']);
  assert.deepEqual(testMode.stdout, ['src/lib.rs:5:#[cfg(test)]', 'src/lib.rs:6:mod tests {', 'src/lib.rs:7:}']);
  assert.match(production.stderr, /: 1 files, 3 production lines,/);
  assert.match(testMode.stderr, /: 1 files, 3 test lines,/);

  // A file named on the command line is scanned when git tracks it, and stops the scan with its path when it does not.
  const tracked = scanDirectory('default', repo, ['src/lib.rs']);
  assert.equal(tracked.status, 0, tracked.stderr);
  assert.deepEqual(tracked.stdout, ['src/lib.rs:1:pub fn f() -> u8 {', 'src/lib.rs:2:  1', 'src/lib.rs:3:}']);
  const untracked = scanDirectory('default', repo, ['src/untracked.rs']);
  assert.equal(untracked.status, 2, untracked.stderr);
  assert.deepEqual(untracked.stdout, []);
  assert.match(untracked.stderr, /src\/untracked\.rs is not a git-tracked file/);
});

test('a path outside a git work tree stops the scan and names the path, in both modes', () => {
  const loose = path.join(ROOT, 'loose');
  fs.mkdirSync(path.join(loose, 'src'), { recursive: true });
  fs.writeFileSync(path.join(loose, 'src/lib.rs'), 'pub fn f() {}\n');
  for (const mode of ['default', 'test']) {
    const run = scanDirectory(mode, loose, ['src']);
    assert.equal(run.status, 2, mode);
    assert.deepEqual(run.stdout, [], mode);
    assert.match(run.stderr, /rust-production-scan: src is not inside a git work tree/, mode);
  }
});

test('the --blank-comments mode prints comment text as spaces and drops comment-only lines', () => {
  const repo = path.join(ROOT, 'comments');
  fs.mkdirSync(path.join(repo, 'src'), { recursive: true });
  fs.mkdirSync(path.join(repo, 'tests'), { recursive: true });
  const lines = [
    'pub fn f() -> u8 { // trailing line comment',
    '  1',
    '} /* trailing block comment */',
    '/* block head',
    '   * nested /* inner */ still comment',
    '   tail */',
    'const S: &str = "http://example.com//kept";',
    'const R: &str = r#"// raw kept"#;',
    'const M: &str = "multi',
    '// string continuation kept',
    'end";',
    '#[cfg(test)]',
    'mod tests {',
    '  // test comment',
    '  #[test]',
    '  fn t() {}',
    '}',
  ];
  fs.writeFileSync(path.join(repo, 'src/lib.rs'), `${lines.join('\n')}\n`);
  fs.writeFileSync(path.join(repo, 'tests/it.rs'), 'pub fn it() {}\n// a comment\n');
  git(repo, ['init', '-q']);
  git(repo, ['add', '--all']);

  // The text of `lines[index]` with its comment, which starts at index `at`, printed as spaces.
  const commentAsSpaces = (index, at) => {
    const line = lines[index];
    return `${line.slice(0, at)}${' '.repeat(line.length - at)}`;
  };
  const row = (file, n, text) => `${file}:${n}:${text}`;

  // Without the option every comment prints as written.
  const plainProduction = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11].map((n) => row('src/lib.rs', n, lines[n - 1]));
  const plainTest = [12, 13, 14, 15, 16, 17].map((n) => row('src/lib.rs', n, lines[n - 1])).concat([
    'tests/it.rs:1:pub fn it() {}',
    'tests/it.rs:2:// a comment',
  ]);
  // With it, comment characters print as spaces at their own columns, a line that holds nothing but a comment
  // prints no line, and the `//` inside strings — a multiline continuation's included — stays.
  const blankedProduction = [
    row('src/lib.rs', 1, commentAsSpaces(0, lines[0].indexOf('//'))),
    row('src/lib.rs', 2, lines[1]),
    row('src/lib.rs', 3, commentAsSpaces(2, lines[2].indexOf('/*'))),
    row('src/lib.rs', 7, lines[6]),
    row('src/lib.rs', 8, lines[7]),
    row('src/lib.rs', 9, lines[8]),
    row('src/lib.rs', 10, lines[9]),
    row('src/lib.rs', 11, lines[10]),
  ];
  const blankedTest = [12, 13, 15, 16, 17]
    .map((n) => row('src/lib.rs', n, lines[n - 1]))
    .concat(['tests/it.rs:1:pub fn it() {}']);

  const plain = scanDirectory('default', repo);
  const plainTestRun = scanDirectory('test', repo);
  const blankedRun = scanDirectory('default', repo, ['.'], true);
  const blankedTestRun = scanDirectory('test', repo, ['.'], true);
  for (const run of [plain, plainTestRun, blankedRun, blankedTestRun]) {
    assert.equal(run.status, 0, run.stderr);
  }
  assert.deepEqual(plain.stdout, plainProduction);
  assert.deepEqual(plainTestRun.stdout, plainTest);
  assert.deepEqual(blankedRun.stdout, blankedProduction);
  assert.deepEqual(blankedTestRun.stdout, blankedTest);

  // Columns stay: a blanked line keeps its length, and the string continuation prints as written.
  const head = blankedRun.stdout.find((line) => line.startsWith('src/lib.rs:1:'));
  assert.equal(head.length, row('src/lib.rs', 1, lines[0]).length);
  assert.ok(blankedRun.stdout.includes('src/lib.rs:10:// string continuation kept'));
  assert.match(blankedRun.stderr, /^rust-production-scan [0-9a-f]{12} production: /);
  assert.match(blankedTestRun.stderr, /^rust-production-scan [0-9a-f]{12} --test: /);
});
