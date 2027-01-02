//! The registration body of the schedule-trigger route. The watch entries stay JSON values: an entry's shape depends on
//! its target kind (a local or remote pid, or a Slurm job), and the wake reads each shape by its keys.

use charliebot_triggers::triggers::{DELAY_SECONDS_FIELD, WATCH_TARGETS_FIELD};
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use serde_json::Value;

use crate::commands::request_body::entry_if_some;

/// One trigger registration: a delay with a message, or a delay with the watch targets that fire it early.
pub struct TriggerRequest<'a> {
  pub session_id: &'a str,
  pub delay_seconds: i64,
  pub message: &'a str,
  pub watch_targets: Option<Vec<Value>>,
  /// The delegate body of `delegate --when`, which the server starts when the watched command exits 0.
  pub delegate: Option<&'a Value>,
}

impl Serialize for TriggerRequest<'_> {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(None)?;
    map.serialize_entry("session_id", self.session_id)?;
    map.serialize_entry(DELAY_SECONDS_FIELD, &self.delay_seconds)?;
    map.serialize_entry("message", self.message)?;
    entry_if_some(&mut map, WATCH_TARGETS_FIELD, &self.watch_targets)?;
    entry_if_some(&mut map, "delegate", &self.delegate)?;
    map.end()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_triggers::triggers;
  use serde_json::{json, to_value};

  #[test]
  fn each_key_is_the_name_the_trigger_route_reads() {
    let body = to_value(TriggerRequest {
      session_id: "s",
      delay_seconds: 60,
      message: "m",
      watch_targets: Some(vec![json!({ "kind": "local_pid" })]),
      delegate: None,
    })
    .unwrap();
    let keys: Vec<&str> = body.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
      keys,
      ["session_id", triggers::DELAY_SECONDS_FIELD, "message", triggers::WATCH_TARGETS_FIELD]
    );
  }
}
