//! The file walk that the usage readers and the sweeps share.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use walkdir::{DirEntry, WalkDir};

/// The files under `root` that `keep` accepts, in walk order. The root itself is not a file, a directory is not a file,
/// and a symlinked directory is not entered. `keep` sees each other entry and decides by it: a predicate that needs the
/// path's own type reads it from the entry.
pub fn walk_files(
  root: &Path,
  keep: impl Fn(&DirEntry) -> bool,
) -> Result<Vec<PathBuf>, walkdir::Error> {
  collect_files(WalkDir::new(root).follow_links(false), keep, |_| false)
}

/// The files of `walk` that `keep` accepts, in walk order, as [`walk_files`] lists them. An entry
/// below the root that is NotFound when the walk reaches it, because a sweep removed it after its
/// directory was listed, is skipped with an info event. Every other error ends the walk.
pub fn walk_files_tolerating_vanished(
  walk: WalkDir,
  keep: impl Fn(&DirEntry) -> bool,
) -> Result<Vec<PathBuf>, walkdir::Error> {
  collect_files(walk, keep, is_vanished_below_root)
}

/// Whether `error` is NotFound for an entry below the walk's root. The root is depth 0.
fn is_vanished_below_root(error: &walkdir::Error) -> bool {
  error.depth() > 0 && error.io_error().is_some_and(|io| io.kind() == ErrorKind::NotFound)
}

fn collect_files(
  walk: WalkDir,
  keep: impl Fn(&DirEntry) -> bool,
  skip: impl Fn(&walkdir::Error) -> bool,
) -> Result<Vec<PathBuf>, walkdir::Error> {
  let mut found = Vec::new();
  for entry in walk {
    let entry = match entry {
      Ok(entry) => entry,
      Err(error) if skip(&error) => {
        tracing::info!(error = %error, "usage_listing_vanished");
        continue;
      }
      Err(error) => return Err(error),
    };
    if entry.depth() == 0 || entry.file_type().is_dir() {
      continue;
    }
    if keep(&entry) {
      found.push(entry.into_path());
    }
  }
  Ok(found)
}
