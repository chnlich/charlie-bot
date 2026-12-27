#!/usr/bin/env node
// The choice of what build-rust.sh compiles, read from the sources: every package that has a program, an example or an
// ignored test, the libraries of those packages, and the binary and integration test targets that hold an ignored test.
//
//   build-targets.mjs args    print two lines of cargo arguments: the package selection, then the target selection
//   build-targets.mjs check   fail when the choice misses an ignored test that cargo lists over the whole workspace, or
//                             gives a dependency features that the whole workspace does not. rust-test runs it, where
//                             every test binary is already built.
import { spawnSync } from 'node:child_process';
import { readdirSync, readFileSync } from 'node:fs';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath, pathToFileURL } from 'node:url';

const WORKSPACE = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../rust');
const IGNORE_ATTRIBUTE = /^\s*#!?\[\s*(cfg_attr\(.*)?\bignore\b/m;
const LIBRARY_KINDS = new Set(['lib', 'rlib', 'proc-macro']);

function holdsIgnoredTest(file) {
  return IGNORE_ATTRIBUTE.test(readFileSync(file, 'utf8'));
}

function treeHoldsIgnoredTest(directory) {
  return readdirSync(directory, { recursive: true })
    .some((name) => name.endsWith('.rs') && holdsIgnoredTest(path.join(directory, name)));
}

// A target in a main.rs owns the files beside it. A program's main.rs beside a library shares them with the library,
// so only the file itself counts for the program.
function targetHoldsIgnoredTest(target, hasLibrary) {
  const source = target.src_path;
  const ownsDirectory = path.basename(source) === 'main.rs' && !(target.kind[0] === 'bin' && hasLibrary);
  return ownsDirectory ? treeHoldsIgnoredTest(path.dirname(source)) : holdsIgnoredTest(source);
}

export function chooseTargets(metadata) {
  const excluded = [];
  const bins = new Set();
  const tests = new Set();
  for (const { name, targets } of metadata.packages) {
    const library = targets.find((target) => LIBRARY_KINDS.has(target.kind[0]));
    let needed = targets.some((t) => t.kind[0] === 'bin' || t.kind[0] === 'example');
    // A library's unit tests live anywhere below its root.
    if (library && treeHoldsIgnoredTest(path.dirname(library.src_path))) needed = true;
    for (const target of targets) {
      const chosen = { bin: bins, test: tests }[target.kind[0]];
      if (!chosen || !targetHoldsIgnoredTest(target, library !== undefined)) continue;
      chosen.add(target.name);
      needed = true;
    }
    if (!needed) excluded.push(name);
  }
  return { excluded, bins: [...bins].sort(), tests: [...tests].sort() };
}

export function packageArgs(choice) {
  return ['--workspace', ...choice.excluded.flatMap((name) => ['--exclude', name])];
}

export function targetArgs(choice) {
  return [
    '--lib',
    ...choice.bins.flatMap((name) => ['--bin', name]),
    ...choice.tests.flatMap((name) => ['--test', name]),
  ];
}

// One line for each listed ignored test whose binary the choice leaves unbuilt: binary id, test name and the root
// source file of its target. `list` is the JSON of `cargo nextest list --run-ignored only` over the whole workspace.
export function uncoveredTests(choice, metadata, list) {
  const misses = [];
  for (const suite of Object.values(list['rust-suites'])) {
    const names = Object.entries(suite.testcases)
      .filter(([, testcase]) => testcase['filter-match'].status === 'matches')
      .map(([name]) => name);
    const { kind } = suite;
    const covered = !choice.excluded.includes(suite['package-name']) && (LIBRARY_KINDS.has(kind) ||
      (kind === 'bin' && choice.bins.includes(suite['binary-name'])) ||
      (kind === 'test' && choice.tests.includes(suite['binary-name'])));
    if (covered || names.length === 0) continue;
    const target = metadata.packages.find((p) => p.name === suite['package-name']).targets
      .find((t) => (LIBRARY_KINDS.has(kind) ? LIBRARY_KINDS.has(t.kind[0]) : t.kind[0] === kind) &&
        (LIBRARY_KINDS.has(kind) || t.name === suite['binary-name']));
    const file = path.relative(path.dirname(WORKSPACE), target.src_path);
    for (const name of names) misses.push(`${suite['binary-id']} ${name} (${file})`);
  }
  return misses;
}

function cargo(args) {
  const result = spawnSync('cargo', args, {
    cwd: WORKSPACE,
    encoding: 'utf8',
    maxBuffer: 256 * 1024 * 1024,
    stdio: ['ignore', 'pipe', 'inherit'],
  });
  if (result.error !== undefined) throw new Error(`cargo could not start: ${result.error.message}`);
  if (result.status !== 0) throw new Error(`cargo ${args.join(' ')} exited ${result.status}`);
  return result.stdout;
}

// Each dependency of the selection with its features, one line each.
function features(selection) {
  const tree = cargo(['tree', '--locked', ...selection, '--edges', 'normal,build,dev', '--prefix', 'none',
    '--format', '{p} features: {f}']);
  return new Set(tree.split('\n').map((line) => line.replace(/ \(\*\)$/, '')).filter((line) => line !== ''));
}

function main(command) {
  if (command !== 'args' && command !== 'check') throw new Error('usage: build-targets.mjs args | check');
  const metadata = JSON.parse(cargo(['metadata', '--locked', '--no-deps', '--format-version', '1']));
  const choice = chooseTargets(metadata);
  if (command === 'args') {
    console.log(packageArgs(choice).join(' '));
    console.log(targetArgs(choice).join(' '));
    return;
  }
  const list = JSON.parse(cargo(['nextest', 'list', '--locked', '--workspace', '--profile', 'ci', '--run-ignored',
    'only', '--message-format', 'json']));
  const misses = uncoveredTests(choice, metadata, list);
  if (misses.length > 0) {
    console.error('The integration build would not compile these ignored tests, so no shard would run them.');
    console.error('Write #[ignore = "integration"] in the source of the test\'s own target:');
    for (const miss of misses) console.error(`  ${miss}`);
    process.exitCode = 1;
  }
  const whole = features(['--workspace']);
  const changed = [...features(packageArgs(choice))].filter((line) => !whole.has(line));
  if (changed.length > 0) {
    console.error('The integration build would compile these with other features than the whole workspace does.');
    for (const line of changed) console.error(`  ${line}`);
    process.exitCode = 1;
  }
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) main(process.argv[2]);
