//! Idle compaction for a worker session whose turn ended with a pending trigger, and for one a restart found in that
//! state. A worker keeps no master metadata, so its Claude session, backend option and directory come from its latest
//! run record. The backend decides the timer (`BackendLifecycle::arm_worker_idle_compaction`).

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::backend::{EmitFn, IdleStartGate, WorkerIdleArmContext};
use charliebot_services::hooks::FeatureContext;
use charliebot_store::layout;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::trigger_files;

use crate::execution::TaskExecutionAdapter;
use crate::master_queue::{idle_base_env, persist_and_broadcast_of};
use crate::task_runtime::TaskRuntime;

/// Whether the session's drive check holds: `true` when this process still runs a launch or a resume for it.
pub(crate) type DrivesFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// The Claude session and the directory that a worker's latest run resumes in.
#[derive(Debug, PartialEq)]
pub(crate) struct WorkerRun {
  pub(crate) resume_id: String,
  pub(crate) backend: String,
  pub(crate) kind: RunKind,
  pub(crate) cwd: PathBuf,
}

/// The identity of a worker run from its record. A review run runs in its work run's worktree, so `work_worktree` takes
/// precedence over the review's own; a repo-less run falls back to its run directory.
pub(crate) fn worker_run_of(
  run: &RunRecord,
  work_worktree: Option<&str>,
  run_dir: PathBuf,
) -> Option<WorkerRun> {
  let resume_id = run.native_session_id.clone().filter(|id| !id.is_empty())?;
  let backend = run.backend.clone().filter(|id| !id.is_empty())?;
  let cwd = work_worktree.or(run.worktree_path.as_deref()).map(PathBuf::from).unwrap_or(run_dir);
  Some(WorkerRun { resume_id, backend, kind: run.kind, cwd })
}

