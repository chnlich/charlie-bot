//! A run's finish as a whole operation: the locks it takes around [`Store::record_finish_locked`].

use super::require_run;
use crate::run_record::RunRecord;
use crate::{RunOutcome, Store, StoreResult};

impl Store {
  /// Record a run's finish under its run lock and the control lock, and wait until the fact is on disk. A finish
  /// already recorded in full takes no control lock: the record was written after its fact reached the disk, and while
  /// the database decides it waits here for the commit of both.
  pub async fn record_finish(
    &self,
    session_id: &str,
    run_id: &str,
    outcome: RunOutcome,
  ) -> StoreResult<RunRecord> {
    // Fold the run facts and the first finish's inputs outside the control lock, which then reads them warm.
    let since = self.refusals();
    let facts = self.node_state(session_id)?;
    let run_lock = self.run_lock(session_id, run_id).await;
    let run = require_run(self, session_id, run_id)?;
    if run.ended_at.is_some()
      && facts.runs.terminal_outcome(run_id)?.is_some()
      && run.input_event_ids == self.first_finish_input_ids(session_id, run_id)?
    {
      drop(run_lock);
      self.wait_written(since)?;
      return Ok(run);
    }
    let guard = self.control_lock_with_facts(&[session_id]).await?;
    self.record_finish_locked(guard, session_id, run_id, outcome).await
  }
}
