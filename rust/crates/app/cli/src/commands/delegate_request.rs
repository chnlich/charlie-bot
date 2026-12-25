//! The request bodies of `POST /api/internal/delegate`: a worker spawn, and a bound task that names an existing task.
//! Entries are written in the order the server route reads them. A key that a server constant names is written from
//! that constant; the test below holds each key to its constant.

use charliebot_core::event_types::{DELEGATE_INVOCATION, REQUEST_ID};
use charliebot_store::metadata::{
  BACKEND_FIELD, BASE_BRANCH_FIELD, FORCE_PUSH_BRANCH_FIELD, KEEP_WORKTREE_FIELD, REPO_PATH_FIELD,
  TASK_TYPE_FIELD,
};
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};

use crate::commands::request_body::entry_if_some;

/// The spawn's task invocation, which the server records with the run.
#[derive(Serialize)]
pub struct DelegateInvocation<'a> {
  pub task_type: &'a str,
  pub repo_path: Option<&'a str>,
  pub base_branch: Option<&'a str>,
  pub task_spec_file: &'a str,
  /// This verb never sends a reviewer context file. The key stays present, as `null`, for the server's reader.
  pub reviewer_context_file: Option<&'a str>,
  pub keep_worktree: bool,
  pub backend: Option<&'a str>,
}

/// A worker spawn. The optional fields are sent only when the caller set them.
pub struct SpawnRequest<'a> {
  pub needs_images: bool,
  pub session_id: &'a str,
  pub description: &'a str,
  pub keep_worktree: bool,
  pub task_type: &'a str,
  pub invocation: DelegateInvocation<'a>,
  pub base_branch: Option<&'a str>,
  pub backend: Option<&'a str>,
  pub repo_path: Option<&'a str>,
  pub request_id: Option<&'a str>,
  pub force_push_branch: Option<&'a str>,
}

impl Serialize for SpawnRequest<'_> {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(None)?;
    map.serialize_entry("session_id", self.session_id)?;
    map.serialize_entry("description", self.description)?;
    map.serialize_entry(KEEP_WORKTREE_FIELD, &self.keep_worktree)?;
    if self.needs_images {
      map.serialize_entry(charliebot_tasks::routes::DELEGATE_NEEDS_IMAGES_FIELD, &true)?;
    }
    map.serialize_entry(TASK_TYPE_FIELD, self.task_type)?;
    map.serialize_entry(DELEGATE_INVOCATION, &self.invocation)?;
    entry_if_some(&mut map, BASE_BRANCH_FIELD, &self.base_branch)?;
    entry_if_some(&mut map, BACKEND_FIELD, &self.backend)?;
    entry_if_some(&mut map, REPO_PATH_FIELD, &self.repo_path)?;
    entry_if_some(&mut map, REQUEST_ID, &self.request_id)?;
    entry_if_some(&mut map, FORCE_PUSH_BRANCH_FIELD, &self.force_push_branch)?;
    map.end()
  }
}

/// A bound task: the session and its note name an existing task, and the server binds the delegate to it.
#[derive(Serialize)]
pub struct BoundTaskRequest<'a> {
  pub session_id: &'a str,
  pub description: &'a str,
  pub bound_task: &'a str,
  /// Sent only when the caller set it, so a round dispatched without the parameter has no grant.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub force_push_branch: Option<&'a str>,
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_core::event_types;
  use charliebot_store::metadata::{
    BACKEND_FIELD, BASE_BRANCH_FIELD, KEEP_WORKTREE_FIELD, REPO_PATH_FIELD, TASK_TYPE_FIELD,
  };
  use charliebot_tasks::routes as task_routes;
  use serde_json::{Value, to_value};

  fn keys(value: &Value) -> Vec<&str> {
    value.as_object().expect("a request body is an object").keys().map(String::as_str).collect()
  }

  #[test]
  fn each_spawn_key_is_the_name_the_server_constant_gives() {
    let invocation = DelegateInvocation {
      task_type: "implement",
      repo_path: None,
      base_branch: None,
      task_spec_file: "spec.md",
      reviewer_context_file: None,
      keep_worktree: false,
      backend: None,
    };
    let spawn = SpawnRequest {
      session_id: "s",
      description: "d",
      keep_worktree: false,
      task_type: "implement",
      invocation,
      base_branch: Some("main"),
      backend: Some("b"),
      repo_path: Some("/r"),
      request_id: Some("q"),
      needs_images: true,
      force_push_branch: Some("b"),
    };
    let body = to_value(spawn).unwrap();
    assert_eq!(
      keys(&body),
      [
        "session_id",
        "description",
        KEEP_WORKTREE_FIELD,
        task_routes::DELEGATE_NEEDS_IMAGES_FIELD,
        TASK_TYPE_FIELD,
        event_types::DELEGATE_INVOCATION,
        BASE_BRANCH_FIELD,
        BACKEND_FIELD,
        REPO_PATH_FIELD,
        event_types::REQUEST_ID,
        FORCE_PUSH_BRANCH_FIELD,
      ]
    );
    assert_eq!(
      keys(&body[event_types::DELEGATE_INVOCATION]),
      [
        TASK_TYPE_FIELD,
        REPO_PATH_FIELD,
        BASE_BRANCH_FIELD,
        task_routes::DELEGATE_TASK_SPEC_FILE_FIELD,
        task_routes::DELEGATE_REVIEWER_CONTEXT_FILE_FIELD,
        KEEP_WORKTREE_FIELD,
        BACKEND_FIELD,
      ]
    );
  }
}
