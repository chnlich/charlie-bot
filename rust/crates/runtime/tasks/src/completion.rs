//! Task close, cancel, reopen, acknowledgement, and completion evidence.

mod close_request_guard;
mod receiving_locks;
mod structured_refs;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use charliebot_core::event_types;
use charliebot_core::run_token::{RunTokenClaims, user_step_refusal};
use charliebot_services::StartupStop;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::sequence::{RestoreOutcome, SequenceCompletion};
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_store::control_events::{
  self, ACTOR_AGENT, ACTOR_SERVER, ACTOR_SYSTEM, ACTOR_USER, CloseFact,
};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskType};
use charliebot_store::run_records::{self, RunDisplayState, RunKind, RunOutcomeKind, RunRecord};
use charliebot_store::session_fork::ReplacedSourceArchive;
use charliebot_store::{
  ControlGuard, RECEIVING_SESSION, Store, StoreError, StoreHookFuture, StoreResult, layout,
  live_append,
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::cron_binding::CronBindings;
use crate::dispatch::{self, Dispatcher, RunFinishedCompletion};
use crate::initiator_notice;
use crate::midturn_delivery;
use crate::plan_close_gate;
use crate::report_runs;
use crate::restore_chain;
use crate::unsaved_work;
use crate::worker_processes;
use crate::{
  archive_gate, listener_hold,
  session_archive::{self, ArchiveMode},
  user_finished,
};

pub use crate::completion_evidence::{
  CompletionEvidence, LANDING_REF_PREFIX, LandingEvidence, REVIEW_REF_PREFIX, RUN_REF_PREFIX,
  SPEC_REF_PREFIX, SequenceCloseOutcome, review_ref, run_ref,
};

enum LandingProof {
  TaskRecord,
  SequencePush,
}

/// The task close answer's field names. The completion owner writes them, the routes re-emit them, and the CLI reads
/// them, so each name is spelled once, here.
pub const CLOSED_EVENT_ID_FIELD: &str = "closed_event_id";
pub const STOPPED_RUNS_FIELD: &str = "stopped_runs";
pub const STOPPED_PROCESSES_FIELD: &str = "stopped_processes";
pub const CANCELLED_TRIGGERS_FIELD: &str = "cancelled_triggers";
/// What a cancel could not end or record, one line each. The close is durable before these steps run, so the answer
/// reports each failure beside the close it made rather than as an error.
pub const FAILURES_FIELD: &str = "failures";
/// The last line of a run-error notice whose run the server does not run again.
pub const RUN_NOT_RERUN_CLOSING: &str =
  "The server did not run it again. Decide whether to run it again or to leave it.";
/// The last lines of a run-error notice whose run handed its scheduled-trigger inputs to the cron owner. The owner
/// runs one more fire of each cron task, and the other inputs stay with the initiator.
pub const TRIGGER_RETRY_CLOSING: &str = "The server did not run these inputs again, except each cron task fire. The cron \
   scheduler runs a cron task fire once more, unless its task has run since the fire. A fire whose id ends in \":retry\" \
   was that retry, and it does not run again. Decide whether to run the other inputs again or to leave them.";
type DeliveryRunOutcomes = (HashMap<String, RunRecord>, HashMap<String, Option<String>>);

/// The archive authority that `archive_task` decided: the operator, an agent caller with the task id of its session, or
/// the server's TTL archive scanner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArchiveAuthority {
  Operator,
  Agent { caller_task_id: String },
  Ttl,
}

struct CloseNowRequest<'a> {
  session_id: &'a str,
  request_id: &'a str,
  evidence: &'a CompletionEvidence,
  actor: &'a str,
  outcome: &'a str,
  exclude_run_ids: &'a HashSet<String>,
  exclude_input_ids: &'a HashSet<String>,
  expected_close_request_owner_run_id: Option<&'a str>,
}

/// One close fact to append plus the parent delivery its caller owns.
struct CloseAppend<'a> {
  session_id: &'a str,
  request_id: &'a str,
  outcome: &'a str,
  summary: &'a str,
  result_refs: &'a [String],
  run_ids: &'a [String],
  actor: &'a str,
  report_to: Option<&'a str>,
  archived_with: Option<&'a str>,
  archived_by: Option<&'a str>,
  sequence_outcome: Option<&'a str>,
}

/// The trigger owner that a worker's cancel stops. The trigger crate depends on this crate, so the cancel reaches the
/// owner through this trait. The wiring sets the owner once, after the trigger owner is built.
pub trait PendingTriggerCancel: Send + Sync {
  /// Cancel every pending trigger of the session. A failure is a line of the outcome, not an error, so the other
  /// triggers are still attempted and the caller reports each failure beside the cancel it made.
  fn cancel_pending<'a>(
    &'a self,
    session_id: &'a str,
  ) -> BoxFuture<'a, PendingTriggerCancelOutcome>;
}

/// What a session's pending triggers did on a cancel: the ids this call cancelled, and one line for each failure. A
/// trigger whose command could not be ended is cancelled and also listed in `failures`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PendingTriggerCancelOutcome {
  pub cancelled: Vec<String>,
  pub failures: Vec<String>,
}

/// The owner of close, cancel, reopen, acknowledgement, and close evidence for one server.
pub struct TaskCompletion {
  pub(crate) features: Arc<FeatureContext>,
  /// The dispatcher that holds this owner as its completion. It is set once, after the dispatcher is built.
  dispatcher: OnceLock<Arc<Dispatcher>>,
  /// The trigger owner the cancel stops. It is set once, after the trigger owner is built.
  triggers: OnceLock<Arc<dyn PendingTriggerCancel>>,
}

impl TaskCompletion {
  /// Build the completion owner over the server's shared feature context. Its dispatcher and trigger owner are set
  /// once they exist.
  pub fn new(features: Arc<FeatureContext>) -> Self {
    Self { features, dispatcher: OnceLock::new(), triggers: OnceLock::new() }
  }

  /// Set the dispatcher the completion reads. Called once, by the builder that creates both.
  pub fn set_dispatcher(&self, dispatcher: Arc<Dispatcher>) {
    assert!(
      self.dispatcher.set(dispatcher).is_ok(),
      "the completion owner takes its dispatcher once"
    );
  }

  /// The completion owner and the dispatcher that serves it, linked: the completion takes that dispatcher once.
  pub fn with_dispatcher(features: Arc<FeatureContext>) -> (Arc<Self>, Arc<Dispatcher>) {
    let completion = Arc::new(Self::new(Arc::clone(&features)));
    let sequence_completion: Arc<dyn SequenceCompletion> = completion.clone();
    let run_completion: Arc<dyn RunFinishedCompletion> = completion.clone();
    let dispatcher = Arc::new(Dispatcher::new(
      Arc::clone(&features.store),
      features,
      sequence_completion,
      run_completion,
    ));
    completion.set_dispatcher(Arc::clone(&dispatcher));
    (completion, dispatcher)
  }

  /// Set the trigger owner the cancel stops. Called once, by the wiring that builds the trigger owner.
  pub fn set_trigger_owner(&self, triggers: Arc<dyn PendingTriggerCancel>) {
    assert!(
      self.triggers.set(triggers).is_ok(),
      "the completion owner takes its trigger owner once"
    );
  }

  pub(crate) fn store(&self) -> &Store {
    &self.features.store
  }

  pub(crate) fn dispatcher(&self) -> StoreResult<Arc<Dispatcher>> {
    Ok(Arc::clone(
      self.dispatcher.get().expect("the completion owner is built with its dispatcher"),
    ))
  }

  fn execution_blockers(
    &self,
    session_id: &str,
    exclude_run_ids: &HashSet<String>,
  ) -> StoreResult<Vec<String>> {
    let mut blockers = self
      .store()
      .run_blockers(session_id)?
      .into_iter()
      .filter(|blocker| !exclude_run_ids.contains(&blocker.run_id))
      .map(|blocker| blocker.reason)
      .collect::<Vec<_>>();
    for descendant in self.store().descendant_ids(session_id)? {
      if self.store().task_state(&descendant)? == "open" {
        blockers.push(format!("has open descendant task {descendant}"));
      }
    }
    Ok(blockers)
  }

  fn completion_blockers(
    &self,
    session_id: &str,
    exclude_run_ids: &HashSet<String>,
    exclude_input_ids: &HashSet<String>,
  ) -> StoreResult<Vec<String>> {
    let mut blockers = self.execution_blockers(session_id, exclude_run_ids)?;
    let pending = self
      .dispatcher()?
      .pending_inputs(session_id)?
      .into_iter()
      .filter(|event| {
        event
          .get("id")
          .and_then(CompactValue::as_str)
          .is_none_or(|id| !exclude_input_ids.contains(id))
      })
      .collect::<Vec<_>>();
    if !pending.is_empty() {
      blockers.insert(0, dispatch::unprocessed_input_blocker(&pending));
    }
    Ok(blockers)
  }

  fn completion_blockers_until(
    &self,
    session_id: &str,
    exclude_run_ids: &HashSet<String>,
    exclude_input_ids: &HashSet<String>,
    should_stop: &mut (impl FnMut() -> bool + Send),
  ) -> StoreResult<Option<Vec<String>>> {
    if should_stop() {
      return Ok(None);
    }
    let mut blockers = self
      .store()
      .run_blockers(session_id)?
      .into_iter()
      .filter(|blocker| !exclude_run_ids.contains(&blocker.run_id))
      .map(|blocker| blocker.reason)
      .collect::<Vec<_>>();
    if should_stop() {
      return Ok(None);
    }
    let Some(descendants) = self.store().descendant_ids_until(session_id, should_stop)? else {
      return Ok(None);
    };
    for descendant in descendants {
      if should_stop() {
        return Ok(None);
      }
      if self.store().task_state(&descendant)? == "open" {
        blockers.push(format!("has open descendant task {descendant}"));
      }
    }
    if should_stop() {
      return Ok(None);
    }
    let pending = self.dispatcher()?.pending_inputs(session_id)?;
    if should_stop() {
      return Ok(None);
    }
    let pending = pending
      .into_iter()
      .filter(|event| {
        event
          .get("id")
          .and_then(CompactValue::as_str)
          .is_none_or(|id| !exclude_input_ids.contains(id))
      })
      .collect::<Vec<_>>();
    if !pending.is_empty() {
      blockers.insert(0, dispatch::unprocessed_input_blocker(&pending));
    }
    Ok(Some(blockers))
  }

  fn cancellation_blockers(&self, session_id: &str) -> StoreResult<Vec<String>> {
    self.execution_blockers(session_id, &HashSet::new())
  }

  fn delivery_run_outcomes(&self, meta: &SessionMetadata) -> StoreResult<DeliveryRunOutcomes> {
    let mut records = HashMap::new();
    let mut outcomes = HashMap::new();
    let facts = self.store().node_facts(&meta.id)?;
    let task_facts = facts.task()?;
    for run in self.store().list_run_records_sync(&meta.id)? {
      outcomes.insert(run.id.clone(), task_facts.run_outcomes.get(&run.id).cloned());
      records.insert(run.id.clone(), run);
    }
    for child_id in self.store().child_ids(&meta.id)? {
      let facts = self.store().node_facts(&child_id)?;
      let facts = facts.task()?;
      for run in self.store().list_run_records_sync(&child_id)? {
        outcomes.insert(run.id.clone(), facts.run_outcomes.get(&run.id).cloned());
        records.insert(run.id.clone(), run);
      }
    }
    Ok((records, outcomes))
  }

  fn evidence_blockers(
    &self,
    meta: &SessionMetadata,
    evidence: &CompletionEvidence,
  ) -> StoreResult<Vec<String>> {
    self.evidence_blockers_with_success(meta, evidence, None)
  }

