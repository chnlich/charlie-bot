//! Each session's newest run that records a backend, as
//! [`crate::Store::latest_run_backend`] keeps it.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use crate::metadata::UtcDateTime;
use crate::run_record::{RunRecord, run_sort_key};

/// The newest run that records a backend: its `(started_at, id)` key and that backend.
pub(crate) type NewestBackend = Option<((UtcDateTime, String), String)>;

/// Each session's [`NewestBackend`], kept once read. The walk behind it stats every run record,
/// which takes seconds on a long-lived session whose files left the page cache. An
/// entry stays current because every run-record write reaches [`NewestBackends::wrote`] and every
/// change that names no record reaches [`NewestBackends::forget`], both after the session's records
/// generation moved.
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

  pub(crate) fn lock(&self) -> MutexGuard<'_, HashMap<String, NewestBackend>> {
    self.0.lock().expect("newest backends mutex is not poisoned")
  }
}
