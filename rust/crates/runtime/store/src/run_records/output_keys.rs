//! The keys that a run's output names, kept on its record.

use super::require_run;
use crate::{Store, StoreResult};

impl Store {
  /// Add the keys that the run's output named to its record. A key the record holds already adds nothing, so a
  /// replayed line writes nothing.
  pub async fn record_output_keys(
    &self,
    session_id: &str,
    run_id: &str,
    keys: Vec<String>,
  ) -> StoreResult<()> {
    let since = self.refusals();
    let run_lock = self.run_lock(session_id, run_id).await;
    let mut run = require_run(self, session_id, run_id)?;
    let held = run.output_keys.len();
    for key in keys {
      if !run.output_keys.contains(&key) {
        run.output_keys.push(key);
      }
    }
    if run.output_keys.len() > held {
      self.write_run_record(session_id, &run)?;
    }
    drop(run_lock);
    self.wait_written(since)
  }
}
