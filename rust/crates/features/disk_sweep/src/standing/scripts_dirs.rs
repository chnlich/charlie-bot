//! The `scripts_dirs` class: the top-level directories of `~/scripts`. The class does not look at references to a
//! directory, and a top-level file is not a candidate.

use std::fs::Metadata;

/// Whether the class admits an entry with `metadata`: it must be a directory. The metadata is the entry's own, so a
/// symbolic link is not a directory here.
pub(super) fn admits(metadata: &Metadata) -> bool {
  metadata.is_dir()
}
