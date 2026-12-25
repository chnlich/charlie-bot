//! The open run of a turn when a session's backend was switched. Its commands keep resolving through its run
//! record, because the session's recorded member belongs to the selection it left.

use serde_json::Value;

use crate::metadata::SessionMetadata;
use crate::run_records::RunRecord;
use crate::{Store, StoreResult};

const SWITCHED_RUN_ID: &str = "backend_switch_run_id";

impl Store {
  /// Only the run already open at the switch can use its previous selection.
  pub fn run_at_backend_switch(&self, meta: &SessionMetadata) -> StoreResult<Option<RunRecord>> {
    let Some(id) = meta.extra(SWITCHED_RUN_ID).and_then(Value::as_str) else { return Ok(None) };
    Ok(self.read_run_sync(&meta.id, id)?.filter(|run| run.ended_at.is_none()))
  }

  /// Record the open run on `meta`, or clear an earlier record when no run is open. A turn's run is open before its
  /// process launches. Unstarted runs sort first, so a started run wins over a queued one.
  pub(crate) fn record_run_at_backend_switch(&self, meta: &mut SessionMetadata) -> StoreResult<()> {
    let open =
      self.list_run_records_sync(&meta.id)?.into_iter().rev().find(|run| run.ended_at.is_none());
    if let Some(run) = open {
      meta.set_extra(SWITCHED_RUN_ID, Value::String(run.id));
    } else {
      meta.extra.remove(SWITCHED_RUN_ID);
    }
    Ok(())
  }
}
