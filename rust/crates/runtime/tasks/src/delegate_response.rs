//! The ids that a delegate response names. Each client of `routes::DELEGATE_PATH` that reports the started worker reads
//! them here.

use charliebot_core::event_types;
use serde_json::Value;

/// The child session and the work run that a delegate started.
pub struct DelegatedWorker<'a> {
  pub session_id: &'a str,
  pub run_id: &'a str,
}

/// Reads both ids from a delegate response. A missing, non-string or empty id is an error that names its field.
pub fn read(response: &Value) -> Result<DelegatedWorker<'_>, String> {
  let id = |field: &str| {
    response
      .get(field)
      .and_then(Value::as_str)
      .filter(|id| !id.is_empty())
      .ok_or_else(|| format!("the delegate response carries no {field}"))
  };
  Ok(DelegatedWorker { session_id: id("session_id")?, run_id: id(event_types::RUN_ID)? })
}
