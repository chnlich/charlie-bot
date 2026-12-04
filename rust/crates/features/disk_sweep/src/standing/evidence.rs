//! The `improve_evidence` class (class 7): each round directory under its roots, such as `~/improve/perf/evidence`. The
//! class runs only while its `enabled` switch is on, and the selection in `super` checks that switch before it scans.

use std::fs::Metadata;

/// Whether the class admits an entry with `metadata`: a round is a directory, and a symbolic link is not one.
pub(super) fn admits(metadata: &Metadata) -> bool {
  metadata.is_dir()
}
