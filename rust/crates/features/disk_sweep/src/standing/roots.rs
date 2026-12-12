//! The class roots: the directories a standing class reads its candidates from. A missing root holds nothing to select,
//! and a root that is not a directory fails the run.

use std::fs;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_core::paths;

use super::age;

/// A direct child of a class root, with its own metadata: a symbolic link's metadata describes the link.
pub(super) struct Child {
  pub(super) path: PathBuf,
  pub(super) metadata: Metadata,
}

/// The direct children of `root`, or `None` when the root does not exist, so the class has nothing to select there.
pub(super) fn children_of(root: &Path) -> Result<Option<Vec<Child>>> {
  if !root_is_present(root)? {
    return Ok(None);
  }
  let entries = fs::read_dir(root)
    .with_context(|| format!("reading standing class root {}", root.display()))?;
  let mut children = Vec::new();
  for entry in entries {
    let entry = entry.with_context(|| format!("reading standing class root {}", root.display()))?;
    match entry.metadata() {
      Ok(metadata) => children.push(Child { path: entry.path(), metadata }),
      // An entry that vanished after the listing is gone; there is nothing to select.
      Err(error) if age::is_gone(&error) => {}
      Err(error) => {
        return Err(error).with_context(|| format!("inspecting {}", entry.path().display()));
      }
    }
  }
  Ok(Some(children))
}

/// Whether `root` exists as a directory. A missing root holds nothing to select; a root that is not a directory fails
/// the run.
pub(super) fn root_is_present(root: &Path) -> Result<bool> {
  match fs::metadata(root) {
    Ok(metadata) if !metadata.is_dir() => {
      bail!("standing class root {} is not a directory", root.display())
    }
    Ok(_) => Ok(true),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
    Err(error) => {
      Err(error).with_context(|| format!("inspecting standing class root {}", root.display()))
    }
  }
}

/// The path with a leading `~` replaced by the home directory.
pub(super) fn expanded(path: &Path) -> PathBuf {
  PathBuf::from(paths::expanduser(&path.to_string_lossy()))
}