  /// Validate one completion claim against this task's own facts. `succeeding_run_ids` names Runs judged as
  /// successful: an own-run archive request's still-active caller Run, whose request is re-evaluated only after it
  /// succeeds.
  fn evidence_blockers_with_success(
    &self,
    meta: &SessionMetadata,
    evidence: &CompletionEvidence,
    succeeding_run_ids: Option<&HashSet<String>>,
  ) -> StoreResult<Vec<String>> {
    let mut blockers = Vec::new();
    if evidence.summary.trim().is_empty() {
      blockers.push("completion requires a non-empty summary".to_string());
    }
    if evidence.result_refs.is_empty() {
      blockers.push("completion requires result evidence (result_refs)".to_string());
    }
    let (records, mut outcomes) = self.delivery_run_outcomes(meta)?;
    let judged_success_run_ids = succeeding_run_ids.into_iter().flatten();
    for run_id in judged_success_run_ids {
      outcomes.insert(run_id.clone(), Some(RunOutcomeKind::Success.as_str().to_string()));
    }
    let some_run_judged_success = succeeding_run_ids.is_some_and(|run_ids| !run_ids.is_empty());
    let facts = self.store().node_facts(&meta.id)?;
    let facts = facts.task()?;
    let mut claimed = HashSet::new();
    for run_id in &evidence.run_ids {
      let Some(run) = records.get(run_id) else {
        blockers.push(format!("run {run_id} is not a Run of task {} or its children", meta.id));
        continue;
      };
      claimed.insert(run_id.as_str());
      if outcomes.get(run_id).and_then(Option::as_deref) != Some(RunOutcomeKind::Success.as_str()) {
        let bare_exit =
          if run.exit_code == Some(0) { " (a bare exit code is not evidence)" } else { "" };
        blockers.push(format!("run {run_id} has no successful run_finished fact{bare_exit}"));
      }
    }
    if !evidence.run_ids.is_empty() && claimed.is_empty() {
      blockers.push("completion evidence names no delivery Run of this task".to_string());
    }
    if evidence.run_ids.is_empty() && !some_run_judged_success {
      if outcomes
        .values()
        .any(|outcome| outcome.as_deref() == Some(RunOutcomeKind::Success.as_str()))
      {
        blockers.push("completion requires delivery run evidence (run_ids)".to_string());
      } else if outcomes
        .values()
        .any(|outcome| outcome.as_deref() == Some(RunOutcomeKind::Failed.as_str()))
      {
        blockers.push(
          "completion requires delivery run evidence (run_ids); failed Runs are not completion evidence".to_string(),
        );
      }
    }
    for result_ref in &evidence.result_refs {
      blockers.extend(self.structured_ref_blockers(meta, result_ref, &records, facts, evidence));
    }

    let claimed_work_ids = evidence.run_ids.iter().map(String::as_str).collect::<HashSet<_>>();
    for review_id in &evidence.review_run_ids {
      let Some(review) = records
        .get(review_id)
        .filter(|run| run.kind == RunKind::Review && run.session_id == meta.id)
      else {
        blockers.push(format!("run {review_id} is not a review Run of task {}", meta.id));
        continue;
      };
      if facts.run_outcomes.get(review_id).map(String::as_str)
        != Some(RunOutcomeKind::Success.as_str())
      {
        blockers.push(format!("review run {review_id} has no successful run_finished fact"));
        continue;
      }
      if let Some(review_of) = review.review_of_run_id.as_deref() {
        if !claimed_work_ids.contains(review_of) {
          blockers.push(format!(
            "review run {review_id} reviews work run {review_of}, which this completion claim does not name"
          ));
        }
      } else if !claimed_work_ids.is_empty() {
        blockers.push(format!(
          "review run {review_id} is not chained to a work Run (review_of_run_id is unset; it cannot prove which work it reviewed)"
        ));
      }
    }
    if meta.task.as_ref().is_some_and(|task| task.task_type == Some(TaskType::Implement)) {
      let successful_reviews = evidence.review_run_ids.iter().any(|review_id| {
        records.get(review_id).is_some_and(|run| {
          run.kind == RunKind::Review
            && run.session_id == meta.id
            && facts.run_outcomes.get(review_id).map(String::as_str)
              == Some(RunOutcomeKind::Success.as_str())
            && run
              .review_of_run_id
              .as_deref()
              .is_none_or(|run_id| evidence.run_ids.contains(&run_id.to_string()))
        })
      });
      let has_review_ref =
        evidence.result_refs.iter().any(|result_ref| result_ref.starts_with(REVIEW_REF_PREFIX));
      if !successful_reviews && !has_review_ref {
        blockers
          .push("implement completion requires a successful review run of this task".to_string());
      }
      if meta.task.as_ref().is_some_and(|task| task.repo_path.is_some())
        && evidence.landing.is_none()
        && !evidence.result_refs.iter().any(|result_ref| result_ref.starts_with(LANDING_REF_PREFIX))
      {
        blockers.push("implement completion requires target-branch landing evidence".to_string());
      }
    }
    Ok(blockers)
  }

  fn landing_claims(&self, evidence: &CompletionEvidence) -> Vec<(String, String, Option<String>)> {
    let mut claims = Vec::new();
    if let Some(landing) = &evidence.landing {
      claims.push((landing.branch.clone(), landing.commit.clone(), landing.repo_path.clone()));
    }
    for result_ref in &evidence.result_refs {
      if let Some(body) = result_ref.strip_prefix(LANDING_REF_PREFIX)
        && let Some((branch, commit)) =
          body.split_once('@').filter(|(branch, commit)| !branch.is_empty() && !commit.is_empty())
      {
        claims.push((branch.to_string(), commit.to_string(), None));
      }
    }
    claims
  }

  async fn landing_blockers(
    &self,
    meta: &SessionMetadata,
    evidence: &CompletionEvidence,
    proof: LandingProof,
  ) -> StoreResult<Vec<String>> {
    let mut blockers = Vec::new();
    let claims = self.landing_claims(evidence);
    if claims.is_empty() {
      return Ok(blockers);
    }
    let records = self.store().list_run_records_sync(&meta.id)?;
    let landing_record = match proof {
      LandingProof::TaskRecord => {
        crate::land::read_landing_record(&self.store().session_dir(&meta.id)).map_err(|error| {
          StoreError::new(format!("cannot read the task landing record: {error:#}"))
        })?
      }
      LandingProof::SequencePush => None,
    };
    let mut fallback_repo = meta.task.as_ref().and_then(|task| task.repo_path.clone());
    if fallback_repo.is_none() {
      fallback_repo = records.iter().find_map(|run| run.repo_path.clone());
    }
    for (branch, commit, repo_override) in claims {
      let Some(repo) = repo_override.or_else(|| fallback_repo.clone()) else {
        blockers.push(format!(
          "landing {branch}@{commit} cannot be verified: no repository is recorded for this task or its runs"
        ));
        continue;
      };
      let (landed, reason) = match proof {
        LandingProof::SequencePush => {
          let target = crate::review_text::review_landing_target(&branch);
          crate::git::git_verify_commit_landed(Path::new(&repo), &target, &commit).await
        }
        LandingProof::TaskRecord => {
          crate::branch_delivery::claim_published(
            meta,
            &records,
            landing_record.as_ref(),
            Path::new(&repo),
            &branch,
            &commit,
          )
          .await
        }
      };
      if !landed {
        blockers
          .push(format!("landing evidence unverified in {repo}: {branch}@{commit}: {reason}"));
      }
    }
    Ok(blockers)
  }

  pub async fn verified_evidence_blockers(
    &self,
    meta: &SessionMetadata,
    evidence: &CompletionEvidence,
    succeeding_run_ids: Option<&HashSet<String>>,
  ) -> StoreResult<Vec<String>> {
    let mut blockers = self.evidence_blockers_with_success(meta, evidence, succeeding_run_ids)?;
    blockers.extend(self.landing_blockers(meta, evidence, LandingProof::TaskRecord).await?);
    Ok(blockers)
  }

  // ------------------------------------------------------------------
  // Archive
  // ------------------------------------------------------------------

  /// Archive one task. An operator closes its subtree. An agent closes its own task through its active Run, or as a
  /// manager archives a task of its subtree, or another task with `non_child`. A session's call that names no run
  /// closes other tasks only: its own close waits for the run that asked for it, and for the user.
  pub async fn archive_task(
    &self,
    session_id: &str,
    request_id: &str,
    evidence: &CompletionEvidence,
    caller: &CallerIdentity,
    non_child: bool,
  ) -> StoreResult<(usize, Value)> {
    if request_id.is_empty() {
      return Err(StoreError::invalid("request_id is required for archive"));
    }
    user_finished::require_own_task(session_id, evidence.user_finished, caller)?;
    match caller {
      CallerIdentity::Operator => {
        if let Some(replay) = self.replay_close_request(session_id, request_id)? {
          return Ok(replay);
        }
        let summary =
          if evidence.summary.is_empty() { "archived by the user" } else { &evidence.summary };
        let archived = self
          .archive_subtree(
            session_id,
            Some(request_id),
            summary,
            &evidence.result_refs,
            &evidence.run_ids,
            &ArchiveAuthority::Operator,
          )
          .await?;
        Ok((200, json!({"archived": archived})))
      }
      CallerIdentity::Agent { claims } if claims.session_id == session_id => {
        self.archive_own_task(session_id, request_id, evidence, &claims.run_id).await
      }
      CallerIdentity::Session { session_id: own } if own == session_id => {
        Err(StoreError::forbidden(user_step_refusal("archiving a session outside its live run")))
      }
      CallerIdentity::Session { session_id: caller_task_id }
      | CallerIdentity::Agent { claims: RunTokenClaims { session_id: caller_task_id, .. } } => {
        self.archive_other_task(session_id, request_id, evidence, caller_task_id, non_child).await
      }
    }
  }

  /// The agent's own-task archive: the close waits for the caller's own active Run to finish.
  async fn archive_own_task(
    &self,
    session_id: &str,
    request_id: &str,
    evidence: &CompletionEvidence,
    caller_run_id: &str,
  ) -> StoreResult<(usize, Value)> {
    let meta = self.store().load_task_meta(session_id).await?;
    if meta.profile != TaskProfile::Manager {
      return Err(StoreError::forbidden("own-task archive requests come from manager tasks only"));
    }
    if session_archive::mode_of(&meta)? == ArchiveMode::Ttl {
      return Err(StoreError::conflict(vec![
        "session archives by ttl; the server archives it".to_string(),
      ]));
    }
    let run = self.store().read_run_sync(session_id, caller_run_id)?.ok_or_else(|| {
      StoreError::invalid(format!("caller run {caller_run_id} not found in task {session_id}"))
    })?;
    let events = self.store().load_all_facts(session_id)?;
    if run_records::terminal_outcome(&events, &run.id)?.is_some()
      || self.store().run_display_state(session_id, &run.id)? != RunDisplayState::Running
    {
      return Err(StoreError::conflict(vec![format!(
        "caller run {caller_run_id} is not active; it cannot request archive"
      )]));
    }
    if let Some(replay) = self.replay_close_request(session_id, request_id)? {
      return Ok(replay);
    }
    user_finished::require_user_done(self.store(), session_id, &meta, evidence.user_finished)?;
    let mut blockers = self.own_run_close_blockers(session_id, &run, evidence).await?;
    blockers.extend(CronBindings::read(&self.features)?.blockers(&[session_id.to_string()]));
    blockers.extend(plan_close_gate::archive_blockers(&self.features, &[session_id.to_string()])?);
    if !blockers.is_empty() {
      return Err(StoreError::conflict(sorted_unique(blockers)));
    }
    self.save_close_request(session_id, request_id, &run.id, evidence).await
  }

  /// One agent archive of another task: manager callers only, inside the caller's subtree, or another task with the
  /// caller's `non_child` confirmation.
  async fn archive_other_task(
    &self,
    session_id: &str,
    request_id: &str,
    evidence: &CompletionEvidence,
    caller_task_id: &str,
    non_child: bool,
  ) -> StoreResult<(usize, Value)> {
    let caller_meta = self.store().load_task_meta(caller_task_id).await?;
    if caller_meta.profile != TaskProfile::Manager {
      return Err(StoreError::forbidden("only a manager can archive another task"));
    }
    let inside_subtree = {
      let guard = self.store().control_lock_after_tree_index()?.await?;
      let inside = self.store().task_below_caller(caller_task_id, session_id)?;
      guard.release().await?;
      inside
    };
    if !inside_subtree && !non_child {
      return Err(StoreError::forbidden(format!(
        "task {session_id} is outside the caller's subtree; pass --archive-non-child to archive it"
      )));
    }
    if let Some(replay) = self.replay_close_request(session_id, request_id)? {
      return Ok(replay);
    }
    let summary = if evidence.summary.is_empty() {
      format!("archived by {caller_task_id}")
    } else {
      evidence.summary.clone()
    };
    let archived = self
      .archive_subtree(
        session_id,
        Some(request_id),
        &summary,
        &evidence.result_refs,
        &evidence.run_ids,
        &ArchiveAuthority::Agent { caller_task_id: caller_task_id.to_string() },
      )
      .await?;
    Ok((200, json!({"archived": archived})))
  }

