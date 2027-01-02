//! Test-only write faults: an errno injected into the first matching chat-event append or run-record write.
//!
//! The seam compiles only in test builds of this crate or under the `write-faults` feature, which a dev-dependency
//! enables, so production builds carry none of it. A fault belongs to one `Store` value, so parallel tests never see
//! each other's faults. A failed write returns before it writes its event line or record file, so no partial event
//! or record is left behind. A directory the caller created before the write stays, as it would after a real
//! failure. Each injector returns a `WriteFault` guard that logs the writes it matches and removes its fault when
//! the guard drops.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

pub use crate::write_fault_types::{Hit, WriteFault};
use crate::write_fault_types::{SyncGate, Target, Write};
use crate::{RunRecord, Store, StoreResult, path_error};

/// Fail the first `times` chat-event appends whose `type` is `event_type` and whose session is in `session_ids`,
/// with `errno`. Every other append writes through.
pub fn inject_chat_append_fault(
  store: &Store,
  event_type: &str,
  session_ids: &[&str],
  times: usize,
  errno: i32,
) -> WriteFault {
  let target = Target::ChatAppend {
    event_type: event_type.to_string(),
    session_ids: session_ids.iter().map(|id| id.to_string()).collect(),
  };
  store.write_faults.install(target, times, errno)
}

/// Fail the first `times` run-record writes with `errno`. With `only_finished`, only a write that sets `ended_at`,
/// a run's finish, is matched. Otherwise every record write is.
pub fn inject_run_record_write_fault(
  store: &Store,
  only_finished: bool,
  times: usize,
  errno: i32,
) -> WriteFault {
  store.write_faults.install(Target::RunRecord { only_finished }, times, errno)
}

/// Let the database decide, as it does at `user_version` 2: appends, record writes and metadata writes then owe
/// their content in the database until its file is synced, and the database's open keeps a `user_version` of 2. Call
/// it before the first write.
pub fn enable_database_authority(store: &Store) {
  store.owed.enable();
}

/// Make the writer refuse the jobs of the next `jobs` writes of `store`, as a commit that fails does.
pub fn refuse_state_jobs(store: &Store, jobs: usize) {
  store.write_faults.refuse_jobs(jobs);
}

/// Cut the next state repair on `store` after its `step`th write, counted from 1: it fails there, as a server that
/// dies does. `0` cuts none.
pub fn cut_state_repair(store: &Store, step: usize) {
  store.write_faults.set_repair_cut(step);
}

/// Whether the cut that [`cut_state_repair`] set has happened.
pub fn state_repair_was_cut(store: &Store) -> bool {
  store.write_faults.repair_was_cut()
}

/// Make every later run-record write on `store` take `delay` longer, as a write on a stalled disk does.
pub fn slow_run_record_writes(store: &Store, delay: Duration) {
  store.write_faults.set_run_record_delay(delay);
}

/// Keeps the data syncs of one log waiting until it drops, as a stalled disk does.
pub struct SyncHold(Arc<SyncGate>);

impl SyncHold {
  /// Whether a sync of the log waits for this hold by now.
  pub fn reached(&self) -> bool {
    self.0.reached()
  }
}

impl Drop for SyncHold {
  fn drop(&mut self) {
    self.0.open();
  }
}

/// Hold every later data sync of appended lines at `path`.
pub fn hold_append_syncs(store: &Store, path: &Path) -> SyncHold {
  let gate = Arc::<SyncGate>::default();
  store.write_faults.gate_syncs(path, Arc::clone(&gate));
  SyncHold(gate)
}

/// Hold every later record and metadata write after it handed its file to the background sync and before it queues its
/// job. [`SyncHold::reached`] tells that a write waits there.
pub fn hold_doc_jobs(store: &Store) -> SyncHold {
  let gate = Arc::<SyncGate>::default();
  store.write_faults.gate_doc_jobs(Arc::clone(&gate));
  SyncHold(gate)
}

/// How many waits for the disk are queued behind the sync of `path` that is under way: each comes from a task that
/// gave the control lock up.
pub fn queued_sync_waits(store: &Store, path: &Path) -> usize {
  store.append_syncs.queued(path)
}

/// Whether a task waits for the lock of a run that another one holds.
pub fn run_lock_waited(store: &Store, session_id: &str, run_id: &str) -> bool {
  store.run_locks.awaited(&(session_id.to_string(), run_id.to_string()))
}

/// Whether a task waits for the lock of a listener place that another one holds.
pub fn place_lock_waited(store: &Store, platform: &str, key: &str) -> bool {
  store.place_locks.awaited(&(platform.to_string(), key.to_string()))
}

