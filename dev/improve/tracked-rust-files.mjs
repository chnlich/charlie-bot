// The file set of the Rust production scan: the `.rs` files that git tracks under each path that the scan is given.
// Ignored and untracked files stay out, so a build's output under `target/` never enters a scan. The listing comes from
// `git ls-files`. Its order is the order a directory walk visits the files in: each directory's entries sorted by name,
// and a subdirectory's files where the subdirectory's name falls among its siblings.
//
// A path outside a git work tree is an error that names the path. So is a file argument that git does not track.

import { execFileSync, spawnSync } from 'node:child_process';
import { statSync } from 'node:fs';
import path from 'node:path';

export class TrackedFilesError extends Error {}

// Fails with the path when `p` does not lie inside a git work tree. Git's own reason follows when it gives one.
function requireWorkTree(p) {
  const dir = statSync(p).isDirectory() ? p : path.dirname(p);
  const run = spawnSync('git', ['-C', dir, 'rev-parse', '--is-inside-work-tree'], { encoding: 'utf8' });
  if (run.error) throw run.error;
  if (run.status !== 0 || run.stdout.trim() !== 'true') {
    const reason = run.stderr.trim();
    throw new TrackedFilesError(`${p} is not inside a git work tree${reason === '' ? '' : `: ${reason}`}`);
  }
}

// The paths that git lists under `dir`, relative to `dir`. A failing git call throws with git's message.
function listTracked(dir, pathspec) {
  const args = ['-C', dir, 'ls-files', '-z'];
  if (pathspec !== undefined) args.push('--', pathspec);
  return execFileSync('git', args, { encoding: 'utf8' })
    .split('\0')
    .filter((name) => name !== '');
}

// The order that a walk visits two relative paths in: the first segment where they differ decides, by name.
function compareWalkOrder(a, b) {
  const x = a.split('/');
  const y = b.split('/');
  const shared = Math.min(x.length, y.length);
  for (let i = 0; i < shared; i++) {
    if (x[i] !== y[i]) return x[i] < y[i] ? -1 : 1;
  }
  return x.length - y.length;
}

// The tracked `.rs` files under `arg`, joined to `arg` as a walk joins them, in walk order. A directory yields its
// tracked files, and leaves out those under a `tests` directory unless `withTests` is set. A file yields itself when
// git tracks it.
export function trackedRustFiles(arg, withTests) {
  requireWorkTree(arg);
  if (!statSync(arg).isDirectory()) {
    if (listTracked(path.dirname(arg), `:(literal)${path.basename(arg)}`).length === 0) {
      throw new TrackedFilesError(`${arg} is not a git-tracked file`);
    }
    return [arg];
  }
  return listTracked(arg)
    .filter((name) => name.endsWith('.rs'))
    .filter((name) => withTests || !name.split('/').slice(0, -1).includes('tests'))
    .sort(compareWalkOrder)
    .map((name) => path.join(arg, name));
}
