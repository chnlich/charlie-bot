//! The open ends of runs. A run's end is open from its start until its outside-stop decision is
//! taken, because that decision may start the run's continuation. A driver that awaits a run's
//! terminal fact waits until no end of the run is open, so the outcome it judges has its
//! continuation beside it.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use super::model::*;

/// Keeps one end of a run open until it drops. An end that stops early, by a failure or a
/// cancellation, drops the guard as well.
pub(super) struct RunEndGuard {
  launches: Arc<Mutex<LaunchState>>,
  key: LaunchKey,
}

impl Drop for RunEndGuard {
  fn drop(&mut self) {
    let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
    let open = state.ends_open.get_mut(&self.key).expect("an open run end is counted");
    *open -= 1;
    if *open == 0 {
      state.ends_open.remove(&self.key);
    }
  }
}

impl TaskExecutionAdapter {
  /// Opens one end of a run until the returned guard drops.
  pub(super) fn open_run_end(&self, session_id: &str, run_id: &str) -> RunEndGuard {
    let key = (session_id.to_string(), run_id.to_string());
    let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
    *state.ends_open.entry(key.clone()).or_insert(0) += 1;
    RunEndGuard { launches: Arc::clone(&self.launches), key }
  }

  /// The session's runs with an open end. A replay takes this set between its read of the outcomes and its listing of
  /// the records: a run outside it, with an outcome read before, has nothing left to write in this process's end of it.
  pub(crate) fn open_run_ends(&self, session_id: &str) -> HashSet<String> {
    let state = self.launches.lock().expect("task execution launch state is not poisoned");
    state.ends_open.keys().filter(|key| key.0 == session_id).map(|key| key.1.clone()).collect()
  }

  /// Whether an end of the run is open.
  pub(super) fn run_end_open(&self, session_id: &str, run_id: &str) -> bool {
    let key = (session_id.to_string(), run_id.to_string());
    self
      .launches
      .lock()
      .expect("task execution launch state is not poisoned")
      .ends_open
      .contains_key(&key)
  }
}
