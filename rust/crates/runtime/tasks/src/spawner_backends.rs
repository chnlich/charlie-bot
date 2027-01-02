//! Backend-resolution refusals used by the manager spawner.

use std::collections::HashSet;
use std::fmt::{Display, Formatter};

use charliebot_agents::backend_pool::{BackendPool, BackendRoute};
use charliebot_agents::slot_reservation::session_hold_key;
use charliebot_agents::slot_selector::{SelectionContext, selection_pool_for_id};
use charliebot_core::config::{BackendOption, CallClass, CallTarget, CharlieBotConfig};
use charliebot_store::Store;
use charliebot_store::StoreError;
use charliebot_store::metadata::{SessionMetadata, TaskType, UtcDateTime};
use charliebot_store::run_records::RunRecord;

use crate::review::ReviewScope;

/// Backend-resolution input errors that the improve route answers as bad requests.
#[derive(Debug)]
pub struct BackendResolutionValueError(String);

impl Display for BackendResolutionValueError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(&self.0)
  }
}

impl std::error::Error for BackendResolutionValueError {}

fn value_error(message: impl Into<String>) -> anyhow::Error {
  anyhow::Error::new(BackendResolutionValueError(message.into()))
}

/// A resolver role is a persisted task type or the improve loop's literal role.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubagentRole {
  Task(TaskType),
  Improve,
}

impl From<TaskType> for SubagentRole {
  fn from(task_type: TaskType) -> Self {
    Self::Task(task_type)
  }
}

impl SubagentRole {
  /// The `backends.calls` class whose target picks this role's backend.
  fn call_class(self) -> CallClass {
    match self {
      Self::Task(TaskType::Implement | TaskType::QuickEdit | TaskType::ScriptRun) => {
        CallClass::Worker
      }
      Self::Task(TaskType::Verify) => CallClass::Verify,
      Self::Task(TaskType::ColdRead) => CallClass::ColdRead,
      Self::Improve => CallClass::Improve,
    }
  }
}

/// Resolve an option id to its option, on the model the run recorded. A pool id is not an option; see
/// [`resolve_run_option`].
pub fn resolve_backend_option(
  cfg: &CharlieBotConfig,
  backend_id: &str,
  model: Option<&str>,
) -> anyhow::Result<BackendOption> {
  if backend_id.is_empty() {
    return Err(value_error("resolved backend is required"));
  }
  let mut option = cfg.get_backend_option(backend_id).cloned().ok_or_else(|| {
    value_error(format!("resolved backend '{backend_id}' is not in backends.options"))
  })?;
  let model = model
    .filter(|model| !model.is_empty())
    .ok_or_else(|| value_error("resolved model is required"))?;
  option.model = model.to_string();
  Ok(option)
}

/// Resolve the option one run launches on from the backend id its record names. An option id resolves as
/// [`resolve_backend_option`] does. A pool id resolves to the member the pool's selection picks
/// now: the record keeps the pool id and no member, so this is the member a new turn of the pool
/// takes. The member's own model is the model the run runs on, since a pool's members may run
/// different models, so a member with no default model is refused.
pub fn resolve_run_option(
  cfg: &CharlieBotConfig,
  pool: &BackendPool,
  backend_id: &str,
  model: Option<&str>,
  needs_images: bool,
) -> anyhow::Result<BackendOption> {
  if cfg.backends.pool(backend_id).is_none() {
    let option = resolve_backend_option(cfg, backend_id, model)?;
    if needs_images && !pool.selector(cfg).reads_images(&option)? {
      return Err(value_error(format!("backend '{backend_id}' cannot read images")));
    }
    return Ok(option);
  }
  let selector = pool.selector(cfg);
  let ctx = SelectionContext::new(UtcDateTime::now()).with_image_reads(needs_images);
  let Some(member) = selector.peek(backend_id, &ctx)?.choice.map(|choice| choice.option) else {
    return Err(value_error(selector.exhausted_message(backend_id, &ctx)?));
  };
  member.required_model("backend").map_err(value_error)?;
  Ok(member)
}

