#!/usr/bin/env node
// The harness identity of a synced tree on the bench host. The caller's upload records the origin commit it was made
// from, and that commit's tree id, in the synced repository's git config (dev/remote-run/common.sh). The bench host has
// no copy of the origin commit, so this module reads that record and checks the synced tree against it: the tree must
// have no uncommitted change, and its tree id must equal the origin's. run.sh calls it before any side starts, and each
// side's JSON records the three values it returns:
//
//   harnessCommit  the origin commit whose dev/poor-network ran the bench
//   harnessTree    the tree id of the synced tree, which equals the origin commit's tree id
//   syncCommit     the synthetic commit that the upload made in the synced tree; it names the sync, not the origin
//
//   node harness-identity.mjs <synced tree>
//
// Prints the three values as one JSON object. A failed check throws a HarnessIdentityError, which the command line
// prints on stderr with exit 2. No other commit stands in for the origin.

import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

export class HarnessIdentityError extends Error {
  constructor(message) {
    super(message);
    this.name = 'HarnessIdentityError';
  }
}

function git(tree, args) {
  return execFileSync('git', ['-C', tree, ...args], { encoding: 'utf8' });
}

// The value of a git config key, or null when the key is unset: `git config --get` exits 1 for an absent key.
function gitConfig(tree, key) {
  try {
    return git(tree, ['config', '--get', key]).trim();
  } catch (caught) {
    if (caught.status === 1) {
      return null;
    }
    throw caught;
  }
}

export function harnessIdentity(tree) {
  const originCommit = gitConfig(tree, 'remote-run.originCommit');
  const originTree = gitConfig(tree, 'remote-run.originTree');
  if (originCommit === null || originTree === null) {
    throw new HarnessIdentityError(
      `no origin commit is recorded in ${tree}: run the bench through dev/remote-run/run.sh from a git worktree`,
    );
  }
  const dirty = git(tree, ['status', '--porcelain', '--untracked-files=all']).trimEnd();
  if (dirty !== '') {
    const paths = dirty.split('\n').map((line) => line.trim()).join('; ');
    throw new HarnessIdentityError(`the synced tree ${tree} has uncommitted changes: ${paths}`);
  }
  const syncedTree = git(tree, ['rev-parse', 'HEAD^{tree}']).trim();
  if (syncedTree !== originTree) {
    throw new HarnessIdentityError(
      `the synced tree ${syncedTree} differs from origin commit ${originCommit}, whose tree is ${originTree}`,
    );
  }
  return {
    harnessCommit: originCommit,
    harnessTree: syncedTree,
    syncCommit: git(tree, ['rev-parse', 'HEAD']).trim(),
  };
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  try {
    process.stdout.write(`${JSON.stringify(harnessIdentity(process.argv[2]))}\n`);
  } catch (caught) {
    if (!(caught instanceof HarnessIdentityError)) {
      throw caught;
    }
    process.stderr.write(`poor-network: ${caught.message}\n`);
    process.exit(2);
  }
}
