// The --self-test harness of the dev diff guards (check-cold-read-growth, check-prompt-dashes): a synthetic git
// repository, and a loop that resets to the base commit, applies each case's file writes and commit message,
// commits, and compares the guard's violations with the case's expectation.
import { spawnSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import process from 'node:process';

// Run git in <root>; throw on a spawn error or a nonzero exit.
export function git(root, args) {
  const out = spawnSync('git', ['-C', root, ...args], { encoding: 'utf8', maxBuffer: 64 << 20 });
  if (out.error !== undefined) throw out.error;
  if (out.status !== 0) throw new Error(`git ${args[0]} exited ${out.status}: ${out.stderr.trim()}`);
  return out.stdout;
}

// Prove a guard on a synthetic repository. `initial` maps each file to its base-commit text; each case is
// [label, {file: text}, commit message, wanted], where `wanted` is true when the guard must report a violation.
// `violations(dir, base)` returns the guard's findings for the checkout at `dir` against `base`.
export function diffSelfTest(prefix, initial, cases, violations) {
  const dir = mkdtempSync(path.join(tmpdir(), prefix));
  const gitIn = (args) => git(dir, args);
  const write = (file, text) => {
    mkdirSync(path.dirname(path.join(dir, file)), { recursive: true });
    writeFileSync(path.join(dir, file), text);
  };
  const commit = (message) => {
    gitIn(['add', '-A']);
    gitIn(['-c', 'user.name=check', '-c', 'user.email=check@example.invalid', '-c', 'commit.gpgSign=false',
      'commit', '-qm', message]);
  };
  try {
    gitIn(['init', '-q']);
    for (const [file, text] of Object.entries(initial)) write(file, text);
    commit('base');
    const base = gitIn(['rev-parse', 'HEAD']).trim();
    let status = 0;
    for (const [label, writes, message, wanted] of cases) {
      gitIn(['reset', '-q', '--hard', base]);
      gitIn(['clean', '-fdq']);
      for (const [file, text] of Object.entries(writes)) write(file, text);
      commit(message);
      const found = violations(dir, base);
      const ok = wanted === (found.length > 0);
      if (ok) {
        console.log(`self-test ok: ${label}`);
      } else {
        console.error(`self-test FAILED: ${label} (wanted ${wanted ? 'a failure' : 'a pass'}): ${found.join('; ')}`);
        status = 1;
      }
    }
    process.exitCode = status;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
