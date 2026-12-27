//! The backend of a session's newest run, without a read of every run record.
//!
//! A long-lived session has thousands of run records, and each page open asks for this one value. A run starts before
//! the write that records its start, so a record's `started_at` is never later than its file's modification time. The
//! records are read newest write first, until no unread one can have started later than the best one read.

use std::fs;
use std::io::ErrorKind;
use std::time::Duration;

use charliebot_core::off_worker::off_worker;
use time::OffsetDateTime;

use super::{read_directory, run_sort_key};
use crate::run_record::RunRecord;
use crate::{Store, StoreResult, path_error};

/// How far a file's modification time can trail the clock that stamped `started_at`: the kernel stamps files from a
/// coarser clock.
const MTIME_LAG: Duration = Duration::from_secs(5);

impl Store {
  /// The backend of the newest run, in `(started_at, id)` order, that records one.
  pub fn latest_run_backend(&self, session_id: &str) -> StoreResult<Option<String>> {
    if let Some(held) = self.held_run_lists.list(session_id) {
      return Ok(held.iter().rev().find_map(|run| run.backend.clone()));
    }
    off_worker(|| {
      let mut written = Vec::new();
      for entry in read_directory(&self.runs_root(session_id), true)? {
        if !entry.file_type().map_err(|error| path_error(&entry.path(), error))?.is_dir() {
          continue;
        }
        let run_id = entry.file_name().to_string_lossy().into_owned();
        let path = self.run_metadata_path(session_id, &run_id);
        match fs::metadata(&path) {
          Ok(metadata) => {
            written.push((metadata.modified().map_err(|e| path_error(&path, e))?, run_id));
          }
          // A directory without a record.
          Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
          Err(e) => return Err(path_error(&path, e)),
        }
      }
      written.sort_unstable_by(|a, b| b.cmp(a));
      let mut best: Option<RunRecord> = None;
      for (modified, run_id) in written {
        if let Some(started_at) = best.as_ref().and_then(|run| run.started_at)
          && OffsetDateTime::from(modified + MTIME_LAG) < started_at.into_inner()
        {
          break;
        }
        if let Some(run) = self.read_run_sync(session_id, &run_id)?
          && run.backend.is_some()
          && best.as_ref().is_none_or(|held| run_sort_key(&run) > run_sort_key(held))
        {
          best = Some(run);
        }
      }
      Ok(best.and_then(|run| run.backend))
    })
  }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use serde_json::json;

  use crate::run_record::RunRecord;
  use crate::store::test_support::make_test_store;

  /// The newest-started run that records a backend names it, though an older run's record was written after its own.
  #[tokio::test]
  async fn the_latest_backend_follows_the_start_time_not_the_write_time() {
    let (_home, store) = make_test_store();
    let guard = store.control_lock().await;
    for (id, started_at, backend) in [
      ("older", "2025-01-01T00:00:00Z", Some("old-backend")),
      ("newer", "2025-02-01T00:00:00Z", Some("new-backend")),
      ("newest-unrouted", "2025-03-01T00:00:00Z", None),
    ] {
      let run = serde_json::from_value::<RunRecord>(
        json!({"id": id, "session_id": "synthetic", "started_at": started_at, "backend": backend}),
      )
      .unwrap();
      store.register_run_locked(&guard, "synthetic", run, None).await.unwrap();
    }
    let older = store.run_metadata_path("synthetic", "older");
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    fs::File::options().write(true).open(older).unwrap().set_modified(later).unwrap();

    assert_eq!(store.latest_run_backend("synthetic").unwrap().as_deref(), Some("new-backend"));
    assert_eq!(store.latest_run_backend("absent").unwrap(), None);
  }
}
