//! The default CharlieBot Manager: a deterministic manager session in the `CharlieBot` group that owns built-in cron
//! tasks and CharlieBot's day-to-day maintenance.
//!
//! The reconcile is stateless and idempotent. The manager's id derives from a fixed request id, so every start finds
//! the same session. A task is built-in when its name is listed in `configs/cron.default.yaml`, its handler is registered,
//! or every prompt file it names is shipped under `prompts/cron/` or `dev/cron/`. A built-in task with no session binds under the open
//! manager. Startup and tick also move an existing built-in task's open root session in no group or in the `CharlieBot`
//! group under it, whether the task is enabled or disabled. A non-task chat session, a session shared with a non-built-in
//! task, an archived session, a session in another group, and a session that already has a parent keep their place.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::sync::Arc;

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::served_tree::DEV_CRON_DIR;
use charliebot_services::FeatureContext;
use charliebot_store::control_events;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::{CreateTask, PatchTask, StructuralBlockers, TaskCaller};
use charliebot_tasks::prompts::prompt_doc_path;
use charliebot_tasks::task_runtime::TaskRuntime;
use serde_json::Map;

use crate::auto_bind;
use crate::config::ScheduledTaskConfig;
use crate::{loader, seed};

/// The group that holds the default manager and the built-in tasks it adopts.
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

/// The parent of a task's auto-bind node: the open default manager for a built-in task, and `None` for any other task or
/// when no open manager exists. The bind and the run-now check both call it, so they name the same node.
pub(crate) async fn parent_for_task(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  task: &ScheduledTaskConfig,
) -> anyhow::Result<Option<String>> {
  if !is_builtin_task(features, task)? {
    return Ok(None);
  }
  open_manager(features, cfg).await
}

/// Binds an unbound task to its auto-bind node: under the open default manager for a built-in task, and as a root for
/// any other task or when no open manager exists.
pub(crate) async fn bind_task(
  tasks: &TaskRuntime,
  task: &mut ScheduledTaskConfig,
  cfg: &CharlieBotConfig,
  old_by_task: &HashMap<String, Vec<Arc<SessionMetadata>>>,
) -> anyhow::Result<()> {
  let parent = parent_for_task(&tasks.features, cfg, task).await?;
  auto_bind::auto_bind(tasks, task, parent.as_deref(), cfg, old_by_task).await
}

/// Reconciles the default manager and built-in tasks: it finds or creates the manager, binds each unbound built-in task
/// under it, and moves each adoptable built-in session under it. Startup runs it once, and a tick runs it when
/// [`tick_needs_reconcile`] holds.
pub(crate) async fn reconcile(tasks: &TaskRuntime) -> anyhow::Result<()> {
  let cfg = tasks.features.config.get()?;
  let Some(manager_id) = open_manager(&tasks.features, &cfg).await? else {
    return Ok(());
  };
  let snapshot = loader::load_snapshot(&tasks.features, &cfg)?;
  let non_builtin_sessions = sessions_bound_by_non_builtin_tasks(&tasks.features, &snapshot.tasks)?;
  // Listing the old sessions builds the task-tree index, and startup waits for this pass before the port opens. So
  // only a binding lists them.
  let mut old_by_task = None;
  for mut task in snapshot.tasks {
    if !is_builtin_task(&tasks.features, &task)? {
      continue;
    }
    match task.session_id.clone().filter(|id| !id.is_empty()) {
      None => {
        let old_by_task = match &mut old_by_task {
          Some(listed) => listed,
          unlisted => unlisted.insert(auto_bind::old_sessions_by_task(&tasks.features)?),
        };
        auto_bind::auto_bind(tasks, &mut task, Some(&manager_id), &cfg, old_by_task).await?
      }
      Some(_) => {
        adopt(&tasks.features, &manager_id, &task, &non_builtin_sessions, tasks.dispatch.as_ref())
          .await?
      }
    }
  }
  Ok(())
}

