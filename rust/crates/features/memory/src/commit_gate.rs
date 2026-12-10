//! The memory store's commit gate: the git pre-commit hook that refuses a commit whose added entry lines name a
//! backend choice. The hook runs `charliebot backend check --staged` with the `charliebot` beside the running
//! executable. A commit on the store and a commit on its proposal worktree both run it, since a worktree shares its
//! repository's hooks.

use std::fs;
use std::fs::Permissions;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use charliebot_core::git::GIT_DIR_NAME;
use tempfile::NamedTempFile;

/// The hook git runs before each commit.
const PRE_COMMIT_HOOK: &str = "pre-commit";
/// The binary the hook runs: the one beside the running executable, which the server and the CLI both ship with.
const CHARLIEBOT_BINARY: &str = "charliebot";

/// Writes the store's pre-commit hook to run the `charliebot` beside the running executable. Each call rewrites it when
/// its bytes or its executable bit differ, so a restart after a release switch points the gate at the new release.
pub(crate) fn install_pre_commit_hook(memory_dir: &Path) -> anyhow::Result<()> {
  let charliebot = charliebot_beside_current_exe()?;
  let hooks = memory_dir.join(GIT_DIR_NAME).join("hooks");
  fs::create_dir_all(&hooks).with_context(|| format!("create {}", hooks.display()))?;
  let hook = hooks.join(PRE_COMMIT_HOOK);
  let body = pre_commit_body(&charliebot);
  if hook_is_current(&hook, body.as_bytes()) {
    return Ok(());
  }
  let mut temp =
    NamedTempFile::new_in(&hooks).with_context(|| format!("create a temporary file in {}", hooks.display()))?;
  temp.write_all(body.as_bytes()).with_context(|| format!("write the hook for {}", hook.display()))?;
  temp.as_file().set_permissions(Permissions::from_mode(0o755)).with_context(|| format!("chmod {}", hook.display()))?;
  temp.persist(&hook).with_context(|| format!("install {}", hook.display()))?;
  Ok(())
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
}