  /// Archive an open task subtree and report the target close to its parent. The authority carries the decision
  /// `archive_task` made: the operator, or an agent caller with its task id.
  pub async fn archive_subtree(
    &self,
    session_id: &str,
    request_id: Option<&str>,
    summary: &str,
    result_refs: &[String],
    run_ids: &[String],
    authority: &ArchiveAuthority,
  ) -> StoreResult<Vec<String>> {
    let (actor, archived_by) = match authority {
      ArchiveAuthority::Operator => (ACTOR_USER, None),
      ArchiveAuthority::Agent { caller_task_id } => (ACTOR_AGENT, Some(caller_task_id.as_str())),
      ArchiveAuthority::Ttl => (ACTOR_SERVER, None),
    };
    let request_id = match request_id {
      None => format!("archive-{}", Uuid::new_v4()),
      Some("") => return Err(StoreError::invalid("request_id is required for archive")),
      Some(request_id) => request_id.to_string(),
    };
    let ttl_minutes =
      session_archive::ttl_minutes_for(&self.features, *authority == ArchiveAuthority::Ttl)?;
    let store = self.store();
    let read_bindings = || match authority {
      ArchiveAuthority::Operator => Ok(CronBindings::default()),
      ArchiveAuthority::Agent { .. } | ArchiveAuthority::Ttl => CronBindings::read(&self.features),
    };
    let by_agent = matches!(authority, ArchiveAuthority::Agent { .. });
    let bindings = read_bindings()?;
    // The locked gates answer from held run listings, as in `own_run_close_blockers`.
    let _run_lists = store.hold_all_run_lists();
    // A subtree that cannot be listed leaves nothing to read ahead; the gates below report it.
    let ahead = self.subtree_ids(session_id).unwrap_or_default();
    // A run that is still recording its end would refuse the archive as unfinished.
    for sid in &ahead {
      store.await_finishes(sid).await?;
    }
    let _ = self.archive_run_blockers(&ahead);
    let gate_sessions = ahead.iter().map(String::as_str).collect::<Vec<_>>();
    let (mut subtree, mut parent_id) = {
      let guard = store.control_lock_after_tree_index_with_facts(&gate_sessions).await?;
      let meta = store.load_task_meta(session_id).await?;
      if store.task_state(session_id)? != "open" {
        guard.release().await?;
        return Ok(Vec::new());
      }
      let subtree = self.subtree_ids(session_id)?;
      let mut blockers = archive_gate::commit_gate_for(
        store,
        &self.dispatcher()?,
        &meta,
        &subtree,
        by_agent,
        ttl_minutes,
      )
      .await?;
      blockers.extend(self.archive_run_blockers(&subtree)?);
      blockers.extend(bindings.blockers(&subtree));
      if by_agent {
        blockers.extend(plan_close_gate::archive_blockers(&self.features, &subtree)?);
      }
      if !blockers.is_empty() {
        return Err(StoreError::conflict(sorted_unique(blockers)));
      }
      guard.release().await?;
      (subtree, meta.task_parent_id.clone())
    };

    // The first build of an aggregator reads the whole log, so the builds run before the lock.
    for sid in subtree.iter().chain(&parent_id) {
      store.prime_aggregator(sid).await?;
    }
    for sid in &subtree {
      self.features.hooks.disarm_idle_compaction(sid);
    }
    session_archive::checkpoint(session_archive::point::ARCHIVE_BEFORE_COMMIT, session_id).await;
    let mut archived: Vec<String> = Vec::new();
    let parent_epoch;
    let mut announcements: Vec<(String, ChatEvent, Option<u64>)> = Vec::new();
    let mut report = ChatEvent::Null;
    let mut report_created = false;
    let bindings = read_bindings()?;
    {
      let (_targets, guard) = self.lock_archive_commit(session_id, &mut subtree).await?;
      session_archive::checkpoint_locked(
        session_archive::point::ARCHIVE_IN_COMMIT,
        session_id,
        &guard,
      )
      .await;
      let target_meta = store.load_task_meta(session_id).await?;
      if store.task_state(session_id)? != "open" {
        guard.release().await?;
        return Ok(Vec::new());
      }
      let mut blockers = archive_gate::commit_gate_for(
        store,
        &self.dispatcher()?,
        &target_meta,
        &subtree,
        by_agent,
        ttl_minutes,
      )
      .await?;
      blockers.extend(self.archive_run_blockers(&subtree)?);
      blockers.extend(bindings.blockers(&subtree));
      if by_agent {
        blockers.extend(plan_close_gate::archive_blockers(&self.features, &subtree)?);
      }
      if !blockers.is_empty() {
        return Err(StoreError::conflict(sorted_unique(blockers)));
      }
      parent_id.clone_from(&target_meta.task_parent_id);
      parent_epoch = parent_id.as_deref().and_then(|parent| store.live_aggregator_epoch(parent));
      for sid in &subtree {
        if store.task_state(sid)? != "open" {
          continue;
        }
        let is_target = sid == session_id;
        let epoch = store.live_aggregator_epoch(sid);
        let (close_event, delivered_report, created) = self
          .append_closed(
            &guard,
            CloseAppend {
              session_id: sid,
              request_id: &request_id,
              outcome: "archived",
              summary: if is_target { summary } else { "" },
              result_refs: if is_target { result_refs } else { &[] },
              run_ids: if is_target { run_ids } else { &[] },
              actor,
              report_to: if is_target { parent_id.as_deref() } else { None },
              archived_with: if is_target { None } else { Some(session_id) },
              archived_by: if is_target { archived_by } else { None },
              sequence_outcome: None,
            },
          )
          .await?;
        archived.push(sid.clone());
        announcements.push((sid.clone(), close_event, epoch));
        if is_target {
          report = delivered_report;
          report_created = created;
        }
      }
      guard.release().await?;
    }
    // The sequence's archive duty runs only once the close facts are durable: a rolled-back fact would leave the hook
    // acting on a close that never landed. Recovery runs it again for an archived session, after a crash here.
    for sid in &archived {
      store.sequence_archive_on_archive(sid).await?;
    }

    for (sid, event, epoch) in announcements {
      live_append::announce_without_cold_build(&self.features.store, &sid, &event, epoch).await?;
    }
    if report_created && let Some(parent_id) = parent_id.as_deref() {
      live_append::announce_without_cold_build(
        &self.features.store,
        parent_id,
        &report,
        parent_epoch,
      )
      .await?;
    }
    if report_created
      && let Some(parent_id) = parent_id.as_deref()
      && let Err(error) = self.dispatcher()?.wake_parent(parent_id, &report).await
    {
      tracing::warn!(target: "charliebot_tasks", session_id, parent = parent_id, report = ?report.get("id"), error = %error, "archive_parent_wake_failed");
      self.dispatcher()?.retry_parent_wake(parent_id, session_id, "archive_parent_wake_failed");
    }
    Ok(archived)
  }

  /// The target and every descendant, parent before child.
  fn subtree_ids(&self, session_id: &str) -> StoreResult<Vec<String>> {
    let mut subtree = vec![session_id.to_string()];
    subtree.extend(self.store().descendant_ids(session_id)?);
    Ok(subtree)
  }

  /// Every unfinished Run blocker across a subtree, before any close fact is written.
  fn archive_run_blockers(&self, subtree: &[String]) -> StoreResult<Vec<String>> {
    let mut blockers = Vec::new();
    for sid in subtree {
      for blocker in self.store().run_blockers(sid)? {
        blockers.push(format!("{sid}: {}", blocker.reason));
      }
    }
    blockers.sort();
    Ok(blockers)
  }

