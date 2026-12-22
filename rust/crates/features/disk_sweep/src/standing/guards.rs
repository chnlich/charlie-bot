//! The checks every admitted entry passes before a class may select it or remove it. A failure here is an error for the
//! whole run: the caller then uses no part of the selection, and removes nothing.

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_core::paths;

use crate::realpath_memo::RealpathMemo;

/// Judges the entry at `entry` by its own path and returns that path, resolved through its parent directory only.
///
/// The parent is resolved, so a class root reached through a link is the same root; the entry itself is not, so a
/// symbolic link directly under a root is judged as a link inside that root, never by its target. Fails when the entry
/// is the root itself or lies outside `real_root`, or when it overlaps one of the `protected` paths: it lies under one,
/// or one lies under it.
///
/// With `parents`, a parent is resolved once for the memo's stage; a delete recheck passes `None` and resolves it now.
pub(super) fn check_entry<'a>(
  real_root: &Path,
  entry: &Path,
  protected: impl IntoIterator<Item = &'a PathBuf>,
  parents: Option<&RealpathMemo>,
) -> Result<PathBuf> {
  let name = entry
    .file_name()
    .with_context(|| format!("standing class entry {} has no name", entry.display()))?;
  let parent = entry
    .parent()
    .with_context(|| format!("standing class entry {} has no parent", entry.display()))?;
  let own = match parents {
    Some(memo) => memo.resolve(parent.as_os_str().as_bytes()).join(name),
    None => paths::realpath(parent).join(name),
  };
  if own == real_root || !own.starts_with(real_root) {
    bail!(
      "standing class entry {} is outside its class root {}",
      entry.display(),
      real_root.display()
    );
  }
  if let Some(path) =
    protected.into_iter().find(|path| own.starts_with(path) || path.starts_with(&own))
  {
    bail!(
      "standing class entry {} overlaps the protected path {}",
      entry.display(),
      path.display()
    );
  }
  Ok(own)
}
