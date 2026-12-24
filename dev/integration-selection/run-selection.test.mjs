import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import { fileURLToPath } from 'node:url';

const SELECTION_DIR = path.dirname(fileURLToPath(import.meta.url));
const roots = [];
after(() => {
  for (const root of roots) rmSync(root, { recursive: true, force: true });
});

// The fixture's mapping: a docs path with no tests, a source file with one Rust filter, and the web tree whose
// integration test files a whole-suite run names.
const MAPPING = [
  '[[entry]]',
  'paths = ["docs/**"]',
  'none = true',
  '',
  '[[entry]]',
  'paths = ["src/widget.ts"]',
  'rust = "binary_id(charliebot-fixture::widget)"',
  '',
  '[[entry]]',
  'paths = ["web/**"]',
  'node = ["web/tests/*.integration.test.mjs"]',
  '',
].join('\n');

function git(repo, args) {
  const result = spawnSync('git', args, { cwd: repo, encoding: 'utf8' });
  assert.equal(result.status, 0, `git ${args.join(' ')} failed:\n${result.stderr}`);
  return result.stdout.trim();
}

function write(repo, file, content) {
  const target = path.join(repo, file);
  mkdirSync(path.dirname(target), { recursive: true });
  writeFileSync(target, content);
}

function commitAll(repo, message) {
  git(repo, ['add', '-A']);
  git(repo, ['commit', '-m', message]);
  return git(repo, ['rev-parse', 'HEAD']);
}

// A checkout whose origin holds a main two commits deep: a dispatched branch at the first commit, a head that main
// holds, and a feature branch one commit past main's tip, a head that main does not hold.
function fixture() {
  const root = mkdtempSync(path.join(tmpdir(), 'run-selection-'));
  roots.push(root);
  git(root, ['init', '--bare', 'origin.git']);
  const repo = path.join(root, 'checkout');
  mkdirSync(repo);
  git(repo, ['init', '-b', 'main']);
  git(repo, ['config', 'user.name', 'Integration Test']);
  git(repo, ['config', 'user.email', 'integration-test@example.com']);
  git(repo, ['config', 'commit.gpgsign', 'false']);
  git(repo, ['remote', 'add', 'origin', path.join(root, 'origin.git')]);

  mkdirSync(path.join(repo, 'dev/integration-selection'), { recursive: true });
  for (const name of ['run-selection.mjs', 'select.mjs']) {
    copyFileSync(path.join(SELECTION_DIR, name), path.join(repo, 'dev/integration-selection', name));
  }
  write(repo, 'dev/integration-paths.toml', MAPPING);
  write(repo, 'web/tests/alpha.integration.test.mjs', '// fixture\n');
  write(repo, 'web/tests/beta.integration.test.mjs', '// fixture\n');
  write(repo, 'web/tests/unit.test.mjs', '// fixture\n');
  write(repo, 'src/widget.ts', 'export const widget = 1;\n');
  write(repo, 'docs/guide.md', '# guide\n');
  const onMain = commitAll(repo, 'fixture base');
  git(repo, ['push', '-u', 'origin', 'main']);
  git(repo, ['fetch', 'origin']);

  write(repo, 'docs/guide.md', '# guide\n\nmore\n');
  commitAll(repo, 'fixture main tip');
  git(repo, ['push', 'origin', 'main']);
  git(repo, ['fetch', 'origin']);

  git(repo, ['branch', 'dispatched', onMain]);
  git(repo, ['switch', '-c', 'feature']);
  write(repo, 'src/widget.ts', 'export const widget = 2;\n');
  const featureHead = commitAll(repo, 'feature change');

  // The selector resolves its dependencies from dev/integration-selection/node_modules; the fixture links the real
  // install so the copies above resolve the same packages.
  const modules = path.join(SELECTION_DIR, 'node_modules');
  assert.ok(existsSync(modules), 'dev/integration-selection/node_modules is missing: run npm ci --prefix dev/integration-selection');
  symlinkSync(modules, path.join(repo, 'dev/integration-selection/node_modules'), 'dir');

  return { repo, onMain, featureHead };
}

function runSelection(repo, event, ref, sha) {
  const out = mkdtempSync(path.join(tmpdir(), 'run-selection-out-'));
  roots.push(out);
  const result = spawnSync('node', [path.join(repo, 'dev/integration-selection/run-selection.mjs')], {
    cwd: repo,
    encoding: 'utf8',
    env: {
      ...process.env,
      GITHUB_EVENT_NAME: event,
      GITHUB_REF: ref,
      GITHUB_SHA: sha,
      GITHUB_STEP_SUMMARY: path.join(out, 'summary.md'),
      GITHUB_OUTPUT: path.join(out, 'output.txt'),
    },
  });
  assert.equal(result.status, 0, `run-selection.mjs failed:\n${result.stdout}\n${result.stderr}`);
  return {
    stdout: result.stdout,
    summary: readFileSync(path.join(out, 'summary.md'), 'utf8'),
    output: readFileSync(path.join(out, 'output.txt'), 'utf8'),
  };
}

test('a dispatched head that origin/main holds selects every integration test', () => {
  const { repo, onMain } = fixture();
  const run = runSelection(repo, 'workflow_dispatch', 'refs/heads/dispatched', onMain);

  assert.match(run.output, /^rust_filter=all\(\)$/m);
  assert.match(
    run.output,
    /^node_files=web\/tests\/alpha\.integration\.test\.mjs web\/tests\/beta\.integration\.test\.mjs$/m,
  );
  assert.match(run.summary, /all Rust integration tests \(workflow_dispatch on a commit of main\)/);
});

test('a dispatched head that origin/main does not hold selects by its diff', () => {
  const { repo, featureHead } = fixture();
  const run = runSelection(repo, 'workflow_dispatch', 'refs/heads/feature', featureHead);

  assert.match(run.output, /^rust_filter=binary_id\(charliebot-fixture::widget\)$/m);
  assert.match(run.output, /^node_files=$/m);
  assert.doesNotMatch(run.summary, /all Rust integration tests \(/);
});