  /// Close an elone source with archive facts while its caller holds the tree lock.
  pub async fn archive_replaced_source_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    successor_id: &str,
  ) -> StoreResult<()> {
    if self.store().task_state(session_id)? != "open" {
      return Ok(());
    }
    let request_id = format!("elone-{}", Uuid::new_v4());
    let summary = format!("archived by elone successor {successor_id}");
    self
      .append_closed(
        guard,
        CloseAppend {
          session_id,
          request_id: &request_id,
          outcome: "archived",
          summary: &summary,
          result_refs: &[],
          run_ids: &[],
          actor: ACTOR_USER,
          report_to: None,
          archived_with: None,
          archived_by: None,
          sequence_outcome: None,
        },
      )
      .await?;
    Ok(())
  }

  /// Archive a failed worker after its report lands, when no work remains.
  pub async fn archive_unsuccessful_worker(
    &self,
    session_id: &str,
    run_id: &str,
    outcome: &str,
  ) -> StoreResult<bool> {
    let store = self.store();
    let epoch = store.prime_aggregator(session_id).await?;
    let request_id = format!("unsuccessful:{run_id}");
    let _run_lists = store.hold_session_run_lists(session_id);
    // Warm the shared history read, the metadata and the fact folds outside the lock; the in-lock
    // reads answer from the warm caches.
    let _ = store.load_meta(session_id).await;
    let _ = store.load_all_facts_shared_sync(session_id)?;
    let _ = store.node_facts(session_id)?;
    let _ = store.run_facts(session_id)?;
    let _ = store.list_run_records_sync(session_id)?;
    let close_event;
    {
      let _target = self.store().place_locks([(RECEIVING_SESSION, session_id)]).await;
      let guard = store.control_lock_after_tree_index_with_facts(&[session_id]).await?;
      let meta = store.load_task_meta(session_id).await?;
      let declined = meta.profile != TaskProfile::Worker
        || store.task_state(session_id)? != "open"
        || store.last_ended_run_id(session_id)?.as_deref() != Some(run_id)
        || !self.execution_blockers(session_id, &HashSet::new())?.is_empty()
        || self.pause_reason(session_id)?.is_some()
        || close_request_answered(store, session_id, &request_id)?;
      if declined {
        guard.release().await?;
        return Ok(false);
      }
      let summary = format!("run {run_id} ended {outcome}; archived by the server");
      let run_ids = [run_id.to_string()];
      let (event, _report, _created) = self
        .append_closed(
          &guard,
          CloseAppend {
            session_id,
            request_id: &request_id,
            outcome: "archived",
            summary: &summary,
            result_refs: &[],
            run_ids: &run_ids,
            actor: ACTOR_SYSTEM,
            report_to: None,
            archived_with: None,
            archived_by: None,
            sequence_outcome: None,
          },
        )
        .await?;
      close_event = event;
      guard.release().await?;
    }
    // As in `archive_subtree`: after the close fact is durable.
    store.sequence_archive_on_archive(session_id).await?;
    store.announce_appended_event(session_id, &close_event, epoch).await?;
    Ok(true)
  }

  /// The answer a close request with `request_id` already has: 202 while a `task_close_requested` line names it, else
  /// 200 with the first `task_closed` line that names it. The node's fold keeps both kinds of line as the raw history
  /// holds them, so the answer reads no log while the facts are folded or sealed.
  fn replay_close_request(
    &self,
    session_id: &str,
    request_id: &str,
  ) -> StoreResult<Option<(usize, Value)>> {
    let facts = self.store().node_facts(session_id)?;
    let Ok(task) = facts.task() else {
      return self.replay_close_request_scanned(session_id, request_id);
    };
    if task.close_request_ids.contains(request_id) {
      return Ok(Some((202, self.pending_close_answer(session_id, request_id)?)));
    }
    Ok(task.first_close_by_request.get(request_id).map(|event| {
      (200, json!({"session_id": session_id, CLOSED_EVENT_ID_FIELD: event.get("id").map(CompactValue::to_value)}))
    }))
  }

  /// [`Self::replay_close_request`] for a history whose task facts failed to fold: the history is scanned unfolded.
  fn replay_close_request_scanned(
    &self,
    session_id: &str,
    request_id: &str,
  ) -> StoreResult<Option<(usize, Value)>> {
    // Scans the full fact history through shared event views, so a replayed run does not clone every event.
    let events = self.store().load_all_facts_view_sync(session_id)?;
    for event in events.iter() {
      if event.get("type").and_then(CompactValue::as_str) == Some(event_types::TASK_CLOSE_REQUESTED)
        && event.get(event_types::REQUEST_ID).and_then(CompactValue::as_str) == Some(request_id)
      {
        return Ok(Some((202, self.pending_close_answer(session_id, request_id)?)));
      }
    }
    for event in events.iter() {
      if event.get("type").and_then(CompactValue::as_str) == Some(event_types::TASK_CLOSED)
        && event.get(event_types::REQUEST_ID).and_then(CompactValue::as_str) == Some(request_id)
      {
        return Ok(Some((
          200,
          json!({"session_id": session_id, CLOSED_EVENT_ID_FIELD: event.get("id").map(CompactValue::to_value)}),
        )));
      }
    }
    Ok(None)
  }

  async fn own_run_close_blockers(
    &self,
    session_id: &str,
    run: &RunRecord,
    evidence: &CompletionEvidence,
  ) -> StoreResult<Vec<String>> {
    // Mid-turn delivery names every input it handed the live Run in the run's raw log, and the finish claim reads the
    // same record. The request excludes those ids whether or not the run's durable claim carries them yet.
    let mut excluded_inputs = run.input_event_ids.iter().cloned().collect::<HashSet<_>>();
    let facts = self.store().load_all_facts(session_id)?;
    excluded_inputs.extend(midturn_delivery::delivered_input_ids(&facts, &run.id));
    let excluded_runs = HashSet::from([run.id.clone()]);
    let blockers = {
      // Each listing reads every run's record file, so the checks run once before the lock and drop that verdict. The
      // locked checks answer from the held listings unless a record changed since.
      let _run_lists = self.store().hold_all_run_lists();
      let meta = self.store().load_task_meta(session_id).await?;
      let _ = self.completion_blockers(session_id, &excluded_runs, &excluded_inputs);
      let _ = self.evidence_blockers_with_success(&meta, evidence, Some(&excluded_runs));
      let guard = self.store().control_lock_after_tree_index_with_facts(&[session_id]).await?;
      let meta = self.store().load_task_meta(session_id).await?;
      let mut blockers = self.completion_blockers(session_id, &excluded_runs, &excluded_inputs)?;
      blockers.extend(self.evidence_blockers_with_success(
        &meta,
        evidence,
        Some(&excluded_runs),
      )?);
      guard.release().await?;
      blockers
    };
    let meta = self.store().load_task_meta(session_id).await?;
    let mut blockers = blockers;
    blockers.extend(self.landing_blockers(&meta, evidence, LandingProof::TaskRecord).await?);
    Ok(blockers)
  }

  async fn save_close_request(
    &self,
    session_id: &str,
    request_id: &str,
    owner_run_id: &str,
    evidence: &CompletionEvidence,
  ) -> StoreResult<(usize, Value)> {
    let guard = self.store().control_lock_with_facts(&[session_id]).await?;
    if let Some(replay) = self.replay_close_request(session_id, request_id)? {
      guard.release().await?;
      return Ok(replay);
    }
    let mut event = control_events::build_control_event(
      event_types::TASK_CLOSE_REQUESTED,
      ACTOR_SYSTEM,
      session_id,
      Some(&control_events::stable_close_request_event_id(session_id, request_id)),
      None,
      [
        (event_types::REQUEST_ID.to_string(), json!(request_id)),
        (event_types::OWNER_RUN_ID.to_string(), json!(owner_run_id)),
        ("summary".to_string(), json!(evidence.summary)),
        (event_types::RESULT_REFS.to_string(), json!(evidence.result_refs)),
        (event_types::RUN_IDS.to_string(), json!(evidence.run_ids)),
      ],
    );
    user_finished::stamp(&mut event, evidence.user_finished);
    self.store().append_control_fact(&guard, session_id, event).await?;
    guard.release().await?;
    tracing::info!(
      target: "charliebot_tasks",
      session_id,
      request_id,
      owner_run_id,
      "{}",
      event_types::TASK_CLOSE_REQUESTED
    );
    Ok((202, self.pending_close_answer(session_id, request_id)?))
  }

  #[allow(clippy::too_many_arguments)]
  async fn close_now(
    &self,
    session_id: &str,
    request_id: &str,
    evidence: &CompletionEvidence,
    actor: &str,
    outcome: &str,
    exclude_run_ids: &HashSet<String>,
    exclude_input_ids: &HashSet<String>,
  ) -> StoreResult<(usize, Value)> {
    Ok(
      self
        .close_now_inner(
          CloseNowRequest {
            session_id,
            request_id,
            evidence,
            actor,
            outcome,
            exclude_run_ids,
            exclude_input_ids,
            expected_close_request_owner_run_id: None,
          },
          None,
        )
        .await?
        .expect("a close without a startup stop completes"),
    )
  }

  async fn close_now_inner(
    &self,
    request: CloseNowRequest<'_>,
    stop: Option<&StartupStop>,
  ) -> StoreResult<Option<(usize, Value)>> {
    let CloseNowRequest {
      session_id,
      request_id,
      evidence,
      actor,
      outcome,
      exclude_run_ids,
      exclude_input_ids,
      expected_close_request_owner_run_id,
    } = request;
    let succeeding_run_ids = (outcome == "archived").then(|| exclude_run_ids.clone());
    let succeeding = succeeding_run_ids.as_ref();
    // The locked checks answer from held run listings, as in `own_run_close_blockers`. A startup close keeps its stop
    // checks between the reads, so only a request's close reads them ahead here.
    let _run_lists = self.store().hold_all_run_lists();
    if stop.is_none() {
      let _ = self.completion_blockers(session_id, exclude_run_ids, exclude_input_ids);
    }
    let (meta, blockers) = {
      let guard = self.store().control_lock_after_tree_index_with_facts(&[session_id]).await?;
      let meta = self.store().load_task_meta(session_id).await?;
      let blockers = match stop {
        Some(stop) => {
          let mut should_stop = || stop.is_cancelled();
          match self.completion_blockers_until(
            session_id,
            exclude_run_ids,
            exclude_input_ids,
            &mut should_stop,
          )? {
            Some(blockers) => blockers,
            None => return Ok(None),
          }
        }
        None => self.completion_blockers(session_id, exclude_run_ids, exclude_input_ids)?,
      };
      guard.release().await?;
      (meta, blockers)
    };
    if !blockers.is_empty() {
      return Err(StoreError::conflict(sorted_unique(blockers)));
    }
    if stop.is_some_and(StartupStop::is_cancelled) {
      return Ok(None);
    }
    let evidence_blockers = self.verified_evidence_blockers(&meta, evidence, succeeding).await?;
    if !evidence_blockers.is_empty() {
      return Err(StoreError::conflict(sorted_unique(evidence_blockers)));
    }
    if stop.is_some_and(StartupStop::is_cancelled) {
      return Ok(None);
    }

    let child_epoch = self.store().prime_aggregator(session_id).await?;
    if stop.is_some_and(StartupStop::is_cancelled) {
      return Ok(None);
    }
    let parent_epoch = match meta.task_parent_id.as_deref() {
      Some(parent_id) => Some(self.store().prime_aggregator(parent_id).await?),
      None => None,
    };
    if stop.is_some_and(StartupStop::is_cancelled) {
      return Ok(None);
    }
    // The close fact holds the summary with its model lines, so a redelivered report reads no run log again.
    let mut summary =
      report_runs::close_summary(self.store(), session_id, evidence, outcome == "completed").await;
    if outcome == "completed" {
      summary =
        unsaved_work::with_unsaved_work(&self.features, &meta, &evidence.run_ids, summary).await;
    }
    if stop.is_some_and(StartupStop::is_cancelled) {
      return Ok(None);
    }
    // Only an accepted agent request names an owner run; a task may have bound the session since it was accepted.
    let bindings = match expected_close_request_owner_run_id {
      Some(_) => CronBindings::read(&self.features)?,
      None => CronBindings::default(),
    };
    let (fresh_meta, close_event, report, report_created) = {
      let _target = self.store().place_locks([(RECEIVING_SESSION, session_id)]).await;
      let read = meta.task_parent_id.as_deref().into_iter().chain([session_id]).collect::<Vec<_>>();
      let guard = self.store().control_lock_after_tree_index_with_facts(&read).await?;
      if stop.is_some_and(StartupStop::is_cancelled) {
        return Ok(None);
      }
      if self.store().task_state(session_id)? != "open" {
        return Err(StoreError::conflict(vec![format!("task {session_id} is no longer open")]));
      }
      if let Some(owner_run_id) = expected_close_request_owner_run_id {
        let facts = self.store().node_facts(session_id)?;
        if !close_request_guard::is_pending(facts.task()?, request_id, owner_run_id)
          || user_finished::request_waits(self.store(), session_id, evidence.user_finished)?
          || listener_hold::reason(&self.features, session_id)?.is_some()
        {
          guard.release().await?;
          return Ok(Some((200, json!({"session_id": session_id}))));
        }
      }
      let fresh_meta = self.store().load_task_meta(session_id).await?;
      let mut blockers = match stop {
        Some(stop) => {
          let mut should_stop = || stop.is_cancelled();
          match self.completion_blockers_until(
            session_id,
            exclude_run_ids,
            exclude_input_ids,
            &mut should_stop,
          )? {
            Some(blockers) => blockers,
            None => return Ok(None),
          }
        }
        None => self.completion_blockers(session_id, exclude_run_ids, exclude_input_ids)?,
      };
      blockers.extend(self.evidence_blockers_with_success(&fresh_meta, evidence, succeeding)?);
      blockers.extend(bindings.blockers(&[session_id.to_string()]));
      if expected_close_request_owner_run_id.is_some() {
        blockers
          .extend(plan_close_gate::archive_blockers(&self.features, &[session_id.to_string()])?);
      }
      let blockers = sorted_unique(blockers);
      if !blockers.is_empty() {
        return Err(StoreError::conflict(blockers));
      }
      let (close_event, report, report_created) = self
        .append_closed(
          &guard,
          CloseAppend {
            session_id,
            request_id,
            outcome,
            summary: &summary,
            result_refs: &evidence.result_refs,
            run_ids: &evidence.run_ids,
            actor,
            report_to: fresh_meta.task_parent_id.as_deref(),
            archived_with: None,
            archived_by: None,
            sequence_outcome: None,
          },
        )
        .await?;
      guard.release().await?;
      (fresh_meta, close_event, report, report_created)
    };
    self.store().announce_appended_event(session_id, &close_event, child_epoch).await?;
    if report_created
      && let (Some(parent_id), Some(epoch)) = (fresh_meta.task_parent_id.as_deref(), parent_epoch)
    {
      self.store().announce_appended_event(parent_id, &report, epoch).await?;
    }
    if report_created
      && let Some(parent_id) = fresh_meta.task_parent_id.as_deref()
      && let Err(error) = self.dispatcher()?.wake_parent(parent_id, &report).await
    {
      tracing::warn!(target: "charliebot_tasks", session_id, parent = parent_id, report = ?report.get("id"), error = %error, "close_parent_wake_failed");
      self.dispatcher()?.retry_parent_wake(parent_id, session_id, "close_parent_wake_failed");
    }
    Ok(Some((
      200,
      json!({"session_id": session_id, CLOSED_EVENT_ID_FIELD: close_event.get("id").map(CompactValue::to_value)}),
    )))
  }

  /// Append one `task_closed` fact, start the closed session's browser sweep, then deliver its parent report. The
  /// caller holds the control lock.
  async fn append_closed(
    &self,
    guard: &ControlGuard,
    append: CloseAppend<'_>,
  ) -> StoreResult<(ChatEvent, ChatEvent, bool)> {
    let CloseAppend {
      session_id,
      request_id,
      outcome,
      summary,
      result_refs,
      run_ids,
      actor,
      report_to,
      archived_with,
      archived_by,
      sequence_outcome,
    } = append;
    let archived = match outcome {
      "archived" => true,
      "completed" | "cancelled" => false,
      other => return Err(StoreError::new(format!("unknown task close outcome: {other}"))),
    };
    let close_event = control_events::close_event(CloseFact {
      session_id,
      request_id,
      outcome,
      summary,
      result_refs,
      run_ids,
      report_to,
      sequence_outcome: if archived { None } else { sequence_outcome },
      archived_with: if archived { archived_with } else { None },
      archived_by: if archived { archived_by } else { None },
      actor,
    });
    let close_event = self.store().append_control_fact(guard, session_id, close_event).await?;
    Self::spawn_session_browser_sweep(session_id, self.store().config().charliebot_home.clone());
    let report_outcome = sequence_outcome.unwrap_or(outcome);
    let (report, report_created) = self
      .dispatcher()?
      .deliver_child_report_locked_as_actor(
        guard,
        session_id,
        close_event.clone(),
        report_outcome,
        summary,
        Some(result_refs),
        report_to,
        ACTOR_SYSTEM,
        dispatch::deferred_delivery::close_report_is_deferred(&close_event),
      )
      .await?;
    Ok((close_event, report, report_created))
  }

  /// End the closed session's browsers without waiting for them: the close returns while the sweep runs on the
  /// blocking pool, and the sweep logs `session_browsers_ended` with its count.
  fn spawn_session_browser_sweep(session_id: &str, home: PathBuf) {
    let base_dir = charliebot_core::cgroup::session_cgroup_base_dir();
    let session_id = session_id.to_string();
    tokio::task::spawn_blocking(move || {
      charliebot_core::cgroup::end_session_browsers(&base_dir, &session_id, &home)
    });
  }

  /// Cancel an open task, stopping non-terminal runs when the target is a worker.
  pub async fn cancel_task(
    &self,
    session_id: &str,
    request_id: &str,
    reason: &str,
    caller: &CallerIdentity,
  ) -> StoreResult<Value> {
    // The close report of an agent's cancel is deferred because the canceller is its recipient
    // (`deferred_delivery::close_report_is_deferred`). This check guarantees that, and runs again under the control
    // lock, where no reparent can move the target before the close fact is written.
    let canceller = caller.session_id();
    let (actor, target_meta) = match canceller {
      None => (ACTOR_USER, None),
      Some(canceller) => {
        let target = self.store().load_task_meta(session_id).await?;
        require_direct_child(&target, canceller)?;
        (ACTOR_AGENT, Some(target))
      }
    };
    if request_id.is_empty() {
      return Err(StoreError::invalid("request_id is required for cancellation"));
    }
    if reason.trim().is_empty() {
      return Err(StoreError::invalid("cancellation requires a reason"));
    }
    let meta = match target_meta {
      Some(meta) => meta,
      None => self.store().load_task_meta(session_id).await?,
    };
    if meta.profile == TaskProfile::Worker {
      return self
        .cancel_worker_task(session_id, request_id, reason, actor, canceller, &meta)
        .await;
    }
    if let Some((_, replay)) = self.replay_close_request(session_id, request_id)? {
      return with_cancel_outcome(replay, Vec::new(), PendingTriggerCancelOutcome::default());
    }
    let child_epoch = self.store().prime_aggregator(session_id).await?;
    let parent_epoch = match meta.task_parent_id.as_deref() {
      Some(parent_id) => Some(self.store().prime_aggregator(parent_id).await?),
      None => None,
    };
    let bindings = match canceller {
      None => CronBindings::default(),
      Some(_) => CronBindings::read(&self.features)?,
    };
    let (fresh_meta, close_event, report, report_created) = {
      let _target = self.store().place_locks([(RECEIVING_SESSION, session_id)]).await;
      let guard = self.store().control_lock_after_tree_index_with_facts(&[session_id]).await?;
      let state = self.store().task_state(session_id)?;
      if state != "open" {
        return Err(StoreError::conflict(vec![format!(
          "task {session_id} is {state}; only an open task can be cancelled"
        )]));
      }
      if let Some((_, replay)) = self.replay_close_request(session_id, request_id)? {
        guard.release().await?;
        return with_cancel_outcome(replay, Vec::new(), PendingTriggerCancelOutcome::default());
      }
      let fresh_meta = self.store().load_task_meta(session_id).await?;
      if let Some(canceller) = canceller {
        require_direct_child(&fresh_meta, canceller)?;
      }
      let mut blockers = self.cancellation_blockers(session_id)?;
      blockers.extend(bindings.blockers(&[session_id.to_string()]));
      let blockers = sorted_unique(blockers);
      if !blockers.is_empty() {
        return Err(StoreError::conflict(blockers));
      }
      let (close_event, report, report_created) = self
        .append_closed(
          &guard,
          CloseAppend {
            session_id,
            request_id,
            outcome: "cancelled",
            summary: reason,
            result_refs: &[],
            run_ids: &[],
            actor,
            report_to: fresh_meta.task_parent_id.as_deref(),
            archived_with: None,
            archived_by: None,
            sequence_outcome: None,
          },
        )
        .await?;
      guard.release().await?;
      (fresh_meta, close_event, report, report_created)
    };
    self.store().announce_appended_event(session_id, &close_event, child_epoch).await?;
    if report_created
      && let (Some(parent_id), Some(epoch)) = (fresh_meta.task_parent_id.as_deref(), parent_epoch)
    {
      self.store().announce_appended_event(parent_id, &report, epoch).await?;
    }
    if report_created
      && let Some(parent_id) = fresh_meta.task_parent_id.as_deref()
      && let Err(error) = self.dispatcher()?.wake_parent(parent_id, &report).await
    {
      tracing::warn!(target: "charliebot_tasks", session_id, parent = parent_id, report = ?report.get("id"), error = %error, "cancel_parent_wake_failed");
    }
    Ok(json!({
      "session_id": session_id,
      CLOSED_EVENT_ID_FIELD: close_event.get("id").map(CompactValue::to_value),
      STOPPED_RUNS_FIELD: [],
      STOPPED_PROCESSES_FIELD: 0,
      CANCELLED_TRIGGERS_FIELD: [],
      FAILURES_FIELD: [],
    }))
  }

  async fn cancel_worker_task(
    &self,
    session_id: &str,
    request_id: &str,
    reason: &str,
    actor: &str,
    canceller: Option<&str>,
    target_meta: &SessionMetadata,
  ) -> StoreResult<Value> {
    self.features.hooks.disarm_idle_compaction(session_id);
    let stop_request_id = format!("cancel:{request_id}");
    let child_epoch = self.store().prime_aggregator(session_id).await?;
    let parent_epoch = match target_meta.task_parent_id.as_deref() {
      Some(parent_id) => Some(self.store().prime_aggregator(parent_id).await?),
      None => None,
    };
    let _run_lists = self.store().hold_session_run_lists(session_id);
    // Warm the shared history read and the fact folds outside the lock; the in-lock reads answer
    // from the warm caches.
    let _ = self.store().load_meta(session_id).await;
    let _ = self.store().load_all_facts_shared_sync(session_id)?;
    let _ = self.store().node_facts(session_id)?;
    let _ = self.store().run_facts(session_id)?;
    let _ = self.store().list_run_records_sync(session_id)?;
    let (close_event, report, report_created, closed_event_id, stop_runs) = {
      let _target = self.store().place_locks([(RECEIVING_SESSION, session_id)]).await;
      let guard = self.store().control_lock_after_tree_index_with_facts(&[session_id]).await?;
      let fresh_meta = self.store().load_task_meta(session_id).await?;
      if let Some((status, replay)) = self.replay_close_request(session_id, request_id)? {
        if status == 202 {
          let triggers = self.cancel_worker_triggers(session_id).await;
          guard.release().await?;
          return with_cancel_outcome(replay, Vec::new(), triggers);
        }
        let closed_event_id = replay
          .get(CLOSED_EVENT_ID_FIELD)
          .cloned()
          .ok_or_else(|| StoreError::new("closed worker replay has no closed_event_id"))?;
        let stop_runs = self.cancellation_stop_runs(session_id, &stop_request_id)?;
        guard.release().await?;
        (None, ChatEvent::Null, false, closed_event_id, stop_runs)
      } else {
        if let Some(canceller) = canceller {
          require_direct_child(&fresh_meta, canceller)?;
        }
        let state = self.store().task_state(session_id)?;
        if state != "open" {
          return Err(StoreError::conflict(vec![format!(
            "task {session_id} is {state}; only an open task can be cancelled"
          )]));
        }
        let mut open_descendants = Vec::new();
        for descendant in self.store().descendant_ids(session_id)? {
          if self.store().task_state(&descendant)? == "open" {
            open_descendants.push(format!("has open descendant task {descendant}"));
          }
        }
        if !open_descendants.is_empty() {
          return Err(StoreError::conflict(open_descendants));
        }
        let run_facts = self.store().run_facts(session_id)?;
        let run_records = self.store().list_run_records_sync(session_id)?;
        let mut sequence_blockers = Vec::new();
        let mut stoppable_runs = Vec::new();
        for run in run_records {
          if run_facts.terminal_outcome(&run.id)?.is_some() {
            continue;
          }
          if run.sequence_ref.is_some() {
            sequence_blockers.push(format!("run {} is owned by a sequence controller", run.id));
          }
          stoppable_runs.push(run);
        }
        if !sequence_blockers.is_empty() {
          return Err(StoreError::conflict(sequence_blockers));
        }
        let (close_event, report, report_created) = self
          .append_closed(
            &guard,
            CloseAppend {
              session_id,
              request_id,
              outcome: "cancelled",
              summary: reason,
              result_refs: &[],
              run_ids: &[],
              actor,
              report_to: fresh_meta.task_parent_id.as_deref(),
              archived_with: None,
              archived_by: None,
              sequence_outcome: None,
            },
          )
          .await?;
        for run in &stoppable_runs {
          if !self
            .store()
            .append_stop_request_locked(&guard, session_id, &run.id, &stop_request_id)
            .await?
          {
            return Err(StoreError::new(format!(
              "run {} became terminal while the worker cancel lock was held",
              run.id
            )));
          }
        }
        let stop_runs = self.cancellation_stop_runs(session_id, &stop_request_id)?;
        let closed_event_id = close_event
          .get("id")
          .map(CompactValue::to_value)
          .ok_or_else(|| StoreError::new("worker close event has no id"))?;
        guard.release().await?;
        (Some(close_event), report, report_created, closed_event_id, stop_runs)
      }
    };

    // The close is durable here, so the worker's pending triggers go before the stop: no fire can resume the closed
    // worker. From here on the close is recorded, so each step that fails adds a line to `failures` and the answer
    // reports the close with those lines; no step returns an error after the close is durable.
    let triggers = self.cancel_worker_triggers(session_id).await;

    let mut failures = Vec::new();
    for run in &stop_runs {
      if run.pid.is_none() {
        continue;
      }
      // A run whose process identity cannot be verified is not signalled, and its refusal is reported.
      if let Err(error) = self.store().reconcile_stop_request(session_id, &run.id).await {
        failures.push(format!("run {} could not be stopped: {error}", run.id));
      }
    }
    // The runs are stopped; the session cgroup's remaining processes are the ones a run stop cannot reach.
    let stopped_processes =
      worker_processes::end_worker_processes(session_id, &self.store().config().charliebot_home)
        .await;
    // The stopped runs are read before the close is announced, so a read failure is answered with the close.
    let stopped_runs = match self.cancellation_stop_results(session_id, &stop_request_id) {
      Ok(runs) => json!(runs),
      Err(error) => {
        failures.push(format!("the stopped runs of {session_id} could not be read: {error}"));
        Value::Null
      }
    };

    if let Some(close_event) = close_event {
      let announced: StoreResult<()> = async {
        self.store().announce_appended_event(session_id, &close_event, child_epoch).await?;
        if report_created
          && let (Some(parent_id), Some(epoch)) =
            (target_meta.task_parent_id.as_deref(), parent_epoch)
        {
          self.store().announce_appended_event(parent_id, &report, epoch).await?;
        }
        if report_created
          && let Some(parent_id) = target_meta.task_parent_id.as_deref()
          && let Err(error) = self.dispatcher()?.wake_parent(parent_id, &report).await
        {
          tracing::warn!(
            target: "charliebot_tasks",
            session_id,
            parent = parent_id,
            report = ?report.get("id"),
            error = %error,
            "cancel_parent_wake_failed"
          );
        }
        Ok(())
      }
      .await;
      if let Err(error) = announced {
        failures.push(format!(
          "the close of {session_id} is recorded, but its announcement failed: {error}"
        ));
      }
    }
    let settlement = worker_processes::settle_worker_cancel(
      session_id,
      failures,
      stopped_processes,
      triggers.cancelled,
      triggers.failures,
    );
    Ok(json!({
      "session_id": session_id,
      CLOSED_EVENT_ID_FIELD: closed_event_id,
      STOPPED_RUNS_FIELD: stopped_runs,
      STOPPED_PROCESSES_FIELD: settlement.stopped_processes,
      CANCELLED_TRIGGERS_FIELD: settlement.cancelled_triggers,
      FAILURES_FIELD: settlement.failures,
    }))
  }

  /// Cancel the worker's pending triggers through the trigger owner, and return what each one did.
  async fn cancel_worker_triggers(&self, session_id: &str) -> PendingTriggerCancelOutcome {
    let triggers =
      self.triggers.get().expect("the completion owner is built with its trigger owner");
    triggers.cancel_pending(session_id).await
  }

  fn cancellation_stop_runs(
    &self,
    session_id: &str,
    request_id: &str,
  ) -> StoreResult<Vec<RunRecord>> {
    let events = self.store().load_all_facts_shared_sync(session_id)?;
    let mut records = self
      .store()
      .list_run_records_sync(session_id)?
      .into_iter()
      .map(|run| (run.id.clone(), run))
      .collect::<HashMap<_, _>>();
    let mut stopped_runs = Vec::new();
    let mut seen = HashSet::new();
    for event in events.iter() {
      if event.get("type").and_then(CompactValue::as_str) != Some(event_types::RUN_STOP_REQUESTED)
        || event.get(event_types::REQUEST_ID).and_then(CompactValue::as_str) != Some(request_id)
      {
        continue;
      }
      let run_id = event
        .get(event_types::RUN_ID)
        .and_then(CompactValue::as_str)
        .ok_or_else(|| StoreError::new("run_stop_requested fact has no string run_id"))?;
      if !seen.insert(run_id.to_string()) {
        continue;
      }
      let run = records.remove(run_id).ok_or_else(|| {
        StoreError::not_found(format!("run {run_id} named by cancellation stop was not found"))
      })?;
      stopped_runs.push(run);
    }
    Ok(stopped_runs)
  }

  fn cancellation_stop_results(
    &self,
    session_id: &str,
    request_id: &str,
  ) -> StoreResult<Vec<Value>> {
    let events = self.store().load_all_facts_shared_sync(session_id)?;
    self
      .cancellation_stop_runs(session_id, request_id)?
      .into_iter()
      .map(|run| {
        let outcome = if run.pid.is_none() {
          json!("never_launched")
        } else {
          match run_records::terminal_outcome(&events, &run.id)? {
            Some(RunOutcomeKind::Interrupted) => json!(RunOutcomeKind::Interrupted.as_str()),
            None => Value::Null,
            Some(outcome) => {
              return Err(StoreError::new(format!(
                "cancelled run {} has unexpected terminal outcome {outcome:?}",
                run.id
              )));
            }
          }
        };
        Ok(json!({(event_types::RUN_ID): run.id, "outcome": outcome}))
      })
      .collect()
  }

  /// Restore one archived task node and its archived ancestors.
  pub async fn restore_task(
    &self,
    session_id: &str,
    request_id: &str,
    reason: &str,
    caller: &CallerIdentity,
  ) -> StoreResult<Value> {
    if let Some(refusal) = caller.user_step_refusal("restoring a task") {
      return Err(StoreError::forbidden(refusal));
    }
    if request_id.is_empty() {
      return Err(StoreError::invalid("request_id is required for restore"));
    }
    let restored = self.restore_chain(session_id, request_id, reason).await?;
    Ok(json!({"session_id": session_id, "restored": restored}))
  }

  /// Restore the target and each archived ancestor, topmost first.
  pub async fn restore_chain(
    &self,
    session_id: &str,
    request_id: &str,
    reason: &str,
  ) -> StoreResult<Vec<String>> {
    let _ = restore_chain::read_ahead(self.store(), session_id).await;
    let (restored, announcements) = {
      let guard = self.store().control_lock_with_facts(&[session_id]).await?;
      let outcome =
        self.restore_chain_locked(&guard, session_id, request_id, ACTOR_USER, reason).await?;
      guard.release().await?;
      outcome
    };
    for (node_id, event, epoch) in announcements {
      live_append::announce_without_cold_build(&self.features.store, &node_id, &event, epoch)
        .await?;
    }
    Ok(restored)
  }

  /// Restore an archived chain while the caller holds the control lock. `actor` is the actor of each reopen record.
  pub async fn restore_chain_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    request_id: &str,
    actor: &str,
    reason: &str,
  ) -> StoreResult<RestoreOutcome> {
    let chain = restore_chain::closed_chain(self.store(), session_id).await?;
    if chain.is_empty() {
      return Ok((Vec::new(), Vec::new()));
    }
    let mut restored = Vec::new();
    let mut announcements = Vec::new();
    let root_first = chain.into_iter().rev();
    for node_id in root_first {
      let (latest_lifecycle, last_close) = restore_chain::newest_lifecycle(self.store(), &node_id)?;
      if latest_lifecycle.is_some_and(|event| {
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::TASK_REOPENED)
          && event.get(event_types::REQUEST_ID).and_then(CompactValue::as_str) == Some(request_id)
      }) {
        restored.push(node_id);
        continue;
      }
      let close_id =
        last_close.as_ref().and_then(|event| event.get("id")).and_then(CompactValue::as_str);
      let event_scope = close_id
        .map_or_else(|| request_id.to_string(), |close_id| format!("{request_id}:{close_id}"));
      let event = control_events::build_control_event(
        event_types::TASK_REOPENED,
        actor,
        &node_id,
        Some(&control_events::stable_reopen_event_id(&node_id, &event_scope)),
        None,
        [
          (event_types::REQUEST_ID.to_string(), json!(request_id)),
          (CLOSED_EVENT_ID_FIELD.to_string(), close_id.map_or(Value::Null, |id| json!(id))),
          ("reason".to_string(), json!(reason)),
        ],
      );
      let epoch = self.store().live_aggregator_epoch(&node_id);
      let event = self.store().append_control_fact(guard, &node_id, event).await?;
      restored.push(node_id.clone());
      announcements.push((node_id, event, epoch));
    }
    for node_id in &restored {
      crate::reopen_catch_up::spawn(&self.features, node_id, request_id);
    }
    Ok((restored, announcements))
  }

  /// Acknowledge the exact pending inputs an operator handled out of band.
  pub async fn acknowledge_inputs(
    &self,
    session_id: &str,
    request_id: &str,
    input_ids: &[String],
    note: &str,
    caller: &CallerIdentity,
  ) -> StoreResult<Value> {
    if let Some(refusal) = caller.user_step_refusal("acknowledging task input") {
      return Err(StoreError::forbidden(refusal));
    }
    if request_id.is_empty() {
      return Err(StoreError::invalid("request_id is required for input acknowledgement"));
    }
    if input_ids.is_empty() {
      return Err(StoreError::invalid("input_ids is required and must name at least one input"));
    }
    if input_ids.iter().collect::<HashSet<_>>().len() != input_ids.len() {
      return Err(StoreError::invalid("input_ids must not repeat an id"));
    }
    if let Some(replay) = self.replay_input_ack(session_id, request_id)? {
      return Ok(replay);
    }
    let epoch = self.store().prime_aggregator(session_id).await?;
    let (event, response) = {
      let event_id = control_events::stable_input_ack_event_id(session_id, request_id);
      let (guard, stored) = self
        .store()
        .lock_with_stored_event(session_id, Some(&event_id), || async {
          self.store().control_lock_with_facts(&[session_id]).await
        })
        .await?;
      self.store().load_task_meta(session_id).await?;
      if let Some(replay) = input_ack_answer(session_id, &event_id, stored) {
        guard.release().await?;
        return Ok(replay);
      }
      let pending = self.dispatcher()?.claimable_inputs(session_id)?;
      let acknowledged = self.store().facts_of(session_id)?.confirmed_input_ids;
      let pending_ids = pending
        .iter()
        .filter_map(|event| event.get("id").and_then(CompactValue::as_str))
        .collect::<HashSet<_>>();
      let unknown = input_ids
        .iter()
        .filter(|input_id| {
          !pending_ids.contains(input_id.as_str()) && !acknowledged.contains(input_id.as_str())
        })
        .cloned()
        .collect::<Vec<_>>();
      if !unknown.is_empty() {
        return Err(StoreError::conflict(vec![dispatch::inputs_not_pending_conflict(
          session_id, &unknown,
        )]));
      }
      let acked_now = input_ids
        .iter()
        .filter(|input_id| pending_ids.contains(input_id.as_str()))
        .cloned()
        .collect::<Vec<_>>();
      if acked_now.is_empty() {
        guard.release().await?;
        return Ok(json!({
          "session_id": session_id,
          "acknowledged_event_id": null,
          (event_types::INPUT_IDS): [],
          "already_acknowledged": input_ids,
        }));
      }
      let event = control_events::build_control_event(
        event_types::TASK_INPUT_ACKNOWLEDGED,
        ACTOR_USER,
        session_id,
        Some(&control_events::stable_input_ack_event_id(session_id, request_id)),
        None,
        [
          (event_types::REQUEST_ID.to_string(), json!(request_id)),
          (event_types::INPUT_IDS.to_string(), json!(acked_now)),
          ("note".to_string(), json!(note)),
        ],
      );
      let event = self.store().append_control_fact(&guard, session_id, event).await?;
      let already_acknowledged =
        input_ids.iter().filter(|id| !acked_now.contains(id)).cloned().collect::<Vec<_>>();
      let response = json!({
        "session_id": session_id,
        "acknowledged_event_id": event.get("id").map(CompactValue::to_value),
        (event_types::INPUT_IDS): acked_now,
        "already_acknowledged": already_acknowledged,
      });
      guard.release().await?;
      (event, response)
    };
    self.store().announce_appended_event(session_id, &event, epoch).await?;
    Ok(response)
  }

  fn replay_input_ack(&self, session_id: &str, request_id: &str) -> StoreResult<Option<Value>> {
    let event_id = control_events::stable_input_ack_event_id(session_id, request_id);
    let stored = self.store().stored_event_sync(session_id, &event_id)?;
    Ok(input_ack_answer(session_id, &event_id, stored))
  }

  /// Close an ended sequence's worker child and report the sequence outcome.
  pub async fn close_sequence_child(
    &self,
    session_id: &str,
    request_id: &str,
    outcome: SequenceCloseOutcome,
    evidence: &CompletionEvidence,
  ) -> StoreResult<(usize, Value)> {
    if request_id.is_empty() {
      return Err(StoreError::invalid("request_id is required for sequence close"));
    }
    if let Some(replay) = self.replay_close_request(session_id, request_id)? {
      return Ok(replay);
    }
    let (outcome, evidence) =
      crate::expected_outputs::assess_sequence(self.store(), session_id, outcome, evidence).await?;
    let evidence = &evidence;
    let sequence_outcome = outcome.as_str();
    let completing = outcome == SequenceCloseOutcome::Completed && !evidence.run_ids.is_empty();
    let pre_meta = self.store().load_task_meta(session_id).await?;
    // The locked checks answer from held run listings, as in `own_run_close_blockers`.
    let _run_lists = self.store().hold_all_run_lists();
    let _ = self.cancellation_blockers(session_id);
    let blockers = {
      let guard = self.store().control_lock_after_tree_index_with_facts(&[session_id]).await?;
      if self.store().task_state(session_id)? != "open" {
        return Err(StoreError::conflict(vec![format!("task {session_id} is no longer open")]));
      }
      let blockers = self.cancellation_blockers(session_id)?;
      guard.release().await?;
      blockers
    };
    if !blockers.is_empty() {
      return Err(StoreError::conflict(sorted_unique(blockers)));
    }
    if completing {
      let mut blockers = self.evidence_blockers(&pre_meta, evidence)?;
      blockers
        .extend(self.landing_blockers(&pre_meta, evidence, LandingProof::SequencePush).await?);
      if !blockers.is_empty() {
        return Err(StoreError::conflict(sorted_unique(blockers)));
      }
    }
    let child_epoch = self.store().prime_aggregator(session_id).await?;
    let parent_epoch = match pre_meta.task_parent_id.as_deref() {
      Some(parent_id) => Some(self.store().prime_aggregator(parent_id).await?),
      None => None,
    };
    let reported = outcome != SequenceCloseOutcome::Cancelled;
    let mut summary =
      report_runs::close_summary(self.store(), session_id, evidence, reported).await;
    if completing {
      summary =
        unsaved_work::with_unsaved_work(&self.features, &pre_meta, &evidence.run_ids, summary)
          .await;
    }
    let (fresh_meta, close_event, report, report_created) = {
      let _target = self.store().place_locks([(RECEIVING_SESSION, session_id)]).await;
      let guard = self.store().control_lock_after_tree_index_with_facts(&[session_id]).await?;
      if let Some(replay) = self.replay_close_request(session_id, request_id)? {
        guard.release().await?;
        return Ok(replay);
      }
      if self.store().task_state(session_id)? != "open" {
        return Err(StoreError::conflict(vec![format!("task {session_id} is no longer open")]));
      }
      let fresh_meta = self.store().load_task_meta(session_id).await?;
      let mut blockers = self.cancellation_blockers(session_id)?;
      if completing {
        blockers.extend(self.evidence_blockers(&fresh_meta, evidence)?);
      }
      let blockers = sorted_unique(blockers);
      if !blockers.is_empty() {
        return Err(StoreError::conflict(blockers));
      }
      let lifecycle_outcome = if completing { "completed" } else { "cancelled" };
      let (close_event, report, report_created) = self
        .append_closed(
          &guard,
          CloseAppend {
            session_id,
            request_id,
            outcome: lifecycle_outcome,
            summary: &summary,
            result_refs: &evidence.result_refs,
            run_ids: &evidence.run_ids,
            actor: ACTOR_SYSTEM,
            report_to: fresh_meta.task_parent_id.as_deref(),
            archived_with: None,
            archived_by: None,
            sequence_outcome: Some(sequence_outcome),
          },
        )
        .await?;
      guard.release().await?;
      (fresh_meta, close_event, report, report_created)
    };
    self.store().announce_appended_event(session_id, &close_event, child_epoch).await?;
    if report_created
      && let (Some(parent_id), Some(epoch)) = (fresh_meta.task_parent_id.as_deref(), parent_epoch)
    {
      self.store().announce_appended_event(parent_id, &report, epoch).await?;
    }
    if report_created
      && let Some(parent_id) = fresh_meta.task_parent_id.as_deref()
      && let Err(error) = self.dispatcher()?.wake_parent(parent_id, &report).await
    {
      tracing::warn!(target: "charliebot_tasks", session_id, parent = parent_id, report = ?report.get("id"), error = %error, "sequence_close_parent_wake_failed");
      self.dispatcher()?.retry_parent_wake(
        parent_id,
        session_id,
        "sequence_close_parent_wake_failed",
      );
    }
    // A closed task's pending triggers go with it: none may wake the ended sequence.
    let failures = self.cancel_worker_triggers(session_id).await.failures;
    if !failures.is_empty() {
      tracing::warn!(target: "charliebot_tasks", session_id, failures = %failures.join("; "), "sequence_close_trigger_cancel_failed");
    }
    Ok((
      200,
      json!({"session_id": session_id, CLOSED_EVENT_ID_FIELD: close_event.get("id").map(CompactValue::to_value)}),
    ))
  }

  /// Recheck saved own-run close requests after the matching run succeeds.
  pub async fn recheck_close_requests(
    &self,
    session_id: &str,
    run_id: &str,
  ) -> StoreResult<Vec<String>> {
    Ok(
      self
        .recheck_close_requests_inner(session_id, run_id, None, None)
        .await?
        .expect("a close-request recheck without a startup stop completes"),
    )
  }

  /// Complete a close that waited for the user, when the newest run decided it. The user's view and the archive
  /// scanner call it.
  pub async fn recheck_newest_close_requests(&self, session_id: &str) -> StoreResult<()> {
    let Some(newest) = self.store().newest_run_record_sync(session_id)? else {
      return Ok(());
    };
    self.recheck_close_requests(session_id, &newest.id).await?;
    Ok(())
  }

  /// Recheck saved own-run close requests during a boot replay that already holds the session's run records in order.
  ///
  /// `newest_run_id` is the last of them, so the recheck does not list the session's runs again. Returns `None` when
  /// recovery is stopped.
  pub async fn recheck_close_requests_newest_until(
    &self,
    session_id: &str,
    run_id: &str,
    newest_run_id: &str,
    stop: &StartupStop,
  ) -> StoreResult<Option<Vec<String>>> {
    self.recheck_close_requests_inner(session_id, run_id, Some(stop), Some(newest_run_id)).await
  }

  async fn recheck_close_requests_inner(
    &self,
    session_id: &str,
    run_id: &str,
    stop: Option<&StartupStop>,
    newest_run_id: Option<&str>,
  ) -> StoreResult<Option<Vec<String>>> {
    if stop.is_some_and(StartupStop::is_cancelled) {
      return Ok(None);
    }
    let facts = self.store().node_facts(session_id)?;
    let task = facts.task()?;
    if task.task_state != "open"
      || task.run_outcomes.get(run_id).map(String::as_str) != Some(RunOutcomeKind::Success.as_str())
    {
      return Ok(Some(Vec::new()));
    }
    let close_requests = task.close_requests.clone();
    drop(facts);
    session_archive::checkpoint(session_archive::point::CLOSE_REQUESTS_CAPTURED, session_id).await;
    // Any later run of the session voids the requests of the earlier runs: a wake starts a run, and that run decides.
    let is_newest = match newest_run_id {
      Some(newest_id) => newest_id == run_id,
      None => {
        self.store().newest_run_record_sync(session_id)?.is_some_and(|newest| newest.id == run_id)
      }
    };
    if !is_newest {
      return Ok(Some(Vec::new()));
    }
    let meta = self.store().load_task_meta(session_id).await?;
    if session_archive::mode_of(&meta)? == ArchiveMode::Ttl {
      return Ok(Some(Vec::new()));
    }
    let mut remaining = Vec::new();
    for request in close_requests {
      if stop.is_some_and(StartupStop::is_cancelled) {
        return Ok(None);
      }
      if request.get(event_types::OWNER_RUN_ID).and_then(CompactValue::as_str) != Some(run_id) {
        continue;
      }
      let Some(request_id) = request
        .get(event_types::REQUEST_ID)
        .and_then(CompactValue::as_str)
        .filter(|value| !value.is_empty())
      else {
        continue;
      };
      if self.replay_close_request(session_id, request_id)?.is_some_and(|(status, _)| status == 200)
      {
        continue;
      }
      let request_value = request.to_value();
      let evidence = evidence_from_close_request(&request_value)?;
      // The wait for the user, and for a listened pull request, is silent: no blocked notice, which would start a run
      // and void the request. The server rechecks when the last pull request leaves.
      if user_finished::request_waits(self.store(), session_id, evidence.user_finished)?
        || listener_hold::reason(&self.features, session_id)?.is_some()
      {
        continue;
      }
      let run = self.store().read_run_sync(session_id, run_id)?;
      let claimed = run.map(|run| run.input_event_ids.into_iter().collect()).unwrap_or_default();
      let exclude_run_ids = HashSet::from([run_id.to_string()]);
      let close_request = CloseNowRequest {
        session_id,
        request_id,
        evidence: &evidence,
        actor: ACTOR_SYSTEM,
        outcome: "archived",
        exclude_run_ids: &exclude_run_ids,
        exclude_input_ids: &claimed,
        expected_close_request_owner_run_id: Some(run_id),
      };
      let result = match self.close_now_inner(close_request, stop).await {
        Ok(Some(result)) => Ok(result),
        Ok(None) => return Ok(None),
        Err(error) => Err(error),
      };
      match result {
        Ok(_) => {}
        Err(StoreError::Conflict(blockers)) => {
          remaining.extend(blockers.iter().cloned());
          tracing::info!(target: "charliebot_tasks", session_id, request_id, blockers = ?blockers, "task_close_request_still_blocked");
          // A boot replay waits silently. A notice admitted now starts a run, and that run voids the request the wait
          // keeps for the blocker's close.
          if stop.is_none() && self.store().node_facts(session_id)?.task()?.task_state == "open" {
            self.notify_close_request_blocked(session_id, request_id, &blockers).await?;
          }
        }
        Err(error) => return Err(error),
      }
    }
    Ok(Some(remaining))
  }

  async fn notify_close_request_blocked(
    &self,
    session_id: &str,
    request_id: &str,
    blockers: &[String],
  ) -> StoreResult<()> {
    let lines =
      blockers.iter().map(|blocker| format!("- {blocker}")).collect::<Vec<_>>().join("\n");
    let content = format!(
      "Closure request {request_id} did not close this task. Blockers:\n{lines}\nResolve them, then send a new closure request."
    );
    let notice_id = control_events::stable_close_blocked_notice_id(session_id, request_id);
    match self
      .dispatcher()?
      .admit_input(
        session_id,
        event_types::SCHEDULED_TRIGGER,
        &content,
        ACTOR_SYSTEM,
        json!({(event_types::INPUT_ID): notice_id}),
      )
      .await
    {
      Ok(_) => self.dispatcher()?.dispatch_pending(session_id).await.map(|_| ()),
      Err(StoreError::Archived(message)) => {
        tracing::info!(target: "charliebot_tasks", session_id, error = %message, "close_blocked_notice_skipped_archived");
        Ok(())
      }
      Err(error) => Err(error),
    }
  }

  /// Build the delivery pause reason from pending triggers and unprocessed input.
  pub fn pause_reason(&self, session_id: &str) -> StoreResult<Option<String>> {
    let triggers_dir = layout::triggers_dir(&self.store().session_dir(session_id));
    let (pending_triggers, _next_fire) =
      charliebot_store::trigger_files::pending_trigger_state(triggers_dir);
    if pending_triggers > 0 {
      return Ok(Some(format!("has {pending_triggers} pending trigger(s)")));
    }
    let pending = self.dispatcher()?.pending_inputs(session_id)?;
    if !pending.is_empty() {
      return Ok(Some(dispatch::unprocessed_input_blocker(&pending)));
    }
    listener_hold::reason(&self.features, session_id)
  }

  /// Record a run's delivery pause. The pause tells the initiator nothing: a worker that waits on a trigger of its own
  /// resumes when the trigger fires, and its report reaches the initiator when its task ends.
  pub fn pause_delivery(&self, session_id: &str, run_id: &str) -> StoreResult<Option<String>> {
    let Some(reason) = self.pause_reason(session_id)? else {
      return Ok(None);
    };
    tracing::info!(target: "charliebot_tasks", session_id, run_id, reason, "worker_delivery_paused");
    Ok(Some(reason))
  }

  /// Tell the initiator of a child manager that its turn `run_id` ended with `error`, the error text. `consumed` holds
  /// one line per input the turn took; an empty list leaves out the block. `closing` says what the server does with
  /// those inputs next, and the initiator decides.
  pub async fn notify_initiator_of_run_error(
    &self,
    session_id: &str,
    run_id: &str,
    error: &str,
    consumed: &[String],
    closing: &str,
  ) -> StoreResult<()> {
    let dispatcher = self.dispatcher()?;
    initiator_notice::notify_run_error(
      &self.features,
      &dispatcher,
      session_id,
      run_id,
      error,
      consumed,
      closing,
      |_| {},
    )
    .await
  }

  /// Tell the initiator of a child session that one of the child's turn-end checks left a notice on a turn with no
  /// message to attach it to. `notice_event_id` is the notice the child recorded, so a replayed delivery admits no
  /// second input to the initiator.
  pub async fn notify_initiator_of_turn_notice(
    &self,
    session_id: &str,
    notice_event_id: &str,
    check: &str,
    notice: &str,
  ) -> StoreResult<()> {
    let notice_id = control_events::stable_turn_notice_id(session_id, notice_event_id);
    let dispatcher = self.dispatcher()?;
    initiator_notice::notify(
      &self.features,
      &dispatcher,
      session_id,
      &notice_id,
      |name| {
        format!(
          "Session {name} ({session_id}) left a notice from turn-end check {check}:\n{notice}"
        )
      },
      |_| {},
    )
    .await
  }

  /// Apply successful-run close requests and ordinary worker delivery follow-ups. A run's live end calls it, and so
  /// does the startup replay of a run that ended before the boot.
  pub async fn after_run_finished(&self, session_id: &str, run_id: &str) -> StoreResult<()> {
    // A caller other than the finisher may arrive while the finish waits for the disk: the record follows the fact.
    drop(self.store().run_lock(session_id, run_id).await);
    let meta = self.store().load_task_meta(session_id).await?;
    self.recheck_close_requests(session_id, run_id).await?;
    if self.store().node_facts(session_id)?.task()?.run_outcomes.get(run_id).map(String::as_str)
      != Some(RunOutcomeKind::Success.as_str())
    {
      return Ok(());
    }
    let Some(run) = self.store().read_run_sync(session_id, run_id)? else {
      return Ok(());
    };
    if meta.profile != TaskProfile::Worker || run.kind != RunKind::Work {
      return Ok(());
    }
    // A declared stop belongs to the blocker report (`report_declared_blocker_to_parent`): no task type closes it here.
    if crate::worker_blocker::read_report(&self.store().run_dir(session_id, run_id))
      .map_err(|error| StoreError::new(error.to_string()))?
      .is_some()
    {
      tracing::info!(target: "charliebot_tasks", session_id, run_id, "worker_delivery_declared_blocker");
      return Ok(());
    }
    if meta.task.as_ref().is_some_and(|task| task.task_type == Some(TaskType::Implement)) {
      tracing::info!(target: "charliebot_tasks", session_id, run_id, "worker_delivery_awaits_review");
      return Ok(());
    }
    if meta.task.as_ref().is_some_and(|task| task.task_type == Some(TaskType::ColdRead)) {
      tracing::info!(target: "charliebot_tasks", session_id, run_id, "cold_read_delivery_awaits_report");
      return Ok(());
    }
    if crate::conditions_check::requires_check(meta.task.as_ref()).map_err(StoreError::new)? {
      tracing::info!(target: "charliebot_tasks", session_id, run_id, "worker_delivery_awaits_conditions_check");
      return Ok(());
    }
    if self.pause_delivery(session_id, run_id)?.is_some() {
      return Ok(());
    }
    match self.evaluate_automatic_completion(session_id, run_id, None, None, None, None).await {
      Ok(_) => Ok(()),
      Err(StoreError::Conflict(blockers)) => {
        tracing::info!(target: "charliebot_tasks", session_id, run_id, blockers = ?blockers, "automatic_worker_completion_blocked");
        Ok(())
      }
      Err(error) => Err(error),
    }
  }

  /// Close a successful worker run with its default or caller-supplied evidence.
  pub async fn evaluate_automatic_completion(
    &self,
    session_id: &str,
    run_id: &str,
    summary: Option<&str>,
    result_refs: Option<&[String]>,
    request_id: Option<&str>,
    evidence: Option<&CompletionEvidence>,
  ) -> StoreResult<(usize, Value)> {
    let meta = self.store().load_task_meta(session_id).await?;
    if meta.profile != TaskProfile::Worker {
      return Err(StoreError::forbidden("automatic completion applies to worker tasks"));
    }
    let facts = self.store().node_facts(session_id)?;
    let facts = facts.task()?;
    if facts.run_outcomes.get(run_id).map(String::as_str) != Some(RunOutcomeKind::Success.as_str())
    {
      return Err(StoreError::conflict(vec![format!(
        "run {run_id} has no successful run_finished fact; failed or interrupted evidence keeps the task open"
      )]));
    }
    let run = self.store().read_run_sync(session_id, run_id)?.ok_or_else(|| {
      StoreError::not_found(run_records::run_not_found_in_task_text(run_id, session_id))
    })?;
    let mut effective_evidence = if let Some(evidence) = evidence {
      evidence.clone()
    } else {
      let mut refs = result_refs.map(<[String]>::to_vec).unwrap_or_else(|| vec![run_ref(run_id)]);
      if let Some(spec_hash) = &run.task_spec_hash {
        refs.push(format!("{SPEC_REF_PREFIX}{spec_hash}"));
      }
      CompletionEvidence {
        summary: summary
          .filter(|summary| !summary.is_empty())
          .map_or_else(|| format!("Run {run_id} completed"), str::to_string),
        result_refs: refs,
        run_ids: vec![run_id.to_string()],
        ..CompletionEvidence::default()
      }
    };
    let effective_request_id = request_id
      .filter(|request_id| !request_id.is_empty())
      .map_or_else(|| format!("auto:{run_id}"), str::to_string);
    if let Some(replay) = self.replay_close_request(session_id, &effective_request_id)? {
      return Ok(replay);
    }
    // A task that is already not open cannot close again. The refusal needs no blocker check. That check's first
    // use of the task index reads every session of the home, so a boot replay of a closed task's run must not pay it.
    if facts.task_state != "open" {
      return Err(StoreError::conflict(vec![format!("task {session_id} is no longer open")]));
    }
    let assessment = crate::expected_outputs::assess_automatic_delivery(
      self.store(),
      &meta,
      &run,
      &effective_evidence.result_refs,
      summary,
    )
    .await;
    effective_evidence.summary = assessment.summary;
    if !assessment.blockers.is_empty() {
      return self
        .close_sequence_child(
          session_id,
          &effective_request_id,
          SequenceCloseOutcome::Blocked,
          &effective_evidence,
        )
        .await;
    }
    self
      .close_now(
        session_id,
        &effective_request_id,
        &effective_evidence,
        ACTOR_SYSTEM,
        "completed",
        &HashSet::new(),
        &HashSet::new(),
      )
      .await
  }
}