/// Resolve the option a live run that a restart reattached runs on. Its process keeps the member that its session
/// recorded for the turn, so a pool run resolves to that member and not to the pool's present pick, which may name
/// another login. A session that recorded no member, or one the pool no longer lists, keeps the present pick, and the
/// log names the run.
pub fn resolve_reattached_run_option(
  cfg: &CharlieBotConfig,
  pool: &BackendPool,
  meta: &SessionMetadata,
  backend_id: &str,
  model: Option<&str>,
  run_id: &str,
) -> anyhow::Result<BackendOption> {
  let Some(pool_config) = cfg.backends.pool(backend_id) else {
    return resolve_backend_option(cfg, backend_id, model);
  };
  let recorded = charliebot_agents::model_pool::recorded_member_id(meta);
  let Some(member_id) =
    recorded.filter(|member| pool_config.members.iter().any(|listed| listed.backend == *member))
  else {
    tracing::warn!(
      target: "charliebot_tasks",
      run_id,
      backend = backend_id,
      recorded_member = ?recorded,
      "task_recovery_reattach_member_unknown"
    );
    return resolve_run_option(cfg, pool, backend_id, model, meta.needs_images());
  };
  let option = cfg.get_backend_option(member_id).ok_or_else(|| {
    value_error(format!("recorded member '{member_id}' is not in backends.options"))
  })?;
  option.required_model("backend").map_err(value_error)?;
  Ok(option.clone())
}

/// The backend id that a member failure of `run` is recorded against. A run that names an option records that option.
/// A run that names a pool records the member its process ran on, resolved as a re-attach resolves it, so the failure
/// lands on the login the process used and not on the pool's present pick.
pub fn failed_run_backend_id(
  cfg: &CharlieBotConfig,
  pool: &BackendPool,
  meta: &SessionMetadata,
  run: &RunRecord,
  backend_id: &str,
) -> anyhow::Result<String> {
  if cfg.backends.pool(backend_id).is_none() {
    return Ok(backend_id.to_string());
  }
  let option =
    resolve_reattached_run_option(cfg, pool, meta, backend_id, run.model.as_deref(), &run.id)?;
  Ok(option.id)
}

/// The `backends.pools` id that `backends.calls` names for `class`, or `None` when the key is unset, names a session or
/// a model.
pub fn class_pool_id(cfg: &CharlieBotConfig, class: CallClass) -> Option<&str> {
  match cfg.backends.calls.get(class) {
    Some(CallTarget::Backend(target)) if cfg.backends.pool(target).is_some() => {
      Some(target.as_str())
    }
    _ => None,
  }
}

/// The pool a run that failed on `failed_backend` fails over within. A review run takes `backends.calls.review` when it
/// names a pool, else the session's route pool, the session's own pool backend, or the worker pool for a routed concrete
/// session. Any other run fails over within its session's own pool backend.
pub(crate) fn failover_pool_id(
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
  review: bool,
  failed_backend: &str,
) -> anyhow::Result<Option<String>> {
  if !review {
    return Ok(cfg.backends.pool(&meta.backend).map(|pool| pool.id.clone()));
  }
  match cfg.backends.calls.get(CallClass::Review) {
    Some(CallTarget::Backend(target)) => Ok(cfg.backends.pool(target).map(|pool| pool.id.clone())),
    None | Some(CallTarget::Session) => {
      let route = meta
        .extra("route")
        .filter(|value| !value.is_null())
        .map(|value| serde_json::from_value::<BackendRoute>(value.clone()))
        .transpose()?;
      if let Some(route_pool) = route.as_ref().and_then(|route| {
        route.backends.iter().find(|backend| {
          cfg.backends.pool(backend).is_some_and(|pool| {
            pool.members.iter().any(|member| member.backend.as_str() == failed_backend)
          })
        })
      }) {
        return Ok(Some(route_pool.clone()));
      }
      if let Some(pool) = cfg.backends.pool(&meta.backend) {
        return Ok(Some(pool.id.clone()));
      }
      if route.as_ref().is_some_and(|route| !route.backends.is_empty()) {
        return Ok(class_pool_id(cfg, CallClass::Worker).map(str::to_string));
      }
      Ok(None)
    }
  }
}

/// Commands issued by a running turn follow its run record across a session backend switch.
pub fn current_turn_backend_model(
  cfg: &CharlieBotConfig,
  store: &Store,
  session_meta: &SessionMetadata,
) -> anyhow::Result<(String, Option<String>)> {
  if let Some(run) = store.run_at_backend_switch(session_meta)?
    && let Some(id) = run.backend
  {
    let option = resolve_backend_option(cfg, &id, run.model.as_deref())?;
    return Ok((option.id, Some(option.model)));
  }
  resolve_session_default_backend_model(cfg, session_meta)
}

