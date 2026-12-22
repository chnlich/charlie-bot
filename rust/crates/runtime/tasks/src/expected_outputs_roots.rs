//! The tmpfs admission rule for declared outputs. Shared scratch (`/tmp` and its peers) does not survive a reboot or
//! another user's cleanup, so an absolute output under it is admitted only inside a configured root: the task's
//! repository, or an allowed directory the caller names.

use std::path::Path;

use anyhow::bail;
use charliebot_core::paths;

/// Refuse each absolute output under a tmpfs root unless `allowed` or `repo` holds it. Relative and `ref:` entries name
/// no tmpfs path, so they pass.
pub fn refuse_tmpfs_entries(
  entries: &[String],
  repo: Option<&str>,
  allowed: &[&Path],
) -> anyhow::Result<()> {
  let mut roots = allowed.to_vec();
  roots.extend(repo.map(Path::new));
  for entry in entries.iter().filter(|entry| entry.starts_with('/')) {
    if paths::tmpfs_outside(Path::new(entry), &roots) {
      bail!(
        "expected output '{entry}' is under a tmpfs root outside the allowed directories; declare a durable path"
      );
    }
  }
  Ok(())
}
