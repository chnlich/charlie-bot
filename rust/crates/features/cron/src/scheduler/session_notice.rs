//! An error that CharlieBot posts in a session on its own: the error event, the unread mark and the wake.

use charliebot_core::event_types;
use charliebot_tasks::task_runtime::TaskRuntime;
use serde_json::json;

use super::wake_input::{admit_wake, dispatch_wake};
use crate::default_manager::default_manager_session_id;

/// Posts `content` as one error in the session `session_id`, marks it unread and wakes it with the input `input_id`.
pub(super) async fn post_error(
  tasks: &TaskRuntime,
  session_id: &str,
  input_id: &str,
  content: &str,
) -> anyhow::Result<()> {
  persist_error(tasks, session_id, content).await?;
  wake(tasks, session_id, input_id, content).await
}

async fn persist_error(tasks: &TaskRuntime, session_id: &str, content: &str) -> anyhow::Result<()> {
  let features = &tasks.features;
  features
    .store
    .persist_and_broadcast(
      session_id,
      json!({"type": event_types::ASSISTANT_ERROR, "content": content}),
    )
    .await?;
  Ok(())
}

async fn wake(
  tasks: &TaskRuntime,
  session_id: &str,
  input_id: &str,
  content: &str,
) -> anyhow::Result<()> {
  tasks.features.store.mark_unread(session_id).await?;
  if admit_wake(tasks, session_id, input_id, content).await? {
    dispatch_wake(tasks, session_id).await;
  }
  Ok(())
}

/// [`post_error`] in the default CharlieBot Manager session. Returns `false` when the home has no such session.
pub async fn post_to_default_manager(
  tasks: &TaskRuntime,
  input_id: &str,
  content: &str,
) -> anyhow::Result<bool> {
  let manager = default_manager_session_id();
  if tasks.features.store.get_session(&manager).await?.is_none() {
    return Ok(false);
  }
  persist_error(tasks, &manager, content).await?;
  // Retrying the post after a wake failure would append the same error again.
  if let Err(error) = wake(tasks, &manager, input_id, content).await {
    tracing::error!(error = %error, "config_notice_wake_failed");
  }
  Ok(true)
}
