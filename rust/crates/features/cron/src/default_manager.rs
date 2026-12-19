//! The default CharlieBot Manager: a deterministic manager session in the `CharlieBot` group that owns this host's default
//! cron tasks and CharlieBot's day-to-day maintenance.
//!
//! The reconcile is stateless and idempotent. The manager's id derives from a fixed request id, so every start finds
//! the same session, and the default task names come from `configs/cron.default.yaml` through `seed::default_task_names`.
//! A default task with no session binds under the manager. An enabled default task whose open session is a root in no
//! group or in the `CharlieBot` group moves under the manager (the upgrade adoption). Nothing else moves: disabled
//! tasks, archived sessions, sessions in another group, and sessions that already have a parent keep their place.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::FeatureContext;
use charliebot_store::control_events;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::{CreateTask, PatchTask, StructuralBlockers, TaskCaller};
use charliebot_tasks::task_runtime::TaskRuntime;
use serde_json::Map;

use crate::auto_bind;
use crate::config::ScheduledTaskConfig;
use crate::{loader, seed};

/// The group that holds the default manager and the default tasks it adopts.
pub(crate) const DEFAULT_GROUP: &str = "CharlieBot";
/// The name of the default manager session.
pub(crate) const DEFAULT_MANAGER_NAME: &str = "CharlieBot Manager";
/// The request id that names the default manager session.
const DEFAULT_MANAGER_REQUEST_ID: &str = "default-manager:charliebot";
/// The manager's instruction doc, under the prompts directory. It is read live in the manager's own turns.
pub(crate) const DEFAULT_MANAGER_PROMPT_REL: &str = "cron/charliebot_manager.md";

/// The id of the default CharlieBot Manager session. Every host derives the same id, so the session is found across
/// restarts and the trial's manifest can name it.
pub fn default_manager_session_id() -> String {
  control_events::stable_task_id(None, DEFAULT_MANAGER_REQUEST_ID)
}

/// The parent of a task's auto-bind node: the open default manager for a default task, and `None` for any other task or
/// when the manager is archived. The bind and the run-now check both call it, so they name the same node.
pub(crate) async fn parent_for_task(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  task_name: &str,
) -> anyhow::Result<Option<String>> {
  if !default_task_names(features)?.contains(task_name) {
    return Ok(None);
  }
  open_manager(features, cfg).await
}

/// Binds an unbound task to its auto-bind node: under the open default manager for a default task, and as a root for
/// any other task, or for a default task while the manager is archived.
pub(crate) async fn bind_task(
  tasks: &TaskRuntime,
  task: &mut ScheduledTaskConfig,
  cfg: &CharlieBotConfig,
  old_by_task: &HashMap<String, Vec<Arc<SessionMetadata>>>,
) -> anyhow::Result<()> {
  let parent = parent_for_task(&tasks.features, cfg, &task.name).await?;
  auto_bind::auto_bind(tasks, task, parent.as_deref(), cfg, old_by_task).await
}

/// Reconciles the default manager and the default tasks: it finds or creates the manager, binds each unbound default
/// task under it, and moves each enabled default task's adoptable session under it. Startup runs it once, and a tick runs
/// it when [`tick_needs_reconcile`] holds.
pub(crate) async fn reconcile(tasks: &TaskRuntime) -> anyhow::Result<()> {
  let cfg = tasks.features.config.get()?;
  let Some(manager_id) = open_manager(&tasks.features, &cfg).await? else {
    return Ok(());
  };
  let names = default_task_names(&tasks.features)?;
  let snapshot = loader::load_snapshot(&tasks.features, &cfg)?;
  let old_by_task = auto_bind::old_sessions_by_task(&tasks.features)?;
  for mut task in snapshot.tasks.into_iter().filter(|task| names.contains(&task.name)) {
    match task.session_id.clone().filter(|id| !id.is_empty()) {
      None => auto_bind::auto_bind(tasks, &mut task, Some(&manager_id), &cfg, &old_by_task).await?,
      Some(session_id) if task.enabled => {
        adopt(&tasks.features, &manager_id, &task.name, &session_id, tasks.dispatch.as_ref()).await?
      }
      Some(_) => {}
    }
  }
  Ok(())
}

