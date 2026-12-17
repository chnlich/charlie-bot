//! The run-record scan that the history route reads every session's records through.
//!
//! A history answer on a server with no memo reads each session's run records once. Each session's reads touch only that
//! session's files, so they map across threads ([`parallel_walk::map`]). The records come back in the order that the
//! store's sequential listing gives: sessions in directory order, each session's runs in run order, and the first error
//! in that order.

use std::fs;
use std::io::ErrorKind;

use charliebot_core::parallel_walk;
use charliebot_store::run_records::RunRecord;
use charliebot_store::{Store, StoreResult, path_error};

/// Whether the history route reads its sessions in parallel. A caller that passes `false` takes the store's sequential
/// listing, which holds the same records in the same order.
pub(super) const USE_PARALLEL_RECORD_SCAN: bool = true;

/// Every session's run records, each paired with its session id, as [`Store::list_all_run_records_sync`] lists them.
/// The sessions are read in parallel when `parallel` holds.
pub(super) fn list_all_run_records(
  store: &Store,
  parallel: bool,
) -> StoreResult<Vec<(String, RunRecord)>> {
  if !parallel {
    return store.list_all_run_records_sync();
  }
  let session_ids = session_ids(store)?;
  let runs = parallel_walk::map(&session_ids, |session_id| store.list_run_records_sync(session_id));
  let mut records = Vec::new();
  for (session_id, session_runs) in session_ids.iter().zip(runs) {
    for run in session_runs? {
      records.push((session_id.clone(), run));
    }
  }
  Ok(records)
}

/// The names of the session directories, in directory order. A missing sessions directory holds no sessions.
fn session_ids(store: &Store) -> StoreResult<Vec<String>> {
  let sessions_dir = store.config().sessions_dir();
  let entries = match fs::read_dir(&sessions_dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(path_error(&sessions_dir, error)),
  };
  let mut ids = Vec::new();
  for entry in entries {
    let entry = entry.map_err(|error| path_error(&sessions_dir, error))?;
    let file_type = entry.file_type().map_err(|error| path_error(&entry.path(), error))?;
    if file_type.is_dir() {
      ids.push(entry.file_name().to_string_lossy().into_owned());
    }
  }
  Ok(ids)
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_core::parallel_walk;
  use serde_json::json;

  use super::*;
  use crate::test_support;

  /// Sessions past the walk's batch floor, each with two runs, so the parallel path reads them across threads. The
  /// parallel listing holds the sequential listing's records in the same order.
  #[test]
  fn the_parallel_scan_lists_the_sequential_records_in_order() {
    let (_home, handles) = test_support::feature_context();
    let features = std::sync::Arc::clone(&handles.features);
    let store: &Store = &features.store;
    for index in 0..parallel_walk::MIN_ITEMS + 4 {
      let session = format!("scan-session-{index:03}");
      for (run, start) in [("first", "2026-10-30T23:00:00Z"), ("second", "2026-10-30T23:10:00Z")] {
        let path = store.run_metadata_path(&session, run);
        fs::create_dir_all(path.parent().expect("a run record has a directory"))
          .expect("a run directory");
        let record = json!({
          "id": run,
          "session_id": session,
          "kind": "work",
          "started_at": start,
          "ended_at": start,
        });
        fs::write(&path, record.to_string()).expect("a run record");
      }
    }
    let sequential = store.list_all_run_records_sync().expect("the sequential listing");
    let parallel = list_all_run_records(store, true).expect("the parallel listing");
    assert!(
      parallel.len() >= 2 * parallel_walk::MIN_ITEMS,
      "the parallel path reads every session"
    );
    assert_eq!(parallel, sequential);
  }
}