/// Resolve the selection for a new launch. A pool must still list the recorded member.
pub fn resolve_session_default_backend_model(
  cfg: &CharlieBotConfig,
  session_meta: &SessionMetadata,
) -> anyhow::Result<(String, Option<String>)> {
  let backend_id = charliebot_agents::model_pool::current_member_id(cfg, session_meta)
    .map_err(|error| value_error(error.to_string()))?;
  let option = cfg.get_backend_option(&backend_id).ok_or_else(|| {
    value_error(format!("session backend '{backend_id}' resolves to no backends.options entry"))
  })?;
  let model = option.required_model("session backend").map_err(value_error)?;
  Ok((option.id.clone(), Some(model)))
}

/// The backend id a child inherits from its parent when no call target or explicit id applies.
fn inherited_backend_id(
  cfg: &CharlieBotConfig,
  session_meta: &SessionMetadata,
) -> anyhow::Result<String> {
  charliebot_agents::model_pool::session_backend_id_or_default(cfg, session_meta)
    .map_err(|error| value_error(error.to_string()))
}

/// The backend id a delegation of `role` names: the requested id, its call class's target, or what the delegating
/// session passes on. `session` is read only for the last.
fn delegation_backend_id(
  cfg: &CharlieBotConfig,
  requested_backend: Option<&str>,
  role: SubagentRole,
  session: impl FnOnce() -> anyhow::Result<SessionMetadata>,
) -> anyhow::Result<String> {
  match requested_backend {
    Some("") => Err(value_error("requested backend is required")),
    Some(backend_id) => Ok(backend_id.to_string()),
    None => match cfg.backends.calls.get(role.call_class()) {
      Some(CallTarget::Backend(target)) => Ok(target.clone()),
      None | Some(CallTarget::Session) => inherited_backend_id(cfg, &session()?),
    },
  }
}

/// Whether a delegation of `role` can be sent to a model that cannot read images: the option it names, or any member
/// of the pool it names.
pub fn may_run_without_image_reads(
  cfg: &CharlieBotConfig,
  pool: &BackendPool,
  requested_backend: Option<&str>,
  role: SubagentRole,
  session: impl FnOnce() -> anyhow::Result<SessionMetadata>,
) -> anyhow::Result<bool> {
  let backend_id = delegation_backend_id(cfg, requested_backend, role, session)?;
  let selector = pool.selector(cfg);
  for member in selection_pool_for_id(cfg, &backend_id)?.members {
    let option = resolve_option(cfg, &member.backend)?;
    if !selector.reads_images(option)? {
      return Ok(true);
    }
  }
  Ok(false)
}

fn resolve_option<'a>(cfg: &'a CharlieBotConfig, id: &str) -> anyhow::Result<&'a BackendOption> {
  cfg
    .get_backend_option(id)
    .ok_or_else(|| value_error(format!("'{id}' names no backends.options entry")))
}

/// The backends of one delegation: the child session's backend and the backend its work run launches on. A pool keeps
/// its id on the child session, and the work run names the member the pool selected, so the run never names a pool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentBackend {
  /// The backend the child session names: the pool id for a pool-chosen run, else the run's backend.
  pub session_backend: String,
  /// The backend the work run launches on: an options id.
  pub run_backend: String,
  /// The model the work run records.
  pub model: Option<String>,
}

/// The backend of a verify or cold-read run that `backends.calls` selected: `backend` is the member the class's pool chose,
/// or the worker's own backend when no member was selectable. A chosen member keeps its pool's id on the child.
pub fn class_selected_backend(
  cfg: &CharlieBotConfig,
  class_pool: Option<&str>,
  backend: String,
  model: Option<String>,
) -> SubagentBackend {
  let pool_id = class_pool.filter(|pool_id| {
    cfg
      .backends
      .pool(pool_id)
      .is_some_and(|pool| pool.members.iter().any(|member| member.backend == backend))
  });
  SubagentBackend {
    session_backend: pool_id.map_or_else(|| backend.clone(), str::to_string),
    run_backend: backend,
    model,
  }
}

