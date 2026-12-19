//! Copied-home gate for improve loop recovery.

use charliebot_services::sequence::SequenceTree;

/// Whether a loop child has a run from another home. A copied loop state is reconciled before ordinary recovery
/// reaches its iteration records, so the loop must leave those records and its report untouched too.
pub(crate) fn child_has_foreign_run(
  tree: &dyn SequenceTree,
  child_id: &str,
) -> anyhow::Result<bool> {
  let mut has_foreign_run = false;
  for run in tree.list_run_records_sync(child_id)? {
    if tree.skip_foreign_run(child_id, &run)? {
      has_foreign_run = true;
    }
  }
  Ok(has_foreign_run)
}
