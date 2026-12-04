//! The checks every admitted child passes before the class may select it. A failure here is an error for the whole run:
//! the selection then returns nothing, so no caller acts on a partial result.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use charliebot_core::paths;

/// Fails when `child` resolves outside `real_root`, or when it overlaps one of the `protected` paths: it lies under
/// one, or one lies under it. `real_root` is the class root's resolved path; `child` is named by its unresolved path,
/// so a symbolic link that leaves the root is found here.
pub(super) fn check_child(real_root: &Path, child: &Path, protected: &[PathBuf]) -> Result<()> {
  let resolved = paths::realpath(child);
  if !resolved.starts_with(real_root) {
    bail!(
      "standing class candidate {} resolves to {}, outside its class root {}",
      child.display(),
      resolved.display(),
      real_root.display()
    );
  }
  if let Some(path) = protected.iter().find(|path| resolved.starts_with(path) || path.starts_with(&resolved)) {
    bail!("standing class candidate {} overlaps the protected path {}", child.display(), path.display());
  }
  Ok(())
}