/// Refuse an agent's cancel of a task that is not a direct child of `canceller`.
fn require_direct_child(target: &SessionMetadata, canceller: &str) -> StoreResult<()> {
  if target.task_parent_id.as_deref() != Some(canceller) {
    return Err(StoreError::forbidden("an agent may only cancel a direct child of its own task"));
  }
  Ok(())
}

/// Add the lists every cancel answer carries: the runs it stopped, the pending triggers it cancelled, and the failures of
/// the triggers' cancel.
fn with_cancel_outcome(
  mut response: Value,
  stopped_runs: Vec<Value>,
  triggers: PendingTriggerCancelOutcome,
) -> StoreResult<Value> {
  let object = response
    .as_object_mut()
    .ok_or_else(|| StoreError::new("cancel response is not a JSON object"))?;
  object.insert(STOPPED_RUNS_FIELD.to_string(), json!(stopped_runs));
  // Only a worker cancel that reaches its process stop signals processes; the other outcomes signal none.
  object.insert(STOPPED_PROCESSES_FIELD.to_string(), json!(0));
  object.insert(CANCELLED_TRIGGERS_FIELD.to_string(), json!(triggers.cancelled));
  object.insert(FAILURES_FIELD.to_string(), json!(triggers.failures));
  Ok(response)
}