/// The ids a verify or cold-read selection leaves out: the member the initiating session runs on now, which is its own
/// backend when that backend is a concrete model.
fn verify_exclusion(
  cfg: &CharlieBotConfig,
  store: &Store,
  meta: &SessionMetadata,
  role: SubagentRole,
) -> anyhow::Result<Vec<String>> {
  match role.call_class() {
    CallClass::Verify | CallClass::ColdRead => Ok(vec![session_current_member(cfg, store, meta)?]),
    _ => Ok(Vec::new()),
  }
}

/// The ids a verify or cold-read child leaves out at every member selection, its quota switches included: the member
/// the initiating session (the session its `task_parent_id` names) runs on now. Empty for every other task type.
pub async fn switch_exclusions(
  cfg: &CharlieBotConfig,
  store: &Store,
  meta: &SessionMetadata,
) -> anyhow::Result<Vec<String>> {
  let verify_or_cold_read = meta
    .task
    .as_ref()
    .and_then(|task| task.task_type)
    .is_some_and(|kind| matches!(kind, TaskType::Verify | TaskType::ColdRead));
  if !verify_or_cold_read {
    return Ok(Vec::new());
  }
  let Some(parent_id) = meta.task_parent_id.as_deref() else { return Ok(Vec::new()) };
  let parent = store.require_session(parent_id).await?;
  Ok(vec![session_current_member(cfg, store, &parent)?])
}

/// The option to exclude when checking the current turn.
pub(crate) fn session_current_member(
  cfg: &CharlieBotConfig,
  store: &Store,
  meta: &SessionMetadata,
) -> anyhow::Result<String> {
  current_turn_backend_model(cfg, store, meta).map(|(backend_id, _)| backend_id)
}

/// Resolve a delegation's backend: the requested id, its call class's target, or the session's own default.
///
/// A `backends.pools` id, whether requested or named by `backends.calls`, selects its member now and keeps the pool id on
/// the child session. A verify or cold read leaves the initiating session's current member out of every selection.
///
/// `child_session_id` names the child task that the selection dispatches: its pending hold is keyed by it, so the child's
/// launch takes over the hold. `None` writes no pending hold.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_requested_subagent_backend_model(
  cfg: &CharlieBotConfig,
  store: &Store,
  session_id: &str,
  requested_backend: Option<&str>,
  role: SubagentRole,
  pool: &BackendPool,
  child_session_id: Option<&str>,
  needs_images: bool,
) -> anyhow::Result<SubagentBackend> {
  let meta = store.require_session(session_id).await.map_err(|error| match error {
    StoreError::NotFound(_) => value_error(format!("session '{session_id}' not found")),
    error => anyhow::Error::new(error),
  })?;
  let excluded = verify_exclusion(cfg, store, &meta, role)?;
  let selector = pool.selector(cfg);
  let backend_id = delegation_backend_id(cfg, requested_backend, role, || Ok(meta.clone()))?;
  let base = SelectionContext::new(UtcDateTime::now()).with_image_reads(needs_images);
  let mut ctx = base.clone().excluding(&excluded);
  ctx.pending_hold_key = child_session_id.map(session_hold_key);
  let Some(member) = selector.select(&backend_id, &ctx)?.choice.map(|choice| choice.option) else {
    return Err(value_error(selector.exhausted_message(&backend_id, &base)?));
  };
  let model = member.required_model("backend").map_err(value_error)?;
  let session_backend =
    if cfg.backends.pool(&backend_id).is_some() { backend_id } else { member.id.clone() };
  Ok(SubagentBackend { session_backend, run_backend: member.id, model: Some(model) })
}

/// The registration check of a delegation that starts later: `requested_backend` has a member that the start can take,
/// now or once its quota hold or cooldown ends. The start selects the member.
pub async fn check_deferred_subagent_backend(
  cfg: &CharlieBotConfig,
  store: &Store,
  session_id: &str,
  requested_backend: &str,
  role: SubagentRole,
  pool: &BackendPool,
  needs_images: bool,
) -> anyhow::Result<()> {
  let meta = store.require_session(session_id).await?;
  let excluded = verify_exclusion(cfg, store, &meta, role)?;
  let selector = pool.selector(cfg);
  let backend_id = delegation_backend_id(cfg, Some(requested_backend), role, || Ok(meta))?;
  let base = SelectionContext::new(UtcDateTime::now()).with_image_reads(needs_images);
  let selection = selector.peek(&backend_id, &base.clone().excluding(&excluded))?;
  if let Some(choice) = selection.choice {
    choice.option.required_model("backend").map_err(value_error)?;
    return Ok(());
  }
  let waiting = selection.skipped.iter().filter(|skip| skip.passes_with_time()).collect::<Vec<_>>();
  if waiting.is_empty() {
    return Err(value_error(selector.exhausted_message(&backend_id, &base)?));
  }
  for skip in waiting {
    let option = resolve_option(cfg, &skip.slot.option_id)?;
    option.required_model("backend").map_err(value_error)?;
  }
  Ok(())
}

