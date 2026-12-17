//! The loads' reads of the records and directories they name. A load that finds an entry absent names nothing,
//! as each guard's contract says. An entry the load found present and then cannot read, or an entry it listed and
//! then finds gone, is a change under the load: the run fails, so no selection rests on a partial list of records.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result, bail};

/// Whether `path` exists, following symbolic links, so a dangling link does not. Any other failure to inspect the path
/// fails the run.
pub(super) fn present(path: &Path) -> Result<bool> {
  match fs::metadata(path) {
    Ok(_) => Ok(true),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
    Err(error) => Err(error).with_context(|| format!("inspecting {}", path.display())),
  }
}

/// Fails the run when `path`, an entry the load listed, is gone.
pub(super) fn require(path: &Path) -> Result<()> {
  #[cfg(test)]
  super::age::vanish_if_armed(path);
  if present(path)? {
    return Ok(());
  }
  bail!("{} vanished while the sweep read its guard records", path.display())
}

/// Whether `path`, a directory entry a listing named, is a directory now. A dangling link is present and not a
/// directory. An entry the listing named that is gone fails the run.
pub(crate) fn listed_dir(path: &Path) -> Result<bool> {
  #[cfg(test)]
  super::age::vanish_if_armed(path);
  match fs::symlink_metadata(path) {
    Ok(_) => Ok(path.is_dir()),
    Err(error) if error.kind() == ErrorKind::NotFound => {
      bail!("{} vanished after the sweep listed it", path.display())
    }
    Err(error) => Err(error).with_context(|| format!("inspecting {}", path.display())),
  }
}

/// The value `read` takes from `path`, or `None` when `path` is absent when the load looks at it. A read that fails
/// after the look, NotFound included, fails the run.
pub(super) fn read_if_present<T, E>(
  path: &Path,
  read: impl FnOnce(&Path) -> Result<T, E>,
) -> Result<Option<T>>
where
  E: std::error::Error + Send + Sync + 'static,
{
  if !present(path)? {
    return Ok(None);
  }
  #[cfg(test)]
  super::age::vanish_if_armed(path);
  read(path).map(Some).with_context(|| format!("reading {}", path.display()))
}