impl RunFinishedCompletion for TaskCompletion {
  fn after_run_finished<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
  ) -> BoxFuture<'a, StoreResult<()>> {
    Box::pin(async move { TaskCompletion::after_run_finished(self, session_id, run_id).await })
  }
}

impl ReplacedSourceArchive for TaskCompletion {
  fn archive_replaced_source_locked<'a>(
    &'a self,
    _store: &'a Store,
    guard: &'a ControlGuard,
    source_id: &'a str,
    successor_id: &'a str,
  ) -> StoreHookFuture<'a, ()> {
    Box::pin(async move {
      TaskCompletion::archive_replaced_source_locked(self, guard, source_id, successor_id).await
    })
  }
}

impl SequenceCompletion for TaskCompletion {
  fn evaluate_automatic_completion<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    summary: Option<&'a str>,
    result_refs: Option<&'a [String]>,
    request_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<(usize, Value)>> {
    Box::pin(async move {
      TaskCompletion::evaluate_automatic_completion(
        self,
        session_id,
        run_id,
        summary,
        result_refs,
        request_id,
        None,
      )
      .await
    })
  }

  fn close_sequence_child<'a>(
    &'a self,
    session_id: &'a str,
    request_id: &'a str,
    outcome: &'a str,
    evidence: &'a Value,
  ) -> BoxFuture<'a, StoreResult<(usize, Value)>> {
    Box::pin(async move {
      let outcome: SequenceCloseOutcome = serde_json::from_value(Value::String(outcome.to_owned()))
        .map_err(|_| StoreError::invalid(format!("unknown sequence close outcome {outcome:?}")))?;
      let evidence: CompletionEvidence =
        serde_json::from_value(evidence.clone()).map_err(|error| {
          StoreError::invalid(format!("invalid sequence close evidence: {error}"))
        })?;
      TaskCompletion::close_sequence_child(self, session_id, request_id, outcome, &evidence).await
    })
  }

  fn restore_chain<'a>(
    &'a self,
    session_id: &'a str,
    request_id: &'a str,
    reason: &'a str,
  ) -> BoxFuture<'a, StoreResult<Vec<String>>> {
    Box::pin(
      async move { TaskCompletion::restore_chain(self, session_id, request_id, reason).await },
    )
  }

  fn restore_chain_locked<'a>(
    &'a self,
    guard: &'a ControlGuard,
    session_id: &'a str,
    request_id: &'a str,
    actor: &'a str,
    reason: &'a str,
  ) -> BoxFuture<'a, StoreResult<RestoreOutcome>> {
    Box::pin(async move {
      TaskCompletion::restore_chain_locked(self, guard, session_id, request_id, actor, reason).await
    })
  }

  fn archive_unsuccessful_worker<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    outcome: &'a str,
  ) -> BoxFuture<'a, StoreResult<bool>> {
    Box::pin(async move {
      TaskCompletion::archive_unsuccessful_worker(self, session_id, run_id, outcome).await
    })
  }
}

