// Names the tests that a pull request's diff touches. A test is touched when a line the diff adds or changes lies in
// its own definition: a rust test's `fn`, from its attributes and doc comments to its closing brace, or a node test's
// `test(` or `it(` call, from the call to the line where its parentheses close. A deleted line marks the line before
// it. check-unit-test-time.mjs judges a touched test by its parallel limit and every other test by its alone limit.
//
// Only the files that the parallel report names are read: a changed file that holds no test of the report is not
// parsed, so an integration suite that the gate never runs cannot fail it. A definition that cannot be closed fails
// the check and names its file and line.
import { spawnSync } from 'node:child_process';
import path from 'node:path';

// Reads the diff of the pull request: the base commit against the checked-out head, with no context lines.
export function diffSince(baseSha) {
  const run = spawnSync(
    'git',
    ['diff', '--unified=0', '--no-color', '--no-ext-diff', baseSha, 'HEAD', '--', '*.rs', '*.js', '*.mjs'],
    { encoding: 'utf8', maxBuffer: 256 * 1024 * 1024 }
  );
  if (run.error || run.status !== 0) {
    throw new Error(`git diff ${baseSha} HEAD failed: ${run.error ? run.error.message : run.stderr.trim()}`);
  }
  return run.stdout;
}

export function repoRoot() {
  const run = spawnSync('git', ['rev-parse', '--show-toplevel'], { encoding: 'utf8' });
  if (run.error || run.status !== 0) {
    throw new Error(`git rev-parse --show-toplevel failed: ${run.error ? run.error.message : run.stderr.trim()}`);
  }
  return run.stdout.trim();
}

// Maps each changed file (repo-relative) to the new-side line numbers its hunks add or change.
export function changedLines(diffText) {
  const files = new Map();
  let current = null;
  let inHeader = false;
  for (const line of diffText.split('\n')) {
    if (line.startsWith('diff --git ')) {
      inHeader = true;
      current = null;
    } else if (inHeader && line.startsWith('+++ ')) {
      current = line.startsWith('+++ b/') ? line.slice('+++ b/'.length) : null;
      if (current !== null) files.set(current, new Set());
    } else if (line.startsWith('@@ ')) {
      inHeader = false;
      const hunk = /^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@/.exec(line);
      if (hunk === null) throw new Error(`unreadable diff hunk: ${line}`);
      if (current === null) continue;
      const start = Number(hunk[1]);
      const count = hunk[2] === undefined ? 1 : Number(hunk[2]);
      const lines = files.get(current);
      if (count === 0) {
        lines.add(Math.max(start, 1));
      } else {
        for (let n = start; n < start + count; n += 1) lines.add(n);
      }
    }
  }
  return files;
}

// The name of the [package] table of a Cargo.toml, or null for a workspace manifest without one. A test's binary id
// starts with the package name.
export function packageName(cargoText) {
  let inPackage = false;
  for (const line of cargoText.split('\n')) {
    if (line.startsWith('[')) inPackage = line.trim() === '[package]';
    const match = inPackage ? /^name\s*=\s*"([^"]+)"/.exec(line) : null;
    if (match !== null) return match[1];
  }
  return null;
}

// The package that a repo-relative file belongs to: the nearest Cargo.toml above it that has a [package]. A file under
// no package (a workspace-level file) belongs to none, so it returns null. readOrNull returns a file's text, or null
// when the file is missing.
export function packageOf(rel, readOrNull) {
  let dir = path.posix.dirname(rel);
  for (;;) {
    const text = readOrNull(path.posix.join(dir, 'Cargo.toml'));
    const name = text === null ? null : packageName(text);
    if (name !== null) return name;
    if (dir === '.') return null;
    dir = path.posix.dirname(dir);
  }
}

const count = (text, char) => text.split(char).length - 1;

