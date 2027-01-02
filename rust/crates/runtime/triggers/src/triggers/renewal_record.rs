//! The renewal record of a watch: the interval between its liveness checks, and the lock under which every trigger
//! file is written, so that a renewal stamped in a file never undoes a cancel.

use std::io;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use charliebot_store::metadata::UtcDateTime;
use charliebot_store::trigger_files::{self, PendingTrigger, TriggerStatus};
use time::Duration;

use super::wait_limits::MAX_TRIGGER_DELAY_SECONDS;

/// The renewal state of one trigger manager.
#[derive(Clone)]
pub(super) struct RenewalState {
  /// The longest a watch waits between liveness checks.
  pub(super) check_interval: Duration,
  /// Held by every trigger-file write. A renewal reads and rewrites its file under it, so a renewal never puts a
  /// cancelled trigger back to pending.
  record_lock: Arc<StdMutex<()>>,
}

impl RenewalState {
  pub(super) fn new() -> Self {
    Self {
      check_interval: Duration::seconds(MAX_TRIGGER_DELAY_SECONDS),
      record_lock: Arc::new(StdMutex::new(())),
    }
  }

  /// One trigger file written under the record lock. It blocks, so the caller runs it on a blocking thread.
  pub(super) fn write_trigger(
    &self,
    session_dir: &Path,
    trigger: &PendingTrigger,
  ) -> anyhow::Result<()> {
    let _guard = self.record_lock.lock().expect("trigger record lock is not poisoned");
    trigger_files::write_trigger(session_dir, trigger)
  }

  /// One renewal stamped in the trigger file at `path`: the read, the pending check and the write run under the
  /// record lock, so a cancel that lands first stays cancelled. Returns the number of renewals the file then holds,
  /// or `None` for a trigger that is gone or no longer pending. It blocks, like `write_trigger`.
  pub(super) fn stamp_renewal(
    &self,
    path: &Path,
    session_dir: &Path,
    renewed_at: UtcDateTime,
  ) -> anyhow::Result<Option<usize>> {
    let _guard = self.record_lock.lock().expect("trigger record lock is not poisoned");
    let mut stored = match trigger_files::read_trigger(path) {
      Ok(stored) => stored,
      Err(error) if is_not_found(&error) => return Ok(None),
      Err(error) => return Err(error),
    };
    if stored.status != TriggerStatus::Pending {
      return Ok(None);
    }
    stored.renewed_at.push(renewed_at);
    trigger_files::write_trigger(session_dir, &stored)?;
    Ok(Some(stored.renewed_at.len()))
  }
}

/// What the cancel of a trigger found in its file.
pub(super) enum CancelRecord {
  Cancelled,
  /// The trigger's delegate start was claimed, so nothing is changed.
  Claimed,
  NotPending,
}

impl RenewalState {
  /// Claims the delegate start of the pending trigger at `path`, in one step with the cancel below. Returns the claimed
  /// record, or `None` for a trigger that is gone or no longer pending. A repeat returns the record already claimed.
  pub(super) fn claim_delegate(
    &self,
    path: &Path,
    session_dir: &Path,
  ) -> anyhow::Result<Option<PendingTrigger>> {
    let _guard = self.record_lock.lock().expect("trigger record lock is not poisoned");
    let mut stored = match trigger_files::read_trigger(path) {
      Ok(stored) => stored,
      Err(error) if is_not_found(&error) => return Ok(None),
      Err(error) => return Err(error),
    };
    if stored.status != TriggerStatus::Pending {
      return Ok(None);
    }
    if stored.delegate_claimed_at.is_none() {
      stored.delegate_claimed_at = Some(UtcDateTime::now());
      trigger_files::write_trigger(session_dir, &stored)?;
    }
    Ok(Some(stored))
  }

  /// Saves the pending trigger at `path` as cancelled, unless its delegate start was claimed.
  pub(super) fn cancel_unclaimed(
    &self,
    path: &Path,
    session_dir: &Path,
  ) -> anyhow::Result<CancelRecord> {
    let _guard = self.record_lock.lock().expect("trigger record lock is not poisoned");
    let mut stored = trigger_files::read_trigger(path)?;
    if stored.status != TriggerStatus::Pending {
      return Ok(CancelRecord::NotPending);
    }
    if stored.delegate_claimed_at.is_some() {
      return Ok(CancelRecord::Claimed);
    }
    stored.status = TriggerStatus::Cancelled;
    trigger_files::write_trigger(session_dir, &stored)?;
    Ok(CancelRecord::Cancelled)
  }
}

/// Whether a trigger-file read failed because the file is gone.
pub(super) fn is_not_found(error: &anyhow::Error) -> bool {
  error.downcast_ref::<io::Error>().is_some_and(|io_error| io_error.kind() == ErrorKind::NotFound)
}
