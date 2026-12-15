//! The refusal of a user message to a cold-read worker.

use charliebot_core::event_types;
use charliebot_store::metadata::{SessionMetadata, TaskType};
use charliebot_store::{StoreError, StoreResult};

/// Refuses a user message to a cold-read worker in every state. A cold read reads one page and answers fixed
/// questions, so new work goes through the parent manager session that the reason names.
pub(crate) fn refuse_user_message(meta: &SessionMetadata, event_type: &str) -> StoreResult<()> {
  let cold_read = meta.task.as_ref().and_then(|task| task.task_type) == Some(TaskType::ColdRead);
  if event_type == event_types::USER && cold_read {
    return Err(StoreError::forbidden(format!(
      "cold-read worker task {} reads one page and answers fixed questions, and takes no messages; new work goes \
       through its parent manager session",
      meta.id
    )));
  }
  Ok(())
}
