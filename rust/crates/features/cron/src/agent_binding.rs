//! The cron binding rule for an agent caller: a cron task binds a session that is the agent's own or sits below it.
//!
//! A manager agent creates a cron task whose new session sits under the agent's session, and rebinds a task to a
//! session in its own subtree. The subtree test is the store's `within_caller_subtree`, which the reparent scope rule
//! uses too. Every refusal answers 403 and names the rule that refused the request.
//!
//! An agent that enables or runs a task may restore the archived session it binds only where a `session send` from the
//! agent would reopen that session: `check_session_reopen` decides, and its refusal answers 409 as the send path does.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::Response;
use charliebot_compat::responses;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::task_errors::{store_error, task_http_error};
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::dispatch::check_session_reopen;
use serde_json::Map;
use uuid::Uuid;

use crate::config::ScheduledTaskConfig;
use crate::{auto_bind, default_manager, loader};

/// The refusal for an agent whose session is not a manager: manager sessions create and rebind cron tasks.
pub(crate) const MANAGER_REFUSAL: &str =
  "an agent may create or rebind a cron task only as a manager session";
/// The refusal for an agent that binds a cron task outside its own subtree, and for a request that clears a binding.
pub(crate) const BINDING_SCOPE_REFUSAL: &str =
  "an agent may bind a cron task only to its own session or a session below it";

/// The create rule: the caller is a manager, and a session the request names is the caller's own or below it.
#[allow(clippy::result_large_err)]
pub(crate) async fn authorize_create(
  features: &FeatureContext,
  caller_session: &str,
  requested: Option<&str>,
) -> Result<(), Response> {
  require_manager(features, caller_session).await?;
  match requested {
    Some(session_id) => require_within_caller(features, caller_session, session_id).await,
    None => Ok(()),
  }
}

/// The rebind rule: the caller is a manager, and the stored binding and the new one are each the caller's own session
/// or below it. A cleared binding sits outside every subtree, so it is refused.
#[allow(clippy::result_large_err)]
pub(crate) async fn authorize_rebind(
  features: &FeatureContext,
  caller_session: &str,
  stored: Option<&str>,
  requested: Option<&str>,
) -> Result<(), Response> {
  require_manager(features, caller_session).await?;
  if let Some(stored) = stored {
    require_within_caller(features, caller_session, stored).await?;
  }
  let Some(requested) = requested else {
    return Err(forbidden(BINDING_SCOPE_REFUSAL));
  };
  require_within_caller(features, caller_session, requested).await
}

/// The session that a new cron task binds: a manager child of the caller's session, by the create-subtask rule. It takes
/// its backend and group from the ordinary session-creation rule, so the task file names neither.
#[allow(clippy::result_large_err)]
pub(crate) async fn create_bound_session(
  features: &FeatureContext,
  caller_session: &str,
  task: &ScheduledTaskConfig,
) -> Result<SessionMetadata, Response> {
  features
    .store
    .create_task(
      CreateTask {
        request_id: format!("cron-create:{}", Uuid::new_v4()),
        task_parent_id: Some(caller_session.to_string()),
        profile: TaskProfile::Manager,
        task: None,
        name: Some(task.name.clone()),
        backend: None,
        group: None,
        session_id: None,
      },
      TaskCaller::Agent { session_id: caller_session.to_string() },
      Map::new(),
    )
    .await
    .map_err(store_error)
}

/// The run-now rule for an agent caller. A task without a binding fires on its auto-bind node, and the scheduler restores
/// that node when it is archived; the restore is refused as a `session send` from the caller would be. A bound task fires
/// on its bound session, which a run never restores, so it passes.
#[allow(clippy::result_large_err)]
pub(crate) async fn authorize_run_now(
  features: &Arc<FeatureContext>,
  caller_session: &str,
  task_name: &str,
) -> Result<(), Response> {
  let cfg = features
    .config
    .get()
    .map_err(|error| responses::internal_error("RuntimeError", error.to_string()))?;
  let snapshot = loader::load_snapshot(features, &cfg)
    .map_err(|error| responses::internal_error("OSError", error.to_string()))?;
  let Some(task) = snapshot.tasks.iter().find(|task| {
    task.name == task_name && task.session_id.as_deref().filter(|id| !id.is_empty()).is_none()
  }) else {
    return Ok(());
  };
  let parent = default_manager::parent_for_task(features, &cfg, task)
    .await
    .map_err(|error| responses::internal_error("RuntimeError", error.to_string()))?;
  let node = auto_bind::auto_bind_node_id_for_parent(parent.as_deref(), &task.name);
  if features.store.get_session(&node).await.map_err(store_error)?.is_none() {
    return Ok(());
  }
  if features.store.task_state(&node).map_err(store_error)? == "open" {
    return Ok(());
  }
  check_session_reopen(&features.store, caller_session, &node, false).await.map_err(task_http_error)
}

#[allow(clippy::result_large_err)]
async fn require_manager(features: &FeatureContext, caller_session: &str) -> Result<(), Response> {
  match features.store.get_session(caller_session).await {
    Ok(Some(meta)) if meta.profile == TaskProfile::Manager => Ok(()),
    Ok(_) => Err(forbidden(MANAGER_REFUSAL)),
    Err(error) => Err(store_error(error)),
  }
}

#[allow(clippy::result_large_err)]
async fn require_within_caller(
  features: &FeatureContext,
  caller_session: &str,
  session_id: &str,
) -> Result<(), Response> {
  let within = match features.store.within_caller_subtree(caller_session, session_id) {
    Ok(within) => within,
    // A session the store does not hold lies outside every subtree.
    Err(error) if error.status_code() == Some(404) => false,
    Err(error) => return Err(store_error(error)),
  };
  if within { Ok(()) } else { Err(forbidden(BINDING_SCOPE_REFUSAL)) }
}

fn forbidden(rule: &str) -> Response {
  responses::http_exception_with_detail(StatusCode::FORBIDDEN, rule)
}
