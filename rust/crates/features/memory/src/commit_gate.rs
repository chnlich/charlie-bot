//! The memory store's commit gate: the git pre-commit hook that refuses a commit whose added entry lines name a
//! backend choice. The hook runs `charliebot backend check --staged` with the `charliebot` beside the running
//! executable. A commit on the store and a commit on its proposal worktree both run it, since a worktree shares its
//! repository's hooks.

use std::ffi::OsStr;
use std::fs;
use std::fs::Permissions;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use charliebot_core::git;
use tempfile::NamedTempFile;

/// The hook git runs before each commit.
const PRE_COMMIT_HOOK: &str = "pre-commit";
/// The binary the hook runs: the one beside the running executable, which the server and the CLI both ship with.
const CHARLIEBOT_BINARY: &str = "charliebot";

/// Writes the store's pre-commit hook to run the `charliebot` beside the running executable. The hook goes in the
/// repository's hooks directory (`hooks_dir`), so a worktree of the store installs the same hook. Each call rewrites it
/// when its bytes or its executable bit differ, so a restart after a release switch points the gate at the new release.
pub(crate) fn install_pre_commit_hook(memory_dir: &Path) -> anyhow::Result<()> {
  let charliebot = charliebot_beside_current_exe()?;
  let hooks = hooks_dir(memory_dir)?;
  fs::create_dir_all(&hooks).with_context(|| format!("create {}", hooks.display()))?;
  let hook = hooks.join(PRE_COMMIT_HOOK);
  let body = pre_commit_body(&charliebot);
  if hook_is_current(&hook, body.as_bytes()) {
    return Ok(());
  }
  let mut temp = NamedTempFile::new_in(&hooks)
    .with_context(|| format!("create a temporary file in {}", hooks.display()))?;
  temp
    .write_all(body.as_bytes())
    .with_context(|| format!("write the hook for {}", hook.display()))?;
  temp
    .as_file()
    .set_permissions(Permissions::from_mode(0o755))
    .with_context(|| format!("chmod {}", hook.display()))?;
  temp.persist(&hook).with_context(|| format!("install {}", hook.display()))?;
  Ok(())
}

/// The directory git reads hooks from for `memory_dir`: the common git directory of its repository. That is `.git` in a
/// store, and the main repository's `.git` in a linked worktree, where `.git` is a file that names it.
fn hooks_dir(memory_dir: &Path) -> anyhow::Result<PathBuf> {
  let output = git::output(memory_dir, &["rev-parse", "--git-common-dir"], &[])
    .with_context(|| format!("run git rev-parse --git-common-dir in {}", memory_dir.display()))?;
  if !output.status.success() {
    bail!(
      "git rev-parse --git-common-dir in {} failed with {}: {}",
      memory_dir.display(),
      output.status,
      String::from_utf8_lossy(&output.stderr).trim_end()
    );
  }
  // git prints a path relative to the directory it ran in, `memory_dir`, or an absolute one; `join` takes both.
  let common = output.stdout.trim_ascii_end();
  Ok(memory_dir.join(OsStr::from_bytes(common)).join("hooks"))
}

/// Whether `hook` already holds `body` and is executable. Git ignores a hook that is not executable, so a file with
/// the right bytes and no executable bit is rewritten.
fn hook_is_current(hook: &Path, body: &[u8]) -> bool {
  let executable = fs::metadata(hook).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0);
  executable && fs::read(hook).is_ok_and(|current| current == body)
}

/// The hook's text: a shell script that runs the gate. The binary's path is single-quoted, so a directory with a space
/// in its name still runs.
fn pre_commit_body(charliebot: &Path) -> String {
  let quoted = format!("'{}'", charliebot.display().to_string().replace('\'', r"'\''"));
  format!("#!/bin/sh\nexec {quoted} backend check --staged\n")
}

/// The `charliebot` in the directory of the running executable.
fn charliebot_beside_current_exe() -> anyhow::Result<PathBuf> {
  let exe = std::env::current_exe().context("read the path of the running executable")?;
  let dir = exe.parent().context("the running executable has no directory")?;
  Ok(dir.join(CHARLIEBOT_BINARY))
}

#[cfg(test)]
mod tests {
  use charliebot_core::git::GIT_DIR_NAME;

  use super::*;
  use crate::memory::ensure_store;

  /// A hook that names another release's binary is rewritten to the one beside the running executable by the next
  /// `ensure_store`.
  #[test]
  fn ensure_store_rewrites_a_hook_that_names_another_binary() {
    let store = tempfile::tempdir().unwrap();
    ensure_store(store.path()).unwrap();
    let hook = store.path().join(GIT_DIR_NAME).join("hooks").join(PRE_COMMIT_HOOK);
    fs::write(&hook, "#!/bin/sh\nexec /old/release/charliebot backend check --staged\n").unwrap();
    ensure_store(store.path()).unwrap();
    let expected = pre_commit_body(&charliebot_beside_current_exe().unwrap());
    assert_eq!(fs::read_to_string(&hook).unwrap(), expected);
  }

  /// A worktree's `.git` is a file that names the store's git directory. `ensure_store` on the worktree installs the
  /// hook in that shared directory, where git runs it for a commit in the worktree.
  #[test]
  fn ensure_store_on_a_worktree_installs_the_hook_that_git_runs_for_it() {
    let temp = tempfile::tempdir().unwrap();
    let (store, worktree) = crate::tests::store_with_worktree(temp.path());
    let hook = store.join(GIT_DIR_NAME).join("hooks").join(PRE_COMMIT_HOOK);
    fs::remove_file(&hook).unwrap();
    ensure_store(&worktree).unwrap();
    assert!(worktree.join(GIT_DIR_NAME).is_file());
    let expected = pre_commit_body(&charliebot_beside_current_exe().unwrap());
    assert_eq!(fs::read_to_string(&hook).unwrap(), expected);
    let git_hook =
      crate::tests::git_stdout(&worktree, &["rev-parse", "--git-path", "hooks/pre-commit"]);
    assert_eq!(fs::canonicalize(git_hook.trim_end()).unwrap(), fs::canonicalize(&hook).unwrap());
  }
}
