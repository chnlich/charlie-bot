import assert from 'node:assert/strict';
import { mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { chooseTargets, uncoveredTests } from './build-targets.mjs';
import { mergeJunitReports } from './merge-junit.mjs';
import { runFilterset } from './run-filter.mjs';
import {
  parseIntegrationPaths,
  renderSelectionSummary,
  selectIntegrationTests,
} from './select.mjs';

const SELECTION_DIR = path.dirname(fileURLToPath(import.meta.url));
const COMMITTED_MAPPING = path.resolve(SELECTION_DIR, '../integration-paths.toml');
const IMPROVE_DIR = path.resolve(SELECTION_DIR, '../improve');
const WORKFLOWS_DIR = path.resolve(SELECTION_DIR, '../../.github/workflows');
const SCRIPT_TESTS_DIR = path.resolve(SELECTION_DIR, '../../rust/crates/app/script-tests/tests');

function mapping(source, cratePackages = [], trackedFiles = []) {
  return { ...parseIntegrationPaths(source), cratePackages, trackedFiles };
}

test('workspace files select all before crate and mapped-file rules', () => {
  const parsed = mapping('[[entry]]\npaths = ["rust/**"]\nnone = true\n', [
    { path: 'rust/crates/features/artifacts', name: 'charliebot-artifacts' },
  ]);
  const selection = selectIntegrationTests(['rust/Cargo.toml', 'rust/crates/features/artifacts/src/lib.rs'], parsed);

  assert.equal(selection.rustFilter, 'all()');
  assert.deepEqual(selection.allFiles, [{ file: 'rust/Cargo.toml', reason: 'workspace-level file' }]);
  assert.equal(selection.decisions[1].kind, 'crate');
});

test('crate files select reverse dependencies of the Cargo package', () => {
  const parsed = mapping('[[entry]]\npaths = ["rust/crates/features/**"]\nnone = true\n', [
    { path: 'rust/crates/features/artifacts', name: 'charliebot-artifacts' },
  ]);
  const selection = selectIntegrationTests(['rust/crates/features/artifacts/src/artifact_check.rs'], parsed);

  assert.equal(selection.rustFilter, 'rdeps(=charliebot-artifacts)');
  assert.equal(selection.decisions[0].kind, 'crate');
});

test('a crate file also selects the mapping entries that match it', () => {
  const parsed = mapping(
    '[[entry]]\npaths = ["rust/crates/**/*.rs"]\nrust = "binary_id(charliebot-structure::structure)"\n',
    [{ path: 'rust/crates/features/artifacts', name: 'charliebot-artifacts' }],
  );
  const selection = selectIntegrationTests(['rust/crates/features/artifacts/src/artifact_check.rs'], parsed);

  assert.equal(
    selection.rustFilter,
    'rdeps(=charliebot-artifacts) + binary_id(charliebot-structure::structure)',
  );
  assert.equal(selection.decisions[0].kind, 'crate');
});

test('a mapped file selects its Rust filter and the tracked node integration files its glob matches', () => {
  const parsed = mapping(
    [
      '[[entry]]',
      'paths = ["scripts/switch-server.sh"]',
      'rust = "binary_id(charliebot-script-tests::switch_server)"',
      'node = ["web/tests/*.integration.test.mjs"]',
      '',
    ].join('\n'),
    [],
    ['web/tests/a.integration.test.mjs', 'web/tests/a.test.mjs', 'web/tests/b.integration.test.js'],
  );
  const selection = selectIntegrationTests(['scripts/switch-server.sh'], parsed);

  assert.equal(selection.rustFilter, 'binary_id(charliebot-script-tests::switch_server)');
  assert.deepEqual(selection.nodeFiles, ['web/tests/a.integration.test.mjs']);
  assert.equal(selection.decisions[0].kind, 'mapped');
});

test('an unmapped file selects all and every node integration file, and appears in the summary', () => {
  const selection = selectIntegrationTests(
    ['LICENSE', 'NOTICE'],
    mapping('[[entry]]\npaths = ["docs/**"]\nnone = true\n', [], ['web/tests/a.integration.test.js', 'web/tests/a.test.js']),
  );
  const summary = renderSelectionSummary(selection);

  assert.equal(selection.rustFilter, 'all()');
  assert.deepEqual(selection.allFiles.map(({ file }) => file), ['LICENSE', 'NOTICE']);
  assert.deepEqual(selection.nodeFiles, ['web/tests/a.integration.test.js']);
  assert.match(summary, /`LICENSE` \(no mapping entry matched\)/);
  assert.match(summary, /`NOTICE` \(no mapping entry matched\)/);
  assert.match(summary, /Node selection \(1\): `web\/tests\/a\.integration\.test\.js`/);
});

test('none entries produce an empty selection and say that no integration tests are touched', () => {
  const selection = selectIntegrationTests(
    ['docs/README.md'],
    mapping('[[entry]]\npaths = ["docs/**"]\nnone = true\n', [], ['web/tests/a.integration.test.js']),
  );
  const summary = renderSelectionSummary(selection);

  assert.equal(selection.rustFilter, null);
  assert.equal(selection.all, false);
  assert.deepEqual(selection.nodeFiles, []);
  assert.match(summary, /`docs\/README.md`/);
  assert.match(summary, /This change touches no integration tests\./);
});

test('unknown mapping fields fail with their entry number', () => {
  assert.throws(
    () => mapping('[[entry]]\npaths = ["docs/**"]\nnone = true\nowner = "nobody"\n'),
    /entry 1 .*unknown field "owner"/,
  );
});

test('invalid nextest filters fail with their mapping entry', () => {
  assert.throws(
    () => mapping('[[entry]]\npaths = ["scripts/**"]\nrust = "rdeps("\n'),
    /entry 1 .*invalid rust filter/,
  );
});

// The committed mapping must select the node integration test that reads each changed file. The cases read
// dev/integration-paths.toml itself, so a mapping entry a new reader needs cannot go missing silently.

test('the committed mapping selects the structure test when the package registry changes', () => {
  const parsed = mapping(
    readFileSync(COMMITTED_MAPPING, 'utf8'),
    [{ path: 'rust/crates/app/wiring', name: 'charliebot-wiring' }],
    ['web/tests/frontend_structure.integration.test.js'],
  );
  const selection = selectIntegrationTests(['rust/crates/app/wiring/src/lib.rs'], parsed);

  assert.equal(selection.all, false);
  assert.deepEqual(selection.nodeFiles, ['web/tests/frontend_structure.integration.test.js']);
});

test('the committed mapping selects shell-harness integration tests when the crate changes', () => {
  const parsed = mapping(readFileSync(COMMITTED_MAPPING, 'utf8'));
  const selection = selectIntegrationTests(['rust/crates/infra/shell-harness/src/temp_root.rs'], parsed);

  assert.equal(selection.all, false);
  assert.ok(selection.rustFilter.includes('package(charliebot-shell-harness)'), selection.rustFilter);
});

test('the committed mapping selects the client-readback test when the readback script changes', () => {
  const parsed = mapping(
    readFileSync(COMMITTED_MAPPING, 'utf8'),
    [],
    ['web/tests/client_readback.integration.test.mjs'],
  );
  const selection = selectIntegrationTests(['dev/client-readback/readback.mjs'], parsed);

  assert.equal(selection.all, false);
  assert.deepEqual(selection.nodeFiles, ['web/tests/client_readback.integration.test.mjs']);
});

test('the committed mapping selects the plan-panel test when the plan template changes', () => {
  const parsed = mapping(
    readFileSync(COMMITTED_MAPPING, 'utf8'),
    [],
    ['web/tests/plan_panel.integration.test.js'],
  );
  const selection = selectIntegrationTests(['prompts/plan_template.html'], parsed);

  assert.equal(selection.all, false);
  assert.deepEqual(selection.nodeFiles, ['web/tests/plan_panel.integration.test.js']);
});

test('the committed mapping selects the switch-helper test when backends or switch-helper change', () => {
  const parsed = mapping(
    readFileSync(COMMITTED_MAPPING, 'utf8'),
    [
      { path: 'rust/crates/backends/all', name: 'charliebot-backends' },
      { path: 'rust/crates/app/cli', name: 'charliebot-cli' },
    ],
    [],
  );
  const backendSelection = selectIntegrationTests(
    ['rust/crates/backends/all/src/drivers/anthropic_compatible/options.rs'],
    parsed,
  );
  assert.equal(backendSelection.all, false);
  assert.ok(backendSelection.rustFilter.includes('package(charliebot-cli) & test(/switch_helper/)'));

  const helperSelection = selectIntegrationTests(
    ['rust/crates/app/cli/src/commands/switch_helper/scan.rs'],
    parsed,
  );
  assert.equal(helperSelection.all, false);
  assert.ok(helperSelection.rustFilter.includes('package(charliebot-cli) & test(/switch_helper/)'));

  const sharedSelection = selectIntegrationTests(
    ['rust/crates/app/cli/src/commands/helper_shared.rs'],
    parsed,
  );
  assert.equal(sharedSelection.all, false);
  assert.ok(sharedSelection.rustFilter.includes('test(/switch_helper/)'));
  assert.ok(sharedSelection.rustFilter.includes('test(/release_helper/)'));
});

test('the committed mapping selects the foreground-call test when the guard changes', () => {
  const parsed = mapping(
    readFileSync(COMMITTED_MAPPING, 'utf8'),
    [
      { path: 'rust/crates/runtime/agents', name: 'charliebot-agents' },
      { path: 'rust/crates/app/cli', name: 'charliebot-cli' },
    ],
    [],
  );
  const selection = selectIntegrationTests(['rust/crates/runtime/agents/src/foreground/call.rs'], parsed);

  assert.equal(selection.all, false);
  assert.ok(selection.rustFilter.includes('binary_id(charliebot-cli::foreground_call)'), selection.rustFilter);
});

test('the committed mapping entries name the web-reply binary for its sources but not for page_read.rs', () => {
  const parsed = mapping(readFileSync(COMMITTED_MAPPING, 'utf8'));
  const sourceSelection = selectIntegrationTests(['rust/crates/features/web_reply/src/reply.rs'], parsed);

  assert.equal(sourceSelection.all, false);
  assert.ok(sourceSelection.rustFilter.includes('binary_id(charliebot-web-reply)'), sourceSelection.rustFilter);
  assert.ok(
    sourceSelection.rustFilter.includes('binary_id(charliebot-server::page_cold_read_rounds)'),
    sourceSelection.rustFilter,
  );

  const taskSelection = selectIntegrationTests(['rust/crates/runtime/tasks/src/page_read.rs'], parsed);
  assert.equal(taskSelection.all, false);
  assert.ok(!taskSelection.rustFilter.includes('charliebot-web-reply'), taskSelection.rustFilter);
});

test('the Rust run keeps the selected tests and drops only the subprocess entries', () => {
  assert.equal(
    runFilterset('binary_id(charliebot-cli::foreground_call)'),
    '(binary_id(charliebot-cli::foreground_call)) and not test(/_subprocess_entry$/)',
  );
});

// A script test reads scripts and workflows that no Cargo dependency names, so only an entry selects it for them.
test('every script-test binary is named by a mapping entry', () => {
  const { entries } = mapping(readFileSync(COMMITTED_MAPPING, 'utf8'));
  const binaries = readdirSync(SCRIPT_TESTS_DIR, { withFileTypes: true })
    .filter((item) => item.isDirectory() && item.name !== 'common')
    .map((item) => item.name);
  const unnamed = binaries.filter(
    (name) => !entries.some((entry) => entry.rust?.includes(`binary_id(charliebot-script-tests::${name})`)),
  );
  assert.deepEqual(unnamed, [], `no entry of dev/integration-paths.toml names: ${unnamed.join(', ')}`);
});

test('a workflow that only its tests read selects those tests, and an unmapped workflow selects all', () => {
  const parsed = mapping(readFileSync(COMMITTED_MAPPING, 'utf8'));
  const selection = selectIntegrationTests(['.github/workflows/screenshots-status.yml'], parsed);

  assert.equal(selection.all, false);
  assert.equal(
    selection.rustFilter,
    'binary_id(charliebot-script-tests::screenshots_status) + binary_id(charliebot-script-tests::workflow_concurrency)',
  );
  const unmapped = mapping('[[entry]]\npaths = ["docs/**"]\nnone = true\n');
  assert.equal(selectIntegrationTests(['.github/workflows/new.yml'], unmapped).all, true);
});

// Every dev/improve Node test must be named by a CI job: ci.yml's Test step, the node-integration split jobs' steps,
// or the mapping. A kit test that no job names would never run, and the file would pass unseen.
test('every dev/improve Node test is named by a CI job', () => {
  const sources = [
    readFileSync(path.resolve(WORKFLOWS_DIR, 'ci.yml'), 'utf8'),
    readFileSync(COMMITTED_MAPPING, 'utf8'),
  ];
  for (const name of readdirSync(IMPROVE_DIR).filter((file) => file.endsWith('.test.mjs'))) {
    const escaped = name.replaceAll('.', '\\.');
    const named = new RegExp(`(^|[\\s"])(\\.\\./)?dev/improve/${escaped}(?=[\\s",\\]]|$)`, 'm');
    assert.ok(sources.some((text) => named.test(text)), `dev/improve/${name} is named by no CI job`);
  }
});

// A shard report in nextest's shape: one testsuite holding one testcase per name.
function shardReport(names, { time = '2.000', tests = names.length, failures = 0 } = {}) {
  const cases = names.map((name) => `    <testcase name="${name}" classname="charliebot-agents" time="0.013"/>`);
  const counts = `tests="${tests}" skipped="0" failures="${failures}" errors="0"`;
  return [
    '<?xml version="1.0" encoding="UTF-8"?>',
    `<testsuites name="nextest-run" ${counts} uuid="u" timestamp="t" time="${time}">`,
    `    <testsuite name="charliebot-agents" tests="${tests}" skipped="0" errors="0" failures="${failures}">`,
    ...cases,
    '    </testsuite>',
    '</testsuites>',
    '',
  ].join('\n');
}

function rootAttributes(xml) {
  const root = /<testsuites\b([^>]*)>/.exec(xml)[1];
  const pairs = [...root.matchAll(/([\w:.-]+)="([^"]*)"/g)];
  return Object.fromEntries(pairs.map((match) => [match[1], match[2]]));
}

// The Rust integration shards each report a disjoint part of the selection. The merged report is the land path's input.
test('the merged shard reports sum their counts under one root and keep every testcase', () => {
  const merged = mergeJunitReports([
    { source: 'shard-1', xml: shardReport(['a::one', 'a::two'], { time: '3.500' }) },
    { source: 'shard-2', xml: shardReport(['b::three'], { time: '1.250', failures: 1 }) },
  ]);
  const root = rootAttributes(merged);
  assert.equal(root.name, 'nextest-run');
  assert.equal(root.tests, '3');
  assert.equal(root.failures, '1');
  assert.equal(root.errors, '0');
  assert.equal(root.skipped, '0');
  assert.equal(root.time, '3.5', 'the run lasted as long as its longest shard');
  assert.equal(merged.match(/<testcase\b/g).length, 3);
  assert.equal(merged.match(/<testsuite\b/g).length, 2);
});

test('a report whose testcases differ from its root count fails the merge', () => {
  const xml = shardReport(['a::one'], { tests: 2 });
  assert.throws(
    () => mergeJunitReports([{ source: 'shard-1', xml }]),
    /shard-1: 1 testcases, but the root reports tests="2"/,
  );
});

test('a testcase that two shards both report fails the merge', () => {
  const reports = [
    { source: 'shard-1', xml: shardReport(['a::one']) },
    { source: 'shard-2', xml: shardReport(['a::one']) },
  ];
  assert.throws(() => mergeJunitReports(reports), /testcase charliebot-agents a::one is in two shards/);
});

test('a file without a testsuites root fails the merge', () => {
  assert.throws(() => mergeJunitReports([{ source: 'shard-1', xml: '<html/>' }]), /shard-1: no <testsuites> root/);
});

test('an ignored test that the source scan cannot see is reported with its binary and file', (t) => {
  const root = mkdtempSync(path.join(tmpdir(), 'build-targets-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const source = (name, content) => {
    const file = path.join(root, name);
    writeFileSync(file, content);
    return file;
  };
  const metadata = { packages: [{ name: 'demo', targets: [
    { kind: ['test'], name: 'written', src_path: source('written.rs', '#[ignore = "integration"]\nfn a() {}\n') },
    { kind: ['test'], name: 'generated', src_path: source('generated.rs', 'slow_test!(b);\n') },
  ] }] };
  const suite = (name, testName) => ({
    'binary-id': `demo::${name}`,
    'binary-name': name,
    'package-name': 'demo',
    kind: 'test',
    testcases: { [testName]: { 'filter-match': { status: 'matches' } } },
  });
  const list = { 'rust-suites': { written: suite('written', 'a'), generated: suite('generated', 'b') } };

  const misses = uncoveredTests(chooseTargets(metadata), metadata, list);

  assert.equal(misses.length, 1);
  assert.match(misses[0], /^demo::generated b \(.*generated\.rs\)$/);
});