/// Whether a tick reconciles. An absent manager reconciles when the host has a backend for it. An open manager reconciles
/// when a built-in task is unbound or its session is adoptable. An archived manager never reconciles: the operator's
/// archive stands.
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
  let non_builtin_sessions = sessions_bound_by_non_builtin_tasks(features, tasks)?;
  for task in tasks {
    if !is_builtin_task(features, task)? {
      continue;
    }
    match task.session_id.as_deref().filter(|id| !id.is_empty()) {
      None => return Ok(true),
      Some(session_id) if !non_builtin_sessions.contains(session_id) => {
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
async fn open_manager(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
) -> anyhow::Result<Option<String>> {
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

/// Moves a built-in task's session under the manager when it is adoptable and no non-built-in task shares it. A session
/// without a task creation boundary, a session that is not open, or one ineligible due to structural blockers keeps its
/// place.
pub(crate) async fn adopt(
  features: &FeatureContext,
  manager_id: &str,
  task: &ScheduledTaskConfig,
  non_builtin_sessions: &HashSet<String>,
  guards: &dyn StructuralBlockers,
) -> anyhow::Result<()> {
  if !is_builtin_task(features, task)? {
    return Ok(());
  }
  let Some(session_id) = task.session_id.as_deref().filter(|id| !id.is_empty()) else {
    return Ok(());
  };
  if non_builtin_sessions.contains(session_id) {
    return Ok(());
  }
  let Some(session) = adoptable_session(features, manager_id, session_id).await? else {
    return Ok(());
  };
  let patch =
    PatchTask { task_parent_id: Some(Some(manager_id.to_string())), ..PatchTask::default() };
  match features.store.patch_task(&session.id, patch, TaskCaller::System, guards).await {
    Ok(_) => {
      tracing::info!(task = %task.name, session = %session.id, "cron_default_task_adopted");
      Ok(())
    }
    Err(error) if error.status_code() == Some(409) => {
      tracing::warn!(task = %task.name, session = %session.id, reason = %error, "cron_default_adoption_deferred");
      Ok(())
    }
    Err(error) => Err(error.into()),
  }
}

/// The session `session_id` names when the reconcile may still adopt it: it has a task creation boundary, is open, is a
/// root in no group or in the default group, and is not the manager itself. A non-task chat session cannot be reparented
/// and keeps its place.
async fn adoptable_session(
  features: &FeatureContext,
  manager_id: &str,
  session_id: &str,
) -> anyhow::Result<Option<SessionMetadata>> {
  let Some(session) = features.store.get_session(session_id).await? else {
    return Ok(None);
  };
  if session.created_by_event.is_none()
    || features.store.task_state(&session.id)? != "open"
    || !is_adoptable(&session, manager_id)
  {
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

/// Whether this task is built-in by name, registered handler, or because every named prompt file is repo-owned.
fn is_builtin_task(features: &FeatureContext, task: &ScheduledTaskConfig) -> anyhow::Result<bool> {
  if default_task_names(features)?.contains(&task.name) {
    return Ok(true);
  }
  if task
    .handler
    .as_deref()
    .is_some_and(|handler| features.hooks.scheduled_handler_named(handler).is_some())
  {
    return Ok(true);
  }
  let prompt_paths = loader::task_prompt_paths(task, &features.services.repo_root)?;
  if prompt_paths.is_empty() {
    return Ok(false);
  }
  let repo = &features.services.repo_root;
  let mut shipped_dirs = Vec::new();
  for dir in
    [repo.served_path(&prompt_doc_path("cron")), repo.served_root(DEV_CRON_DIR).join(DEV_CRON_DIR)]
  {
    match std::fs::canonicalize(dir) {
      Ok(path) => shipped_dirs.push(path),
      Err(error) if error.kind() == ErrorKind::NotFound => {}
      Err(error) => return Err(error.into()),
    }
  }
  for prompt_path in prompt_paths {
    let prompt_path = std::fs::canonicalize(prompt_path)?;
    if !shipped_dirs.iter().any(|dir| prompt_path.starts_with(dir)) {
      return Ok(false);
    }
  }
  Ok(true)
}

/// The sessions bound by non-built-in tasks, which an upgrade adoption must leave where they are.
fn sessions_bound_by_non_builtin_tasks(
  features: &FeatureContext,
  tasks: &[ScheduledTaskConfig],
) -> anyhow::Result<HashSet<String>> {
  let mut sessions = HashSet::new();
  for task in tasks {
    if !is_builtin_task(features, task)?
      && let Some(session_id) = task.session_id.as_deref().filter(|id| !id.is_empty())
    {
      sessions.insert(session_id.to_string());
    }
  }
  Ok(sessions)
}

/// The names of the repo's seeded cron tasks, which are one criterion for a task to be built-in.
fn default_task_names(features: &FeatureContext) -> anyhow::Result<BTreeSet<String>> {
  seed::default_task_names(&features.services.repo_root).map_err(anyhow::Error::msg)
}
