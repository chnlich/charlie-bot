//! The request check of a delegation whose request id already names a child. A replay carries the backend and the spec
//! the child was created with; a request that differs in either starts nothing, and the refusal names what differs.

use charliebot_store::metadata::{SessionMetadata, TaskSpec};
use charliebot_store::{StoreResult, task_spec_hash};

/// The 409 detail for a request whose backend or spec differs from the child its id names, or `None` when both match.
/// `backend` is the backend the request resolves to: its `--backend`, or the one the server chooses without it. A child
/// with no stored spec matches no request.
pub(crate) fn replay_mismatch_detail(
  child: &SessionMetadata,
  request_id: &str,
  backend: &str,
  spec: &TaskSpec,
  state: &str,
) -> StoreResult<Option<String>> {
  let mut differing = Vec::new();
  if child.backend != backend {
    differing.push("backend");
  }
  let stored = child.task.as_ref().map(task_spec_hash).transpose()?;
  if stored.as_deref() != Some(task_spec_hash(spec)?.as_str()) {
    differing.push("spec");
  }
  if differing.is_empty() {
    return Ok(None);
  }
  Ok(Some(format!(
    "delegated child {} ({state}) holds request id {request_id} with a different {}; the new request was not started. \
     Wait for the child if it is open, or pass a new --request-id to delegate the new request as a new worker.",
    child.id,
    differing.join(" and ")
  )))
}
