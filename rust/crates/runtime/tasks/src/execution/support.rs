//! Helpers that the adapter's child modules share: launch errors, worker binding and record reads, cold-read specs,
//! and the native anchor match.

use super::model::*;
use super::wake::native_continuation_matches;

use crate::git::BaseBranchResolutionError;
use crate::review;
use anyhow::Context;
use charliebot_agents::quota_ledger::CooldownReason;
use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{
  ColdReadSpec, SessionMetadata, TaskSpec, ThreadMetadata, ThreadStatus, UtcDateTime,
};
use charliebot_store::run_event_scan::visit_events_from_end;
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{StoreError, StoreResult};
use serde_json::{Map, Value};
use std::path::Path;

/// The error class a launch failure's evidence records. `BaseBranchResolutionError` and `TaskInvalidError` are
/// fixed for their Rust error types; any other failure records the class the call site names.
pub(super) fn launch_error_class(error: &anyhow::Error, call_site: &'static str) -> &'static str {
  if error.downcast_ref::<BaseBranchResolutionError>().is_some() {
    return "BaseBranchResolutionError";
  }
  if error.downcast_ref::<SequenceRunWithoutControllerError>().is_some() {
    return "TaskInvalidError";
  }
  call_site
}

pub(super) fn is_worker_kind(kind: RunKind) -> bool {
  matches!(
    kind,
    RunKind::Work
      | RunKind::Review
      | RunKind::Iteration
      | RunKind::ScheduledStep
      | RunKind::ConditionsCheck
  )
}

pub(super) fn worker_binding(run_id: &str, session_id: &str, run: &RunRecord) -> ThreadMetadata {
  ThreadMetadata {
    id: run_id.to_string(),
    session_id: session_id.to_string(),
    description: String::new(),
    status: ThreadStatus::Idle,
    created_at: UtcDateTime::now(),
    started_at: run.started_at,
    completed_at: None,
    pid: run.pid,
    pid_start: run.pid_start.clone(),
    exit_code: None,
    branch_name: None,
    base_branch: None,
    repo_path: None,
    worktree_path: None,
    context: None,
    backend: None,
    model: None,
    keep_worktree: false,
    tried_backends: Vec::new(),
    task_type: None,
    extra: Map::new(),
  }
}

/// The failed run a quota-failover retry continues, with its backend, when this run is the retry a quota failover
/// registered. The switch is recorded in the session the retry belongs to.
pub(super) fn worker_failover_source(
  features: &FeatureContext,
  meta: &SessionMetadata,
  run: &RunRecord,
  option: &BackendOption,
) -> anyhow::Result<Option<(RunRecord, String)>> {
  let Some(previous_id) = run.retry_of_run_id.as_deref() else { return Ok(None) };
  let Some(previous) = features.store.read_run_sync(&meta.id, previous_id)? else {
    return Ok(None);
  };
  let from = previous.backend.clone().unwrap_or_default();
  if from == option.id || from.is_empty() {
    return Ok(None);
  }
  let switched = features.store.load_chat_events_sync(&meta.id)?.iter().rev().any(|event| {
    event.get("type").and_then(CompactValue::as_str) == Some(event_types::QUOTA_FAILOVER)
      && event
        .get(event_types::QUOTA_FAILOVER_REASON)
        .and_then(CompactValue::as_str)
        .is_some_and(|reason| CooldownReason::from_event_reason(reason).is_some())
      && event.get("from").and_then(CompactValue::as_str) == Some(from.as_str())
      && event.get("to").and_then(CompactValue::as_str) == Some(option.id.as_str())
  });
  Ok(switched.then_some((previous, from)))
}

pub(super) fn result_success(event: &Value) -> bool {
  charliebot_agents::transport::recovery::result_exit_code(std::slice::from_ref(event)) == 0
}

pub(super) fn events_log_result_success(path: &Path) -> anyhow::Result<bool> {
  let (success, _) =
    visit_events_from_end(path, &[event_types::RESULT], |event| Some(result_success(&event)))?;
  Ok(success.unwrap_or(false))
}

pub(super) fn worker_run_record(
  session_id: &str,
  run_id: &str,
  backend: &str,
  model: Option<&str>,
) -> RunRecord {
  RunRecord { kind: RunKind::Work, ..manager_run_record(session_id, run_id, backend, model) }
}

pub(super) async fn read_worker_summary_file(path: &Path) -> anyhow::Result<Option<String>> {
  let path = path.to_path_buf();
  tokio::task::spawn_blocking(move || {
    charliebot_store::run_conclusion::read_worker_summary_file(&path)
  })
  .await
  .context("joining worker summary reader")?
}

pub(super) async fn read_worker_error_file(path: &Path) -> anyhow::Result<Option<String>> {
  let path = path.to_path_buf();
  tokio::task::spawn_blocking(move || review::read_worker_error_file(&path))
    .await
    .context("joining worker error reader")?
}

/// The cold-read spec of a task. Only a cold-read node carries one, and its runs read the page it names.
pub(super) fn cold_spec<'a>(
  meta: &'a SessionMetadata,
  run_id: &str,
) -> anyhow::Result<&'a ColdReadSpec> {
  meta.task.as_ref().and_then(|task| task.cold_read.as_ref()).with_context(|| {
    format!("cold-read run {run_id} of task {} carries no cold_read spec", meta.id)
  })
}

pub(crate) fn canonical_task_spec_text(task: Option<&TaskSpec>) -> StoreResult<Option<String>> {
  task
    .map(serde_json::to_string)
    .transpose()
    .map_err(|error| StoreError::new(format!("serializing task spec: {error}")))
}

pub(super) fn native_anchor_matches(
  meta: &SessionMetadata,
  prompt_hash: &str,
  backend: &str,
  model: &str,
  reloads_instructions: bool,
) -> bool {
  native_continuation_matches(
    meta.cc_session_id.as_deref(),
    meta.native_prompt_hash.as_deref(),
    meta.native_backend.as_deref(),
    meta.native_model.as_deref(),
    prompt_hash,
    &BackendOption {
      id: backend.to_string(),
      label: backend.to_string(),
      model: model.to_string(),
      prompt_overlay: None,
      billing: None,
      backend_type: String::new(),
      type_fields: Default::default(),
      visible: true,
    },
    reloads_instructions,
  )
}

pub(super) fn manager_run_record(
  session_id: &str,
  run_id: &str,
  backend: &str,
  model: Option<&str>,
) -> RunRecord {
  RunRecord {
    charliebot_home: None,
    id: run_id.to_string(),
    session_id: session_id.to_string(),
    kind: RunKind::ManagerTurn,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: Some(backend.to_string()),
    model: model.map(str::to_string),
    native_session_id: None,
    pid: None,
    pid_start: None,
    started_at: None,
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: None,
    base_branch: None,
    branch_name: None,
    worktree_path: None,
    work_commits: None,
    review_start_sha: None,
    force_push_start_sha: None,
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
    held_since: None,
  }
}

/// The last manager turn that launched on the session before `current_run_id`. A turn that never launched has no start
/// time, so an exhausted turn that ended without a member is skipped.
pub(super) fn previous_launched_manager_run(
  features: &FeatureContext,
  session_id: &str,
  current_run_id: &str,
) -> StoreResult<Option<RunRecord>> {
  Ok(features.store.list_run_records_sync(session_id)?.into_iter().rfind(|run| {
    run.id != current_run_id && run.kind == RunKind::ManagerTurn && run.started_at.is_some()
  }))
}
