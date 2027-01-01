//! Reads of a session's newest runs, without a read of every run record.
//!
//! A long-lived session has thousands of run records, and most readers want the newest few. A run starts before the
//! write that records its start, and ends before the write that records its end, so a record's `started_at` and
//! `ended_at` are never later than its file's modification time. The records are ordered by that time, which costs a
//! stat of each file and no read.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use charliebot_core::off_worker::off_worker;
use time::OffsetDateTime;

use super::{read_directory, run_sort_key};
use crate::metadata::UtcDateTime;
use crate::run_record::RunRecord;
use crate::{Store, StoreResult, path_error};

/// How far a file's modification time can trail the clock that stamped `started_at`: the kernel stamps files from a
/// coarser clock.
const MTIME_LAG: Duration = Duration::from_secs(5);

/// Whether a file written at `modified` can hold a time at or after `at`.
fn may_hold(modified: SystemTime, at: UtcDateTime) -> bool {
  OffsetDateTime::from(modified + MTIME_LAG) >= at.into_inner()
}

/// The newest run that records a backend: its `(started_at, id)` key and that backend.
type NewestBackend = Option<((UtcDateTime, String), String)>;

/// Each session's [`NewestBackend`], kept once read. The walk behind it stats every run record, which
/// takes seconds on a long-lived session whose files left the page cache. An entry stays current
/// because every run-record write reaches [`NewestBackends::wrote`] and every change that names no
/// record reaches [`NewestBackends::forget`], both after the session's records generation moved.
#[derive(Default)]
pub(crate) struct NewestBackends(Mutex<HashMap<String, NewestBackend>>);

impl NewestBackends {
  /// Apply a written record. An entry that the write may have moved to an older run is dropped.
  pub(crate) fn wrote(&self, session_id: &str, record: &RunRecord) {
    let mut kept = self.lock();
    let Some(newest) = kept.get_mut(session_id) else {
      return;
    };
    let key = run_sort_key(record);
    if let Some((held, _)) = newest
      && held.1 == record.id
      && (record.backend.is_none() || key < *held)
    {
      kept.remove(session_id);
    } else if let Some(backend) = &record.backend
      && newest.as_ref().is_none_or(|(held, _)| key >= *held)
    {
      *newest = Some((key, backend.clone()));
    }
  }

  pub(crate) fn forget(&self, session_id: &str) {
    self.lock().remove(session_id);
  }

  fn lock(&self) -> MutexGuard<'_, HashMap<String, NewestBackend>> {
    self.0.lock().expect("newest backends mutex is not poisoned")
  }
}

impl Store {
  /// The backend of the newest run, in `(started_at, id)` order, that records one.
  pub fn latest_run_backend(&self, session_id: &str) -> StoreResult<Option<String>> {
    if let Some(newest) = self.newest_backends.lock().get(session_id) {
      return Ok(newest.as_ref().map(|(_, backend)| backend.clone()));
    }
    let generation = self.session_records_generation(session_id);
    let newest: NewestBackend = self
      .newest_run_record_where(session_id, |run| run.backend.is_some())?
      .and_then(|run| Some((run_sort_key(&run), run.backend?)));
    let backend = newest.as_ref().map(|(_, backend)| backend.clone());
    let mut kept = self.newest_backends.lock();
    // A write during the walk found no entry to update, so the walk's answer may predate it.
    if self.session_records_generation(session_id) == generation {
      kept.insert(session_id.to_string(), newest);
    }
    Ok(backend)
  }

  /// The last run in `(started_at, id)` order that `wanted` accepts. The records are read newest write first, until no
  /// unread one can have started later than the best one read.
  pub fn newest_run_record_where(
    &self,
    session_id: &str,
    wanted: impl Fn(&RunRecord) -> bool,
  ) -> StoreResult<Option<RunRecord>> {
    if let Some(held) = self.held_run_lists.list(session_id) {
      return Ok(held.iter().rev().find(|run| wanted(run)).cloned());
    }
    off_worker(|| {
      let mut best: Option<RunRecord> = None;
      for (modified, run_id) in self.run_write_times(session_id)? {
        if let Some(started_at) = best.as_ref().and_then(|run| run.started_at)
          && !may_hold(modified, started_at)
        {
          break;
        }
        if let Some(run) = self.read_run_sync(session_id, &run_id)?
          && wanted(&run)
          && best.as_ref().is_none_or(|held| run_sort_key(&run) > run_sort_key(held))
        {
          best = Some(run);
        }
      }
      Ok(best)
    })
  }

  /// In `(started_at, id)` order, every run that can have started or ended at or after `since`, and every run that
  /// `unsettled` names. The list may hold older runs too, so a caller still applies its own condition.
  pub fn run_records_written_since(
    &self,
    session_id: &str,
    since: UtcDateTime,
    unsettled: impl Fn(&str) -> bool,
  ) -> StoreResult<Vec<RunRecord>> {
    if let Some(held) = self.held_run_lists.list(session_id) {
      return Ok(held.as_ref().clone());
    }
    off_worker(|| {
      let run_ids = self
        .run_write_times(session_id)?
        .into_iter()
        .filter(|(modified, run_id)| may_hold(*modified, since) || unsettled(run_id))
        .map(|(_, run_id)| run_id)
        .collect::<Vec<_>>();
      let mut records = self.read_run_records(session_id, &run_ids)?;
      records.sort_by_key(run_sort_key);
      Ok(records)
    })
  }

  /// Each run record's modification time and run id, newest write first.
  fn run_write_times(&self, session_id: &str) -> StoreResult<Vec<(SystemTime, String)>> {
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
    Ok(written)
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

  /// A kept answer follows later run writes: a newer run replaces it without a read, and a rewrite
  /// that takes the backend from the newest run sends the next call back to the files.
  #[tokio::test]
  async fn a_kept_latest_backend_follows_later_writes() {
    let (_home, store) = make_test_store();
    let guard = store.control_lock().await;
    let run = |id: &str, month: u8, backend: Option<&str>| {
      let started_at = format!("2025-{month:02}-01T00:00:00Z");
      serde_json::from_value::<RunRecord>(
        json!({"id": id, "session_id": "synthetic", "started_at": started_at, "backend": backend}),
      )
      .unwrap()
    };
    let latest = || store.latest_run_backend("synthetic").unwrap();
    store.register_run_locked(&guard, "synthetic", run("a", 1, Some("one")), None).await.unwrap();
    assert_eq!(latest().as_deref(), Some("one"));

    store.register_run_locked(&guard, "synthetic", run("b", 2, Some("two")), None).await.unwrap();
    let reads = store.run_record_read_count();
    assert_eq!(latest().as_deref(), Some("two"));
    assert_eq!(store.run_record_read_count(), reads);

    store.write_run_record("synthetic", &run("b", 2, None)).unwrap();
    assert_eq!(latest().as_deref(), Some("one"));
  }
}
