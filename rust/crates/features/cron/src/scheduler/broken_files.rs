//! The notice of a task file that stops loading: one error in the session that the file names, else in the default
//! manager's, and that session marked unread and woken. What was already told lives in this memory alone.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use charliebot_core::event_types;
use charliebot_store::metadata::UtcDateTime;
use charliebot_tasks::task_runtime::TaskRuntime;
use serde_json::{Value, json};

use super::wake_input::{admit_wake, dispatch_wake};
use crate::config::ScheduledTaskError;
use crate::default_manager::default_manager_session_id;
use crate::error_chain::chain_text;
use crate::loader::read_task_file;

/// The broken task files of the last tick, by path, each with whether its notice was posted.
#[derive(Clone, Default)]
pub(super) struct BrokenFiles(Arc<Mutex<HashMap<String, bool>>>);

impl BrokenFiles {
  /// Takes one tick's load errors and posts the notice of each file that was broken at the previous tick too and has
  /// none yet. A file caught in the middle of a write is whole at the next tick and is never told. A notice that
  /// cannot be posted is logged and tried again at the next tick.
  pub(super) async fn tell(&self, tasks: &TaskRuntime, errors: &[ScheduledTaskError]) {
    let due: Vec<&ScheduledTaskError> = {
      let mut seen = self.0.lock().expect("broken files mutex is not poisoned");
      seen.retain(|path, _| errors.iter().any(|error| error.path == *path));
      let due = errors.iter().filter(|error| seen.get(&error.path) == Some(&false)).collect();
      for error in errors {
        seen.entry(error.path.clone()).or_insert(false);
      }
      due
    };
    for error in due {
      match post(tasks, error).await {
        Ok(true) => {
          let mut seen = self.0.lock().expect("broken files mutex is not poisoned");
          seen.insert(error.path.clone(), true);
        }
        Ok(false) => {
          tracing::warn!(task = %error.name, "scheduler_broken_file_no_session");
        }
        Err(failure) => {
          tracing::error!(task = %error.name, error = %chain_text(&tasks.features, &failure), "scheduler_broken_file_notice_error");
        }
      }
    }
  }
}

/// Posts one file's notice. Returns `false` when neither the named session nor the default manager exists.
async fn post(tasks: &TaskRuntime, error: &ScheduledTaskError) -> anyhow::Result<bool> {
  let features = &tasks.features;
  let mut session_id = None;
  if let Some(named) = named_session(Path::new(&error.path))
    && features.store.get_session(&named).await?.is_some()
  {
    session_id = Some(named);
  }
  if session_id.is_none() {
    let manager = default_manager_session_id();
    if features.store.get_session(&manager).await?.is_some() {
      session_id = Some(manager);
    }
  }
  let Some(session_id) = session_id else { return Ok(false) };
  // The server-start check refuses every file that does not load, so the restart clause holds for each of them.
  let detected = UtcDateTime::now().to_isoformat_text();
  let content = format!(
    "At {detected}, scheduled task '{}' does not run: its task file {} does not load: {}. A restarted server does not start until \
     the file is repaired.",
    error.name,
    error.path,
    notice_reason(&error.error)
  );
  features
    .store
    .persist_and_broadcast(
      &session_id,
      json!({"type": event_types::ASSISTANT_ERROR, "content": content}),
    )
    .await?;
  features.store.mark_unread(&session_id).await?;
  let input_id = format!("broken-task:{}:{detected}", error.name);
  if admit_wake(tasks, &session_id, &input_id, &content).await? {
    dispatch_wake(tasks, &session_id).await;
  }
  Ok(true)
}

/// The session that the file names, when the file still reads as a mapping and holds one.
fn named_session(path: &Path) -> Option<String> {
  let file = read_task_file(path).ok()?;
  file.get("session_id").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string)
}

/// Loader diagnostics can interpolate arbitrary YAML keys, values and paths. Only post fixed
/// diagnostic text, including the expected type when the decoder supplies one.
fn notice_reason(error: &str) -> &'static str {
  if error.starts_with("invalid type:") {
    for expected in
      ["expected a boolean", "expected a string", "expected a sequence", "expected a map"]
    {
      if error.ends_with(expected) {
        return expected;
      }
    }
    return "invalid field type";
  }
  for reason in [
    "file name is not a valid cron task name",
    "cron config must be a mapping",
    "unknown field",
    "unknown variant",
    "missing field `cron`",
    "missing field",
    "duplicate field",
    "duplicate step name",
    "steps must be a non-empty list",
    "handler_args needs a task with 'handler'",
  ] {
    if error.starts_with(reason) {
      return reason;
    }
  }
  if error.contains("prompt_file unreadable") {
    return "prompt_file unreadable";
  }
  if error.contains("timezone") {
    return "invalid timezone";
  }
  if error.contains("cron") {
    return "invalid cron configuration";
  }
  "cannot read or validate the task mapping (see cron_task_load_failed in the server log)"
}
