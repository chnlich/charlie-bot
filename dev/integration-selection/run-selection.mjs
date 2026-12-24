import { spawnSync } from 'node:child_process';
import { appendFileSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import process from 'node:process';
import TOML from '@iarna/toml';
import {
  parseIntegrationPaths,
  renderSelectionSummary,
  selectAllIntegrationTests,
  selectIntegrationTests,
} from './select.mjs';

const repositoryRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');

main();

function main() {
  const eventName = requiredEnvironment('GITHUB_EVENT_NAME');
  const reference = requiredEnvironment('GITHUB_REF');
  const mappingPath = path.join(repositoryRoot, 'dev/integration-paths.toml');
  const mapping = parseIntegrationPaths(readFileSync(mappingPath, 'utf8'));
  mapping.trackedFiles = trackedFiles();
  let selection;

  if ((eventName === 'push' || eventName === 'workflow_dispatch') && reference === 'refs/heads/main') {
    selection = selectAllIntegrationTests(
      eventName === 'push' ? 'push to main' : 'workflow_dispatch on main',
      mapping.trackedFiles,
    );
  } else if (eventName === 'workflow_dispatch') {
    const head = requiredEnvironment('GITHUB_SHA');
    fetchMain();
    // A head that main already holds has an empty diff against it, so the run selects every test, as on main does.
    if (headIsOnMain(head)) {
      selection = selectAllIntegrationTests('workflow_dispatch on a commit of main', mapping.trackedFiles);
    } else {
      const changedFiles = changedFilesFromMain(head);
      mapping.cratePackages = workspaceCratePackages(mapping.trackedFiles);
      selection = selectIntegrationTests(changedFiles, mapping);
    }
  } else {
    throw new Error(`unsupported Integration event ${eventName} on ${reference}`);
  }

  const summary = renderSelectionSummary(selection);
  process.stdout.write(summary);
  appendFileSync(requiredEnvironment('GITHUB_STEP_SUMMARY'), summary);
  appendFileSync(
    requiredEnvironment('GITHUB_OUTPUT'),
    `rust_filter=${selection.rustFilter ?? ''}\nnode_files=${nodeFileOutput(selection.nodeFiles)}\n`,
  );
}

function fetchMain() {
  runCommand('git', ['fetch', '--no-tags', 'origin', 'main'], repositoryRoot);
}

// `git merge-base --is-ancestor` exits 1 when the head is not on main; only a git failure is an error.
function headIsOnMain(head) {
  const result = spawnSync('git', ['merge-base', '--is-ancestor', head, 'origin/main'], {
    cwd: repositoryRoot,
    encoding: 'utf8',
  });
  if (result.error !== undefined) {
    throw new Error(`git merge-base --is-ancestor ${head} origin/main could not start: ${result.error.message}`);
  }
  if (result.status !== 0 && result.status !== 1) {
    throw new Error(`git merge-base --is-ancestor ${head} origin/main exited ${result.status}: ${result.stderr.trim()}`);
  }
  return result.status === 0;
}

function changedFilesFromMain(head) {
  const base = runCommand('git', ['merge-base', 'origin/main', head], repositoryRoot).trim();
  const paths = runCommand(
    'git',
    ['diff', '--name-only', '-z', '--no-renames', `${base}..${head}`],
    repositoryRoot,
  );
  return paths.split('\0').filter((file) => file !== '').sort();
}

function trackedFiles() {
  return runCommand('git', ['ls-files', '-z'], repositoryRoot).split('\0').filter((file) => file !== '');
}

// The workspace crates, read from the manifests the checkout tracks under rust/crates. Each crate's package
// name is literal in its manifest, so no cargo run is needed: a node-only job has no Rust toolchain.
function workspaceCratePackages(files) {
  return files
    .filter((file) => /^rust\/crates\/.+\/Cargo\.toml$/.test(file))
    .map((file) => {
      const manifest = TOML.parse(readFileSync(path.join(repositoryRoot, file), 'utf8'));
      if (typeof manifest.package?.name !== 'string') throw new Error(`${file} has no literal [package] name`);
      return { path: path.dirname(file), name: manifest.package.name };
    });
}

// The job reads this list as whitespace-separated words, so a file name with whitespace would split in two.
function nodeFileOutput(files) {
  for (const file of files) {
    if (/\s/.test(file)) throw new Error(`node integration file name contains whitespace: ${JSON.stringify(file)}`);
  }
  return files.join(' ');
}

function runCommand(command, args, cwd) {
  const result = spawnSync(command, args, { cwd, encoding: 'utf8' });
  if (result.error !== undefined) {
    throw new Error(`${command} ${args.join(' ')} could not start: ${result.error.message}`);
  }
  if (result.status !== 0) {
    throw new Error(`${command} ${args.join(' ')} exited ${result.status}: ${result.stderr.trim()}`);
  }
  return result.stdout;
}

function requiredEnvironment(name) {
  const value = process.env[name];
  if (value === undefined || value === '') throw new Error(`${name} is required`);
  return value;
}