/// Whether a tick reconciles. An absent manager reconciles when the host has a backend for it. An open manager reconciles
/// when a default task is unbound or an enabled default task's session is adoptable. An archived manager never
/// reconciles: the operator's archive stands.
pub(crate) async fn tick_needs_reconcile(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  tasks: &[ScheduledTaskConfig],
) -> anyhow::Result<bool> {
  let manager_id = default_manager_session_id();
  let Some(_) = features.store.get_session(&manager_id).await? else {
    return Ok(cfg.backends.new_session_backend().is_some());
  };
  if features.store.task_state(&manager_id)? != "open" {
    return Ok(false);
  }
  let names = default_task_names(features)?;
  for task in tasks.iter().filter(|task| names.contains(&task.name)) {
    match task.session_id.as_deref().filter(|id| !id.is_empty()) {
      None => return Ok(true),
      Some(session_id) if task.enabled => {
        if adoptable_session(features, &manager_id, session_id).await?.is_some() {
          return Ok(true);
        }
      }
      Some(_) => {}
    }
  }
  Ok(false)
}

/// The id of the open default manager. The manager is created when the host has a backend for it. The result is `None`
/// when the manager is archived, which the operator decided, or when the host has no backend for a missing manager; each
/// case is logged, and startup goes on.
async fn open_manager(features: &FeatureContext, cfg: &CharlieBotConfig) -> anyhow::Result<Option<String>> {
  let manager_id = default_manager_session_id();
  let backend = cfg.backends.new_session_backend();
  features.store.refresh_new_session_backend(backend.clone());
  if features.store.get_session(&manager_id).await?.is_none() && backend.is_none() {
    tracing::warn!(
      manager = DEFAULT_MANAGER_NAME,
      "cron_default_manager_init_failed: the host has no backend for a new session"
    );
    return Ok(None);
  }
  let manager = features
    .store
    .create_task(
      CreateTask {
        request_id: DEFAULT_MANAGER_REQUEST_ID.to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some(DEFAULT_MANAGER_NAME.to_string()),
        backend: None,
        group: Some(DEFAULT_GROUP.to_string()),
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await?;
  if features.store.task_state(&manager.id)? != "open" {
    tracing::warn!(session = %manager.id, "cron_default_manager_archived");
    return Ok(None);
  }
  Ok(Some(manager.id))
}

/// Moves a default task's enabled session under the manager when it is still adoptable. A session that is not open, is
/// busy, or holds an undelivered report keeps its place or refuses the move; the refusal is logged, and a later tick
/// retries it.
pub(crate) async fn adopt(
  features: &FeatureContext,
  manager_id: &str,
  task_name: &str,
  session_id: &str,
  guards: &dyn StructuralBlockers,
) -> anyhow::Result<()> {
  let Some(session) = adoptable_session(features, manager_id, session_id).await? else {
    return Ok(());
  };
  let patch = PatchTask { task_parent_id: Some(Some(manager_id.to_string())), ..PatchTask::default() };
  match features.store.patch_task(&session.id, patch, TaskCaller::System, guards).await {
    Ok(_) => {
      tracing::info!(task = %task_name, session = %session.id, "cron_default_task_adopted");
      Ok(())
    }
    Err(error) if error.status_code() == Some(409) => {
      tracing::warn!(task = %task_name, session = %session.id, reason = %error, "cron_default_adoption_deferred");
      Ok(())
    }
    Err(error) => Err(error.into()),
  }
}

/// The session `session_id` names when the reconcile may still adopt it: the session exists, is open, is a root in no
/// group or in the default group, and is not the manager itself. An archived session keeps its place.
async fn adoptable_session(
  features: &FeatureContext,
  manager_id: &str,
  session_id: &str,
) -> anyhow::Result<Option<SessionMetadata>> {
  let Some(session) = features.store.get_session(session_id).await? else {
    return Ok(None);
  };
  if features.store.task_state(&session.id)? != "open" || !is_adoptable(&session, manager_id) {
    return Ok(None);
  }
  Ok(Some(session))
}

/// Whether a session is a root in no group or in the default group, and is not the manager itself.
fn is_adoptable(session: &SessionMetadata, manager_id: &str) -> bool {
  session.id != manager_id
    && session.task_parent_id.is_none()
    && session.group.as_deref().is_none_or(|group| group == DEFAULT_GROUP)
}

/// The names of the repo's default cron tasks, read from the repo's defaults file.
fn default_task_names(features: &FeatureContext) -> anyhow::Result<BTreeSet<String>> {
  seed::default_task_names(&features.services.repo_root).map_err(anyhow::Error::msg)
}
