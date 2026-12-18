//! The live close requests a task still owns after a concurrent reopen.

use charliebot_core::event_types;
use charliebot_store::TaskFacts;
use charliebot_store::compact::CompactValue;

/// Whether the saved request is still pending after the close path reacquires the control lock.
pub(super) fn is_pending(task: &TaskFacts, request_id: &str, owner_run_id: &str) -> bool {
  task.close_requests.iter().any(|request| {
    request.get(event_types::REQUEST_ID).and_then(CompactValue::as_str) == Some(request_id)
      && request.get(event_types::OWNER_RUN_ID).and_then(CompactValue::as_str) == Some(owner_run_id)
  })
}