/// The latest run of a worker session, or `None` when the session has no run that names a Claude session.
pub(crate) fn worker_run(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<Option<WorkerRun>> {
  let store = &features.store;
  let Some(run) = store.newest_run_record_sync(session_id)? else {
    return Ok(None);
  };
  let work_worktree = match run.review_of_run_id.as_deref() {
    Some(work_run_id) => {
      let work = store
        .read_run_sync(session_id, work_run_id)?
        .with_context(|| format!("work run {work_run_id} of review run {} is missing", run.id))?;
      work.worktree_path
    }
    None => None,
  };
  let run_dir = store.run_dir(session_id, &run.id);
  Ok(worker_run_of(&run, work_worktree.as_deref(), run_dir))
}

/// Whether a worker session has an idle compaction to arm or to run: its task is open, a trigger is pending, and its
/// directory exists.
pub(crate) fn worker_eligible(task_open: bool, pending_triggers: usize, cwd_is_dir: bool) -> bool {
  task_open && pending_triggers > 0 && cwd_is_dir
}

/// Whether the session is eligible now, judged from its task state, its pending triggers and its run's directory.
fn eligible_now(
  features: &FeatureContext,
  session_id: &str,
  run: &WorkerRun,
) -> anyhow::Result<bool> {
  let task_open = features.store.task_state(session_id)? == "open";
  let triggers = layout::triggers_dir(&features.store.session_dir(session_id));
  let (pending, _) = trigger_files::pending_trigger_state(triggers);
  Ok(worker_eligible(task_open, pending, run.cwd.is_dir()))
}

/// The start gate of a worker's idle compaction: the session is not driven by this process and is still eligible at
/// fire time.
struct WorkerIdleStartGate {
  features: Arc<FeatureContext>,
  drives: DrivesFn,
}

impl IdleStartGate for WorkerIdleStartGate {
  fn reserve(&self, session_id: &str) -> anyhow::Result<bool> {
    if (self.drives)(session_id) {
      return Ok(false);
    }
    match worker_run(&self.features, session_id)? {
      Some(run) => eligible_now(&self.features, session_id, &run),
      None => Ok(false),
    }
  }

  /// A worker holds no queue reservation. A launch of its next run waits on the running compaction instead
  /// (`settle_for_turn`).
  fn release(&self, _session_id: &str) -> anyhow::Result<()> {
    Ok(())
  }
}

/// The writer of a worker's idle compaction events to the session's stored log.
fn worker_emit(features: &Arc<FeatureContext>, session_id: &str) -> EmitFn {
  let persist = persist_and_broadcast_of(features);
  let session_id = session_id.to_string();
  let emit: EmitFn = Arc::new(move |event| {
    let persist = Arc::clone(&persist);
    let session_id = session_id.clone();
    Box::pin(async move { persist(session_id, event).await })
  });
  emit
}

/// The option a run's idle compaction arms on. A pool id is no option, and the pool's pick for a new turn can differ from
/// the member the session's conversation ran on. The timer arms on the option the session last ran on (`native_backend`),
/// as `idle_compaction_startup` arms a manager session.
fn run_option(
  cfg: &CharlieBotConfig,
  session: &SessionMetadata,
  backend: &str,
) -> anyhow::Result<BackendOption> {
  let Some(pool) = cfg.backends.pool(backend) else {
    return cfg
      .get_backend_option(backend)
      .cloned()
      .with_context(|| format!("backend option {backend} is not configured"));
  };
  let last_round = session
    .native_backend
    .as_deref()
    .filter(|id| pool.members.iter().any(|member| member.backend == *id))
    .with_context(|| {
      format!("session {} last ran on no member that pool {backend} lists", session.id)
    })?;
  cfg
    .get_backend_option(last_round)
    .cloned()
    .with_context(|| format!("backend option {last_round} is not configured"))
}

/// Arms the idle compaction of a worker session that is eligible now: its turn ended with a pending trigger, or a restart
/// found it in that state. A worker that is not eligible, or whose backend keeps no idle compaction, arms nothing.
pub(crate) async fn arm_paused_worker(
  adapter: &TaskExecutionAdapter,
  session_id: &str,
) -> anyhow::Result<()> {
  let features = &adapter.features;
  let Some(run) = worker_run(features, session_id)? else {
    return Ok(());
  };
  if !eligible_now(features, session_id, &run)? {
    return Ok(());
  }
  let cfg = features.config.get()?;
  let session = features.store.load_task_meta(session_id).await?;
  let option = run_option(&cfg, &session, &run.backend)?;
  let lifecycle = features.hooks.lifecycle_for(&option.backend_type)?;
  if !lifecycle.supports_idle_compaction() {
    return Ok(());
  }
  let base_env = idle_base_env(features, &cfg)?;
  lifecycle
    .arm_worker_idle_compaction(WorkerIdleArmContext {
      features,
      option: &option,
      session_id,
      resume_id: &run.resume_id,
      run_kind: run.kind,
      cwd: run.cwd,
      base_env,
      emit: worker_emit(features, session_id),
      compaction: adapter.queue.compaction.clone(),
      gate: Arc::new(WorkerIdleStartGate {
        features: Arc::clone(features),
        drives: adapter.drives_session_fn(),
      }),
    })
    .await
}

/// Arms a worker session that a server start found: a session this process drives keeps its own turn's arm.
pub(crate) async fn arm_startup_session(
  runtime: &TaskRuntime,
  meta: &SessionMetadata,
) -> anyhow::Result<()> {
  if runtime.adapter.drives_session(&meta.id) {
    return Ok(());
  }
  arm_paused_worker(&runtime.adapter, &meta.id).await
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  fn run_record(kind: &str, review_of: Option<&str>, worktree: Option<&str>) -> RunRecord {
    serde_json::from_value(json!({
      "id": "run-2",
      "session_id": "worker",
      "kind": kind,
      "input_event_ids": [],
      "backend": "claude-main",
      "native_session_id": "cc-session",
      "review_of_run_id": review_of,
      "worktree_path": worktree,
    }))
    .expect("run record parses")
  }

  fn worker(kind: RunKind, cwd: &str) -> WorkerRun {
    WorkerRun {
      resume_id: "cc-session".to_string(),
      backend: "claude-main".to_string(),
      kind,
      cwd: PathBuf::from(cwd),
    }
  }

  #[test]
  fn a_work_run_resumes_in_its_own_worktree_or_its_run_directory() {
    let run_dir = PathBuf::from("/runs/run-2");
    let in_worktree = run_record("work", None, Some("/worktrees/task"));
    assert_eq!(
      worker_run_of(&in_worktree, None, run_dir.clone()),
      Some(worker(RunKind::Work, "/worktrees/task"))
    );
    let repo_less = run_record("work", None, None);
    assert_eq!(
      worker_run_of(&repo_less, None, run_dir.clone()),
      Some(worker(RunKind::Work, "/runs/run-2"))
    );
  }

  #[test]
  fn a_review_run_resumes_in_the_worktree_of_the_work_run_it_reviews() {
    let review = run_record("review", Some("run-1"), None);
    let run = worker_run_of(&review, Some("/worktrees/task"), PathBuf::from("/runs/run-2"));
    assert_eq!(run, Some(worker(RunKind::Review, "/worktrees/task")));
  }

  #[test]
  fn a_run_without_a_claude_session_or_backend_names_no_worker_run() {
    let mut no_session = run_record("work", None, None);
    no_session.native_session_id = None;
    assert_eq!(worker_run_of(&no_session, None, PathBuf::from("/runs/run-2")), None);
    let mut no_backend = run_record("work", None, None);
    no_backend.backend = Some(String::new());
    assert_eq!(worker_run_of(&no_backend, None, PathBuf::from("/runs/run-2")), None);
  }

  #[test]
  fn a_worker_is_eligible_only_with_an_open_task_a_pending_trigger_and_a_directory() {
    assert!(worker_eligible(true, 1, true));
    assert!(!worker_eligible(true, 0, true));
    assert!(!worker_eligible(false, 1, true));
    assert!(!worker_eligible(true, 1, false));
  }
}
