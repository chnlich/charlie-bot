import { appendFileSync, mkdirSync } from 'node:fs';
import { spawn, spawnSync } from 'node:child_process';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import process from 'node:process';
import { runFilterset } from './run-filter.mjs';

const repositoryRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const workspaceRoot = path.join(repositoryRoot, 'rust');
const selection = process.env.RUST_INTEGRATION_FILTER;
if (selection === undefined || selection === '') throw new Error('RUST_INTEGRATION_FILTER is required');
// The shard of the selection this run takes, as nextest's `--partition` names it (for example `slice:2/3`).
const partition = process.env.RUST_INTEGRATION_PARTITION;
if (partition === undefined || partition === '') throw new Error('RUST_INTEGRATION_PARTITION is required');

// The directory build-rust.sh wrote in the build job.
const buildDirectory = process.env.RUST_INTEGRATION_BUILD_DIR;
if (buildDirectory === undefined || buildDirectory === '') throw new Error('RUST_INTEGRATION_BUILD_DIR is required');

// The foreground-call suite runs a guard unit under the user systemd manager; the workflow starts that manager first.
const filter = runFilterset(selection);

function runCargo(args, env = process.env) {
  const child = spawn('cargo', args, { cwd: workspaceRoot, env });
  let stderrTail = '';
  child.stdout.pipe(process.stdout);
  child.stderr.on('data', (chunk) => {
    process.stderr.write(chunk);
    stderrTail = `${stderrTail}${chunk.toString('utf8')}`.slice(-4096);
  });
  return new Promise((resolve, reject) => {
    child.once('error', reject);
    child.once('close', (code, signal) => resolve({ code, signal, stderrTail }));
  });
}

function exitOnFailure(command, result) {
  if (result.code === 0) return;
  const status = result.code ?? 1;
  if (result.signal !== null) console.error(`cargo ${command} was terminated by ${result.signal}`);
  process.exit(status);
}

// The archive unpacks beside these, at the paths of this same checkout, so the compile-time paths the tests hold
// (CARGO_BIN_EXE_*, CARGO_TARGET_TMPDIR) stay right.
mkdirSync(path.join(workspaceRoot, 'target/tmp'), { recursive: true });
const unpack = spawnSync('tar', ['-C', 'target', '--zstd', '-xf', path.join(buildDirectory, 'extra.tar.zst')], {
  cwd: workspaceRoot,
  stdio: 'inherit',
});
if (unpack.status !== 0) throw new Error(`tar of extra.tar.zst exited ${unpack.status}`);

const args = [
  'nextest',
  'run',
  '--archive-file',
  path.join(buildDirectory, 'tests.tar.zst'),
  '--extract-to',
  workspaceRoot,
  '--extract-overwrite',
  '--workspace-remap',
  workspaceRoot,
  '--profile',
  'integration',
  '--run-ignored',
  'only',
  '--no-tests=warn',
  '--partition',
  partition,
  '--filterset',
  filter,
];
const result = await runCargo(args);
exitOnFailure('nextest', result);
const { stderrTail } = result;

if (stderrTail.includes('no tests to run')) {
  const line = `No integration test fell in partition ${partition} of this non-empty selection; this shard passed.`;
  console.log(line);
  appendFileSync(process.env.GITHUB_STEP_SUMMARY, `\n${line}\n`);
}
