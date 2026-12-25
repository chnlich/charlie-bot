//! The loop's restart-safe position and end: where a controller run resumes, the final report that lands
//! once by its stable id, and the reason a loop with no recorded iteration count ends.

use charliebot_services::sequence::SequenceTree;
use charliebot_store::control_events;
use serde_json::{Value, json};

/// Where a controller run starts in its loop. A new loop starts at the default.
pub struct Resume {
  /// An earlier server ran the loop, so the loop's worktree may already be there.
  pub taken_over: bool,
  /// The first iteration to run, from 1.
  pub iteration: i64,
  /// The attempt of that iteration.
  pub attempt: i64,
  /// The summaries of the iterations before it.
  pub summaries: Vec<String>,
  /// The iteration count was never recorded, so the loop ends after `LoopSpec::iterations`, blocked.
  pub uncounted: bool,
}

impl Default for Resume {
  fn default() -> Self {
    Self { taken_over: false, iteration: 1, attempt: 0, summaries: Vec::new(), uncounted: false }
  }
}

/// The reason a loop ends with when its state records no iteration count.
pub(crate) const UNCOUNTED_REASON: &str = "the loop started under a server version that did not record its iteration count, \
  so it ends after the iteration that was running at the restart";

/// The stable id of a loop's final report event.
pub(crate) fn final_report_id(session_id: &str, loop_id: i64) -> String {
  control_events::stable_task_id(Some(session_id), &format!("improve:{loop_id}:final-report"))
}

/// Delivers a loop's final report unless an earlier server already did.
pub(crate) async fn deliver_final_report(
  tree: &dyn SequenceTree,
  session_id: &str,
  loop_id: i64,
  mut report: Value,
) -> anyhow::Result<()> {
  let id = final_report_id(session_id, loop_id);
  if tree.successor_event(session_id, &id)?.is_none() {
    report["id"] = json!(id);
    tree.deliver_to_successor(session_id, report).await?;
  }
  Ok(())
}
