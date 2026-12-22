//! The request bodies of the `session` verbs. Each struct is one POST or PATCH body, and its entries are written in the
//! order the server route reads them. A key that a server constant names is written from that constant; the test below
//! holds each key to its constant.

use charliebot_core::event_types::{NO_WAKE, REQUEST_ID};
use charliebot_store::metadata::{BACKEND_FIELD, TASK_PARENT_ID_FIELD};
use charliebot_tasks::routes::SESSION_MESSAGE_TARGET_SESSION_ID_FIELD;
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use serde_json::Value;

use crate::commands::request_body::entry_if_some;

/// `POST /api/sessions`: a metadata-only session, or a v2 task create when `parent` is set.
pub struct CreateRequest<'a> {
  pub name: Option<&'a str>,
  pub backend: Option<&'a str>,
  pub task: Option<Value>,
  pub parent: Option<&'a str>,
  pub profile: Option<&'a str>,
  pub request_id: Option<String>,
}

impl Serialize for CreateRequest<'_> {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(None)?;
    entry_if_some(&mut map, "name", &self.name)?;
    entry_if_some(&mut map, BACKEND_FIELD, &self.backend)?;
    entry_if_some(&mut map, "task", &self.task)?;
    entry_if_some(&mut map, TASK_PARENT_ID_FIELD, &self.parent)?;
    entry_if_some(&mut map, "profile", &self.profile)?;
    entry_if_some(&mut map, REQUEST_ID, &self.request_id)?;
    map.end()
  }
}

/// `POST` of a session's group name.
#[derive(Serialize)]
pub struct GroupRequest<'a> {
  pub group: &'a str,
}

/// `POST /api/sessions/{session_id}/retry`.
#[derive(Serialize)]
pub struct RetryRequest<'a> {
  pub request_id: String,
  pub run_id: &'a str,
}

/// `POST /api/sessions/{session_id}/task-inputs/acknowledge`.
#[derive(Serialize)]
pub struct AcknowledgeRequest<'a> {
  pub request_id: String,
  pub input_ids: Vec<String>,
  pub note: &'a str,
}

/// `POST /api/sessions/{session_id}/cancel`.
#[derive(Serialize)]
pub struct CancelRequest<'a> {
  pub request_id: String,
  pub reason: &'a str,
}

/// `PATCH /api/sessions/{session_id}`, setting who approves the task.
#[derive(Serialize)]
pub struct SetApproverRequest<'a> {
  pub approver: &'a str,
}

/// `PATCH /api/sessions/{session_id}`, moving the task under a new parent.
pub struct ReparentRequest<'a> {
  pub parent: &'a str,
}

impl Serialize for ReparentRequest<'_> {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(Some(1))?;
    map.serialize_entry(TASK_PARENT_ID_FIELD, self.parent)?;
    map.end()
  }
}

/// `POST /api/internal/session-message`. `no_wake` is sent only when set.
pub struct SendRequest<'a> {
  pub target_session_id: &'a str,
  pub content: &'a str,
  pub no_wake: bool,
}

impl Serialize for SendRequest<'_> {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(None)?;
    map.serialize_entry(SESSION_MESSAGE_TARGET_SESSION_ID_FIELD, self.target_session_id)?;
    map.serialize_entry("content", self.content)?;
    if self.no_wake {
      map.serialize_entry(NO_WAKE, &true)?;
    }
    map.end()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_core::event_types;
  use charliebot_tasks::routes as task_routes;
  use serde_json::to_value;

  fn keys(value: &Value) -> Vec<&str> {
    value.as_object().expect("a request body is an object").keys().map(String::as_str).collect()
  }

  #[test]
  fn each_rename_is_the_key_the_server_constant_names() {
    let send =
      to_value(SendRequest { target_session_id: "s", content: "c", no_wake: true }).unwrap();
    assert_eq!(
      keys(&send),
      [task_routes::SESSION_MESSAGE_TARGET_SESSION_ID_FIELD, "content", event_types::NO_WAKE]
    );
    let reparent = to_value(ReparentRequest { parent: "p" }).unwrap();
    assert_eq!(keys(&reparent), [charliebot_store::metadata::TASK_PARENT_ID_FIELD]);
    let retry = to_value(RetryRequest { request_id: "r".to_string(), run_id: "run" }).unwrap();
    assert_eq!(keys(&retry), [event_types::REQUEST_ID, event_types::RUN_ID]);
    let approver = to_value(SetApproverRequest { approver: "user" }).unwrap();
    assert_eq!(keys(&approver), [charliebot_store::metadata::APPROVER_FIELD]);
    let acknowledge =
      to_value(AcknowledgeRequest { request_id: "r".to_string(), input_ids: vec![], note: "" })
        .unwrap();
    assert_eq!(keys(&acknowledge), [event_types::REQUEST_ID, event_types::INPUT_IDS, "note"]);
  }
}
