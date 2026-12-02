// Tests of the Rust production scan's test mode, `--test`. The fixture tree holds one case of each test element that
// the scanner's header comment lists. A fixture line that starts with `@` is test code, and the marker is not part of
// the file. The default mode must print the unmarked lines, the test mode the marked ones, and the two share no line.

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

// Writes the fixture tree under TREE, and returns the `path:line:text` rows that each mode must print.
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
  return expected;
}

// Runs the scan on `.` from `cwd` in the given mode, and returns its status, its stdout lines and its stderr.
function scanDirectory(mode, cwd = TREE) {
  const args = mode === 'test' ? ['--test', '.'] : ['.'];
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
  for (const mode of ['default', 'test']) {
    const run = scanDirectory(mode, broken);
    assert.equal(run.status, 1, mode);
    assert.deepEqual(run.stdout, [], mode);
    assert.match(run.stderr, /src\/bad\.rs:1: /, mode);
  }
});
