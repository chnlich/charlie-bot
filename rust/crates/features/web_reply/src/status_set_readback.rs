//! The CLI's post-write read-back of `status set`: after the set posts, the stored status is read back through the
//! status route and must match the status table the set wrote. A mismatch fails the command.

use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::response::field;
use charliebot_core::event_types;
use serde_json::{Map, Value, json};

use crate::login_wait;
use crate::route_paths::STATUS_PATH;
use crate::status_record::{
  CONFIRMED_AT_FIELD, GOAL_FIELD, KEEP_IMPROVING, NOW_FIELD, QUOTA_PACED, REMAINING_FIELD,
  UPDATED_AT_FIELD, WAITING_FIELD,
};

/// The stored-table projection of a status payload: the fields the store keeps, each waiting item reduced to the
/// fields a stored item carries. A status read adds `item_id`, `shown_since`, click marks and `login_target`
/// to each item, and drops an item whose login wait the host catalog answers, so the projection skips the items a
/// login link can hide; the server's own read-back verifies those.
fn stored_projection(status: &Value) -> Value {
  const ITEM_FIELDS: [&str; 6] = ["text", "context", "link", "kind", "since", "since_exact"];
  let mut projected = Map::new();
  for name in [
    GOAL_FIELD,
    KEEP_IMPROVING,
    QUOTA_PACED,
    NOW_FIELD,
    REMAINING_FIELD,
    WAITING_FIELD,
    UPDATED_AT_FIELD,
    CONFIRMED_AT_FIELD,
  ] {
    projected.insert(name.to_string(), status.get(name).cloned().unwrap_or(Value::Null));
  }
  let waiting = status
    .get(WAITING_FIELD)
    .and_then(Value::as_array)
    .map(|items| {
      Value::Array(
        items
          .iter()
          .filter(|item| {
            let link = item.get("link").and_then(Value::as_str);
            login_wait::login_target_name(link).is_none()
              && login_wait::sudo_target_id(link).is_none()
          })
          .map(|item| {
            let mut kept = Map::new();
            for name in ITEM_FIELDS {
              if let Some(value) = item.get(name) {
                kept.insert(name.to_string(), value.clone());
              }
            }
            Value::Object(kept)
          })
          .collect(),
      )
    })
    .unwrap_or_else(|| json!([]));
  projected.insert(WAITING_FIELD.to_string(), waiting);
  Value::Object(projected)
}

/// Re-read the stored status of `session_id` after a set and fail when the stored table does not match `written`, the
/// status payload the set returned.
pub(crate) fn verify_status_readback(session_id: &str, written: &Value) -> Result<(), CliExit> {
  let readback =
    client::get(STATUS_PATH, Some(vec![("session_id".to_string(), session_id.to_string())]))?;
  let stored = field(&readback, event_types::WEB_STATUS)?;
  if stored.is_null() || stored_projection(stored) != stored_projection(written) {
    return Err(CliExit::error(
      "the stored status does not match what the set wrote: the write's read-back diverged",
    ));
  }
  Ok(())
}