fn evidence_from_close_request(request: &Value) -> StoreResult<CompletionEvidence> {
  let string_field =
    |name: &str| request.get(name).and_then(Value::as_str).map(str::to_string).unwrap_or_default();
  let strings_field = |name: &str| -> StoreResult<Vec<String>> {
    match request.get(name) {
      None | Some(Value::Null) => Ok(Vec::new()),
      Some(Value::Array(values)) => values
        .iter()
        .map(|value| {
          value.as_str().map(str::to_string).ok_or_else(|| {
            StoreError::new(format!("saved close request {name} must contain strings"))
          })
        })
        .collect(),
      Some(_) => Err(StoreError::new(format!("saved close request {name} must be an array"))),
    }
  };
  Ok(CompletionEvidence {
    summary: string_field("summary"),
    result_refs: strings_field(event_types::RESULT_REFS)?,
    run_ids: strings_field(event_types::RUN_IDS)?,
    user_finished: user_finished::saved_user_finished(request)?,
    ..CompletionEvidence::default()
  })
}

/// The answer of an input acknowledgement that the session already holds as `stored`.
fn input_ack_answer(session_id: &str, event_id: &str, stored: Option<ChatEvent>) -> Option<Value> {
  let event = stored.filter(|event| {
    event.get("type").and_then(CompactValue::as_str) == Some(event_types::TASK_INPUT_ACKNOWLEDGED)
  })?;
  Some(json!({
    "session_id": session_id,
    "acknowledged_event_id": event_id,
    (event_types::INPUT_IDS): event.get(event_types::INPUT_IDS).map(CompactValue::to_value).unwrap_or(Value::Null),
    "already_acknowledged": [],
  }))
}

/// Whether a `task_closed` line already names `request_id`. The node's fold keeps the first such line of each request
/// id before any dedupe, so the answer equals a scan of the raw history and reads no log.
fn close_request_answered(store: &Store, session_id: &str, request_id: &str) -> StoreResult<bool> {
  let facts = store.node_facts(session_id)?;
  Ok(facts.task()?.first_close_by_request.contains_key(request_id))
}

fn sorted_unique(mut values: Vec<String>) -> Vec<String> {
  values.sort();
  values.dedup();
  values
}

#[cfg(test)]
#[path = "completion_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "warm_lock_tests.rs"]
mod warm_lock_tests;
