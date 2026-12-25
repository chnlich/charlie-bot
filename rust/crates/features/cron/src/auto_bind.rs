//! The auto-bind of a cron task that has no session: the task's node is created under the parent the caller names,
//! restored when it is archived, and written to the task file as its `session_id`. A built-in task's node sits under the
//! open default manager when one exists; every other node is a root.

use std::collections::HashMap;
use std::sync::Arc;

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::control_events;
use charliebot_store::metadata::{SCHEDULED_TASK, SessionMetadata, SessionStatus, TaskProfile};
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::task_runtime::TaskRuntime;
use serde_json::{Map, Value};

use crate::config::ScheduledTaskConfig;
use crate::loader;

const AUTO_BIND_PREFIX: &str = "scheduled-node:";

/// The request id of a task's auto-bind node. `create_task` gives it the same id for a given parent on every call, so the
/// id names the node a task without a binding fires on.
pub(crate) fn auto_bind_request_id(name: &str) -> String {
  format!("{AUTO_BIND_PREFIX}{name}")
}

/// The id of a task's auto-bind node under `parent_id`, a root node when it is `None`.
pub(crate) fn auto_bind_node_id_for_parent(parent_id: Option<&str>, name: &str) -> String {
  control_events::stable_task_id(parent_id, &auto_bind_request_id(name))
}

/// The active sessions that carry a scheduled task's name, grouped by that name.
pub(crate) fn old_sessions_by_task(
  features: &FeatureContext,
) -> anyhow::Result<HashMap<String, Vec<Arc<SessionMetadata>>>> {
  let old_sessions =
    features.store.list_sessions(Some(SessionStatus::Active), None, Some(true))?.rows;
  let mut old_by_task: HashMap<String, Vec<Arc<SessionMetadata>>> = HashMap::new();
  for session in old_sessions {
    if let Some(name) = session.extra.get(SCHEDULED_TASK).and_then(Value::as_str) {
      old_by_task.entry(name.to_string()).or_default().push(session);
    }
  }
  Ok(old_by_task)
}

/// Binds an unbound task to its auto-bind node under `parent_id`, then archives the task's older active sessions.
pub(crate) async fn auto_bind(
  tasks: &TaskRuntime,
  task: &mut ScheduledTaskConfig,
  parent_id: Option<&str>,
  cfg: &CharlieBotConfig,
  old_by_task: &HashMap<String, Vec<Arc<SessionMetadata>>>,
) -> anyhow::Result<()> {
  let features = &tasks.features;
  let mut node = features
    .store
    .create_task(
      CreateTask {
        request_id: auto_bind_request_id(&task.name),
        task_parent_id: parent_id.map(str::to_string),
        profile: TaskProfile::Manager,
        task: None,
        name: Some(task.name.clone()),
        backend: None,
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await?;
  if node.status == SessionStatus::Archived {
    node = features.store.unarchive_session(&node.id).await?.ok_or_else(|| {
      anyhow::anyhow!("scheduled task '{}' node {} vanished during unarchive", task.name, node.id)
    })?;
  }
  if features.store.task_state(&node.id)? != "open" {
    let request_id = format!("{AUTO_BIND_PREFIX}{}:restore", task.name);
    let restored = tasks.completion.restore_chain(&node.id, &request_id, "cron auto-bind").await?;
    if restored.is_empty() {
      anyhow::bail!(
        "scheduled task '{}' node {} stayed archived during auto-bind",
        task.name,
        node.id
      );
    }
    node = features.store.load_meta(&node.id).await?.ok_or_else(|| {
      anyhow::anyhow!("scheduled task '{}' node {} vanished after restore", task.name, node.id)
    })?;
  }
  loader::write_task_key(
    &cfg.charliebot_home,
    &task.name,
    "session_id",
    Value::String(node.id.clone()),
  )?;
  task.session_id = Some(node.id.clone());
  archive_legacy(features, &task.name, old_by_task).await?;
  tracing::info!(task = %task.name, session = %node.id, "scheduled_task_auto_bound");
  Ok(())
}

/// Archives the active sessions of `task_name` that an older binding left behind.
pub(crate) async fn archive_legacy(
  features: &FeatureContext,
  task_name: &str,
  old_by_task: &HashMap<String, Vec<Arc<SessionMetadata>>>,
) -> anyhow::Result<()> {
  if let Some(sessions) = old_by_task.get(task_name) {
    for listed in sessions {
      // The close is decided from the file: a listed row can lag an edit another process made.
      let Some(session) = features.store.read_metadata_fresh(&listed.id)? else { continue };
      if session.status == SessionStatus::Active
        && session.extra.get(SCHEDULED_TASK).and_then(Value::as_str) == Some(task_name)
      {
        features.store.archive_session(&session.id).await?;
      }
    }
  }
  Ok(())
}
