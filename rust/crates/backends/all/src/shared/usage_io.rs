//! The file walk that the usage readers and the sweeps share.

use std::path::{Path, PathBuf};

use walkdir::{DirEntry, WalkDir};

/// The files under `root` that `keep` accepts, in walk order. The root itself is not a file, a directory is not a file,
/// and a symlinked directory is not entered. `keep` sees each other entry and decides by it: a predicate that needs the
/// path's own type reads it from the entry.
pub fn walk_files(
  root: &Path,
  keep: impl Fn(&DirEntry) -> bool,
) -> Result<Vec<PathBuf>, walkdir::Error> {
  let mut found = Vec::new();
  for entry in WalkDir::new(root).follow_links(false) {
    let entry = entry?;
    if entry.depth() == 0 || entry.file_type().is_dir() {
      continue;
    }
    if keep(&entry) {
      found.push(entry.into_path());
    }
  }
  Ok(found)
}
