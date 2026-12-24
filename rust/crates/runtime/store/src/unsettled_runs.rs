//! Each session's unsettled run records (those with no `ended_at`), kept until a run-record write of the session.
//!
//! An activity verdict reads no other run record. The verdict is derived again when the session's history grows or when
//! it judges a process through `/proc`, and neither changes a run record. So a derivation at an unchanged run-record
//! generation reads no run file. A session whose runs all ended keeps an empty list.
//!
//! "Unchanged" means that the session's run-record generation has not moved. Every
//! run-record write of this process moves it, and so does the store's `invalidate_cache`, which a caller runs after
//! it changes a session's files by another route. A run file edited outside both is not seen until one of them runs.
//!
//! The switch `USE_UNSETTLED_RUNS_MEMO` turns the memo off, and each derivation then lists the session's run records.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use charliebot_core::env_switch;

use crate::run_record::RunRecord;

/// The environment switch for the memo.
const USE_UNSETTLED_RUNS_MEMO: &str = "USE_UNSETTLED_RUNS_MEMO";

/// The switch, read once per process.
fn enabled() -> bool {
  static ENABLED: OnceLock<bool> = OnceLock::new();
  *ENABLED.get_or_init(|| env_switch::on_unless_off(USE_UNSETTLED_RUNS_MEMO))
}

/// One session's list, with the run-record generation read before its listing.
struct Listed {
  records_gen: u64,
  runs: Arc<Vec<RunRecord>>,
}

/// The lists of the sessions that have been asked for.
#[derive(Default)]
pub(crate) struct UnsettledRuns(Mutex<HashMap<String, Listed>>);

impl UnsettledRuns {
  /// The session's run records with no `ended_at`, at the run-record generation `records_gen` that the caller read
  /// before this call. `list` reads all the session's run records, in the order the answer keeps.
  pub(crate) fn of<E>(
    &self,
    session_id: &str,
    records_gen: u64,
    list: impl FnOnce() -> Result<Vec<RunRecord>, E>,
  ) -> Result<Arc<Vec<RunRecord>>, E> {
    let lock = || self.0.lock().expect("unsettled runs mutex is not poisoned");
    if enabled()
      && let Some(listed) = lock().get(session_id)
      && listed.records_gen == records_gen
    {
      return Ok(Arc::clone(&listed.runs));
    }
    let mut runs = list()?;
    runs.retain(|run| run.ended_at.is_none());
    let runs = Arc::new(runs);
    if enabled() {
      lock().insert(session_id.to_string(), Listed { records_gen, runs: Arc::clone(&runs) });
    }
    Ok(runs)
  }
}