// Each rust `fn` in a file: its name, and its first and last line (1-based). The first line is the first line of the
// attributes and doc comments above the fn, so a change to an attribute counts as a change to the test. A macro's
// generated fn (`fn $name`) is not a name, so it is not found.
export function rustDefinitions(text, file) {
  return definitions(text.split('\n'), file, {
    head: (lines, index) => {
      const match = /^(\s*)(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([A-Za-z_]\w*)/.exec(lines[index]);
      return match === null ? null : { indent: match[1].length, name: match[2] };
    },
    startOf: (lines, index) => {
      // Attributes can span lines (`#[allow(` ... `)]`), so the block above the fn is every line up to a blank line or
      // to the close of the item above it.
      let start = index;
      while (start > 0 && lines[start - 1].trim() !== '' && !/[{};]\s*$/.test(lines[start - 1])) start -= 1;
      return start;
    },
    endOf: (lines, index, head, file) => {
      const line = lines[index];
      // A body whose braces balance on the head line ends there. A declaration without a body ends at the `;` that
      // closes its signature, which is a later line when the parameters break. Any other fn ends at its closing brace.
      if (line.includes('{')) {
        if (count(line, '{') === count(line, '}')) return index;
      } else {
        const semicolon = signatureEnd(lines, index);
        if (semicolon !== null) return semicolon;
      }
      return closingAtColumn(lines, index, head.indent, '\\}', file, head.name);
    },
  });
}

// The first line from `index` that ends in `;`, when no `{` opens a body before it; null when a body comes first.
function signatureEnd(lines, index) {
  for (let j = index; j < lines.length; j += 1) {
    if (lines[j].includes('{')) return null;
    if (lines[j].trimEnd().endsWith(';')) return j;
  }
  return null;
}

// Each node test in a file: its title, and its first and last line (1-based). The title is the call's first string
// argument, on the call's line or on the line after a call that breaks after its `(`. A call whose first argument is
// not a string literal is not a test here.
export function nodeDefinitions(text, file) {
  return definitions(text.split('\n'), file, {
    head: (lines, index) => {
      const call = /^(\s*)(?:test|it)(?:\.(?:only|skip|todo))?\((.*)$/.exec(lines[index]);
      if (call === null) return null;
      const argument = call[2].trim() === '' ? (lines[index + 1] ?? '') : call[2];
      const title = /^\s*(['"`])((?:\\.|(?!\1).)*)\1/.exec(argument);
      return title === null ? null : { indent: call[1].length, name: title[2].replace(/\\(.)/g, '$1') };
    },
    startOf: (_lines, index) => index,
    endOf: (lines, index, head, file) => closingParen(lines, index, file, head.name),
  });
}

// Finds each definition that `rules.head` matches, and its last line from `rules.endOf`.
function definitions(lines, file, rules) {
  const defs = [];
  lines.forEach((_line, index) => {
    const head = rules.head(lines, index);
    if (head === null) return;
    const end = rules.endOf(lines, index, head, file);
    defs.push({ name: head.name, start: rules.startOf(lines, index) + 1, end: end + 1 });
  });
  return defs;
}

// The first line after `index` that starts with `closer` at `indent` columns: the close of a block whose head is at
// that column.
function closingAtColumn(lines, index, indent, closer, file, name) {
  const pattern = new RegExp(`^ {${indent}}${closer}`);
  for (let j = index + 1; j < lines.length; j += 1) {
    if (pattern.test(lines[j])) return j;
  }
  throw new Error(`${file}:${index + 1}: no closing line at column ${indent} for ${name}`);
}

// A `/` starts a regular expression after one of these characters (or at the start), and divides after any other.
const REGEX_AFTER = new Set([
  '', '(', ',', '=', ':', '[', '!', '&', '|', '?', '{', '}', ';', '+', '-', '*', '%', '<', '>',
]);

// The line where the parentheses opened on `index` close. Strings, regular expressions and line comments do not count;
// a template literal may span lines. A regular expression that does not close on its line fails the check.
function closingParen(lines, index, file, name) {
  let depth = 0;
  let quote = null;
  let prev = '';
  for (let i = index; i < lines.length; i += 1) {
    const line = lines[i];
    for (let c = 0; c < line.length; c += 1) {
      const ch = line[c];
      if (quote !== null) {
        if (ch === '\\') c += 1;
        else if (ch === quote) {
          quote = null;
          prev = ch;
        }
      } else if (ch === ' ' || ch === '\t') {
        continue;
      } else if (ch === '/' && line[c + 1] === '/') {
        break;
      } else if (ch === '/' && REGEX_AFTER.has(prev)) {
        c = regexEnd(line, c, file, i + 1);
        prev = ')';
      } else if (ch === '"' || ch === "'" || ch === '`') {
        quote = ch;
      } else {
        prev = ch;
        if (ch === '(') {
          depth += 1;
        } else if (ch === ')') {
          depth -= 1;
          if (depth === 0) return i;
        }
      }
    }
    if (quote !== null && quote !== '`') quote = null;
  }
  throw new Error(`${file}:${index + 1}: the call of ${name} never closes its parentheses`);
}

// The index of the `/` that closes the regular expression opened at `start`: a `/` inside a `[...]`
// class does not close it.
function regexEnd(line, start, file, lineNumber) {
  let inClass = false;
  for (let k = start + 1; k < line.length; k += 1) {
    const ch = line[k];
    if (ch === '\\') k += 1;
    else if (inClass) inClass = ch !== ']';
    else if (ch === '[') inClass = true;
    else if (ch === '/') return k;
  }
  throw new Error(`${file}:${lineNumber}: a regular expression does not close on its line`);
}

function touches(lines, def) {
  for (let n = def.start; n <= def.end; n += 1) {
    if (lines.has(n)) return true;
  }
  return false;
}

// The keys `${binaryId} ${name}` of the testcases that the diff touches. A rust testcase's binary id starts with its
// package, and its name ends with the test's own name. A node testcase's binary id is its test file's absolute path.
// `changed` comes from changedLines, readOrNull returns a repo-relative file's text or null, and root is the repo root.
export function touchedTestKeys(testcases, { runner, changed, readOrNull, root }) {
  if (runner === 'node') {
    // The report names each test file by its absolute path, which must lie in the root for the diff's paths to match.
    for (const testcase of testcases) {
      if (!testcase.binaryId.startsWith(`${root}${path.sep}`)) {
        throw new Error(`the report names ${testcase.binaryId}, which is not under the repo root ${root}`);
      }
    }
  }
  const reported = new Set(
    testcases.map((testcase) => (runner === 'rust' ? testcase.binaryId.split('::')[0] : testcase.binaryId))
  );
  const owners = new Map();
  const note = (owner, name) => {
    if (!owners.has(owner)) owners.set(owner, new Set());
    owners.get(owner).add(name);
  };
  for (const [rel, lines] of changed) {
    if (runner === 'rust' && rel.endsWith('.rs')) {
      const pkg = packageOf(rel, readOrNull);
      if (pkg === null || !reported.has(pkg)) continue;
      for (const def of rustDefinitions(textOf(rel, readOrNull), rel)) {
        if (touches(lines, def)) note(pkg, def.name);
      }
    } else if (runner === 'node' && /\.m?js$/.test(rel)) {
      const owner = path.join(root, rel);
      if (!reported.has(owner)) continue;
      for (const def of nodeDefinitions(textOf(rel, readOrNull), rel)) {
        if (touches(lines, def)) note(owner, def.name);
      }
    }
  }
  const keys = new Set();
  for (const testcase of testcases) {
    const owner = runner === 'rust' ? testcase.binaryId.split('::')[0] : testcase.binaryId;
    const name = runner === 'rust' ? testcase.name.split('::').pop() : testcase.name;
    if (owners.has(owner) && owners.get(owner).has(name)) keys.add(`${testcase.binaryId} ${testcase.name}`);
  }
  return keys;
}

function textOf(rel, readOrNull) {
  const text = readOrNull(rel);
  if (text === null) throw new Error(`changed file ${rel} is missing from the head`);
  return text;
}
