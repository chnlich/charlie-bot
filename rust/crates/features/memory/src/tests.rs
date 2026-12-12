use std::fs;
use std::path::{Path, PathBuf};

use charliebot_core::test_support::synthetic_config;
use charliebot_services::RuntimeHooks;

use super::register;
use crate::memory::ensure_store;

#[test]
fn the_diff_root_is_the_home_memory_dir() {
  let mut registry = RuntimeHooks::new();
  registry.install_package("features.memory", register).unwrap();
  let cfg = synthetic_config("/synthetic/home");
  let roots: Vec<_> = registry.diff_roots().map(|(name, root)| (name, root(&cfg))).collect();
  assert_eq!(roots, [("memory", Path::new("/synthetic/home/memory").to_path_buf())]);
}

/// A memory store under `root/store` with one committed entry, and a git worktree of it at `root/proposal` that holds
/// an uncommitted entry of its own. Returns the store root and the worktree root.
pub(crate) fn store_with_worktree(root: &Path) -> (PathBuf, PathBuf) {
  let store = root.join("store");
  ensure_store(&store).unwrap();
  fs::write(store.join("topics"), "profile resident\n").unwrap();
  write_entry(&store, "main-entry", "Main Entry");
  git_stdout(&store, &["add", "-A"]);
  // `--no-verify`: the commit gate runs the `charliebot` beside the test binary, and a test binary has none.
  git_stdout(&store, &["commit", "--no-verify", "-m", "seed the store"]);
  let worktree = root.join("proposal");
  git_stdout(&store, &["worktree", "add", "-b", "proposal", worktree.to_str().unwrap()]);
  write_entry(&worktree, "proposal-entry", "Proposal Entry");
  (store, worktree)
}

/// Writes a valid `profile` entry with `slug` and `title` under `store`'s `entries/` directory.
fn write_entry(store: &Path, slug: &str, title: &str) {
  let directory = store.join("entries").join("profile");
  fs::create_dir_all(&directory).unwrap();
  let text = format!(
    "---\nscope: user\ntopic: profile\naudience: master, worker\ntitle: {title}\n---\nbody of {slug}\n"
  );
  fs::write(directory.join(format!("{slug}.md")), text).unwrap();
}

/// The stdout of `git <args>` run in `dir`, which must succeed. The commit identity comes from the environment, so
/// the test needs no git configuration.
pub(crate) fn git_stdout(dir: &Path, args: &[&str]) -> String {
  let env = [
    ("GIT_AUTHOR_NAME", "memory test"),
    ("GIT_AUTHOR_EMAIL", "memory@test.invalid"),
    ("GIT_COMMITTER_NAME", "memory test"),
    ("GIT_COMMITTER_EMAIL", "memory@test.invalid"),
  ];
  let output = charliebot_core::git::output(dir, args, &env).unwrap();
  assert!(
    output.status.success(),
    "git {args:?} in {} failed: {}",
    dir.display(),
    String::from_utf8_lossy(&output.stderr)
  );
  String::from_utf8(output.stdout).unwrap()
}
