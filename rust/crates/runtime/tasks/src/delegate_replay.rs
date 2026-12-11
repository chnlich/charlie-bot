//! The spec check of a delegation whose request id already names a child. A replay carries the spec the child was
//! created with; any other spec starts nothing, and the refusal says so.

use charliebot_store::metadata::{SessionMetadata, TaskSpec};
use charliebot_store::{StoreResult, task_spec_hash};

/// The 409 detail for a request whose spec differs from the stored spec of the child its id names, or `None` when the
/// spec matches. A child with no stored spec matches no request.
pub(crate) fn spec_mismatch_detail(
  child: &SessionMetadata,
  request_id: &str,
  spec: &TaskSpec,
  state: &str,
) -> StoreResult<Option<String>> {
  let stored = child.task.as_ref().map(task_spec_hash).transpose()?;
  if stored.as_deref() == Some(task_spec_hash(spec)?.as_str()) {
    return Ok(None);
  }
  Ok(Some(format!(
    "delegated child {} ({state}) holds request id {request_id} with a different spec; the new spec was not started. \
     Wait for the child if it is open, or pass a new --request-id to delegate the new spec as a new worker.",
    child.id
  )))
}