/// Fail the data sync of appended lines at `path` `times` times with `errno`. The appended lines stay in the
/// file's page cache unconfirmed, as they would after a real fsync failure.
pub fn inject_append_sync_fault(
  store: &Store,
  path: &Path,
  times: usize,
  errno: i32,
) -> WriteFault {
  store.write_faults.install(Target::Sync { path: path.to_path_buf() }, times, errno)
}

impl Store {
  /// Turn the database's authority on when `CHARLIEBOT_TEST_DATABASE_DECIDES` is `1`: the way a test starts a server
  /// binary with the switch on. A build without `write-faults` does not have this function's body.
  pub(crate) fn test_database_authority(&self) -> StoreResult<()> {
    match std::env::var("CHARLIEBOT_TEST_DATABASE_DECIDES").as_deref() {
      Ok("1") => self.owed.enable(),
      Ok("0") | Err(std::env::VarError::NotPresent) => {}
      value => {
        return Err(crate::StoreError::new(format!(
          "CHARLIEBOT_TEST_DATABASE_DECIDES is neither 0 nor 1: {value:?}"
        )));
      }
    }
    Ok(())
  }

  /// Fail a chat-event append that an installed fault matches, before the event log is touched.
  pub(crate) fn fail_chat_append(
    &self,
    session_id: &str,
    event: &Value,
    path: &Path,
  ) -> StoreResult<()> {
    let write =
      Write::ChatAppend { session_id, event_type: event.get("type").and_then(Value::as_str) };
    injected(self.write_faults.decide(&write), path)
  }

  /// Fail a run-record write that an installed fault matches, before the record or its directory is touched.
  pub(crate) fn fail_run_record_write(&self, run: &RunRecord, path: &Path) -> StoreResult<()> {
    std::thread::sleep(self.write_faults.run_record_delay());
    injected(self.write_faults.decide(&Write::RunRecord { finished: run.ended_at.is_some() }), path)
  }
}

