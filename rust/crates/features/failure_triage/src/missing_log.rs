//! The rule for a run record whose named event log is missing. A record names its event log by path. A run that a
//! silence limit stopped before its capture wrote the log leaves that path with no file behind it. Such a run has no
//! events: the scan judges it from its record's `error`, and its cause material names the absent path. Only not-found
//! reads as absent; any other stat error stays an error.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

use charliebot_store::run_logs;

use crate::signature::redact;

/// Whether the event log at `plain` is stored, as the plain file or its compressed `.zst` (the file `run_logs::resolve`
/// finds). Only not-found reads as absent here: `resolve` would hide any other stat error as a missing file.
pub(crate) fn named_log_is_stored(plain: &Path) -> io::Result<bool> {
  for candidate in [plain.to_path_buf(), run_logs::compressed_path(plain)] {
    match fs::metadata(&candidate) {
      Ok(metadata) if metadata.is_file() => return Ok(true),
      Ok(_) => {}
      Err(error) if error.kind() == ErrorKind::NotFound => {}
      Err(error) => return Err(error),
    }
  }
  Ok(false)
}

/// The example material of a run: its cause's `anchor`, then, when the run's named log is missing, a note that names
/// the absent file, so the verdict shows the log the record pointed at.
pub(crate) fn example_material(anchor: String, missing: Option<&Path>) -> String {
  let Some(path) = missing else {
    return anchor;
  };
  let note =
    redact(&format!("the run record names the event log {}, which is missing", path.display()));
  if anchor.is_empty() { note } else { format!("{anchor}\n{note}") }
}

#[cfg(test)]
#[path = "missing_log_tests.rs"]
mod tests;
