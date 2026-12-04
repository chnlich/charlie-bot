//! The `tmp` class: the children of its roots (`/tmp`) that this process's uid owns. An entry another uid owns is never
//! a candidate, whatever its age.

use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;

/// Whether the class admits an entry with `metadata`: it must be owned by `uid`.
pub(super) fn admits(metadata: &Metadata, uid: u32) -> bool {
  metadata.uid() == uid
}