/// The error a failed write reports, shaped as the store's I/O errors are: the path, then the OS error.
fn injected(errno: Option<i32>, path: &Path) -> StoreResult<()> {
  match errno {
    Some(errno) => Err(path_error(path, io::Error::from_raw_os_error(errno))),
    None => Ok(()),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::event_types::stored_form;
  use crate::store::test_support::make_test_store;
  use crate::test_doubles::blank_run_record as run_record;
  use crate::{RunOutcome, RunOutcomeKind};
  use nix::errno::Errno;
  use serde_json::json;

  fn os_error_text(errno: i32) -> String {
    io::Error::from_raw_os_error(errno).to_string()
  }

  #[tokio::test]
  async fn chat_append_fault_fails_the_first_matching_appends_then_writes_through() {
    let (_home, store) = make_test_store();
    let errno = Errno::ENOSPC as i32;
    let fault = inject_chat_append_fault(&store, "run_finished", &["worker"], 2, errno);
    for _ in 0..2 {
      let error =
        store.append_chat_event("worker", json!({"type": "run_finished"})).await.unwrap_err();
      assert!(error.to_string().contains(&os_error_text(errno)), "{error}");
    }
    assert!(!store.chat_events_path("worker").exists());

    let written = store.append_chat_event("worker", json!({"type": "run_finished"})).await.unwrap();
    // The returned event carries its read-time index stamp; the stored history does not.
    assert_eq!(store.load_chat_events_sync("worker").unwrap(), vec![stored_form(&written)]);
    assert_eq!(fault.hits(), [Hit::Failed, Hit::Failed, Hit::Written]);
  }

  #[tokio::test]
  async fn chat_append_fault_leaves_other_types_sessions_and_stores_alone() {
    let (_home, store) = make_test_store();
    let (_other_home, other) = make_test_store();
    let fault = inject_chat_append_fault(&store, "run_finished", &["worker"], 5, Errno::EIO as i32);
    store.append_chat_event("worker", json!({"type": "user"})).await.unwrap();
    store.append_chat_event("manager", json!({"type": "run_finished"})).await.unwrap();
    other.append_chat_event("worker", json!({"type": "run_finished"})).await.unwrap();
    assert!(fault.hits().is_empty());
  }

  #[tokio::test]
  async fn dropping_the_guards_removes_both_kinds_of_fault() {
    let (_home, store) = make_test_store();
    let errno = Errno::ENOSPC as i32;
    let chat = inject_chat_append_fault(&store, "run_finished", &["worker"], 10, errno);
    let record = inject_run_record_write_fault(&store, false, 10, errno);
    assert!(store.append_chat_event("worker", json!({"type": "run_finished"})).await.is_err());
    drop(chat);
    drop(record);

    let guard = store.control_lock().await;
    store.register_run_locked(&guard, "worker", run_record("worker", "run-a"), None).await.unwrap();
    drop(guard);
    store.append_chat_event("worker", json!({"type": "run_finished"})).await.unwrap();
  }

  #[tokio::test]
  async fn run_record_fault_passes_non_finish_writes_and_fails_the_finish_once() {
    let (_home, store) = make_test_store();
    let errno = Errno::EIO as i32;
    let fault = inject_run_record_write_fault(&store, true, 1, errno);
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, "worker", run_record("worker", "run-a"), None).await.unwrap();
    assert!(fault.hits().is_empty());

    let error = store
      .record_finish_locked(guard, "worker", "run-a", RunOutcome::new(RunOutcomeKind::Failed))
      .await
      .unwrap_err();
    assert!(error.to_string().contains(&os_error_text(errno)), "{error}");
    assert!(store.read_run_sync("worker", "run-a").unwrap().unwrap().ended_at.is_none());

    let guard = store.control_lock().await;
    let finished = store
      .record_finish_locked(guard, "worker", "run-a", RunOutcome::new(RunOutcomeKind::Failed))
      .await
      .unwrap();
    assert!(finished.ended_at.is_some());
    assert_eq!(fault.hits(), [Hit::Failed, Hit::Written]);
  }

  #[tokio::test]
  async fn run_record_fault_without_the_finish_gate_fails_the_first_record_write() {
    let (_home, store) = make_test_store();
    let errno = Errno::ENOSPC as i32;
    let fault = inject_run_record_write_fault(&store, false, 1, errno);
    let guard = store.control_lock().await;
    let error = store
      .register_run_locked(&guard, "worker", run_record("worker", "run-a"), None)
      .await
      .unwrap_err();
    assert!(error.to_string().contains(&os_error_text(errno)), "{error}");
    assert!(store.read_run_sync("worker", "run-a").unwrap().is_none());

    store.register_run_locked(&guard, "worker", run_record("worker", "run-a"), None).await.unwrap();
    assert_eq!(fault.hits(), [Hit::Failed, Hit::Written]);
  }

  /// While a finish waits for its fsync the fact is visible and the record has no exit code: a gate counts the run as
  /// unfinished and a stop asks again once the record is written. A failed fsync leaves no finished-looking run, and
  /// the finish can be repeated.
  #[tokio::test(flavor = "multi_thread")]
  async fn a_finish_waiting_for_its_fsync_reads_as_unfinished_and_a_failed_one_leaves_no_end() {
    let (_home, store) = make_test_store();
    let store = Arc::new(store);
    let guard = store.control_lock().await;
    let mut record = run_record("worker", "run-a");
    record.pid = Some(1);
    store.register_run_locked(&guard, "worker", record, None).await.unwrap();
    drop(guard);
    let path = store.chat_events_path("worker");
    let finish = |store: Arc<Store>| {
      tokio::spawn(async move {
        let mut outcome = RunOutcome::new(RunOutcomeKind::Failed);
        outcome.exit_code = Some(143);
        store.record_finish("worker", "run-a", outcome).await
      })
    };
    let ended = || store.read_run_sync("worker", "run-a").unwrap().unwrap().ended_at;
    let finished = || store.run_has_terminal_outcome("worker", "run-a").unwrap();

    let fault = inject_append_sync_fault(&store, &path, 1, Errno::EIO as i32);
    assert!(finish(Arc::clone(&store)).await.unwrap().is_err());
    assert_eq!((ended(), finished()), (None, false));
    drop(fault);

    let hold = hold_append_syncs(&store, &path);
    let writing = finish(Arc::clone(&store));
    while !hold.reached() {
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(finished(), "the fact is visible during its sync");
    assert_eq!(ended(), None, "the record follows the fact");
    let blockers = store.run_blockers("worker").unwrap();
    assert_eq!(blockers[0].reason, "run run-a is finishing");
    assert!(store.outside_stop_continuable("worker", "run-a").unwrap());
    let stop = store.request_stop("worker", "run-a", "synthetic-stop");
    tokio::pin!(stop);
    tokio::select! {
      _ = &mut stop => panic!("the stop answered before the record"),
      () = async {
        while !run_lock_waited(&store, "worker", "run-a") {
          tokio::time::sleep(Duration::from_millis(5)).await;
        }
      } => {}
    }
    drop(hold);
    let stop = stop.await.unwrap();
    assert!(stop.stop_requested, "the stop saw the exit code 143 of the written record");
    writing.await.unwrap().unwrap();
    assert!(ended().is_some() && store.run_blockers("worker").unwrap().is_empty());
  }
}