/// Resolve a verify or cold-read checker for the call class `class`, excluding the session's current backend.
pub async fn select_verify_backend(
  cfg: &CharlieBotConfig,
  store: &Store,
  session_id: &str,
  class: CallClass,
  tried_backends: &[String],
  pool: &BackendPool,
  needs_images: bool,
) -> anyhow::Result<Option<(String, Option<String>, Vec<String>)>> {
  let meta = store.require_session(session_id).await?;
  let (session_backend, session_model) = current_turn_backend_model(cfg, store, &meta)?;
  let selector = pool.selector(cfg);
  crate::review::select_checker_backend(
    cfg,
    &selector,
    class,
    needs_images,
    ReviewScope {
      route: None,
      worker_backend: &session_backend,
      worker_model: session_model.as_deref(),
      tried_backends,
      used_backends: &HashSet::new(),
      earlier_review_models: &[],
    },
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_agents::quota_ledger::QuotaLedger;
  use charliebot_agents::slot_reservation::ReservationTable;
  use charliebot_core::accounts::AccountsConfig;
  use charliebot_core::config::{
    CallsConfig, PoolBilling, PoolConfig, PoolMember, RemoteRunConfig,
  };
  use charliebot_services::RuntimeHooks;
  use charliebot_store::metadata::TaskProfile;
  use std::sync::Arc;

  #[test]
  fn a_missing_session_backend_uses_the_core_validity_error() {
    let cfg = test_config();
    let mut meta = SessionMetadata::new("unknown", "Unknown", TaskProfile::Manager);
    meta.backend = "synthetic-missing".to_string();

    assert_eq!(
      resolve_session_default_backend_model(&cfg, &meta).unwrap_err().to_string(),
      "backend 'synthetic-missing' is not a backends.options or backends.pools id; valid ids: ['synthetic']"
    );
  }

  #[test]
  fn resolved_backend_requires_an_explicit_backend_and_model() {
    let cfg = test_config();
    assert_eq!(
      resolve_backend_option(&cfg, "synthetic", Some("model-2")).unwrap().model,
      "model-2"
    );
    assert_eq!(
      resolve_backend_option(&cfg, "", Some("model-2")).unwrap_err().to_string(),
      "resolved backend is required"
    );
    assert_eq!(
      resolve_backend_option(&cfg, "synthetic", None).unwrap_err().to_string(),
      "resolved model is required"
    );
  }

  /// The id of the pool that the pool-session tests name.
  const POOL_ID: &str = "auto";

  #[test]
  fn a_pool_session_resolves_to_the_recorded_member() {
    let cfg = pool_config();
    let meta = pool_session();
    let home = tempfile::tempdir().unwrap();
    let hooks = Arc::new(RuntimeHooks::new());
    let mut config = cfg.clone();
    config.charliebot_home = home.path().to_path_buf();
    let store = Store::new(config, hooks.metadata_slots(), hooks.store_hooks()).unwrap();

    assert_eq!(
      resolve_session_default_backend_model(&cfg, &meta).unwrap(),
      ("synthetic".to_string(), Some("model-1".to_string()))
    );
    assert_eq!(
      session_current_member(&cfg, &store, &meta).unwrap(),
      "synthetic",
      "verify excludes the member the turn runs on"
    );
  }

  #[test]
  fn a_pool_session_on_a_config_without_its_pool_fails_naming_the_backend() {
    let error = resolve_session_default_backend_model(&test_config(), &pool_session())
      .unwrap_err()
      .to_string();
    assert!(error.contains("'auto'"), "{error}");
  }

  #[test]
  fn a_recorded_member_the_pool_drops_fails_naming_backends_pools() {
    let mut cfg = pool_config();
    cfg.backends.pools[0].members[0].backend = "retired".to_string();

    let error =
      resolve_session_default_backend_model(&cfg, &pool_session()).unwrap_err().to_string();
    assert!(error.contains("backends.pools") && error.contains("no longer lists"), "{error}");
  }

  #[test]
  fn a_run_backend_that_is_neither_an_option_nor_a_pool_fails_naming_it() {
    let home = tempfile::tempdir().unwrap();
    let pool =
      charliebot_agents::backend_pool::build_pool(home.path(), Arc::new(RuntimeHooks::new()), true);
    let error = resolve_run_option(&pool_config(), &pool, "retired-pool", Some("model-1"), false)
      .unwrap_err()
      .to_string();
    assert!(error.contains("'retired-pool'") && error.contains("backends.options"), "{error}");
  }

  #[test]
  fn a_pool_member_with_no_default_model_fails_naming_it() {
    let home = tempfile::tempdir().unwrap();
    let pool =
      charliebot_agents::backend_pool::build_pool(home.path(), Arc::new(RuntimeHooks::new()), true);
    let mut cfg = pool_config();
    cfg.backends.options.iter_mut().for_each(|option| option.model.clear());
    let error = resolve_run_option(&cfg, &pool, POOL_ID, None, false).unwrap_err().to_string();
    assert!(error.contains("'synthetic'") && error.contains("no default model"), "{error}");
  }

  #[tokio::test]
  async fn a_delegation_request_naming_a_pool_selects_a_member_and_keeps_the_pool_id() {
    use charliebot_store::{CreateTask, Store, TaskCaller};
    use serde_json::Map;

    let home = tempfile::tempdir().unwrap();
    let mut cfg = pool_config();
    cfg.charliebot_home = home.path().to_path_buf();
    let registry = Arc::new(RuntimeHooks::new());
    let store = Store::new(cfg.clone(), registry.metadata_slots(), registry.store_hooks()).unwrap();
    let pool = BackendPool::new(
      Arc::clone(&registry),
      Arc::new(QuotaLedger::open(home.path())),
      Arc::new(ReservationTable::new(true)),
    );
    let session = store
      .create_task(
        CreateTask {
          request_id: "pool-delegation".to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some("Pool delegation".to_string()),
          backend: Some(POOL_ID.to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .unwrap();

    let subagent = resolve_requested_subagent_backend_model(
      &cfg,
      &store,
      &session.id,
      Some(POOL_ID),
      SubagentRole::Improve,
      &pool,
      None,
      false,
    )
    .await
    .unwrap();

    assert_eq!(subagent.session_backend, POOL_ID, "the child keeps the pool id");
    assert_eq!(subagent.run_backend, "synthetic", "the run names the member the pool selected");
    assert_eq!(subagent.model.as_deref(), Some("model-1"));

    let model_subagent = resolve_requested_subagent_backend_model(
      &cfg,
      &store,
      &session.id,
      Some("synthetic"),
      SubagentRole::Improve,
      &pool,
      None,
      false,
    )
    .await
    .unwrap();
    assert_eq!(model_subagent.session_backend, "synthetic");
    assert_eq!(model_subagent.run_backend, subagent.run_backend);

    pool
      .record_member_failure(
        &cfg,
        "synthetic",
        charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
        "spent",
        None,
      )
      .unwrap();
    for backend_id in ["synthetic", POOL_ID] {
      let error = resolve_requested_subagent_backend_model(
        &cfg,
        &store,
        &session.id,
        Some(backend_id),
        SubagentRole::Improve,
        &pool,
        None,
        false,
      )
      .await
      .unwrap_err()
      .to_string();
      assert!(
        error.contains("no selectable member") && error.contains("quota_error"),
        "{backend_id}: {error}"
      );
    }
  }

  #[tokio::test]
  async fn a_delegation_and_a_verify_fallback_never_take_a_manager_only_option() {
    use charliebot_store::{CreateTask, Store, TaskCaller};
    use serde_json::Map;

    let home = tempfile::tempdir().unwrap();
    let mut cfg = test_config();
    cfg.charliebot_home = home.path().to_path_buf();
    let mut team = cfg.backends.options[0].clone();
    team.id = "team-key".to_string();
    cfg.backends.options[0].manager_turns_only = true;
    cfg.backends.options.push(team);
    for (id, members) in [(POOL_ID, vec!["synthetic", "team-key"]), ("solo", vec!["synthetic"])] {
      cfg.backends.pools.push(PoolConfig {
        id: id.to_string(),
        label: id.to_string(),
        members: members.iter().map(|id| PoolMember { backend: (*id).to_string() }).collect(),
        visible: true,
      });
    }
    cfg.backends.options.iter_mut().for_each(|option| option.billing = Some(PoolBilling::Payg));
    let registry = Arc::new(RuntimeHooks::new());
    let store = Store::new(cfg.clone(), registry.metadata_slots(), registry.store_hooks()).unwrap();
    let pool = BackendPool::new(
      Arc::clone(&registry),
      Arc::new(QuotaLedger::open(home.path())),
      Arc::new(ReservationTable::new(true)),
    );
    let session = store
      .create_task(
        CreateTask {
          request_id: "manager-only".to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some("Manager only".to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .unwrap();
    let delegate = async |backend: &str| {
      resolve_requested_subagent_backend_model(
        &cfg,
        &store,
        &session.id,
        Some(backend),
        SubagentRole::Improve,
        &pool,
        None,
        false,
      )
      .await
    };

    assert_eq!(delegate(POOL_ID).await.unwrap().run_backend, "team-key");
    let refusal = "only manager turns may use it; 'team-key' runs the same model";
    for backend in ["solo", "synthetic"] {
      let error = delegate(backend).await.unwrap_err().to_string();
      assert!(error.contains(refusal), "{backend}: {error}");
    }
    // With no verify target, the checker would take the manager's own backend without a selection.
    let error =
      select_verify_backend(&cfg, &store, &session.id, CallClass::Verify, &[], &pool, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains(refusal), "{error}");
  }

  fn pool_config() -> CharlieBotConfig {
    let mut cfg = test_config();
    cfg.backends.pools.push(PoolConfig {
      id: POOL_ID.to_string(),
      label: "Auto".to_string(),
      members: vec![PoolMember { backend: "synthetic".to_string() }],
      visible: true,
    });
    cfg.backends.options.iter_mut().for_each(|option| {
      option.billing = Some(PoolBilling::Subscription);
    });
    cfg
  }

  fn pool_session() -> SessionMetadata {
    let mut meta = SessionMetadata::new("pool-session", "Pool session", TaskProfile::Manager);
    meta.backend = POOL_ID.to_string();
    meta
      .set_extra(charliebot_agents::model_pool::POOL_MEMBER_FIELD, serde_json::json!("synthetic"));
    meta
  }

  fn test_config() -> CharlieBotConfig {
    use charliebot_core::config::{BackendsConfig, PathsConfig, ServerConfig, UiConfig};
    use std::path::PathBuf;

    CharlieBotConfig {
      charliebot_home: PathBuf::from("/synthetic/home"),
      headless_chrome_bin: "chromium".to_string(),
      timezone: "UTC".to_string(),
      server: ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 18600,
        subprocess_buffer_limit_mb: 1,
        session_memory_max_mb: 1,
        session_swap_max_mb: 0,
        public_url: None,
        session_tasks_max: 1,
        min_free_disk_gib: 0,
        enable_session_cpu_weight: true,
        enable_session_io_weight: true,
        enable_local_work_guard: false,
        backend_check_exempt_files: Vec::new(),
        enable_foreground_guard_alert: false,
        enable_offline_shell: false,
      },
      paths: PathsConfig {
        workspace_dirs: Vec::new(),
        worktree_dir: "/synthetic/worktrees".to_string(),
        scratch_dir: "/synthetic/scripts".to_string(),
        secret_files: Vec::new(),
      },
      backends: BackendsConfig {
        entries: Default::default(),
        pools: Vec::new(),
        calls: CallsConfig::default(),
        routing: None,
        options: vec![BackendOption {
          id: "synthetic".to_string(),
          label: "synthetic".to_string(),
          model: "model-1".to_string(),
          prompt_overlay: Some("none".to_string()),
          billing: None,
          backend_type: "synthetic".to_string(),
          type_fields: Default::default(),
          visible: true,
          manager_turns_only: false,
        }],
      },
      ui: UiConfig { home_services: Vec::new(), user_name: None, known_terms: Vec::new() },
      remote_run: RemoteRunConfig::default(),
      github: Default::default(),
      linear: Default::default(),
      accounts: AccountsConfig::default(),
      sections: Default::default(),
    }
  }
}
