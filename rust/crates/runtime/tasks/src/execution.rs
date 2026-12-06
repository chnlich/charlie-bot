//! The manager-run adapter that connects durable task inputs to the existing master queue.

mod worker_finalize;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};
#[cfg(feature = "test-hooks")]
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, anyhow};
use charliebot_agents::backend_pool;
use charliebot_agents::backend_types;
use charliebot_agents::foreground::{SESSION_CGROUP_ENV, session_cgroup_dir};
use charliebot_agents::launch_loop;
use charliebot_agents::model_pool;
use charliebot_agents::quota_ledger::{CooldownReason, switch_after_reason, switch_cause, switch_recovery_label};
use charliebot_agents::slot_failure;
use charliebot_agents::slot_selector::{SelectionContext, SlotSelector};
use charliebot_core::cgroup::system_cgroup_base_dir;
use charliebot_core::config::{BackendOption, CallClass, CallTarget, CharlieBotConfig};
use charliebot_core::event_types;
use charliebot_core::fsutil;
use charliebot_core::git::remote_ref;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::run_token::{RUN_TOKEN_ENV, RunTokenClaims, sign_run_token};
use charliebot_core::text_repr;
use charliebot_registry::backend::{Env, LaunchArgs, LaunchRefused};
use charliebot_registry::context::FeatureContext;
use charliebot_registry::registry::ReattachHold;
use charliebot_registry::sequence::{QuotaFailure, SequenceCompletion, SequenceExecutor, SequenceLaunchSettlement};
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_store::control_events::{self, ACTOR_SYSTEM};
use charliebot_store::metadata::{
  COLD_READ_PAGE_PATH_FIELD, ColdReadSpec, SessionMetadata, TaskProfile, TaskType, ThreadMetadata, ThreadStatus,
  UtcDateTime,
};
use charliebot_store::run_records::{
  self, OBSERVATION_BASE_BRANCH, OBSERVATION_BRANCH_NAME, OBSERVATION_EVENTS_REF, OBSERVATION_MODEL,
  OBSERVATION_NATIVE_SESSION_ID, OBSERVATION_PROMPT_SNAPSHOT_REF, OBSERVATION_RAW_LOG_REF, OBSERVATION_REPO_PATH,
  OBSERVATION_RESULT_REF, OBSERVATION_WORKTREE_PATH, RunKind, RunOutcome, RunOutcomeKind, RunRecord,
  visit_events_from_end,
};
use charliebot_store::{ChatEventHistory, NodeFacts, RunFacts, StoreError, StoreResult};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::auto_switch::{self, MemberSwitch};
use crate::cold_read::{self, ColdReadOutcome};
use crate::dispatch::{DispatchExecutor, Dispatcher, RunFinishedCompletion, note_run_liveness};
use crate::git;
use crate::handoff::{self, HandoffSource};
use crate::kept_worktree_detach;
use crate::master_queue::{MasterQueue, PersistAndBroadcastFn, SessionCallbacks, TaskTreeActivityFn};
use crate::master_run;
use crate::master_state::{MasterTurnRequest, TaskFinishCallback, TaskRunBinding, TaskSpawnCallback};
use crate::no_work;
use crate::prompts::{self, PromptSnapshot, SnapshotChange, TaskPromptError};
use crate::refused_turn;
use crate::review;
use crate::review_text;
use crate::run_error;
use crate::session_anchors;
use crate::spawner_backends;
use crate::spawner_prompt;
use crate::task_input_prompt::compose_input_prompt;
use crate::turn_merge;
use crate::worker::{self, Worker, WorkerSpec};

/// The launch result visible to sequence callers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LaunchSettlement {
  /// The durable terminal outcome when the run executed.
  pub outcome: Option<String>,
  /// The reason a launch was withheld before a process started.
  pub withheld: Option<String>,
}

#[derive(Debug)]
struct SequenceRunWithoutControllerError {
  message: String,
}

impl std::fmt::Display for SequenceRunWithoutControllerError {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(&self.message)
  }
}

impl Error for SequenceRunWithoutControllerError {}

type LaunchKey = (String, String);

#[derive(Default)]
pub(crate) struct LaunchState {
  inflight: HashSet<LaunchKey>,
  settlements: HashMap<LaunchKey, watch::Sender<Option<LaunchSettlement>>>,
  /// The task of each scheduled launch until it ends; the let-go step cancels the ones left.
  tasks: HashMap<LaunchKey, JoinHandle<()>>,
  /// Set when the let-go step begins: a launch scheduled after it starts no task.
  let_go: bool,
}

/// The end-landing retry's cadence: the first round runs at once and later rounds every interval, with no round limit.
pub const RUN_END_LANDING_RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// The process-local state of the recovery: the resume follows this process drives, the nodes that run an end-landing
/// retry, and the nodes whose recorded failure is an upstream refusal. The refused set is the boot marker's
/// `refused_sessions`; every change writes it through to the marker (`recovery.rs`).
#[derive(Default)]
pub(crate) struct RecoveryState {
  pub(crate) resume_follows: Mutex<HashSet<(String, String)>>,
  pub(crate) landing_retries: Mutex<HashSet<String>>,
  pub(crate) refused_nodes: Mutex<BTreeSet<String>>,
  #[cfg(feature = "test-hooks")]
  pub(crate) reconcile_node_calls: AtomicUsize,
  #[cfg(feature = "test-hooks")]
  pub(crate) landing_retry_interval: Mutex<Option<Duration>>,
  #[cfg(feature = "test-hooks")]
  pub(crate) injected_failures: Mutex<InjectedFailures>,
}

/// Test hook: the error text that a session's node pass and resume call fail with, and how many calls each session's
/// injected failure answered.
#[cfg(feature = "test-hooks")]
#[derive(Default)]
pub(crate) struct InjectedFailures {
  pub(crate) errors: HashMap<String, String>,
  pub(crate) hits: HashMap<String, usize>,
}

impl RecoveryState {
  /// The end-landing retry's interval: the production constant unless a test hook replaced it.
  pub(crate) fn landing_retry_interval(&self) -> Duration {
    #[cfg(feature = "test-hooks")]
    {
      let replaced = *self.landing_retry_interval.lock().expect("landing retry interval is not poisoned");
      if let Some(interval) = replaced {
        return interval;
      }
    }
    RUN_END_LANDING_RETRY_INTERVAL
  }
}

/// The stop-request id settling a never-launched run on a closed node. The launch path and the startup pass derive the
/// same id, so a run both settle carries one `run_stop_requested` fact.
pub fn closed_task_stop_request_id(run_id: &str) -> String {
  format!("closed-task:{run_id}")
}

/// The manager execution adapter for durable task runs.
#[derive(Clone)]
pub struct TaskExecutionAdapter {
  pub(crate) features: Arc<FeatureContext>,
  pub(crate) queue: Arc<MasterQueue>,
  pub(crate) dispatch: Arc<Dispatcher>,
  pub(crate) launches: Arc<Mutex<LaunchState>>,
  pub(crate) recovery: Arc<RecoveryState>,
  quota_failures: Arc<Mutex<HashMap<LaunchKey, QuotaFailure>>>,
  /// The members a failover chain has left, keyed by the retry run the failover registered. A token shortage records no
  /// member out, so the chain carries the members its earlier runs left to the next switch.
  failover_left: Arc<Mutex<HashMap<LaunchKey, Vec<String>>>>,
}

struct RunContinuation {
  previous: RunRecord,
  native_id: Option<String>,
}

/// What one failed run's quota failover did.
enum Failover {
  /// The retry run was registered and launched on the next member.
  Moved,
  /// No member of the run's pool is selectable; the message lists every member.
  Exhausted(String),
  /// The session is bound to one model, so no pool serves the run: the run ends failed after the model is recorded out.
  NoMember,
}

/// What a completed work run's review dispatch could do.
pub(crate) enum ReviewSpawnOutcome {
  Pending(String),
  NotEligible,
  NoReviewer(String),
}

/// Whether the let-go has begun, with every launch aborted (`let_go_launches`). Integration tests release a held launch
/// only after this, so the release never precedes the abort.
#[cfg(feature = "test-hooks")]
impl TaskExecutionAdapter {
  pub fn launches_let_go_for_test(&self) -> bool {
    self.launches.lock().expect("task execution launch state is not poisoned").let_go
  }

  /// Whether this process still drives a run of `session_id` (`drives_run` over the node's runs). A run's terminal fact
  /// lands before its after-run chain, which reports to the parent, so a reader of the chain's results waits for false.
  pub fn drives_a_run_of_for_test(&self, session_id: &str) -> bool {
    let of_node = |(session, _): &LaunchKey| session == session_id;
    self.launches.lock().expect("task execution launch state is not poisoned").inflight.iter().any(of_node)
      || self.recovery.resume_follows.lock().expect("resume follow set is not poisoned").iter().any(of_node)
  }
}

impl TaskExecutionAdapter {
  /// Build the adapter that dispatches manager turns on `queue`.
  pub fn new(features: Arc<FeatureContext>, queue: Arc<MasterQueue>, dispatch: Arc<Dispatcher>) -> Self {
    Self {
      features,
      queue,
      dispatch,
      launches: Arc::new(Mutex::new(LaunchState::default())),
      recovery: Arc::new(RecoveryState::default()),
      quota_failures: Arc::new(Mutex::new(HashMap::new())),
      failover_left: Arc::new(Mutex::new(HashMap::new())),
    }
  }

  /// Reserve one fresh input batch or schedule one queued run.
  pub async fn call(
    &self,
    session_id: &str,
    pending_inputs: &[ChatEvent],
    launch_run_id: Option<&str>,
  ) -> StoreResult<Option<String>> {
    let mut scheduled = None;
    let mut member_event: Option<ChatEvent> = None;
    // A manager's turn-start switch persists its intent under the control lock and records its event after the lock,
    // once the handoff is assembled outside it.
    let mut switch_intent: Option<(SessionMetadata, Value)> = None;
    // An Auto set with no selectable member ends the turn here, after the end of this lock. The flag marks a single-model
    // worker, whose failure goes to its parent; a pool-bound worker keeps the turn's own error.
    let mut exhausted_turn: Option<(String, String, bool)> = None;
    // A turn start that changes an Auto session's member records its event: a worker's under the control lock, and a
    // manager's after its handoff is assembled. The epoch primes the live aggregator the announce after the lock feeds.
    let member_epoch = self.features.store.prime_aggregator(session_id).await?;
    let run_id;
    {
      let guard = self.features.store.control_lock().await;
      let mut meta = self.features.store.load_task_meta(session_id).await?;
      let state = self.features.store.node_state(session_id)?;
      if state.task_state()? != "open" {
        return Ok(None);
      }
      if let Some(launch_run_id) = launch_run_id {
        let run = self
          .features
          .store
          .read_run_sync(session_id, launch_run_id)?
          .ok_or_else(|| StoreError::not_found(run_records::run_not_found_in_task_text(launch_run_id, session_id)))?;
        if state.runs.terminal_outcome(&run.id)?.is_some()
          || run.pid.is_some()
          || state.runs.stop_requested(&run.id, None)
        {
          return Ok(None);
        }
        if run.kind == RunKind::ManagerTurn && run.input_event_ids.is_empty() && !pending_inputs.is_empty() {
          self.dispatch.claim_input_batch_locked(&guard, session_id, &run.id, None)?;
        } else if run.kind == RunKind::ManagerTurn
          && run.input_event_ids.is_empty()
          && self.features.store.closed_ancestor_blocker(session_id)?.is_none()
        {
          // A queued manager turn with no input is void. Under a closed ancestor it reserves instead, so its launch
          // path withholds and stops it.
          tracing::info!(target: "charliebot_tasks", session_id, run_id = %run.id, "queued_run_void_reservation");
          return Ok(None);
        }
        run_id = run.id;
      } else {
        let pending_now = self.dispatch.pending_inputs(session_id)?;
        if pending_now.is_empty() {
          return Ok(None);
        }
        let cfg = self.features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
        // Turn start runs before the run is built, so the run records the member this turn runs on.
        let (change, exhausted) = match model_pool::start_turn(&self.features, &cfg, &mut meta)
          .await
          .map_err(|error| StoreError::invalid(error.to_string()))?
        {
          model_pool::TurnStart::Kept => (None, None),
          model_pool::TurnStart::Changed(change) => (Some(change), None),
          model_pool::TurnStart::Exhausted(message) => (None, Some(message)),
        };
        let (backend, model) = match &exhausted {
          Some(_) => (String::new(), None),
          None => spawner_backends::resolve_session_default_backend_model(&cfg, &meta)
            .map_err(|error| StoreError::invalid(error.to_string()))?,
        };
        let mut input_ids = turn_merge::claimed_at_start(&pending_now);
        input_ids.sort();
        let request_id = format!("dispatch:{}", text_repr::sha256_hex(&input_ids.join("\0")));
        run_id = control_events::stable_run_id(session_id, &request_id);
        if self.features.store.read_run_sync(session_id, &run_id)?.is_none() {
          let run = if meta.profile == TaskProfile::Manager {
            let mut run = manager_run_record(session_id, &run_id, &backend, model.as_deref());
            if exhausted.is_some() {
              // The turn never names a member: it ends with the exhausted error.
              run.backend = meta.extra(model_pool::POOL_MEMBER_FIELD).and_then(Value::as_str).map(str::to_string);
            }
            run
          } else {
            let mut run = worker_run_record(session_id, &run_id, &backend, model.as_deref());
            self.inherit_worker_continuation(&meta, &mut run).await?;
            run
          };
          let task_spec = canonical_task_spec_text(meta.task.as_ref())?;
          self.features.store.register_run_locked(&guard, session_id, run, task_spec.as_deref()).await?;
        }
        match self.dispatch.claim_input_batch_locked(&guard, session_id, &run_id, None) {
          Ok(bound) if !bound.is_empty() => {}
          Ok(_) => {
            return Err(StoreError::new(format!(
              "dispatch reserved run {run_id} against a batch that vanished within one lock hold ({session_id})"
            )));
          }
          Err(StoreError::Conflict(blockers)) => {
            tracing::info!(target: "charliebot_tasks", session_id, run_id, error = %blockers.join("; "), "dispatch_reservation_contested");
            return Ok(None);
          }
          Err(error) => return Err(error),
        }
        if let Some(change) = change {
          if meta.profile == TaskProfile::Manager {
            let intent = change.event();
            let run_dir = self.features.store.run_dir(session_id, &run_id);
            handoff::write_pending_switch(&run_dir, &intent).map_err(|error| StoreError::new(format!("{error:#}")))?;
            switch_intent = Some((meta.clone(), intent));
          } else {
            member_event = Some(self.features.store.append_control_fact(&guard, session_id, change.event()).await?);
          }
        }
        if let Some(message) = exhausted {
          let single_model_worker = meta.profile == TaskProfile::Worker && cfg.backends.pool(&meta.backend).is_none();
          exhausted_turn = Some((run_id.clone(), message, single_model_worker));
        }
      }
      if exhausted_turn.is_none() {
        let key = (session_id.to_string(), run_id.clone());
        let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
        if !state.inflight.contains(&key) {
          state.inflight.insert(key.clone());
          let (sender, _) = watch::channel(None);
          state.settlements.insert(key.clone(), sender);
          scheduled = Some(key);
        }
      }
    }
    if let Some((meta, intent)) = switch_intent {
      match self.record_turn_start_switch(&meta, &run_id, &intent).await {
        Ok((_, event)) => member_event = Some(event),
        Err(error) => {
          if let Some(key) = &scheduled {
            self.release_launch(key);
          }
          return Err(error);
        }
      }
    }
    if let Some(event) = member_event {
      self.features.store.announce_appended_event(session_id, &event, member_epoch).await?;
    }
    if let Some((run_id, message, single_model_worker)) = exhausted_turn {
      // The turn ends with this one error and its input is consumed: the retry the user would resend has no member
      // to run on either. The run lands terminal first, so no reader mistakes it for one waiting to launch.
      let mut outcome = RunOutcome::new(RunOutcomeKind::Failed);
      outcome.error = Some(message.clone());
      self.dispatch.finish_run(session_id, &run_id, outcome).await?;
      self
        .features
        .store
        .persist_and_broadcast(
          session_id,
          json!({
            "type": event_types::ASSISTANT_ERROR,
            "content": message.clone(),
            event_types::QUOTA_EXHAUSTED: true,
          }),
        )
        .await?;
      self.features.store.mark_unread(session_id).await?;
      self
        .report_lost_trigger(session_id, &run_id, &message)
        .await
        .map_err(|error| StoreError::new(format!("{error:#}")))?;
      if single_model_worker {
        // The parent learns the model and its recovery time from the same report a run's failure sends.
        let run = self
          .features
          .store
          .read_run_sync(session_id, &run_id)?
          .ok_or_else(|| StoreError::not_found(run_records::run_not_found_in_task_text(&run_id, session_id)))?;
        self
          .report_failure_to_parent(session_id, &run, RunOutcomeKind::Failed.as_str(), Some(&message))
          .await
          .map_err(|error| StoreError::new(format!("{error:#}")))?;
      }
      return Ok(Some(run_id));
    }
    if let Some(key) = scheduled {
      self.schedule_launch(key.0.clone(), key.1.clone(), None);
    }
    Ok(Some(run_id))
  }

  /// Schedule a registered run once.
  pub fn launch(&self, session_id: &str, run_id: &str) -> StoreResult<()> {
    let key = (session_id.to_string(), run_id.to_string());
    let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
    if state.inflight.contains(&key) {
      return Ok(());
    }
    state.inflight.insert(key.clone());
    let (sender, _) = watch::channel(None);
    state.settlements.insert(key, sender);
    drop(state);
    self.schedule_launch(session_id.to_string(), run_id.to_string(), None);
    Ok(())
  }

  /// Recheck a registered run and execute its manager turn.
  pub async fn execute_run(&self, session_id: &str, run_id: &str) -> anyhow::Result<LaunchSettlement> {
    self.execute_run_with_prompt(session_id, run_id, None).await
  }

  async fn execute_run_with_prompt(
    &self,
    session_id: &str,
    run_id: &str,
    launch_prompt: Option<&str>,
  ) -> anyhow::Result<LaunchSettlement> {
    let cfg = self.features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
    let meta;
    let run;
    let withheld;
    {
      let _guard = self.features.store.control_lock().await;
      meta = self.features.store.load_task_meta(session_id).await?;
      run = self
        .features
        .store
        .read_run_sync(session_id, run_id)?
        .ok_or_else(|| StoreError::not_found(run_records::run_not_found_in_task_text(run_id, session_id)))?;
      let manager_run = meta.profile == TaskProfile::Manager && run.kind == RunKind::ManagerTurn;
      let worker_run = meta.profile == TaskProfile::Worker && is_worker_kind(run.kind);
      if !manager_run && !worker_run {
        return Err(
          StoreError::invalid(format!(
            "run {run_id} (profile={}, kind={}) has no executable adapter",
            meta.profile.as_str(),
            run.kind.as_str()
          ))
          .into(),
        );
      }
      let facts = self.features.store.node_state(session_id)?;
      let state = facts.task_state()?;
      if state != "open" {
        let reason = format!("task {session_id} is {state}");
        tracing::info!(
          target: "charliebot_tasks",
          session_id,
          run_id,
          reason,
          "{}",
          event_types::RUN_LAUNCH_WITHHELD
        );
        withheld = Some((reason, true));
      } else if let Some(reason) = self.features.store.closed_ancestor_blocker(session_id)? {
        tracing::info!(
          target: "charliebot_tasks",
          session_id,
          run_id,
          reason,
          "{}",
          event_types::RUN_LAUNCH_WITHHELD
        );
        withheld = Some((reason, true));
      } else {
        if facts.runs.terminal_outcome(run_id)?.is_some() {
          tracing::info!(target: "charliebot_tasks", session_id, run_id, "run_launch_refused_by_facts");
          return Ok(LaunchSettlement {
            outcome: Some(
              facts.runs.terminal_outcome(run_id)?.expect("the terminal fact was checked").as_str().to_string(),
            ),
            withheld: None,
          });
        }
        if facts.runs.stop_requested(run_id, None) {
          let reason = format!("run {run_id} has a durable stop request");
          tracing::info!(
            target: "charliebot_tasks",
            session_id,
            run_id,
            reason,
            "{}",
            event_types::RUN_LAUNCH_WITHHELD
          );
          withheld = Some((reason, false));
        } else if worker_run {
          if let Some(reason) = disk_headroom_withhold_reason(cfg.as_ref())? {
            tracing::info!(
              target: "charliebot_tasks",
              session_id,
              run_id,
              reason,
              "{}",
              event_types::RUN_LAUNCH_WITHHELD
            );
            withheld = Some((reason, false));
          } else {
            withheld = None;
          }
        } else {
          withheld = None;
        }
      }
    }
    if let Some((reason, settle_closed)) = withheld {
      self.record_launch_withheld(&meta, &run, &reason).await?;
      if settle_closed {
        let stop = self.features.store.request_stop(session_id, run_id, &closed_task_stop_request_id(run_id)).await?;
        if run.pid.is_none() || stop.outcome.is_some() {
          self.remove_idle_worktree_target(session_id, &run).await;
        }
      }
      return Ok(LaunchSettlement { outcome: None, withheld: Some(format!("withheld: {reason}")) });
    }

    let option = match self.resolve_run_backend(&cfg, &run) {
      Ok(option) => option,
      Err(error) => {
        self.land_launch_failure(&meta, &run, &error, "ValueError").await;
        return Err(error);
      }
    };
    let snapshot = match self.prepare_launch_snapshot(Arc::clone(&cfg), &meta, &run, &option).await {
      Ok(snapshot) => snapshot,
      Err(error) if error.downcast_ref::<TaskPromptError>().is_some() => {
        tracing::error!(target: "charliebot_tasks", session_id, run_id, kind = run.kind.as_str(), error = %error, "task_prompt_preparation_failed");
        let reason = format!("prompt preparation failed: {error}");
        self.record_launch_withheld(&meta, &run, &reason).await?;
        return Ok(LaunchSettlement { outcome: None, withheld: Some(format!("withheld: {reason}")) });
      }
      Err(error) => {
        self.land_launch_failure(&meta, &run, &error, "RuntimeError").await;
        return Err(error);
      }
    };
    if meta.profile == TaskProfile::Manager {
      if let Err(error) = self.execute_manager_turn(&cfg, &meta, &run, &option, &snapshot).await {
        if error.downcast_ref::<master_run::TurnLetGo>().is_some()
          || error.downcast_ref::<master_run::TurnCancelled>().is_some()
        {
          return Err(error);
        }
        self.land_launch_failure(&meta, &run, &error, "RuntimeError").await;
        return Err(error);
      }
    } else {
      if let Err(error) = self.execute_worker_run(&cfg, &meta, &run, &option, &snapshot, launch_prompt).await {
        if error.downcast_ref::<master_run::TurnLetGo>().is_some()
          || error.downcast_ref::<master_run::TurnCancelled>().is_some()
        {
          return Err(error);
        }
        self.land_launch_failure(&meta, &run, &error, launch_error_class(&error, "RuntimeError")).await;
        return Err(error);
      }
    }
    let outcome = self.await_terminal(session_id, run_id).await?;
    Ok(LaunchSettlement { outcome: Some(outcome), withheld: None })
  }

  fn schedule_launch(&self, session_id: String, run_id: String, prompt: Option<String>) {
    let key = (session_id.clone(), run_id.clone());
    let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
    if state.let_go {
      // A task started now would outlive the let-go and run into the runtime's teardown. The run stays queued, and the
      // next boot's dispatch launches it.
      state.inflight.remove(&key);
      tracing::info!(target: "charliebot_tasks", session_id, run_id, "run_launch_after_let_go");
      return;
    }
    let adapter = self.clone();
    // The task's own removal of its entry takes this lock, so it cannot run before the insert below.
    let task = tokio::spawn(async move {
      let result = adapter.execute_run_with_prompt(&session_id, &run_id, prompt.as_deref()).await;
      let settlement = match result {
        Ok(settlement) => settlement,
        Err(error) => {
          let shutdown_cancelled = error.downcast_ref::<master_run::TurnLetGo>().is_some()
            || error.downcast_ref::<master_run::TurnCancelled>().is_some();
          if !shutdown_cancelled {
            tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %error, "task_run_execution_failed");
          }
          if is_out_of_space_error(error.as_ref()) {
            adapter.note_launch_out_of_space(&session_id, &run_id);
          }
          match adapter.terminal_outcome(&session_id, &run_id) {
            Ok(Some(outcome)) => LaunchSettlement { outcome: Some(outcome), withheld: None },
            Ok(None) => LaunchSettlement {
              outcome: None,
              withheld: Some(if shutdown_cancelled {
                "manager turn cancelled at server shutdown".to_string()
              } else {
                format!("failed-to-start: {error}")
              }),
            },
            Err(read_error) => {
              tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %read_error, "run_terminal_read_failed");
              LaunchSettlement { outcome: None, withheld: Some(format!("failed-to-start: {error}")) }
            }
          }
        }
      };
      let key = (session_id, run_id);
      let mut state = adapter.launches.lock().expect("task execution launch state is not poisoned");
      state.inflight.remove(&key);
      state.tasks.remove(&key);
      if let Some(sender) = state.settlements.remove(&key) {
        let _ = sender.send(Some(settlement));
      }
    });
    state.tasks.insert(key, task);
  }

  /// Cancel every launch task at the server's let-go and wait for each to end. A cancelled launch runs none of its
  /// failure paths, so it lands no terminal fact, and a started agent keeps running. The next boot then launches a run
  /// that has no process and re-attaches one that has (`recovery::reconcile_node`). A launch that finished before the
  /// cancel keeps its own result. The first panicked launch task is returned after every task has ended.
  pub(crate) async fn let_go_launches(&self) -> anyhow::Result<()> {
    // The flag and the aborts share one lock, so a reader that sees the flag sees every launch already aborted.
    let tasks = {
      let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
      state.let_go = true;
      let tasks = std::mem::take(&mut state.tasks);
      for task in tasks.values() {
        task.abort();
      }
      tasks
    };
    let mut failure = None;
    for (key, task) in tasks {
      match task.await {
        Ok(()) => {}
        Err(error) if error.is_cancelled() => {
          tracing::info!(target: "charliebot_tasks", session_id = %key.0, run_id = %key.1, "run_launch_let_go");
          self.launches.lock().expect("task execution launch state is not poisoned").inflight.remove(&key);
        }
        Err(error) => {
          failure.get_or_insert(anyhow::Error::new(error).context(format!("joining the launch task of run {}", key.1)));
        }
      }
    }
    failure.map_or(Ok(()), Err)
  }

  pub(crate) fn resolve_run_backend(&self, cfg: &CharlieBotConfig, run: &RunRecord) -> anyhow::Result<BackendOption> {
    let backend = run
      .backend
      .as_deref()
      .filter(|backend| !backend.is_empty())
      .ok_or_else(|| anyhow!("run {} records no backend; refusing to substitute one", run.id))?;
    spawner_backends::resolve_backend_option(cfg, backend, run.model.as_deref())
  }

  async fn prepare_launch_snapshot(
    &self,
    cfg: Arc<CharlieBotConfig>,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
  ) -> anyhow::Result<PromptSnapshot> {
    let checkout = self.features.startup.require::<charliebot_core::RepoRoot>()?;
    let coherent = prompts::assemble_coherent_snapshot_for_launch(
      &self.features.store,
      cfg,
      Arc::clone(&self.features.registry),
      checkout,
      meta,
      run.kind.as_str(),
      option,
    )
    .await?;
    let run_dir = self.features.store.run_dir(&meta.id, &run.id);
    let snapshot_path = run_dir.join(prompts::SNAPSHOT_FILENAME);
    let snapshot_text = serde_json::to_string_pretty(&coherent.snapshot.to_json_dict())?;
    fsutil::atomic_write_text(&snapshot_path, &snapshot_text)?;
    self
      .features
      .store
      .record_observation(
        &meta.id,
        &run.id,
        Map::from_iter([(OBSERVATION_PROMPT_SNAPSHOT_REF.to_string(), json!(snapshot_path.to_string_lossy()))]),
      )
      .await?;
    if !coherent.declared || coherent.overlay_error.is_some() {
      self.alert_overlay_inactive(meta, option, coherent.overlay_error.as_ref()).await?;
    }
    Ok(coherent.snapshot)
  }

  async fn alert_overlay_inactive(
    &self,
    meta: &SessionMetadata,
    option: &BackendOption,
    overlay_error: Option<&prompts::OverlayError>,
  ) -> StoreResult<()> {
    let reason = if overlay_error.is_some() { "unreadable" } else { "undeclared" };
    tracing::warn!(target: "charliebot_tasks", session_id = %meta.id, backend = %option.id, reason, "task_overlay_inactive");
    let mut event = Map::from_iter([
      ("type".to_string(), json!(event_types::BACKEND_OVERLAY_INACTIVE)),
      ("backend".to_string(), json!(option.id)),
      ("reason".to_string(), json!(reason)),
    ]);
    if let Some(error) = overlay_error {
      event.insert("overlay".to_string(), json!(option.prompt_overlay));
      event.insert("error".to_string(), json!(error.class_name()));
    }
    self.features.store.persist_and_broadcast(&meta.id, Value::Object(event)).await?;
    Ok(())
  }

  async fn execute_manager_turn(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
    snapshot: &PromptSnapshot,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    let run_id = run.id.as_str();
    let run_dir = self.features.store.run_dir(session_id, run_id);
    let batch_ids = run.input_event_ids.iter().cloned().collect::<HashSet<_>>();
    let history = self.features.store.load_all_facts_view_sync(session_id)?;
    let events = history
      .iter()
      .filter(|event| event.get("id").and_then(CompactValue::as_str).is_some_and(|id| batch_ids.contains(id)))
      .cloned()
      .collect::<Vec<_>>();
    drop(history);
    let provenances = self.dispatch.child_report_provenances(&events).await?;
    let (mut content, uploaded_files) = compose_input_prompt(&self.features, meta, &events, &provenances)?;
    if content.is_empty() {
      anyhow::bail!("run {run_id} claimed no consumable input; nothing to execute");
    }
    if let Some(prefix) = apply_sequence_wake_duties(&self.features, meta, &events).await? {
      content = format!("{prefix}{content}");
    }
    let wake_meta = self
      .features
      .store
      .get_session(session_id)
      .await?
      .ok_or_else(|| anyhow!("session {session_id} disappeared after sequence wake duties"))?;
    let prompt_hash = snapshot.prompt_hash();
    let reloads_instructions = self
      .features
      .registry
      .backend_type_of(&option.backend_type)
      .is_some_and(|registration| registration.traits.resume_reloads_instructions);
    let fresh_native = !native_continuation_matches(
      wake_meta.cc_session_id.as_deref(),
      wake_meta.native_prompt_hash.as_deref(),
      wake_meta.native_backend.as_deref(),
      wake_meta.native_model.as_deref(),
      &prompt_hash,
      option,
      reloads_instructions,
    );
    let mut prompt = content;
    if let Some((previous, reason)) = auto_switch_source(&self.features, meta, run, option)? {
      let handoff = crate::handoff::handoff(
        &self.features,
        &wake_meta,
        crate::handoff::HandoffSource::ManagerRun { run: &previous },
        &reason,
      )?;
      prompt = format!("{}\n\n{prompt}", handoff.note);
    } else if let Some(note) = self.turn_start_note(&wake_meta, run).await? {
      prompt = format!("{note}\n\n{prompt}");
    } else if fresh_native && wake_meta.cc_session_id.is_some() {
      let reason = manager_reset_reason(&wake_meta, option);
      prompt = format!("{}\n\n{prompt}", session_anchors::manager_context_reset_note(&wake_meta.id, &reason));
    } else if !fresh_native && wake_meta.native_prompt_hash.as_deref().is_some_and(|recorded| recorded != prompt_hash) {
      // The conversation continues under changed instructions, so the turn's input names the change.
      let change = self.instructions_change(&wake_meta, run_id, snapshot);
      let note = session_anchors::manager_instructions_changed_note(&change.changed, &change.removed);
      prompt = format!("{note}\n\n{prompt}");
    }
    self.persist_launch_text(session_id, run_id, &prompt)?;
    tracing::info!(
      target: "charliebot_tasks",
      session_id,
      run_id,
      backend = %option.id,
      inputs = run.input_event_ids.len(),
      prompt_hash = %prompt_hash.chars().take(12).collect::<String>(),
      fresh_native,
      "manager_turn_launching"
    );

    let queue = Arc::clone(&self.queue);
    let callbacks = self.turn_callbacks();
    let spawn_features = Arc::clone(&self.features);
    let spawn_meta = meta.clone();
    let spawn_snapshot_hash = prompt_hash;
    let spawn_backend = option.id.clone();
    let spawn_model = option.model.clone();
    let spawn_session = session_id.to_string();
    let spawn_run = run_id.to_string();
    let on_task_spawn: TaskSpawnCallback = Arc::new(move |pid, pid_start| {
      let features = Arc::clone(&spawn_features);
      let meta = spawn_meta.clone();
      let prompt_hash = spawn_snapshot_hash.clone();
      let backend = spawn_backend.clone();
      let model = spawn_model.clone();
      let session_id = spawn_session.clone();
      let run_id = spawn_run.clone();
      Box::pin(async move {
        let pid_start = pid_start.ok_or_else(|| anyhow!("run {run_id} spawned without a pinned pid_start"))?;
        features.store.record_launch(&session_id, &run_id, pid, &pid_start).await?;
        features
          .store
          .record_native_anchor_with_reset(
            &session_id,
            &prompt_hash,
            &backend,
            Some(&model),
            !native_anchor_matches(&meta, &prompt_hash, &backend, &model, reloads_instructions),
          )
          .await?;
        Ok(())
      })
    });
    let on_task_finish = self.manager_finish_recorder(
      meta,
      run_id,
      option,
      run_dir.join(run_records::RAW_LOG_NAME),
      None,
      Arc::clone(&callbacks.persist_and_broadcast),
    );
    let env = self.child_env(session_id, run_id, meta.name.as_str())?;
    queue
      .run_message(MasterTurnRequest {
        cfg: Arc::new(cfg.clone()),
        session_meta: meta.clone(),
        user_content: prompt,
        callbacks,
        user_event_ids: run.input_event_ids.clone(),
        task_instructions: snapshot.instructions_text(),
        task_run: TaskRunBinding {
          session_id: session_id.to_string(),
          run_id: run_id.to_string(),
          transport_dir: run_dir,
          fresh_native_context: fresh_native,
        },
        on_task_spawn,
        on_task_finish,
        backend_option: Some(option.clone()),
        extra_claude_flags: None,
        uploaded_files: (!uploaded_files.is_empty()).then_some(uploaded_files),
        extra_env: Some(env),
      })
      .await?;
    Ok(())
  }

  async fn execute_worker_run(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
    snapshot: &PromptSnapshot,
    launch_prompt: Option<&str>,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    let run_id = run.id.as_str();
    let task_type = prompts::prompt_task_type(meta.task.as_ref());
    let history = self.features.store.load_all_facts_view_sync(session_id)?;
    let facts = self.features.store.node_state(session_id)?;
    let continuation = self.run_continuation(meta, run, option, snapshot, &facts, &facts.runs)?;
    let continued = continuation.as_ref().is_some_and(|continuation| continuation.native_id.is_some());
    let context = if run.kind == RunKind::Review {
      let work_run = self
        .features
        .store
        .read_run_sync(session_id, run.review_of_run_id.as_deref().unwrap_or_default())?
        .ok_or_else(|| anyhow!("review run {run_id} names no recorded work Run"))?;
      if continued {
        self.batch_only_context(meta, run, &history).await?
      } else {
        self.build_review_context(session_id, &work_run, run, &history).await?
      }
    } else if let Some(sequence_ref) = &run.sequence_ref {
      let Some(controller) = self.owning_controller(&sequence_ref.kind) else {
        // The run fails here, before any process starts.
        return Err(
          SequenceRunWithoutControllerError {
            message: format!(
              "sequence run {run_id} carries owner_ref {} and no registered controller owns its kind",
              text_repr::str_repr(&sequence_ref.owner_ref)
            ),
          }
          .into(),
        );
      };
      let launch_text = launch_prompt.unwrap_or_default();
      match controller.launch_context(meta, run, launch_text).await? {
        Some(context) => context,
        None => self.build_step_context(meta, run, launch_text, task_type)?,
      }
    } else if let Some(step_prompt) = launch_prompt {
      self.build_step_context(meta, run, step_prompt, task_type)?
    } else if continued {
      self.batch_only_context(meta, run, &history).await?
    } else {
      self.build_work_context(cfg, meta, run, task_type, &history).await?
    };
    let mut prompt = context;
    if let Some(continuation) = continuation.as_ref().filter(|continuation| continuation.native_id.is_none()) {
      let previous = &continuation.previous;
      let reason = if previous.backend.as_deref().is_some_and(|backend| backend != option.id) {
        session_anchors::backend_switch_reset_reason(
          previous.backend.as_deref().expect("the is_some_and check above proves a backend is recorded"),
          &option.id,
        )
      } else if previous.native_session_id.is_none() {
        "the previous run recorded no native conversation id, so this run starts a fresh native conversation"
          .to_string()
      } else {
        "this task's managed instructions or sources changed since the previous run, so this run starts a fresh native conversation".to_string()
      };
      let handoff = crate::handoff::handoff(
        &self.features,
        meta,
        crate::handoff::HandoffSource::WorkerRun { run: previous },
        &reason,
      )?;
      prompt = format!("{}\n\n{prompt}", handoff.note);
    } else if let Some((previous, from)) = worker_failover_source(&self.features, meta, run, option)? {
      let reason = {
        let cfg = self.features.config.get()?;
        backend_pool::backend_pool(&self.features)?
          .selector(&cfg)
          .member_reason_code(&from, &SelectionContext::new(UtcDateTime::now()))?
          .unwrap_or_default()
      };
      let handoff = crate::handoff::handoff(
        &self.features,
        meta,
        crate::handoff::HandoffSource::WorkerRun { run: &previous },
        &format!(
          "this task switched from backend {from} to {} after {from} {}",
          option.id,
          switch_after_reason(reason)
        ),
      )?;
      prompt = format!("{}\n\n{prompt}", handoff.note);
    }
    drop(history);
    drop(facts);
    self.persist_launch_text(session_id, run_id, &prompt)?;

    let mut binding = worker_binding(run_id, session_id, run);
    let registration = self
      .features
      .registry
      .backend_type_of(&option.backend_type)
      .ok_or_else(|| anyhow!("unknown backend type {}", option.backend_type))?;
    let lifecycle = self.features.registry.lifecycle_for(&option.backend_type)?;
    let held_native_id = continuation.as_ref().and_then(|continuation| continuation.native_id.clone());
    if registration.traits.preassigned_session_id {
      let preassigned = held_native_id.clone().unwrap_or_else(|| Uuid::new_v4().to_string());
      lifecycle.assign_thread_native_id(&mut binding, Some(&preassigned));
      // A re-attach rebuilds the run from its record, so the conversation the process was launched on is recorded now.
      self
        .features
        .store
        .record_observation(
          session_id,
          run_id,
          Map::from_iter([(OBSERVATION_NATIVE_SESSION_ID.to_string(), json!(preassigned))]),
        )
        .await?;
    }

    let run_dir = self.features.store.run_dir(session_id, run_id);
    let fresh_run = self
      .features
      .store
      .read_run_sync(session_id, run_id)?
      .ok_or_else(|| anyhow!("run {run_id} lost its record while its launch context was built"))?;
    let worktree = if run.kind == RunKind::Review {
      self
        .features
        .store
        .read_run_sync(session_id, fresh_run.review_of_run_id.as_deref().unwrap_or_default())?
        .and_then(|work_run| work_run.worktree_path)
    } else {
      fresh_run.worktree_path.clone()
    };
    let working_dir = worktree.map_or_else(|| run_dir.clone(), PathBuf::from);
    let features = Arc::clone(&self.features);
    let spawned_session = session_id.to_string();
    let spawned_run = run_id.to_string();
    let on_spawned = Arc::new(move |thread: ThreadMetadata| {
      let features = Arc::clone(&features);
      let session_id = spawned_session.clone();
      let run_id = spawned_run.clone();
      Box::pin(async move {
        let pid_start =
          thread.pid_start.as_deref().ok_or_else(|| anyhow!("run {run_id} spawned without a pinned pid_start"))?;
        let pid = thread.pid.ok_or_else(|| anyhow!("run {run_id} spawned without a pid"))?;
        let run = features.store.record_launch(&session_id, &run_id, pid, pid_start).await?;
        note_run_liveness(&features.store, &session_id, &run).await;
        Ok(())
      }) as BoxFuture<'static, anyhow::Result<()>>
    });
    let mut worker = Worker::new(
      Arc::clone(&self.features),
      WorkerSpec {
        thread: binding,
        working_dir,
        events_log: run_dir.join(run_records::RUN_EVENTS_NAME),
        task_description: prompt,
        cfg: Arc::new(cfg.clone()),
        backend_option: Some(option.clone()),
        extra_env: self.child_env(session_id, run_id, meta.name.as_str())?,
        on_spawned: Some(on_spawned),
        instructions_content: Some(snapshot.instructions_text()),
        session_meta: Some(meta.clone()),
        held_native_id,
        run_kind: run.kind,
      },
    )?;
    let store = Arc::clone(&self.features.store);
    let session_id_owned = session_id.to_string();
    worker.set_on_session_event(Arc::new(move |event| {
      let store = Arc::clone(&store);
      let session_id = session_id_owned.clone();
      Box::pin(async move {
        store.deliver_to_successor(&session_id, event).await?;
        Ok(())
      })
    }));
    let process_result = worker.run().await;
    if process_result.is_err() {
      worker.terminate().await?;
    }
    self.end_worker_run(meta, run, option, process_result, None).await
  }

  /// The one end-of-run handling of a worker run: it classifies the process result, records the run's end, and runs
  /// the first-launch follow-up. A first launch, a re-attach follow and a boot drain all end here.
  async fn end_worker_run(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
    process_result: anyhow::Result<i32>,
    ended_at: Option<UtcDateTime>,
  ) -> anyhow::Result<()> {
    let (exit_code, error_text) = match process_result {
      Ok(exit_code) => (exit_code, String::new()),
      Err(error) if master_run::is_launch_stopped(&error) => {
        // The store recorded the run as stopped when it refused the launch: the stop is the run's result, not an error.
        tracing::info!(target: "charliebot_tasks", session_id = %meta.id, run_id = %run.id, "task_run_stopped");
        (-1, String::new())
      }
      Err(error) => {
        self.record_worker_error(meta, run, &error).await?;
        (-1, error.to_string())
      }
    };
    let durable = self.finalize_worker_run(meta, run, option, exit_code, &error_text, ended_at).await?;
    let fresh = self
      .features
      .store
      .read_run_sync(&meta.id, &run.id)?
      .ok_or_else(|| StoreError::not_found(run_records::run_not_found_in_task_text(&run.id, &meta.id)))?;
    self.after_worker_run(meta, &fresh, &durable).await
  }

  /// Record the error that ended a worker run. A refused launch keeps its own event, and a member failure that fails
  /// over enters the failure map that decides the failover. Every other error is logged.
  async fn record_worker_error(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    error: &anyhow::Error,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    let run_id = run.id.as_str();
    if let Some(refusal) = error.downcast_ref::<LaunchRefused>() {
      tracing::warn!(target: "charliebot_tasks", session_id, run_id, error = %refusal.message, failure = ?refusal.failure, "task_run_launch_refused");
      if refusal.failure.fails_over() {
        let failure = QuotaFailure {
          resets_at: refusal.resets_at,
          message: refusal.message.clone(),
          reason: refusal.failure.availability_reason().map(str::to_string),
          account_label: None,
        };
        self
          .quota_failures
          .lock()
          .expect("worker quota failure map is not poisoned")
          .insert((session_id.to_string(), run_id.to_string()), failure);
      }
      let quota = Some(refusal.failure == backend_pool::MemberFailure::Quota);
      self.record_launch_error_event(session_id, run_id, &refusal.message, quota).await?;
    } else if let Some(quota) = error.downcast_ref::<worker::QuotaExhaustedError>() {
      tracing::warn!(target: "charliebot_tasks", session_id, run_id, error = %quota, "task_run_quota_exhausted");
      let resets_at = quota
        .resets_at
        .map(|value| value.format(&time::format_description::well_known::Rfc3339))
        .transpose()?
        .map(|value| UtcDateTime::parse(&value))
        .transpose()?;
      let failure = QuotaFailure {
        resets_at,
        message: quota.to_string(),
        reason: quota.failure().availability_reason().map(str::to_string),
        account_label: quota.account_label().map(str::to_string),
      };
      self
        .quota_failures
        .lock()
        .expect("worker quota failure map is not poisoned")
        .insert((session_id.to_string(), run_id.to_string()), failure);
    } else if error.downcast_ref::<charliebot_agents::transport::silence::SilentTurnError>().is_some() {
      tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %error, "task_run_silence_ended");
      if let Err(record_error) = self.record_launch_error_event(session_id, run_id, &error.to_string(), None).await {
        tracing::error!(
          target: "charliebot_tasks",
          session_id,
          run_id,
          error = %record_error,
          "task_run_silence_error_record_failed"
        );
      }
    } else {
      tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %error, "task_run_failed");
    }
    Ok(())
  }

  async fn inherit_worker_continuation(&self, meta: &SessionMetadata, run: &mut RunRecord) -> StoreResult<()> {
    let Some(latest) = self.features.store.list_run_records_sync(&meta.id)?.last().cloned() else {
      return Ok(());
    };
    let facts = self.features.store.node_state(&meta.id)?;
    if !facts.task()?.close_events.is_empty() {
      return Ok(());
    }
    run.repo_path = latest.repo_path.clone();
    run.base_branch = latest.base_branch.clone();
    run.branch_name = latest.branch_name.clone();
    run.worktree_path = latest.worktree_path.clone();
    if latest.kind == RunKind::Review
      && facts.runs.terminal_outcome(&latest.id)? == Some(RunOutcomeKind::Success)
      && !self.blocked_report_sent(meta)?
    {
      let work_run_id = latest
        .review_of_run_id
        .as_deref()
        .ok_or_else(|| StoreError::invalid(format!("review run {} names no work run", latest.id)))?;
      run.work_commits =
        crate::work_commits::continued_review_commits(&self.features.store, &meta.id, work_run_id).await?;
      run.kind = RunKind::Review;
      run.review_of_run_id = latest.review_of_run_id;
      run.backend = latest.backend;
      run.model = latest.model;
    }
    Ok(())
  }

  fn blocked_report_sent(&self, meta: &SessionMetadata) -> StoreResult<bool> {
    let Some(parent_id) = meta.task_parent_id.as_deref() else { return Ok(false) };
    Ok(self.features.store.load_all_facts_view_sync(parent_id)?.iter().any(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::CHILD_REPORT)
        && event.get(event_types::CHILD_SESSION_ID).and_then(CompactValue::as_str) == Some(meta.id.as_str())
        && event.get("outcome").and_then(CompactValue::as_str) == Some("blocked")
    }))
  }

  fn run_continuation(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
    snapshot: &PromptSnapshot,
    facts: &NodeFacts,
    runs: &RunFacts,
  ) -> anyhow::Result<Option<RunContinuation>> {
    if run.sequence_ref.is_some() || run.retry_of_run_id.is_some() {
      return Ok(None);
    }
    if meta.task.as_ref().is_some_and(|task| task.task_type == Some(TaskType::ColdRead)) {
      return Ok(None);
    }
    let mut previous = None;
    for record in self.features.store.list_run_records_sync(&meta.id)? {
      if record.id != run.id {
        previous = Some(record);
      }
    }
    let Some(previous) = previous else {
      return Ok(None);
    };
    if run.kind == RunKind::Review {
      if previous.kind != RunKind::Review
        || previous.review_of_run_id != run.review_of_run_id
        || runs.terminal_outcome(&previous.id)? != Some(RunOutcomeKind::Success)
      {
        return Ok(None);
      }
    } else if run.kind == RunKind::Work {
      if !facts.task()?.close_events.is_empty() {
        return Ok(None);
      }
    } else {
      return Ok(None);
    }
    let prior_hash = previous
      .prompt_snapshot_ref
      .as_deref()
      .map(|path| -> anyhow::Result<String> {
        let text = fs::read_to_string(path).with_context(|| format!("reading prompt snapshot {path}"))?;
        let snapshot: Value = serde_json::from_str(&text).with_context(|| format!("parsing prompt snapshot {path}"))?;
        snapshot
          .get("prompt_hash")
          .and_then(Value::as_str)
          .map(str::to_string)
          .ok_or_else(|| anyhow!("prompt snapshot {path} has no prompt_hash"))
      })
      .transpose()?;
    let native_id = if native_continuation_matches(
      previous.native_session_id.as_deref(),
      prior_hash.as_deref(),
      previous.backend.as_deref(),
      previous.model.as_deref(),
      &snapshot.prompt_hash(),
      option,
      // A worker's instructions reach some backends through a channel that a resumed conversation does not reload
      // (Codex takes them as a `--profile`), so a changed prompt hash starts a worker's follow-up run fresh.
      false,
    ) {
      previous.native_session_id.clone()
    } else {
      None
    };
    Ok(Some(RunContinuation { previous, native_id }))
  }

  async fn batch_only_context(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    history: &ChatEventHistory,
  ) -> anyhow::Result<String> {
    let ids = run.input_event_ids.iter().cloned().collect::<HashSet<_>>();
    let batch = history
      .iter()
      .filter(|event| event.get("id").and_then(CompactValue::as_str).is_some_and(|id| ids.contains(id)))
      .cloned()
      .collect::<Vec<_>>();
    let provenance = if batch.is_empty() { Map::new() } else { self.dispatch.child_report_provenances(&batch).await? };
    let (content, _) = compose_input_prompt(&self.features, meta, &batch, &provenance)?;
    if content.trim().is_empty() {
      anyhow::bail!("run {} continues a conversation but claims no consumable input", run.id);
    }
    Ok(content)
  }

  async fn later_messages_section(
    &self,
    meta: &SessionMetadata,
    work_run: &RunRecord,
    history: &ChatEventHistory,
  ) -> anyhow::Result<String> {
    let mut claimed_ids = Vec::new();
    let mut found_work_run = false;
    for run in self.features.store.list_run_records_sync(&meta.id)? {
      if run.kind != RunKind::Work {
        continue;
      }
      claimed_ids.extend(run.input_event_ids);
      if run.id == work_run.id {
        found_work_run = true;
        break;
      }
    }
    anyhow::ensure!(found_work_run, "review of run {}: it is not a work run of node {}", work_run.id, meta.id);
    if claimed_ids.is_empty() {
      return Ok(String::new());
    }
    let mut events_by_id = HashMap::new();
    for event in history.iter() {
      if let Some(id) = event.get("id").and_then(CompactValue::as_str) {
        events_by_id.insert(id, event);
      }
    }
    let events = claimed_ids
      .iter()
      .map(|event_id| {
        events_by_id
          .get(event_id.as_str())
          .map(|event| (*event).clone())
          .ok_or_else(|| anyhow!("review input event {event_id} is missing from node {} history", meta.id))
      })
      .collect::<anyhow::Result<Vec<_>>>()?;
    let provenance = self.dispatch.child_report_provenances(&events).await?;
    let (content, _) = compose_input_prompt(&self.features, meta, &events, &provenance)?;
    if content.trim().is_empty() {
      return Ok(String::new());
    }
    Ok(format!("**Later Messages:**\n{content}"))
  }

  async fn build_review_context(
    &self,
    session_id: &str,
    work_run: &RunRecord,
    review_run: &RunRecord,
    history: &ChatEventHistory,
  ) -> anyhow::Result<String> {
    if work_run.repo_path.as_deref().is_none_or(str::is_empty) {
      return self.build_repo_less_review_context(session_id, work_run, history).await;
    }
    anyhow::ensure!(
      work_run.branch_name.as_deref().is_some_and(|value| !value.is_empty())
        && work_run.worktree_path.as_deref().is_some_and(|value| !value.is_empty())
        && work_run.repo_path.as_deref().is_some_and(|value| !value.is_empty())
        && work_run.base_branch.as_deref().is_some_and(|value| !value.is_empty()),
      "review of work run {} needs its exact repo/base/branch/worktree provenance; an unset base is never silently replaced with main",
      work_run.id
    );
    let meta = self.features.store.load_meta(session_id).await?;
    anyhow::ensure!(
      meta.as_ref().is_some_and(|meta| meta.task.is_some()),
      "review of work run {} needs its node's task record for the spec",
      work_run.id
    );
    let meta = meta.expect("the task record was checked above");
    let spec = review_text::review_spec_text(meta.task.as_ref().expect("the task record was checked above"))?;
    let worker_log_path = self.features.store.run_dir(session_id, &work_run.id).join(run_records::RUN_EVENTS_NAME);
    let worker_summary = review::extract_review_context(session_id, &work_run.id, &worker_log_path).await;
    let context_lines = review_text::review_context_lines(
      &spec,
      &self.later_messages_section(&meta, work_run, history).await?,
      worker_summary.as_deref(),
      &format!("(work run {})", work_run.id),
    );
    let work_commits = review_run.work_commits.ok_or_else(|| {
      anyhow!("review run {} of a repo task records no work_commits; the review cannot pick its steps", review_run.id)
    })?;
    Ok(prompts::review_task_context(
      work_run.branch_name.as_deref().expect("the review provenance was checked above"),
      work_run.worktree_path.as_deref().expect("the review provenance was checked above"),
      work_run.base_branch.as_deref().expect("the review provenance was checked above"),
      work_commits,
      &self.features.store.chat_events_path(session_id),
      &worker_log_path,
      &context_lines.join("\n"),
    ))
  }

  async fn build_repo_less_review_context(
    &self,
    session_id: &str,
    work_run: &RunRecord,
    history: &ChatEventHistory,
  ) -> anyhow::Result<String> {
    let meta = self.features.store.load_meta(session_id).await?;
    anyhow::ensure!(
      meta.as_ref().is_some_and(|meta| meta.task.is_some()),
      "review of work run {} needs its node's task record for the spec",
      work_run.id
    );
    let meta = meta.expect("the task record was checked above");
    let spec = review_text::review_spec_text(meta.task.as_ref().expect("the task record was checked above"))?;
    let worker_log_path = self.features.store.run_dir(session_id, &work_run.id).join(run_records::RUN_EVENTS_NAME);
    let worker_summary = review::extract_review_context(session_id, &work_run.id, &worker_log_path).await;
    Ok(prompts::repo_less_review_task_context(
      &self.features.store.chat_events_path(session_id),
      &worker_log_path,
      &spec,
      &self.later_messages_section(&meta, work_run, history).await?,
      worker_summary.as_deref(),
    ))
  }

  async fn work_description(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    history: &ChatEventHistory,
  ) -> anyhow::Result<String> {
    let spec_text =
      meta.task.as_ref().map(|task| task.goal.as_str()).filter(|goal| !goal.trim().is_empty()).unwrap_or_default();
    let ids = run.input_event_ids.iter().cloned().collect::<HashSet<_>>();
    let batch = history
      .iter()
      .filter(|event| event.get("id").and_then(CompactValue::as_str).is_some_and(|id| ids.contains(id)))
      .cloned()
      .collect::<Vec<_>>();
    let provenance = if batch.is_empty() { Map::new() } else { self.dispatch.child_report_provenances(&batch).await? };
    let (content, _) = compose_input_prompt(&self.features, meta, &batch, &provenance)?;
    let description =
      [spec_text, content.as_str()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n");
    if description.trim().is_empty() {
      anyhow::bail!("run {} has no task spec and no input; nothing to execute", run.id);
    }
    Ok(description)
  }

  async fn build_work_context(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    run: &RunRecord,
    task_type: TaskType,
    history: &ChatEventHistory,
  ) -> anyhow::Result<String> {
    if task_type == TaskType::ColdRead {
      return self.build_cold_read_context(meta, run);
    }
    let description = self.work_description(meta, run, history).await?;
    if task_type == TaskType::Verify {
      let checkout = self.features.startup.require::<charliebot_core::RepoRoot>()?;
      return prompts::render_task_body(&checkout, &description);
    }
    let checkout = self.features.startup.require::<charliebot_core::RepoRoot>()?;
    let mut parts = vec![prompts::render_session_info(&checkout, &meta.name)?];
    let task = meta.task.as_ref();
    let Some(task_repo) = task.and_then(|task| task.repo_path.as_deref()) else {
      parts.push(prompts::render_task_body(&checkout, &description)?);
      return Ok(parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n"));
    };
    if backend_runs_beyond_this_host(meta) {
      // The launcher decides where the process works, so this host prepares no worktree and the brief names none:
      // a path here would be a place that exists on this host only, and the round's protocol owns the real one.
      parts.push(prompts::render_task_body(&checkout, &description)?);
      return Ok(parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n"));
    }
    let repo_path = fs::canonicalize(task_repo).with_context(|| format!("resolving repository {task_repo}"))?;
    let mut base_branch = run.base_branch.clone().or_else(|| task.and_then(|task| task.base_branch.clone()));
    let mut branch_name = run.branch_name.clone();
    let mut worktree_path = run.worktree_path.clone();
    let mut start_point = None;
    if base_branch.is_none() || branch_name.is_none() || worktree_path.is_none() {
      let (resolved_base, resolved_branch, resolved_worktree, resolved_start) =
        self.prepare_worktree(cfg, meta, run, &repo_path).await?;
      base_branch = Some(resolved_base);
      branch_name = Some(resolved_branch);
      worktree_path = Some(resolved_worktree);
      start_point = Some(resolved_start);
    }
    let base_branch = base_branch.context("worktree preparation returned no base branch")?;
    let branch_name = branch_name.context("worktree preparation returned no branch name")?;
    let worktree_path = worktree_path.context("worktree preparation returned no worktree path")?;
    let origin = format!("`{base_branch}`") + &start_point.map_or_else(String::new, |point| format!(" @ `{point}`"));
    parts.push(prompts::render_worktree_bindings(
      &checkout,
      task_type,
      &prompts::binding_intro(&checkout, run)?,
      &branch_name,
      &origin,
      &worktree_path,
      &repo_path.to_string_lossy(),
    )?);
    parts.push(prompts::render_task_body(&checkout, &description)?);
    if task.is_some_and(|task| task.keep_worktree) {
      parts.push(prompts::render_worktree_persistence(&checkout)?);
    }
    Ok(parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n"))
  }

  /// The cold-read run's whole input: the page text, one blank line, then the questions. The launch records the page's
  /// sha256 on the run's evidence file first, so the report states what this run read (`_build_cold_read_context`).
  fn build_cold_read_context(&self, meta: &SessionMetadata, run: &RunRecord) -> anyhow::Result<String> {
    let cold = cold_spec(meta, &run.id)?;
    let page_bytes = fs::read(&cold.page_path).with_context(|| format!("reading cold-read page {}", cold.page_path))?;
    let evidence =
      json!({ (COLD_READ_PAGE_PATH_FIELD): cold.page_path, "page_sha256": cold_read::page_sha256(&page_bytes) });
    let evidence_path = self.features.store.run_dir(&meta.id, &run.id).join(cold_read::EVIDENCE_FILENAME);
    fsutil::atomic_write_text(&evidence_path, &text_repr::json_dumps(&evidence, &text_repr::DEFAULT_JSON))?;
    let checkout = self.features.startup.require::<charliebot_core::RepoRoot>()?;
    let (_system_prompt, questions) = cold_read::load_texts(checkout.path())?;
    let page_text =
      String::from_utf8(page_bytes).with_context(|| format!("decoding cold-read page {}", cold.page_path))?;
    cold_read::probe_input(&page_text, &questions, &cold.trigger)
  }

  fn build_step_context(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    step_prompt: &str,
    task_type: TaskType,
  ) -> anyhow::Result<String> {
    let checkout = self.features.startup.require::<charliebot_core::RepoRoot>()?;
    let mut parts = vec![prompts::render_session_info(&checkout, &meta.name)?];
    if let (Some(repo_path), Some(base_branch), Some(branch_name), Some(worktree_path)) =
      (&run.repo_path, &run.base_branch, &run.branch_name, &run.worktree_path)
    {
      parts.push(prompts::render_worktree_bindings(
        &checkout,
        task_type,
        &prompts::binding_intro(&checkout, run)?,
        branch_name,
        &format!("`{base_branch}`"),
        worktree_path,
        repo_path,
      )?);
    }
    parts.push(prompts::render_task_body(&checkout, step_prompt)?);
    Ok(parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n"))
  }

  async fn prepare_worktree(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    run: &RunRecord,
    repo_path: &Path,
  ) -> anyhow::Result<(String, String, String, String)> {
    let (base_branch, remote_tip) =
      match run.base_branch.clone().or_else(|| meta.task.as_ref().and_then(|task| task.base_branch.clone())) {
        Some(base_branch) => (base_branch, None),
        None => {
          let (default_branch, remote_tip) = git::git_remote_default_branch_and_tip(repo_path).await?;
          (remote_ref(&default_branch), remote_tip)
        }
      };
    let branch_name = run.branch_name.clone().unwrap_or_else(|| {
      format!("charliebot/task-{}-{}", time::OffsetDateTime::now_utc().unix_timestamp(), &run.id[..8])
    });
    let worktree_root = PathBuf::from(&cfg.paths.worktree_dir);
    fs::create_dir_all(&worktree_root)
      .with_context(|| format!("creating worktree root {}", worktree_root.display()))?;
    let worktree_path = worktree_root.join(git::git_worktree_dir_name(&branch_name));
    let resolution =
      git::git_create_worktree(repo_path, &base_branch, &branch_name, &worktree_path, remote_tip.as_deref()).await?;
    let worktree_path =
      worktree_path.canonicalize().with_context(|| format!("resolving worktree {}", worktree_path.display()))?;
    self
      .features
      .store
      .record_observation(
        &meta.id,
        &run.id,
        Map::from_iter([
          (OBSERVATION_REPO_PATH.to_string(), json!(repo_path.to_string_lossy())),
          (OBSERVATION_BASE_BRANCH.to_string(), json!(base_branch)),
          (OBSERVATION_BRANCH_NAME.to_string(), json!(branch_name)),
          (OBSERVATION_WORKTREE_PATH.to_string(), json!(worktree_path.to_string_lossy())),
        ]),
      )
      .await?;
    Ok((base_branch, branch_name, worktree_path.to_string_lossy().into_owned(), resolution.start_point))
  }

  async fn worker_outcome(&self, run_dir: &Path, option: &BackendOption) -> anyhow::Result<String> {
    if !self.result_succeeded(run_dir, option).await? {
      return Ok(RunOutcomeKind::Failed.as_str().to_string());
    }
    // A run that could run no command did no work, whatever its result says; see `no_work`.
    let events_path = run_dir.join(run_records::RUN_EVENTS_NAME);
    let ended_without_work = tokio::task::spawn_blocking(move || no_work::ended_without_work(&events_path))
      .await
      .context("joining run no-work reader")??;
    let outcome = if ended_without_work { RunOutcomeKind::Failed } else { RunOutcomeKind::Success };
    Ok(outcome.as_str().to_string())
  }

  /// Whether the run's result event reports success: the raw log's result, else the events log's.
  async fn result_succeeded(&self, run_dir: &Path, option: &BackendOption) -> anyhow::Result<bool> {
    let raw_path = run_dir.join(run_records::RAW_LOG_NAME);
    if raw_path.is_file() {
      let translate = self.fresh_translate(option, Some(run_dir));
      let (_, result, _) = charliebot_agents::transport::recovery::scan_result_exit(&raw_path, translate)?;
      if result.as_ref().is_some_and(result_success) {
        return Ok(true);
      }
    }
    let events_path = run_dir.join(run_records::RUN_EVENTS_NAME);
    if events_path.is_file() {
      let events_path = events_path.clone();
      if tokio::task::spawn_blocking(move || events_log_result_success(&events_path))
        .await
        .context("joining run result reader")??
      {
        return Ok(true);
      }
    }
    Ok(false)
  }

  async fn native_session_id(&self, raw_path: &Path, option: &BackendOption) -> anyhow::Result<Option<String>> {
    if !raw_path.is_file() {
      return Ok(None);
    }
    let mut translate = self.fresh_translate(option, raw_path.parent());
    let raw_path = raw_path.to_path_buf();
    tokio::task::spawn_blocking(move || {
      let raw = fs::File::open(&raw_path).with_context(|| format!("reading raw run log {}", raw_path.display()))?;
      for line in std::io::BufReader::new(raw).split(b'\n') {
        let line = line.with_context(|| format!("reading raw run log {}", raw_path.display()))?;
        for event in charliebot_agents::transport::recovery::parse_raw_lines(&line) {
          if event.get("type").and_then(Value::as_str) == Some("system")
            && event.get("subtype").and_then(Value::as_str) == Some("init")
            && let Some(session_id) = event.get("session_id")
          {
            return Ok(Some(text_repr::value_str(session_id)));
          }
          for translated in translate(event)? {
            if translated.get("type").and_then(Value::as_str) == Some(event_types::SESSION_ATTACHED)
              && let Some(session_id) = translated.get("session_id")
            {
              return Ok(Some(text_repr::value_str(session_id)));
            }
          }
        }
      }
      Ok(None)
    })
    .await
    .context("joining native session id reader")?
  }

  fn fresh_translate(
    &self,
    option: &BackendOption,
    log_dir: Option<&Path>,
  ) -> Box<dyn FnMut(Value) -> anyhow::Result<Vec<Value>> + Send> {
    let cfg = match self.features.config.get() {
      Ok(cfg) => cfg,
      Err(error) => {
        tracing::warn!(target: "charliebot_tasks", backend = %option.id, error = %error, "task_run_translate_unresolved");
        return Box::new(|event| Ok(vec![event]));
      }
    };
    let launch = LaunchArgs { log_dir: log_dir.map(Path::to_path_buf), ..LaunchArgs::default() };
    match backend_types::build_backend(Arc::clone(&self.features.registry), option, &cfg, launch) {
      Ok(built) => match crate::midturn_delivery::translator_from_backend(built.backend.as_ref(), log_dir) {
        Ok(translate) => translate,
        Err(error) => {
          tracing::warn!(target: "charliebot_tasks", backend = %option.id, error = %error, "task_run_translate_unresolved");
          Box::new(|event| Ok(vec![event]))
        }
      },
      Err(error) => {
        tracing::warn!(target: "charliebot_tasks", backend = %option.id, error = %error, "task_run_translate_unresolved");
        Box::new(|event| Ok(vec![event]))
      }
    }
  }

  pub(crate) async fn after_worker_run(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    durable_outcome: &str,
  ) -> anyhow::Result<()> {
    let result = self.after_worker_run_inner(meta, run, durable_outcome).await;
    // Every end of a worker run reaches here, after its follow-up has registered any review in the worktree.
    self.remove_idle_worktree_target(&meta.id, run).await;
    self.dispatch.dispatch_pending(&meta.id).await?;
    result
  }

  /// Test hooks over the worker's delivery chain (feature `test-hooks`): one run's chain for its durable outcome, and
  /// the quota failure a launch records before its chain runs.
  #[cfg(feature = "test-hooks")]
  pub async fn after_worker_run_for_test(&self, session_id: &str, run_id: &str, outcome: &str) -> anyhow::Result<()> {
    let meta = self.features.store.load_task_meta(session_id).await?;
    let run = self
      .features
      .store
      .read_run_sync(session_id, run_id)?
      .ok_or_else(|| anyhow!(run_records::run_not_found_in_task_text(run_id, session_id)))?;
    self.after_worker_run(&meta, &run, outcome).await
  }

  #[cfg(feature = "test-hooks")]
  pub fn record_quota_failure_for_test(&self, session_id: &str, run_id: &str, resets_at: Option<UtcDateTime>) {
    let failure = QuotaFailure {
      resets_at,
      message: "synthetic quota error".to_string(),
      reason: Some(event_types::QUOTA_REASON_QUOTA_ERROR.to_string()),
      account_label: None,
    };
    self
      .quota_failures
      .lock()
      .expect("worker quota failure map is not poisoned")
      .insert((session_id.to_string(), run_id.to_string()), failure);
  }

  /// Test hook: the member failure of one class (`reason`, a switch event reason) that a run's end records, with no
  /// stated reset.
  #[cfg(feature = "test-hooks")]
  pub fn record_failure_class_for_test(&self, session_id: &str, run_id: &str, reason: &str) {
    let failure = QuotaFailure {
      resets_at: None,
      message: format!("synthetic {reason} error"),
      reason: Some(reason.to_string()),
      account_label: None,
    };
    self
      .quota_failures
      .lock()
      .expect("worker quota failure map is not poisoned")
      .insert((session_id.to_string(), run_id.to_string()), failure);
  }

  async fn after_worker_run_inner(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    durable_outcome: &str,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    if let Some(sequence_ref) = &run.sequence_ref {
      let Some(controller) = self.owning_controller(&sequence_ref.kind) else {
        // A Run whose owning package is gone only logs its finish.
        tracing::warn!(
          target: "charliebot_tasks",
          session_id,
          run_id = %run.id,
          owner_ref = %sequence_ref.owner_ref,
          "sequence_run_without_controller"
        );
        return Ok(());
      };
      let tree = self.sequence_tree()?;
      // The failure stays recorded: the owner that settles the run's launch takes it from here.
      let quota_failure = self.quota_failure_of(session_id, &run.id);
      controller.after_run(session_id, run, quota_failure.as_ref(), &tree).await?;
      return Ok(());
    }

    let quota_failure = self.take_quota_failure(session_id, &run.id);
    let failover_left = self.take_failover_left(session_id, &run.id);
    // Any run that ended on a member failure which records the member out, with the shared classification's reason.
    // That holds whether a pool chose the member or the request named it: one out record is shared by every pool that
    // lists it.
    if let Some(failure) = quota_failure.as_ref()
      && let Some(reason) = failure.reason.as_deref()
      && let Some(backend) = run.backend.as_deref()
    {
      let cfg = self.features.config.get()?;
      let pool = backend_pool::backend_pool(&self.features)?;
      let selector = pool.selector(&cfg);
      slot_failure::record_session_failure(
        &selector,
        meta,
        backend,
        failure.account_label.as_deref(),
        reason,
        &failure.message,
        failure.resets_at,
        UtcDateTime::now(),
      )?;
    }

    if run.kind == RunKind::Review {
      return self
        .after_review_run(meta, run, durable_outcome, crate::completion::RunEnd::Live, quota_failure, failover_left)
        .await;
    }
    let task_type = meta.task.as_ref().and_then(|task| task.task_type);
    if task_type == Some(TaskType::ColdRead)
      && matches!(RunOutcomeKind::parse(durable_outcome), Some(RunOutcomeKind::Success | RunOutcomeKind::Failed))
    {
      return self.after_cold_read_run(meta, run, durable_outcome).await;
    }
    if durable_outcome == RunOutcomeKind::Success.as_str() {
      if spawner_prompt::reviewer_run_follows(meta.task.as_ref()) {
        let completion = self.features.startup.require::<crate::completion::TaskCompletion>()?;
        if completion.pause_delivery(session_id, &run.id, crate::completion::RunEnd::Live).await?.is_some() {
          return Ok(());
        }
        if let ReviewSpawnOutcome::NoReviewer(reason) = self.maybe_spawn_review(session_id, run).await? {
          self
            .report_failure_to_parent(
              session_id,
              run,
              "blocked",
              Some(&format!("review of work run {} found no available reviewer backend; {reason}", run.id)),
            )
            .await?;
        }
        return Ok(());
      }
      self.cleanup_worktree_if_delivered(session_id, run).await?;
      return Ok(());
    }
    if matches!(RunOutcomeKind::parse(durable_outcome), Some(RunOutcomeKind::Failed | RunOutcomeKind::Interrupted)) {
      let mut summary = None;
      if let Some(failure) = quota_failure.as_ref().filter(|_| durable_outcome == RunOutcomeKind::Failed.as_str()) {
        match self.fail_over_quota(meta, run, failure, HandoffSource::WorkerRun { run }, failover_left).await? {
          Failover::Moved => return Ok(()),
          Failover::Exhausted(message) => summary = Some(message),
          Failover::NoMember => summary = Some(self.single_model_failure_summary(meta, run).await?),
        }
      }
      self.report_failure_to_parent(session_id, run, durable_outcome, summary.as_deref()).await?;
    }
    Ok(())
  }

  /// The cold-read delivery chain: report the answer, retry the next backend, or report that every model failed
  /// (`_after_cold_read_run`). An empty answer is a failed attempt. A retry takes a new work run in the same child.
  pub(crate) async fn after_cold_read_run(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    durable_outcome: &str,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    let store = &self.features.store;
    if durable_outcome == RunOutcomeKind::Success.as_str() {
      let events_log = store.run_dir(session_id, &run.id).join(run_records::RUN_EVENTS_NAME);
      if let Some(answer) = read_worker_summary_file(&events_log).await? {
        return self.complete_cold_read(meta, run, &answer).await;
      }
    }
    let error = if durable_outcome == RunOutcomeKind::Success.as_str() {
      "empty final answer".to_string()
    } else {
      self.cold_read_attempt_error(session_id, run).await?
    };
    self.record_cold_read_attempt(meta, run, &error)?;
    let work_runs = store
      .list_run_records_sync(session_id)?
      .into_iter()
      .filter(|record| record.kind == RunKind::Work)
      .collect::<Vec<_>>();
    let tried = work_runs.iter().filter_map(|record| record.backend.clone()).collect::<Vec<_>>();
    let cfg = self.features.config.get()?;
    let pool = backend_pool::backend_pool(&self.features)?;
    let parent_id = meta.task_parent_id.as_deref().unwrap_or_default();
    let selection =
      spawner_backends::select_verify_backend(&cfg, store, parent_id, CallClass::ColdRead, &tried, &pool).await?;
    if let Some((backend, model, _tried)) = selection {
      let run_id = control_events::stable_run_id(session_id, &format!("cold-read:work:{}", work_runs.len()));
      {
        let guard = store.control_lock().await;
        let record = worker_run_record(session_id, &run_id, &backend, model.as_deref());
        let task_spec = canonical_task_spec_text(meta.task.as_ref())?;
        store.register_run_locked(&guard, session_id, record, task_spec.as_deref()).await?;
      }
      self.launch(session_id, &run_id)?;
      return Ok(());
    }
    let body = self.cold_read_report(meta, run, ColdReadOutcome::AllFailed)?;
    self.report_failure_to_parent(session_id, run, RunOutcomeKind::Failed.as_str(), Some(&body)).await
  }

  /// The success report, then the automatic completion closes the child (`_complete_cold_read`).
  async fn complete_cold_read(&self, meta: &SessionMetadata, run: &RunRecord, answer: &str) -> anyhow::Result<()> {
    let backend_id = run.backend.as_deref().with_context(|| format!("cold-read run {} has no backend", run.id))?;
    let body = self.cold_read_report(meta, run, ColdReadOutcome::Answered { backend_id, answer })?;
    let completion = self.features.startup.require::<crate::completion::TaskCompletion>()?;
    match completion.evaluate_automatic_completion(&meta.id, &run.id, Some(&body), None, None, None).await {
      Ok(_) => Ok(()),
      Err(StoreError::Conflict(blockers)) => {
        tracing::warn!(
          target: "charliebot_tasks",
          session_id = %meta.id,
          run_id = %run.id,
          blockers = ?blockers,
          "cold_read_delivery_close_blocked"
        );
        Ok(())
      }
      Err(error) => Err(error.into()),
    }
  }

  /// The failed run's error for its attempt line: the error event, else its closing text, else a fallback.
  async fn cold_read_attempt_error(&self, session_id: &str, run: &RunRecord) -> anyhow::Result<String> {
    let events_log = self.features.store.run_dir(session_id, &run.id).join(run_records::RUN_EVENTS_NAME);
    if events_log.is_file() {
      if let Some(error) = read_worker_error_file(&events_log).await? {
        return Ok(error);
      }
      if let Some(text) = read_worker_summary_file(&events_log).await? {
        return Ok(text);
      }
    }
    Ok(format!("run {} failed without a reportable output", run.id))
  }

  /// Record one failed attempt on the run's evidence file, which the report reads back (`_record_cold_read_attempt`).
  fn record_cold_read_attempt(&self, meta: &SessionMetadata, run: &RunRecord, error: &str) -> anyhow::Result<()> {
    let cold = cold_spec(meta, &run.id)?;
    let evidence_path = self.features.store.run_dir(&meta.id, &run.id).join(cold_read::EVIDENCE_FILENAME);
    let mut evidence = if evidence_path.is_file() {
      serde_json::from_slice::<Value>(&fs::read(&evidence_path)?)?
    } else {
      json!({ (COLD_READ_PAGE_PATH_FIELD): cold.page_path, "page_sha256": null })
    };
    evidence["error"] = json!(error);
    fsutil::atomic_write_text(&evidence_path, &text_repr::json_dumps(&evidence, &text_repr::DEFAULT_JSON))?;
    Ok(())
  }

  /// The report body for one settled cold read: the page and its sha256, every failed attempt in run order, then the
  /// answer or the all-failed trailer (`_cold_read_report`). The sha256 is the settling run's, read at its launch.
  fn cold_read_report(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    outcome: ColdReadOutcome<'_>,
  ) -> anyhow::Result<String> {
    let cold = cold_spec(meta, &run.id)?;
    let session_id = meta.id.as_str();
    let store = &self.features.store;
    let mut attempts = Vec::new();
    let mut page_sha256 = None;
    for record in store.list_run_records_sync(session_id)? {
      if record.kind != RunKind::Work {
        continue;
      }
      let evidence_path = store.run_dir(session_id, &record.id).join(cold_read::EVIDENCE_FILENAME);
      if !evidence_path.is_file() {
        continue;
      }
      let evidence = serde_json::from_slice::<Value>(&fs::read(&evidence_path)?)?;
      if record.id == run.id {
        page_sha256 = evidence["page_sha256"].as_str().map(str::to_string);
      }
      if let (Some(error), Some(backend)) = (evidence["error"].as_str(), record.backend.as_deref()) {
        attempts.push((backend.to_string(), error.to_string()));
      }
    }
    let page_sha256 = match page_sha256 {
      Some(digest) => digest,
      // The settling run never read the page: its launch failed on the read, so the page is stated as it stands now.
      None => cold_read::page_sha256(&fs::read(&cold.page_path)?),
    };
    Ok(cold_read::format_report(&cold.page_path, &page_sha256, &attempts, outcome))
  }

  pub(crate) async fn maybe_spawn_review(
    &self,
    session_id: &str,
    work_run: &RunRecord,
  ) -> anyhow::Result<ReviewSpawnOutcome> {
    let store = &self.features.store;
    let guard = store.control_lock().await;
    if store.task_state(session_id)? != "open" {
      return Ok(ReviewSpawnOutcome::NotEligible);
    }
    let events = store.load_all_facts(session_id)?;
    if run_records::terminal_outcome(&events, &work_run.id)? != Some(RunOutcomeKind::Success) {
      return Ok(ReviewSpawnOutcome::NotEligible);
    }
    let mut work_run = work_run.clone();
    if let Some(fresh) = store.read_run_sync(session_id, &work_run.id)? {
      work_run = fresh;
    }
    let runs = store.list_run_records_sync(session_id)?;
    let existing = runs
      .iter()
      .filter(|run| run.kind == RunKind::Review && run.review_of_run_id.as_deref() == Some(work_run.id.as_str()))
      .cloned()
      .collect::<Vec<_>>();
    for review_run in &existing {
      if run_records::terminal_outcome(&events, &review_run.id)? == Some(RunOutcomeKind::Success) {
        return Ok(ReviewSpawnOutcome::Pending(review_run.id.clone()));
      }
    }
    for review_run in &existing {
      if run_records::terminal_outcome(&events, &review_run.id)?.is_none() {
        return Ok(ReviewSpawnOutcome::Pending(review_run.id.clone()));
      }
    }
    let first_review_id = crate::work_commits::first_review_run_id(session_id, &work_run.id);
    let first_review = existing.iter().find(|review_run| review_run.id == first_review_id);
    anyhow::ensure!(
      existing.is_empty() || first_review.is_some(),
      "review history for work run {} has no first attempt {}",
      work_run.id,
      first_review_id
    );
    let tried_backends = existing.iter().filter_map(|run| run.backend.clone()).collect::<Vec<_>>();
    let used_backends = runs.iter().filter_map(|run| run.backend.clone()).collect::<HashSet<_>>();
    let cfg = self.features.config.get()?;
    let selector = SlotSelector::from_features(&self.features, &cfg)?;
    let meta = store.load_meta(session_id).await?;
    let route = meta
      .as_ref()
      .and_then(|meta| meta.extra("route"))
      .filter(|value| !value.is_null())
      .map(|value| serde_json::from_value::<backend_pool::BackendRoute>(value.clone()))
      .transpose()?;
    let (backend, model, _tried) = match review::select_reviewer_backend(
      &cfg,
      &selector,
      review::ReviewScope {
        route: route.as_ref(),
        worker_backend: work_run.backend.as_deref().unwrap_or_default(),
        worker_model: work_run.model.as_deref(),
        tried_backends: &tried_backends,
        used_backends: &used_backends,
      },
    )? {
      review::ReviewerBackendDecision::Selected(selection) => selection,
      review::ReviewerBackendDecision::Unavailable { reason } => {
        tracing::warn!(target: "charliebot_tasks", session_id, work_run = %work_run.id, "reviewer_backends_exhausted");
        return Ok(ReviewSpawnOutcome::NoReviewer(reason));
      }
    };
    let attempt = existing.len() + 1;
    let run_id = control_events::stable_run_id(session_id, &format!("review:{}:{attempt}", work_run.id));
    let record = RunRecord {
      kind: RunKind::Review,
      review_of_run_id: Some(work_run.id.clone()),
      backend: Some(backend),
      model,
      repo_path: work_run.repo_path.clone(),
      base_branch: work_run.base_branch.clone(),
      branch_name: work_run.branch_name.clone(),
      worktree_path: work_run.worktree_path.clone(),
      work_commits: crate::work_commits::work_commits_for_review(&work_run, first_review).await?,
      ..worker_run_record(session_id, &run_id, "", None)
    };
    store.register_run_locked(&guard, session_id, record, Some(&format!("review of work run {}", work_run.id))).await?;
    drop(guard);
    self.launch(session_id, &run_id)?;
    Ok(ReviewSpawnOutcome::Pending(run_id))
  }

  pub(crate) async fn after_review_run(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    durable_outcome: &str,
    end: crate::completion::RunEnd,
    quota_failure: Option<QuotaFailure>,
    failover_left: Vec<String>,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    let work_run = self
      .features
      .store
      .read_run_sync(session_id, run.review_of_run_id.as_deref().unwrap_or_default())?
      .ok_or_else(|| anyhow!("review run {} names no recorded work Run", run.id))?;
    if durable_outcome == RunOutcomeKind::Failed.as_str() {
      match self.maybe_spawn_review(session_id, &work_run).await? {
        ReviewSpawnOutcome::NoReviewer(reason) => {
          self
            .report_failure_to_parent_with_decider(
              session_id,
              &work_run,
              "blocked",
              Some(&format!(
                "review of work run {} failed and no reviewer backend is selectable; {reason}",
                work_run.id
              )),
              Some(run),
            )
            .await?;
        }
        ReviewSpawnOutcome::Pending(retried_id) => {
          let events = self.features.store.load_all_facts(session_id)?;
          if run_records::terminal_outcome(&events, &retried_id)? == Some(RunOutcomeKind::Success) {
            let mut summary = None;
            if let Some(failure) = quota_failure.as_ref() {
              match self.fail_over_quota(meta, run, failure, HandoffSource::WorkerRun { run }, failover_left).await? {
                Failover::Moved => return Ok(()),
                Failover::Exhausted(message) => summary = Some(message),
                Failover::NoMember => summary = Some(self.single_model_failure_summary(meta, run).await?),
              }
            }
            self.report_failure_to_parent(session_id, run, durable_outcome, summary.as_deref()).await?;
          }
        }
        ReviewSpawnOutcome::NotEligible => {}
      }
      return Ok(());
    }
    if durable_outcome == RunOutcomeKind::Interrupted.as_str() {
      self.report_failure_to_parent(session_id, run, durable_outcome, None).await?;
      return Ok(());
    }
    if durable_outcome != RunOutcomeKind::Success.as_str() {
      return Ok(());
    }
    let task_state = self.features.store.task_state(session_id)?;
    if task_state != "open" {
      tracing::debug!(
        target: "charliebot_tasks",
        session_id,
        run_id = %run.id,
        work_run = %work_run.id,
        task_state,
        "review_followup_skipped_closed_task"
      );
      self.cleanup_worktree_if_delivered(session_id, &work_run).await?;
      return Ok(());
    }
    let completion = self.features.startup.require::<crate::completion::TaskCompletion>()?;
    if completion.pause_delivery(session_id, &run.id, end).await?.is_some() {
      return Ok(());
    }
    let mut result_refs = vec![format!("run:{}", work_run.id)];
    if let Some(spec_hash) = &work_run.task_spec_hash {
      result_refs.push(format!("spec:{spec_hash}"));
    }
    result_refs.push(format!("review:{}", run.id));
    let evidence = if work_run.repo_path.as_deref().is_some_and(|repo_path| !repo_path.is_empty()) {
      let (landing, reason) =
        crate::work_landing::landing_for_work(&work_run, &self.features.store.session_dir(session_id)).await?;
      let Some((branch, commit, repo_path)) = landing else {
        // A review that stopped before its push states its verdict in its closing words; the report quotes them.
        let events_log = self.features.store.run_dir(session_id, &run.id).join(run_records::RUN_EVENTS_NAME);
        let verdict = read_worker_summary_file(&events_log)
          .await?
          .unwrap_or_else(|| "The review run left no closing words, so its verdict is unknown.".to_string());
        self
          .report_failure_to_parent_with_decider(
            session_id,
            &work_run,
            "blocked",
            Some(&format!(
              "review run {} ended without landing work run {} on {}: {reason}\n\nReview verdict:\n{verdict}",
              run.id,
              work_run.id,
              work_run.base_branch.as_deref().unwrap_or("the requested base")
            )),
            Some(run),
          )
          .await?;
        self.cleanup_worktree_if_delivered(session_id, &work_run).await?;
        return Ok(());
      };
      result_refs.push(format!("landed:{branch}@{commit}"));
      // The delivery summary carries the landing record's evidence: the draft PR and the CI page
      // that gated the push, or the no-CI note of a repository whose base declares no pull_request
      // workflow.
      let landing_record = crate::land::read_landing_record(&self.features.store.session_dir(session_id))?;
      let mut summary = format!(
        "work run {} delivered after review {} landed {} on {branch}",
        work_run.id,
        run.id,
        commit.chars().take(12).collect::<String>()
      );
      if let Some(record) = &landing_record {
        match record.state.as_str() {
          crate::land::STATE_LANDED => {
            if let Some(pr_url) = &record.pr_url {
              result_refs.push(format!("pr:{pr_url}"));
              result_refs.push(format!("ci:{pr_url}/checks"));
            }
          }
          crate::land::STATE_LANDED_NO_CI => {
            summary.push_str(" (no CI: the repository declares no pull_request workflow)");
          }
          _ => {}
        }
      }
      crate::completion::CompletionEvidence {
        summary,
        result_refs,
        run_ids: vec![work_run.id.clone()],
        review_run_ids: vec![run.id.clone()],
        landing: Some(crate::completion::LandingEvidence { branch, commit, repo_path: Some(repo_path) }),
      }
    } else {
      crate::completion::CompletionEvidence {
        summary: format!(
          "work run {} delivered after review {} checked the reported paths against the acceptance tests",
          work_run.id, run.id
        ),
        result_refs,
        run_ids: vec![work_run.id.clone()],
        review_run_ids: vec![run.id.clone()],
        landing: None,
      }
    };
    // The close cites the review that landed the work: it is the newest successful run of the delivery, so its
    // conclusion leads. The reviewed work run stays in the evidence as a delivered run.
    let completion_result =
      completion.evaluate_automatic_completion(session_id, &run.id, None, None, None, Some(&evidence)).await;
    let cleanup_result = self.cleanup_worktree_if_delivered(session_id, &work_run).await;
    match completion_result {
      Ok(_) => cleanup_result?,
      Err(StoreError::Conflict(blockers)) => {
        tracing::warn!(
          target: "charliebot_tasks",
          session_id,
          run_id = %run.id,
          blockers = ?blockers,
          "task_delivery_close_blocked"
        );
        cleanup_result?;
      }
      Err(error) => {
        cleanup_result?;
        return Err(error.into());
      }
    }
    Ok(())
  }

  /// The quota failure recorded for one run, left recorded for the owner that takes it.
  fn quota_failure_of(&self, session_id: &str, run_id: &str) -> Option<QuotaFailure> {
    self
      .quota_failures
      .lock()
      .expect("worker quota failure map is not poisoned")
      .get(&(session_id.to_string(), run_id.to_string()))
      .cloned()
  }

  /// Remove and return the members the failover chain left before one run, empty for a run that began no chain.
  fn take_failover_left(&self, session_id: &str, run_id: &str) -> Vec<String> {
    self
      .failover_left
      .lock()
      .expect("failover chain map is not poisoned")
      .remove(&(session_id.to_string(), run_id.to_string()))
      .unwrap_or_default()
  }

  /// Remove and return the quota failure recorded for one run, distinguishing no failure from an unknown reset.
  pub fn take_quota_failure(&self, session_id: &str, run_id: &str) -> Option<QuotaFailure> {
    self
      .quota_failures
      .lock()
      .expect("worker quota failure map is not poisoned")
      .remove(&(session_id.to_string(), run_id.to_string()))
  }

  /// The request id of the retry one run's quota failover registers. The store derives the retry's id from it.
  pub(crate) fn failover_request_id(session_id: &str, run_id: &str) -> String {
    control_events::stable_run_id(session_id, &format!("quota-failover:{run_id}"))
  }

  /// The stored id of the retry one run's quota failover registers. The recovery replay compares it with the retry
  /// records to tell that retry from an operator's.
  pub(crate) fn failover_retry_id(session_id: &str, run_id: &str) -> String {
    control_events::stable_run_id(session_id, &Self::failover_request_id(session_id, run_id))
  }

  /// Resolve the pool a continued review run fails over within: `backends.calls.review` when it names a pool, else
  /// the session's route pool, the session's own pool backend, or the worker pool for a routed concrete session.
  fn review_failover_pool_id(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    failed_backend: &str,
  ) -> anyhow::Result<Option<String>> {
    match cfg.backends.calls.get(CallClass::Review) {
      Some(CallTarget::Backend(target)) => Ok(cfg.backends.pool(target).map(|pool| pool.id.clone())),
      None | Some(CallTarget::Session) => {
        let route = meta
          .extra("route")
          .filter(|value| !value.is_null())
          .map(|value| serde_json::from_value::<backend_pool::BackendRoute>(value.clone()))
          .transpose()?;
        if let Some(route_pool) = route.as_ref().and_then(|route| {
          route.backends.iter().find(|backend| {
            cfg
              .backends
              .pool(backend)
              .is_some_and(|pool| pool.members.iter().any(|member| member.backend.as_str() == failed_backend))
          })
        }) {
          return Ok(Some(route_pool.clone()));
        }
        if let Some(pool) = cfg.backends.pool(&meta.backend) {
          return Ok(Some(pool.id.clone()));
        }
        if route.as_ref().is_some_and(|route| !route.backends.is_empty()) {
          return Ok(spawner_backends::class_pool_id(cfg, CallClass::Worker).map(str::to_string));
        }
        Ok(None)
      }
    }
  }

  /// Continue a failed run on the next member of its pool, as one retry run. A session whose backend is a pool id
  /// switches in that pool; a session bound to one model has no pool here, so the result is `NoMember`. The caller has
  /// already recorded a member that records out. `left` are the members the failover chain left before this run; this
  /// run's member joins them.
  async fn fail_over_quota(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    failure: &QuotaFailure,
    source: HandoffSource<'_>,
    mut left: Vec<String>,
  ) -> anyhow::Result<Failover> {
    let cfg = self.features.config.get()?;
    let from = run
      .backend
      .as_deref()
      .filter(|backend| !backend.is_empty())
      .ok_or_else(|| anyhow!("run {} records no backend; refusing to substitute one", run.id))?;
    let pool_id = if run.kind == RunKind::Review {
      self.review_failover_pool_id(&cfg, meta, from)?
    } else {
      cfg.backends.pool(&meta.backend).map(|pool| pool.id.clone())
    };
    let Some(pool_id) = pool_id else { return Ok(Failover::NoMember) };
    left.push(from.to_string());
    let switch = auto_switch::switch_member(&self.features, &pool_id, meta, source, from, failure, &left).await?;
    let member = match switch {
      MemberSwitch::Moved { member } => member,
      MemberSwitch::Exhausted(message) => return Ok(Failover::Exhausted(message)),
    };
    let retry = crate::task_sessions::create_retry(
      &self.features.store,
      &cfg,
      &meta.id,
      &Self::failover_request_id(&meta.id, &run.id),
      &run.id,
      Some(&member),
      Some(run.input_event_ids.clone()),
    )
    .await?;
    self
      .failover_left
      .lock()
      .expect("failover chain map is not poisoned")
      .insert((meta.id.clone(), retry.id.clone()), left);
    tracing::warn!(
      target: "charliebot_tasks",
      session_id = %meta.id,
      run_id = %run.id,
      retry_run_id = %retry.id,
      from_backend = from,
      to_backend = %member,
      pool = %pool_id,
      "worker_quota_failover"
    );
    self.launch(&meta.id, &retry.id)?;
    Ok(Failover::Moved)
  }

  pub(crate) async fn report_failure_to_parent(
    &self,
    session_id: &str,
    run: &RunRecord,
    outcome: &str,
    summary: Option<&str>,
  ) -> anyhow::Result<()> {
    self.report_failure_to_parent_with_decider(session_id, run, outcome, summary, None).await
  }

  async fn report_failure_to_parent_with_decider(
    &self,
    session_id: &str,
    run: &RunRecord,
    outcome: &str,
    summary: Option<&str>,
    deciding_run: Option<&RunRecord>,
  ) -> anyhow::Result<()> {
    let Some(meta) = self.features.store.load_meta(session_id).await? else { return Ok(()) };
    let Some(parent_id) = meta.task_parent_id.as_deref() else { return Ok(()) };
    let source = self.features.store.load_all_facts(session_id)?.into_iter().rev().find(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::RUN_FINISHED)
        && event.get(event_types::RUN_ID).and_then(CompactValue::as_str) == Some(run.id.as_str())
    });
    let Some(source) = source else { return Ok(()) };
    let summary = match summary {
      Some(summary) => summary.to_string(),
      None => self.worker_failure_summary(session_id, run).await?,
    };
    let parent_epoch = self.features.store.prime_aggregator(parent_id).await?;
    let (report, report_created) = {
      let guard = self.features.store.control_lock().await;
      if self.features.store.task_state(session_id)? != "open" {
        return Ok(());
      }
      self
        .dispatch
        .deliver_child_report_locked(
          &guard,
          session_id,
          source,
          outcome,
          &summary,
          Some(&[format!("run:{}", run.id)]),
          Some(parent_id),
        )
        .await?
    };
    if report_created {
      self.features.store.announce_appended_event(parent_id, &report, parent_epoch).await?;
      if self.features.store.task_state(parent_id)? != "open" {
        tracing::info!(
          target: "charliebot_tasks",
          parent = parent_id,
          child = session_id,
          report = ?report.get("id"),
          "child_report_into_archived_parent_kept_as_history"
        );
      } else {
        self.dispatch.wake_parent(parent_id, &report).await?;
      }
    }
    let archive_run = deciding_run.unwrap_or(run);
    let completion = self.features.startup.require::<crate::completion::TaskCompletion>()?;
    completion.archive_unsuccessful_worker(session_id, &archive_run.id, outcome).await?;
    Ok(())
  }

  /// The failure summary of a run whose backend is one model: that model's exhausted line with its recovery time, a blank
  /// line, then the run's own error text.
  async fn single_model_failure_summary(&self, meta: &SessionMetadata, run: &RunRecord) -> anyhow::Result<String> {
    let backend = run
      .backend
      .as_deref()
      .filter(|backend| !backend.is_empty())
      .ok_or_else(|| anyhow!("run {} records no backend; refusing to substitute one", run.id))?;
    let cfg = self.features.config.get()?;
    let selector = SlotSelector::from_features(&self.features, &cfg)?;
    let exhausted = selector.exhausted_message(backend, &SelectionContext::new(UtcDateTime::now()))?;
    let own = self.worker_failure_summary(&meta.id, run).await?;
    Ok(format!("{exhausted}\n\n{own}"))
  }

  async fn worker_failure_summary(&self, session_id: &str, run: &RunRecord) -> anyhow::Result<String> {
    let events_path = self.features.store.run_dir(session_id, &run.id).join(run_records::RUN_EVENTS_NAME);
    if events_path.is_file() {
      if let Some(summary) = read_worker_summary_file(&events_path).await? {
        return Ok(summary);
      }
      if let Some(error) = read_worker_error_file(&events_path).await? {
        return Ok(error);
      }
    }
    Ok(format!("run {} failed without a reportable output", run.id))
  }

  /// Whether a run of this session other than `run` works in `worktree_path` and has no terminal outcome yet.
  pub(crate) fn worktree_has_live_run(
    &self,
    session_id: &str,
    run: &RunRecord,
    worktree_path: &str,
  ) -> anyhow::Result<bool> {
    for other in self.features.store.list_run_records_sync(session_id)? {
      if other.id != run.id
        && other.worktree_path.as_deref() == Some(worktree_path)
        && !self.features.store.run_has_terminal_outcome(session_id, &other.id)?
      {
        return Ok(true);
      }
    }
    Ok(false)
  }

  async fn cleanup_worktree_if_delivered(&self, session_id: &str, run: &RunRecord) -> anyhow::Result<()> {
    let Some(meta) = self.features.store.load_meta(session_id).await? else { return Ok(()) };
    if meta.task.as_ref().is_some_and(|task| task.keep_worktree) {
      // The worktree stays for the process that needs it. Its branch is released once no other run of the task still
      // works in it: a run that a restart re-attached is live until it ends, and its checkout keeps the branch.
      if let Some(worktree_path) = run.worktree_path.as_deref()
        && !self.worktree_has_live_run(session_id, run, worktree_path)?
      {
        kept_worktree_detach::detach_kept_worktree(Path::new(worktree_path), &run.id).await;
      }
      return Ok(());
    }
    if self.features.store.task_state(session_id)? != "completed" {
      return Ok(());
    }
    let fields =
      Map::from_iter([(event_types::RUN_ID.to_string(), json!(run.id)), ("session".to_string(), json!(session_id))]);
    git::git_worktree_remove_reporting(
      run.repo_path.as_deref(),
      run.worktree_path.as_deref(),
      run.branch_name.as_deref(),
      &run.id,
      Path::new(&self.features.config.get()?.paths.worktree_dir),
      &fields,
      "Task worktree",
      "task_worktree_cleanup_failed",
      "task_worktree_remove_failed",
    )
    .await;
    Ok(())
  }

  pub(crate) async fn resume_worker_run(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
    is_alive: Arc<dyn Fn() -> bool + Send + Sync>,
    ended_at: Option<UtcDateTime>,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    let run_id = run.id.as_str();
    let run_dir = self.features.store.run_dir(session_id, run_id);
    let held_native_id = match run.native_session_id.as_deref() {
      Some(native_id) => Some(native_id.to_string()),
      None => self.native_session_id(&run_dir.join(run_records::RAW_LOG_NAME), option).await?,
    };
    if run.native_session_id.is_none()
      && let Some(native_id) = held_native_id.as_deref()
    {
      self
        .features
        .store
        .record_observation(
          session_id,
          run_id,
          Map::from_iter([(OBSERVATION_NATIVE_SESSION_ID.to_string(), json!(native_id))]),
        )
        .await?;
    }
    let mut thread = worker_binding(run_id, session_id, run);
    let lifecycle = self.features.registry.lifecycle_for(&option.backend_type)?;
    lifecycle.assign_thread_native_id(&mut thread, held_native_id.as_deref());
    let mut worker = Worker::new(
      Arc::clone(&self.features),
      WorkerSpec {
        thread,
        working_dir: run.worktree_path.as_deref().map_or_else(|| run_dir.clone(), PathBuf::from),
        events_log: run_dir.join(run_records::RUN_EVENTS_NAME),
        task_description: String::new(),
        cfg: self.features.config.get()?,
        backend_option: Some(option.clone()),
        extra_env: Env::new(),
        on_spawned: None,
        instructions_content: None,
        session_meta: Some(meta.clone()),
        held_native_id,
        run_kind: run.kind,
      },
    )?;
    let store = Arc::clone(&self.features.store);
    let session_id_owned = session_id.to_string();
    worker.set_on_session_event(Arc::new(move |event| {
      let store = Arc::clone(&store);
      let session_id = session_id_owned.clone();
      Box::pin(async move {
        store.deliver_to_successor(&session_id, event).await?;
        Ok(())
      })
    }));
    let process_result = worker.resume(Arc::clone(&is_alive)).await;
    if self.features.store.run_has_terminal_outcome(session_id, run_id)? {
      return Ok(());
    }
    if process_result.is_err()
      && let Some(pid) = run.pid
      && is_alive()
    {
      // A re-attached process can outlive the error that ended its run; the end handling must not leave it running.
      let identity = charliebot_agents::transport::identity::ProcessIdentity { pid, pid_start: run.pid_start.clone() };
      if let Err(error) =
        charliebot_agents::transport::kill::kill_group_escalating_for_identity(&identity, || is_alive()).await
      {
        tracing::error!(
          target: "charliebot_tasks",
          session_id,
          run_id,
          error = %error,
          "worker_resume_termination_failed"
        );
      }
    }
    self.end_worker_run(meta, run, option, process_result, ended_at).await
  }

  /// The session callbacks of a manager turn, with the task-tree activity read the queue consults.
  pub(crate) fn turn_callbacks(&self) -> SessionCallbacks {
    let features = Arc::clone(&self.features);
    let tree_activity: TaskTreeActivityFn = Arc::new(move |id| {
      let activity = features.store.task_tree_activity(id)?;
      Ok((activity.has_running_tasks, activity.work_state))
    });
    self.queue.session_callbacks(Arc::clone(&self.features), tree_activity)
  }

  /// The finish recorder both manager-turn paths hand the master queue: it records the run's evidence, lands the
  /// terminal fact with the observed exit, and dispatches the node's pending inputs. It records the observation
  /// before persisting `master_done` and
  /// `run_finished` under the control lock. `ended_at` is the drain rule's end time for a turn that ended unseen; None
  /// keeps the observed write time.
  pub fn manager_finish_recorder(
    &self,
    meta: &SessionMetadata,
    run_id: &str,
    option: &BackendOption,
    raw_log: PathBuf,
    ended_at: Option<UtcDateTime>,
    persist_done: PersistAndBroadcastFn,
  ) -> TaskFinishCallback {
    let features = Arc::clone(&self.features);
    let dispatch = Arc::clone(&self.dispatch);
    let adapter = self.clone();
    let session_id = meta.id.clone();
    let run_id = run_id.to_string();
    let option = option.clone();
    let meta = meta.clone();
    Arc::new(move |native_session_id, exit_code, extras, done_event, run_error_text| {
      let features = Arc::clone(&features);
      let dispatch = Arc::clone(&dispatch);
      let adapter = adapter.clone();
      let persist_done = Arc::clone(&persist_done);
      let session_id = session_id.clone();
      let run_id = run_id.clone();
      let option = option.clone();
      let meta = meta.clone();
      let raw_log = raw_log.clone();
      Box::pin(async move {
        let finished: anyhow::Result<bool> = async {
          // The finish recorder claims only the inputs the live Run delivered, as its persisted events name them, so a
          // queued message the live Run never took stays pending for the next turn.
          let delivered =
            crate::midturn_delivery::delivered_input_ids(&features.store.load_all_facts(&session_id)?, &run_id);
          crate::midturn_delivery::claim_finish_inputs(dispatch.as_ref(), &meta, &run_id, delivered, exit_code == 0)
            .await?;
          features
            .store
            .record_observation(
              &session_id,
              &run_id,
              Map::from_iter([
                (OBSERVATION_NATIVE_SESSION_ID.to_string(), json!(native_session_id)),
                (
                  OBSERVATION_MODEL.to_string(),
                  json!(
                    extras
                      .get("model")
                      .and_then(Value::as_str)
                      .filter(|model| !model.is_empty())
                      .unwrap_or(&option.model)
                  ),
                ),
                (OBSERVATION_RAW_LOG_REF.to_string(), json!(raw_log.to_string_lossy())),
                (OBSERVATION_RESULT_REF.to_string(), json!(raw_log.to_string_lossy())),
              ]),
            )
            .await?;

          let guard = features.store.control_lock().await;
          let facts = features.store.load_all_facts(&session_id)?;
          if features.store.run_has_terminal_outcome(&session_id, &run_id)? {
            let master_done_recorded = facts.iter().any(|event| {
              event.get("type").and_then(CompactValue::as_str) == Some(event_types::MASTER_DONE)
                && event.get(event_types::RUN_ID).and_then(CompactValue::as_str) == Some(run_id.as_str())
            });
            if !master_done_recorded {
              persist_done(session_id.clone(), done_event).await?;
            }
            tracing::info!(
              target: "charliebot_tasks",
              session_id,
              run_id,
              "manager_finish_already_recorded"
            );
            drop(guard);
            return Ok(true);
          }
          let stop_requested = run_records::stop_requested_in_events(&facts, &run_id, None);
          let kind = if stop_requested {
            RunOutcomeKind::Interrupted
          } else if exit_code == 0 {
            RunOutcomeKind::Success
          } else {
            RunOutcomeKind::Failed
          };
          let mut outcome = RunOutcome::new(kind);
          outcome.exit_code = Some(exit_code);
          outcome.ended_at = ended_at;
          outcome.error = run_error_text;
          persist_done(session_id.clone(), done_event).await?;
          features.store.record_finish_locked(&guard, &session_id, &run_id, outcome.clone()).await?;
          drop(guard);

          dispatch.finish_run(&session_id, &run_id, outcome).await?;
          // The failed run's terminal fact is durable, so the retry this switch registers points at a finished run.
          adapter.auto_quota_failover(&meta, &run_id, &extras).await?;
          Ok(true)
        }
        .await;
        charliebot_registry::midturn_delivery::release_run(&run_id);
        if let Err(error) = finished {
          tracing::error!(
            target: "charliebot_tasks",
            session_id,
            run_id,
            error = %error,
            "run_finish_record_failed"
          );
          return Err(error);
        }
        // Inputs admitted during this turn waited for the serialized consumer; the turn's finish is what dispatches
        // their next run.
        dispatch.dispatch_pending(&session_id).await?;
        Ok(true)
      })
    })
  }

  /// Continue a pool session's manager turn on its next member when this run ended on a member's spent quota.
  ///
  /// Every quota end records its failed slot. A pool-id session uses the one member-switch path
  /// (`auto_switch::switch_member`), and the retry run on the next member reuses the failed turn's input and launches.
  /// When no member is selectable the turn ends with one error that lists every member, and the parent of a launched
  /// run hears that error (`refused_turn`). A concrete session records its failed slot and ends its turn with the quota
  /// error, as every other run does. Each end that leaves the turn failed reports the turn's scheduled-trigger inputs to
  /// their owner (`report_lost_trigger`).
  async fn auto_quota_failover(
    &self,
    meta: &SessionMetadata,
    run_id: &str,
    extras: &Map<String, Value>,
  ) -> anyhow::Result<()> {
    let Some(failure) = auto_quota_failure(extras) else { return Ok(()) };
    let run = self
      .features
      .store
      .read_run_sync(&meta.id, run_id)?
      .ok_or_else(|| StoreError::not_found(run_records::run_not_found_in_task_text(run_id, &meta.id)))?;
    if let (Some(backend), Some(reason)) =
      (run.backend.as_deref().filter(|backend| !backend.is_empty()), failure.reason.as_deref())
    {
      let cfg = self.features.config.get()?;
      let pool = backend_pool::backend_pool(&self.features)?;
      let selector = pool.selector(&cfg);
      slot_failure::record_session_failure(
        &selector,
        meta,
        backend,
        failure.account_label.as_deref(),
        reason,
        &failure.message,
        failure.resets_at,
        UtcDateTime::now(),
      )?;
    }
    if self.features.config.get()?.backends.pool(&meta.backend).is_none() {
      if failure.reason.as_deref() == Some(event_types::QUOTA_REASON_QUOTA_ERROR) && run.started_at.is_some() {
        let backend = run
          .backend
          .as_deref()
          .filter(|backend| !backend.is_empty())
          .with_context(|| format!("run {run_id} records no backend; refusing to notify its parent"))?;
        refused_turn::notify_launched_quota_end(&self.features, &meta.id, run_id, backend).await?;
      }
      return self.report_lost_trigger(&meta.id, run_id, &failure.message).await;
    }
    match self.fail_over_quota(meta, &run, &failure, HandoffSource::ManagerRun { run: &run }, Vec::new()).await? {
      Failover::Moved => Ok(()),
      Failover::Exhausted(message) => {
        self
          .features
          .store
          .persist_and_broadcast(
            &meta.id,
            json!({
              "type": event_types::ASSISTANT_ERROR,
              "content": message.clone(),
              event_types::QUOTA_EXHAUSTED: true,
            }),
          )
          .await?;
        tracing::warn!(target: "charliebot_tasks", session_id = %meta.id, run_id, "auto_set_exhausted_mid_turn");
        refused_turn::notify_launched_member_failure(&self.features, &meta.id, run_id, &message).await?;
        self.report_lost_trigger(&meta.id, run_id, &message).await
      }
      Failover::NoMember => Ok(()),
    }
  }

  /// Whether this process already drives `run_id`: its launch is in flight, or a resume follow holds it.
  pub(crate) fn drives_run(&self, session_id: &str, run_id: &str) -> bool {
    let key = (session_id.to_string(), run_id.to_string());
    self.launches.lock().expect("task execution launch state is not poisoned").inflight.contains(&key)
      || self.recovery.resume_follows.lock().expect("resume follow set is not poisoned").contains(&key)
  }

  pub(crate) fn child_env(&self, session_id: &str, run_id: &str, agent: &str) -> StoreResult<Env> {
    let key = self
      .features
      .credentials
      .get()
      .map_err(|error| StoreError::new(error.to_string()))?
      .access_key()
      .filter(|key| !key.is_empty())
      .ok_or_else(|| StoreError::new(
        "run-token signing requires credentials.yaml charliebot.access_key; agent child environments cannot be built without it",
      ))?;
    let token = sign_run_token(
      &RunTokenClaims {
        session_id: session_id.to_string(),
        run_id: run_id.to_string(),
        agent: if agent.is_empty() { "worker".to_string() } else { agent.to_string() },
      },
      &key,
    )
    .map_err(|error| StoreError::new(error.to_string()))?;
    Ok(Env::from([
      (launch_loop::SESSION_ID_ENV.to_string(), session_id.to_string()),
      (
        SESSION_CGROUP_ENV.to_string(),
        session_cgroup_dir(&system_cgroup_base_dir(), session_id).to_string_lossy().into_owned(),
      ),
      (RUN_TOKEN_ENV.to_string(), token),
      (
        CHARLIEBOT_HOME_ENV.to_string(),
        self
          .features
          .config
          .get()
          .map_err(|error| StoreError::new(error.to_string()))?
          .charliebot_home
          .to_string_lossy()
          .into_owned(),
      ),
    ]))
  }

  /// Drop the launch claim of a run that will not launch from this call, so a later dispatch can schedule it.
  fn release_launch(&self, key: &(String, String)) {
    let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
    state.inflight.remove(key);
    state.settlements.remove(key);
  }

  /// Assemble a turn-start switch's handoff outside the control lock, write its finished note, then record the switch's
  /// `quota_failover` event with the summary the assembly reached. The event follows the note on disk, so a recorded
  /// `ok` summary always has its note. Return the note and the recorded event.
  async fn record_turn_start_switch(
    &self,
    meta: &SessionMetadata,
    run_id: &str,
    intent: &Value,
  ) -> StoreResult<(String, ChatEvent)> {
    let store = &self.features.store;
    let previous = previous_launched_manager_run(&self.features, &meta.id, run_id)?;
    let assembled = handoff::turn_start(&self.features, meta, intent, previous.as_ref())
      .map_err(|error| StoreError::new(format!("{error:#}")))?;
    handoff::write_finished_note(&store.run_dir(&meta.id, run_id), &assembled.note)
      .map_err(|error| StoreError::new(format!("{error:#}")))?;
    let mut event = intent.clone();
    event[event_types::QUOTA_FAILOVER_SUMMARY] = json!(assembled.summary);
    let guard = store.control_lock().await;
    let event = store.append_control_fact(&guard, &meta.id, event).await?;
    Ok((assembled.note, event))
  }

  /// The note a manager run launches with when its turn starts on a member its pool switched to, or `None` when the run
  /// carries no such switch. A crash between the switch's intent and its finished note leaves the intent in the run's
  /// handoff note file; the launch finishes the note and records the event before it starts. A retry takes the
  /// mid-turn failover's note and reads no intent.
  async fn turn_start_note(&self, meta: &SessionMetadata, run: &RunRecord) -> StoreResult<Option<String>> {
    if run.retry_of_run_id.is_some() {
      return Ok(None);
    }
    let run_dir = self.features.store.run_dir(&meta.id, &run.id);
    // Only a manager turn-start switch writes this file; check its presence before opening it on an ordinary turn.
    match run_dir.join(prompts::HANDOFF_NOTE_FILENAME).try_exists() {
      Ok(false) => return Ok(None),
      Ok(true) => {}
      Err(error) => {
        tracing::warn!(
          target: "charliebot_tasks",
          session_id = %meta.id,
          run_id = %run.id,
          error = %error,
          "turn_start_note_unreadable"
        );
        return Ok(Some(session_anchors::manager_context_reset_note(
          &meta.id,
          "this turn starts a fresh conversation, so read the session chat history",
        )));
      }
    }
    match handoff::read_note(&run_dir) {
      Ok(None) => Ok(None),
      Ok(Some(handoff::HandoffNote::Finished(note))) => Ok(Some(note)),
      Ok(Some(handoff::HandoffNote::Pending(intent))) => {
        let epoch = self.features.store.prime_aggregator(&meta.id).await?;
        let (note, event) = self.record_turn_start_switch(meta, &run.id, &intent).await?;
        self.features.store.announce_appended_event(&meta.id, &event, epoch).await?;
        Ok(Some(note))
      }
      Err(error) => {
        tracing::warn!(
          target: "charliebot_tasks",
          session_id = %meta.id,
          run_id = %run.id,
          error = %format!("{error:#}"),
          "turn_start_note_unreadable"
        );
        Ok(Some(session_anchors::manager_context_reset_note(
          &meta.id,
          "this turn starts a fresh conversation, so read the session chat history",
        )))
      }
    }
  }

  /// The blocks that differ between the snapshot of the session's previous launched manager turn and `snapshot`. The
  /// change names no block when that earlier snapshot is missing, unreadable, or not the one the held conversation
  /// recorded; the turn still launches and its note then names no block.
  fn instructions_change(&self, meta: &SessionMetadata, run_id: &str, snapshot: &PromptSnapshot) -> SnapshotChange {
    let previous = || -> anyhow::Result<Option<PromptSnapshot>> {
      let Some(run) = previous_launched_manager_run(&self.features, &meta.id, run_id)? else { return Ok(None) };
      let Some(path) = run.prompt_snapshot_ref else { return Ok(None) };
      let text = fs::read_to_string(&path).with_context(|| format!("reading prompt snapshot {path}"))?;
      let data: Value = serde_json::from_str(&text).with_context(|| format!("parsing prompt snapshot {path}"))?;
      Ok(Some(PromptSnapshot::from_json_dict(&data)?))
    };
    match previous() {
      Ok(Some(previous)) if meta.native_prompt_hash.as_deref() == Some(previous.prompt_hash().as_str()) => {
        prompts::snapshot_change(&previous, snapshot)
      }
      Ok(_) => SnapshotChange::default(),
      Err(error) => {
        tracing::warn!(
          target: "charliebot_tasks",
          session_id = %meta.id,
          run_id,
          error = %format!("{error:#}"),
          "previous_prompt_snapshot_unreadable"
        );
        SnapshotChange::default()
      }
    }
  }

  fn persist_launch_text(&self, session_id: &str, run_id: &str, prompt: &str) -> StoreResult<()> {
    let path = self.features.store.run_dir(session_id, run_id).join(prompts::LAUNCH_TEXT_FILENAME);
    fsutil::atomic_write_text(&path, prompt).map_err(|error| charliebot_store::path_error(&path, error))
  }

  async fn record_launch_withheld(&self, meta: &SessionMetadata, run: &RunRecord, reason: &str) -> StoreResult<()> {
    let session_id = &meta.id;
    let run_id = &run.id;
    let event_id = control_events::stable_withheld_event_id(run_id, reason);
    let epoch = self.features.store.prime_aggregator(session_id).await?;
    let parent_epoch = match meta.task_parent_id.as_deref() {
      Some(parent) => Some(self.features.store.prime_aggregator(parent).await?),
      None => None,
    };
    let (event, report, report_created) = {
      let guard = self.features.store.control_lock().await;
      let existing = self
        .features
        .store
        .load_all_facts(session_id)?
        .into_iter()
        .find(|fact| fact.get("id").and_then(CompactValue::as_str) == Some(event_id.as_str()));
      let event = match existing {
        Some(event) => event,
        None => {
          let event = control_events::build_control_event(
            event_types::RUN_LAUNCH_WITHHELD,
            ACTOR_SYSTEM,
            session_id,
            Some(&event_id),
            None,
            [(event_types::RUN_ID.to_string(), json!(run_id)), ("reason".to_string(), json!(reason))],
          );
          self.features.store.append_control_fact(&guard, session_id, event).await?
        }
      };
      let result = if let Some(parent) = meta.task_parent_id.as_deref() {
        self
          .dispatch
          .deliver_child_report_locked(
            &guard,
            session_id,
            event.clone(),
            "blocked",
            &format!("launch withheld: {reason}"),
            Some(&[format!("run:{run_id}")]),
            Some(parent),
          )
          .await?
      } else {
        (ChatEvent::Null, false)
      };
      (event, result.0, result.1)
    };
    self.features.store.announce_appended_event(session_id, &event, epoch).await?;
    if report_created && let (Some(parent), Some(parent_epoch)) = (meta.task_parent_id.as_deref(), parent_epoch) {
      self.features.store.announce_appended_event(parent, &report, parent_epoch).await?;
      self.dispatch.wake_parent(parent, &report).await?;
    }
    if meta.profile == TaskProfile::Manager {
      self.record_turn_launch_notice(session_id, run_id, reason).await?;
    }
    Ok(())
  }

  pub(crate) async fn land_launch_failure(
    &self,
    meta: &SessionMetadata,
    initial_run: &RunRecord,
    error: &anyhow::Error,
    error_kind: &str,
  ) {
    let session_id = meta.id.as_str();
    let run_id = initial_run.id.as_str();
    tracing::error!(target: "charliebot_tasks", session_id, run_id, kind = initial_run.kind.as_str(), error = %error, "task_run_launch_failed");
    let run =
      self.features.store.read_run_sync(session_id, run_id).ok().flatten().unwrap_or_else(|| initial_run.clone());
    let error_text = format!("{error_kind}: {error}").chars().take(2000).collect::<String>();
    if run.pid.is_some() && is_out_of_space_error(error.as_ref()) {
      if let Err(landing_error) = self.record_launch_error_event(session_id, run_id, &error_text, None).await {
        tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %landing_error, "task_run_launch_failure_landing_failed");
      }
      return;
    }
    let landing = async {
      self.record_launch_error_event(session_id, run_id, &error_text, None).await?;
      let mut outcome = RunOutcome::new(RunOutcomeKind::Failed);
      outcome.exit_code = Some(-1);
      outcome.error = Some(error_text.clone());
      self.dispatch.finish_run(session_id, run_id, outcome).await?;
      if meta.profile == TaskProfile::Manager {
        self.record_turn_launch_notice(session_id, run_id, &error_text).await?;
        self.dispatch.dispatch_pending(session_id).await?;
      } else {
        let run = self
          .features
          .store
          .read_run_sync(session_id, run_id)?
          .ok_or_else(|| StoreError::not_found(run_records::run_not_found_in_task_text(run_id, session_id)))?;
        let durable =
          self.terminal_outcome(session_id, run_id)?.unwrap_or_else(|| RunOutcomeKind::Failed.as_str().to_string());
        self.after_worker_run(meta, &run, &durable).await?;
      }
      Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(landing_error) = landing {
      tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %landing_error, "task_run_launch_failure_landing_failed");
      if is_out_of_space_error(landing_error.as_ref()) {
        self.start_run_end_landing_retry(session_id, Some(run_id));
      }
    }
  }

  async fn record_launch_error_event(
    &self,
    session_id: &str,
    run_id: &str,
    error_text: &str,
    quota_exhausted: Option<bool>,
  ) -> anyhow::Result<()> {
    let event_path = self.features.store.run_dir(session_id, run_id).join(run_records::RUN_EVENTS_NAME);
    let mut event = Map::from_iter([
      ("type".to_string(), json!(event_types::ERROR)),
      ("message".to_string(), json!(error_text)),
      ("content".to_string(), json!(error_text)),
      ("timestamp".to_string(), json!(charliebot_store::metadata::UtcDateTime::now().to_isoformat_text())),
    ]);
    if let Some(quota_exhausted) = quota_exhausted {
      event.insert(event_types::QUOTA_EXHAUSTED.to_string(), json!(quota_exhausted));
    }
    worker::append_run_event_to_path(&event_path, &Value::Object(event))?;
    self
      .features
      .store
      .record_observation(
        session_id,
        run_id,
        Map::from_iter([(OBSERVATION_EVENTS_REF.to_string(), json!(event_path.to_string_lossy()))]),
      )
      .await?;
    Ok(())
  }

  async fn record_turn_launch_notice(&self, session_id: &str, run_id: &str, reason: &str) -> StoreResult<()> {
    let run = self
      .features
      .store
      .read_run_sync(session_id, run_id)?
      .ok_or_else(|| StoreError::not_found(run_records::run_not_found_in_task_text(run_id, session_id)))?;
    let outcome = if run.pid.is_some() { "Turn failed" } else { "Turn did not start" };
    let event_id = control_events::stable_turn_launch_event_id(run_id, reason);
    let epoch = self.features.store.prime_aggregator(session_id).await?;
    let event = {
      let _guard = self.features.store.control_lock().await;
      if self
        .features
        .store
        .load_all_facts(session_id)?
        .iter()
        .any(|event| event.get("id").and_then(CompactValue::as_str) == Some(event_id.as_str()))
      {
        return Ok(());
      }
      self
        .features
        .store
        .append_chat_event(
          session_id,
          json!({
            "id": event_id,
            "type": event_types::ERROR,
            "source": "turn_launch",
            (event_types::RUN_ID): run_id,
            "content": format!("{outcome}: {reason}"),
            "timestamp": charliebot_store::metadata::UtcDateTime::now().to_isoformat_text(),
          }),
        )
        .await?
    };
    self.features.store.announce_appended_event(session_id, &event, epoch).await?;
    Ok(())
  }

  async fn await_terminal(&self, session_id: &str, run_id: &str) -> StoreResult<String> {
    loop {
      if let Some(outcome) = self.terminal_outcome(session_id, run_id)? {
        return Ok(outcome);
      }
      tokio::time::sleep(Duration::from_millis(200)).await;
    }
  }

  fn terminal_outcome(&self, session_id: &str, run_id: &str) -> StoreResult<Option<String>> {
    let outcome = self.features.store.node_state(session_id)?.runs.terminal_outcome(run_id)?;
    Ok(outcome.map(|outcome| outcome.as_str().to_string()))
  }

  fn note_launch_out_of_space(&self, session_id: &str, run_id: &str) {
    self.start_run_end_landing_retry(session_id, Some(run_id));
  }

  /// Follow a live worker run without holding the startup reconcile pass open. The follow holds `hold` — the login
  /// reservation a reattach took for the run — until the run's follow ends.
  pub(crate) fn follow_run_in_background(&self, session_id: &str, run_id: &str, hold: ReattachHold) {
    let key = (session_id.to_string(), run_id.to_string());
    self.recovery.resume_follows.lock().expect("resume follow set is not poisoned").insert(key);
    let adapter = self.clone();
    let session_id = session_id.to_string();
    let run_id = run_id.to_string();
    tokio::spawn(async move {
      if let Err(error) = adapter.resume_run(&session_id, &run_id, None, hold).await {
        if is_out_of_space_error(error.as_ref()) {
          adapter.start_run_end_landing_retry(&session_id, Some(&run_id));
        }
        tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %error, "task_resume_follow_failed");
      }
    });
  }
}

/// Whether the run's process executes beyond this host: its task names an `improve_host`, and the improve launcher
/// carries the process to that host. This host prepares no worktree for such a run, and its brief names none.
fn backend_runs_beyond_this_host(meta: &SessionMetadata) -> bool {
  meta.improve_host().is_some()
}

/// The member failure an Auto session's manager turn ended on, read from the finish extras. The recorder writes the
/// availability reason the shared classification chose, beside the message it classified.
fn auto_quota_failure(extras: &Map<String, Value>) -> Option<QuotaFailure> {
  let message = extras.get(master_run::FINISH_ERROR_MESSAGE).and_then(Value::as_str)?.to_string();
  let reason = extras.get(master_run::FINISH_FAILURE_REASON).and_then(Value::as_str)?.to_string();
  let resets_at = extras
    .get(master_run::FINISH_QUOTA_RESETS_AT)
    .and_then(Value::as_str)
    .and_then(|text| UtcDateTime::parse(text).ok());
  let account_label = extras.get(master_run::FINISH_FAILURE_ACCOUNT_LABEL).and_then(Value::as_str).map(str::to_string);
  Some(QuotaFailure { resets_at, message, reason: Some(reason), account_label })
}

/// The last manager turn that launched on the session before `current_run_id`. A turn that never launched has no start
/// time, so an exhausted turn that ended without a member is skipped.
fn previous_launched_manager_run(
  features: &FeatureContext,
  session_id: &str,
  current_run_id: &str,
) -> StoreResult<Option<RunRecord>> {
  Ok(
    features
      .store
      .list_run_records_sync(session_id)?
      .into_iter()
      .rfind(|run| run.id != current_run_id && run.kind == RunKind::ManagerTurn && run.started_at.is_some()),
  )
}

/// The failed run an Auto switch retry continues, with the reason its fresh conversation starts, when this run is a
/// retry the Auto set's quota failover registered.
fn auto_switch_source(
  features: &FeatureContext,
  meta: &SessionMetadata,
  run: &RunRecord,
  option: &BackendOption,
) -> anyhow::Result<Option<(RunRecord, String)>> {
  if features.config.get()?.backends.pool(&meta.backend).is_none() {
    return Ok(None);
  }
  let Some(previous_id) = run.retry_of_run_id.as_deref() else { return Ok(None) };
  let Some(previous) = features.store.read_run_sync(&meta.id, previous_id)? else { return Ok(None) };
  let from = previous.backend.clone().unwrap_or_default();
  if from == option.id || from.is_empty() {
    return Ok(None);
  }
  let events = features.store.load_chat_events_sync(&meta.id)?;
  let Some(switch) = events.iter().rev().find(|event| {
    event.get("type").and_then(CompactValue::as_str) == Some(event_types::QUOTA_FAILOVER)
      && event
        .get(event_types::QUOTA_FAILOVER_REASON)
        .and_then(CompactValue::as_str)
        .is_some_and(|reason| CooldownReason::from_event_reason(reason).is_some())
      && event.get("from").and_then(CompactValue::as_str) == Some(from.as_str())
      && event.get("to").and_then(CompactValue::as_str) == Some(option.id.as_str())
  }) else {
    return Ok(None);
  };
  let reason = switch.get(event_types::QUOTA_FAILOVER_REASON).and_then(CompactValue::as_str).unwrap_or_default();
  let recovers_at =
    switch.get(event_types::QUOTA_FAILOVER_RECOVERS_AT).and_then(CompactValue::as_str).unwrap_or_default();
  Ok(Some((
    previous,
    format!(
      "pool '{}' switched from {from} to {}: {}, {} {recovers_at}",
      meta.backend,
      option.id,
      switch_cause(reason),
      switch_recovery_label(reason)
    ),
  )))
}

impl DispatchExecutor for TaskExecutionAdapter {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    pending_inputs: &'a [ChatEvent],
    launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move { self.call(session_id, pending_inputs, launch_run_id).await })
  }
}

impl SequenceExecutor for TaskExecutionAdapter {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    prompt: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<()>> {
    Box::pin(async move {
      let key = (session_id.to_string(), run_id.to_string());
      let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
      if state.inflight.contains(&key) {
        return Ok(());
      }
      state.inflight.insert(key.clone());
      let (sender, _) = watch::channel(None);
      state.settlements.insert(key, sender);
      drop(state);
      self.schedule_launch(session_id.to_string(), run_id.to_string(), prompt.map(str::to_string));
      Ok(())
    })
  }

  fn launch_and_settle<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    prompt: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<SequenceLaunchSettlement>> {
    Box::pin(async move {
      if let Some(outcome) = self.terminal_outcome(session_id, run_id)? {
        return Ok(SequenceLaunchSettlement { outcome: Some(outcome), withheld: None });
      }
      let run = self
        .features
        .store
        .read_run_sync(session_id, run_id)?
        .ok_or_else(|| StoreError::not_found(run_records::run_not_found_in_task_text(run_id, session_id)))?;
      if run.pid.is_some() {
        let outcome = self.await_terminal(session_id, run_id).await?;
        return Ok(SequenceLaunchSettlement { outcome: Some(outcome), withheld: None });
      }
      <Self as SequenceExecutor>::launch(self, session_id, run_id, prompt).await?;
      let key = (session_id.to_string(), run_id.to_string());
      let mut receiver = {
        let state = self.launches.lock().expect("task execution launch state is not poisoned");
        state.settlements.get(&key).map(watch::Sender::subscribe)
      };
      if let Some(receiver) = receiver.as_mut() {
        loop {
          if let Some(settlement) = receiver.borrow().clone() {
            return Ok(SequenceLaunchSettlement { outcome: settlement.outcome, withheld: settlement.withheld });
          }
          receiver.changed().await.map_err(|_| StoreError::new(format!("run {run_id} launch settlement closed")))?;
        }
      }
      if let Some(outcome) = self.terminal_outcome(session_id, run_id)? {
        return Ok(SequenceLaunchSettlement { outcome: Some(outcome), withheld: None });
      }
      Err(StoreError::new(format!("run {run_id} settled without a terminal fact or launch verdict")))
    })
  }
}

/// Run the sequence binding's wake duties and return its input prefix.
pub async fn apply_sequence_wake_duties(
  features: &FeatureContext,
  meta: &SessionMetadata,
  input_events: &[ChatEvent],
) -> anyhow::Result<Option<String>> {
  let owned = input_events.iter().map(ChatEvent::to_value).collect::<Vec<_>>();
  match features.registry.binding_for(&meta.id)? {
    Some(binding) => binding.on_wake(meta, &owned).await,
    None => Ok(None),
  }
}

/// Whether a held native conversation can continue under this snapshot and backend. The backend and the model must
/// match the recorded ones. The prompt hash must match too, unless `reloads_instructions` says the resumed
/// conversation receives this launch's instruction text (`BackendTraits::resume_reloads_instructions`).
pub fn native_continuation_matches(
  held_id: Option<&str>,
  recorded_hash: Option<&str>,
  recorded_backend: Option<&str>,
  recorded_model: Option<&str>,
  prompt_hash: &str,
  option: &BackendOption,
  reloads_instructions: bool,
) -> bool {
  held_id.is_some()
    && (reloads_instructions || recorded_hash == Some(prompt_hash))
    && recorded_backend == Some(option.id.as_str())
    && recorded_model == Some(option.model.as_str())
}

/// Why a manager turn that holds a native conversation starts a fresh one: the backend changed, the model changed, or
/// the instructions changed on a backend whose resumed conversation keeps its first instruction text.
fn manager_reset_reason(meta: &SessionMetadata, option: &BackendOption) -> String {
  let recorded_backend = meta.native_backend.as_deref().filter(|backend| !backend.is_empty());
  if let Some(previous) = recorded_backend.filter(|backend| *backend != option.id) {
    return session_anchors::backend_switch_reset_reason(previous, &option.id);
  }
  match meta.native_model.as_deref().filter(|model| !model.is_empty() && *model != option.model) {
    Some(previous) => session_anchors::model_switch_reset_reason(previous, &option.model),
    None => session_anchors::INSTRUCTIONS_RESET_REASON.to_string(),
  }
}

/// Whether an error or one of its sources reports ENOSPC or EDQUOT. The store flattens filesystem errors into its
/// message text (`StoreError::Failure`), so a message that carries the errno's `(os error N)` suffix counts too.
pub fn is_out_of_space_error(error: &(dyn Error + 'static)) -> bool {
  let out_of_space_suffixes = [format!("(os error {})", libc::ENOSPC), format!("(os error {})", libc::EDQUOT)];
  let mut current = Some(error);
  let mut seen = HashSet::new();
  while let Some(error) = current {
    let identity = error as *const dyn Error as *const () as usize;
    if !seen.insert(identity) {
      return false;
    }
    if error
      .downcast_ref::<std::io::Error>()
      .and_then(std::io::Error::raw_os_error)
      .is_some_and(|errno| errno == libc::ENOSPC || errno == libc::EDQUOT)
    {
      return true;
    }
    let message = error.to_string();
    if out_of_space_suffixes.iter().any(|suffix| message.contains(suffix.as_str())) {
      return true;
    }
    current = error.source();
  }
  false
}

/// Free GiB on the filesystem containing `path`, probing its nearest existing ancestor.
pub fn free_disk_gib(path: &Path) -> anyhow::Result<f64> {
  let probe = nearest_existing_ancestor(path)?;
  let stat = nix::sys::statvfs::statvfs(probe.as_os_str())
    .with_context(|| format!("reading disk space at {}", probe.display()))?;
  Ok(free_disk_gib_from_statvfs(stat.blocks_available(), stat.fragment_size()))
}

/// The worker launch's free-space check for the data and worktree filesystems (`_disk_headroom_withhold_reason`).
fn disk_headroom_withhold_reason(cfg: &CharlieBotConfig) -> StoreResult<Option<String>> {
  let min_free_gib = cfg.server.min_free_disk_gib;
  if min_free_gib <= 0 {
    return Ok(None);
  }
  for path in [cfg.charliebot_home.as_path(), Path::new(&cfg.paths.worktree_dir)] {
    let free_gib = free_disk_gib(path).map_err(|error| StoreError::new(error.to_string()))?;
    if free_gib < min_free_gib as f64 {
      return Ok(Some(format!("disk free {free_gib:.1} GiB, below {min_free_gib} GiB ({})", path.display())));
    }
  }
  Ok(None)
}

fn nearest_existing_ancestor(path: &Path) -> anyhow::Result<&Path> {
  let mut probe = path;
  while !probe.exists() {
    let parent = probe.parent().ok_or_else(|| anyhow!("no existing ancestor to probe for {}", path.display()))?;
    if parent == probe {
      anyhow::bail!("no existing ancestor to probe for {}", path.display());
    }
    probe = parent;
  }
  Ok(probe)
}

fn free_disk_gib_from_statvfs(available_blocks: libc::fsblkcnt_t, fragment_size: libc::c_ulong) -> f64 {
  (available_blocks as f64 * fragment_size as f64) / (1024.0_f64.powi(3))
}

fn manager_run_record(session_id: &str, run_id: &str, backend: &str, model: Option<&str>) -> RunRecord {
  RunRecord {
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
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
  }
}

/// The error class a launch failure's evidence records. `BaseBranchResolutionError` and `TaskInvalidError` are
/// fixed for their Rust error types; any other failure records the class the call site names.
fn launch_error_class(error: &anyhow::Error, call_site: &'static str) -> &'static str {
  if error.downcast_ref::<crate::git::BaseBranchResolutionError>().is_some() {
    return "BaseBranchResolutionError";
  }
  if error.downcast_ref::<SequenceRunWithoutControllerError>().is_some() {
    return "TaskInvalidError";
  }
  call_site
}

fn is_worker_kind(kind: RunKind) -> bool {
  matches!(kind, RunKind::Work | RunKind::Review | RunKind::Iteration | RunKind::ScheduledStep)
}

fn worker_binding(run_id: &str, session_id: &str, run: &RunRecord) -> ThreadMetadata {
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
fn worker_failover_source(
  features: &FeatureContext,
  meta: &SessionMetadata,
  run: &RunRecord,
  option: &BackendOption,
) -> anyhow::Result<Option<(RunRecord, String)>> {
  let Some(previous_id) = run.retry_of_run_id.as_deref() else { return Ok(None) };
  let Some(previous) = features.store.read_run_sync(&meta.id, previous_id)? else { return Ok(None) };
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

fn result_success(event: &Value) -> bool {
  charliebot_agents::transport::recovery::result_exit_code(std::slice::from_ref(event)) == 0
}

fn events_log_result_success(path: &Path) -> anyhow::Result<bool> {
  let (success, _) = visit_events_from_end(path, &[event_types::RESULT], |event| Some(result_success(&event)))?;
  Ok(success.unwrap_or(false))
}

fn worker_run_record(session_id: &str, run_id: &str, backend: &str, model: Option<&str>) -> RunRecord {
  RunRecord { kind: RunKind::Work, ..manager_run_record(session_id, run_id, backend, model) }
}

async fn read_worker_summary_file(path: &Path) -> anyhow::Result<Option<String>> {
  let path = path.to_path_buf();
  tokio::task::spawn_blocking(move || review::read_worker_summary_file(&path))
    .await
    .context("joining worker summary reader")?
}

async fn read_worker_error_file(path: &Path) -> anyhow::Result<Option<String>> {
  let path = path.to_path_buf();
  tokio::task::spawn_blocking(move || review::read_worker_error_file(&path))
    .await
    .context("joining worker error reader")?
}

/// The cold-read spec of a task. Only a cold-read node carries one, and its runs read the page it names.
fn cold_spec<'a>(meta: &'a SessionMetadata, run_id: &str) -> anyhow::Result<&'a ColdReadSpec> {
  meta
    .task
    .as_ref()
    .and_then(|task| task.cold_read.as_ref())
    .with_context(|| format!("cold-read run {run_id} of task {} carries no cold_read spec", meta.id))
}

pub(crate) fn canonical_task_spec_text(
  task: Option<&charliebot_store::metadata::TaskSpec>,
) -> StoreResult<Option<String>> {
  task
    .map(serde_json::to_string)
    .transpose()
    .map_err(|error| StoreError::new(format!("serializing task spec: {error}")))
}

fn native_anchor_matches(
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

/// Build the task execution runtime before recovery begins.
pub fn pre_recovery_step(features: Arc<FeatureContext>) -> BoxFuture<'static, anyhow::Result<()>> {
  Box::pin(async move {
    let pool = backend_pool::backend_pool(&features)?;
    features.startup.insert(MasterQueue::new(pool))?;
    let queue = features.startup.require::<MasterQueue>()?;
    features.startup.insert(crate::completion::TaskCompletion::new(Arc::clone(&features)))?;
    let completion = features.startup.require::<crate::completion::TaskCompletion>()?;
    let sequence_completion: Arc<dyn SequenceCompletion> = completion.clone();
    let run_completion: Arc<dyn RunFinishedCompletion> = completion;
    features.startup.insert(Dispatcher::new(
      Arc::clone(&features.store),
      Arc::clone(&features),
      sequence_completion,
      run_completion,
    ))?;
    let dispatch = features.startup.require::<Dispatcher>()?;
    let adapter = Arc::new(TaskExecutionAdapter::new(Arc::clone(&features), Arc::clone(&queue), Arc::clone(&dispatch)));
    dispatch.set_executor(Some(adapter.clone()));
    features.startup.insert((*adapter).clone())?;
    Ok(())
  })
}

#[cfg(test)]
mod review_commits_tests;

#[cfg(test)]
mod tests {
  use super::{
    TaskExecutionAdapter, free_disk_gib, free_disk_gib_from_statvfs, is_out_of_space_error,
    native_continuation_matches, nearest_existing_ancestor, pre_recovery_step,
  };
  use charliebot_core::config::BackendOption;
  use charliebot_store::control_events;

  #[test]
  fn out_of_space_errors_are_found_through_context_and_cause() {
    let enospc = std::io::Error::from_raw_os_error(libc::ENOSPC);
    let wrapped = anyhow::Error::new(enospc).context("launch evidence write failed");
    assert!(is_out_of_space_error(wrapped.as_ref()));

    let edquot = std::io::Error::from_raw_os_error(libc::EDQUOT);
    assert!(is_out_of_space_error(&edquot));
    assert!(!is_out_of_space_error(&std::io::Error::from_raw_os_error(libc::EACCES)));
  }

  #[test]
  fn out_of_space_text_from_a_flattened_store_error_is_found() {
    let flattened = charliebot_store::StoreError::new(format!(
      "/synthetic/home/sessions/node/data/runs/run-1/metadata.json: {}",
      std::io::Error::from_raw_os_error(libc::ENOSPC)
    ));
    assert!(is_out_of_space_error(&flattened));
    let other = charliebot_store::StoreError::new("/synthetic/home/sessions: Permission denied (os error 13)");
    assert!(!is_out_of_space_error(&other));
  }

  #[test]
  fn nearest_existing_ancestor_returns_the_closest_existing_path() {
    let directory = tempfile::tempdir().expect("temporary directory exists");
    let ancestor = directory.path().join("existing");
    std::fs::create_dir(&ancestor).expect("the test ancestor is created");
    let missing = ancestor.join("not-created").join("worktree");
    assert_eq!(nearest_existing_ancestor(&missing).unwrap(), ancestor.as_path());
  }

  #[test]
  fn free_disk_gib_arithmetic_uses_available_blocks_and_fragment_size() {
    assert_eq!(free_disk_gib_from_statvfs(4, 1024 * 1024 * 1024), 4.0);
  }

  #[test]
  fn free_disk_gib_probes_the_nearest_existing_ancestor_of_a_missing_path() {
    let root = tempfile::tempdir().unwrap();
    assert!(free_disk_gib(root.path()).unwrap() > 0.0);
    assert!(free_disk_gib(&root.path().join("missing").join("child")).unwrap() > 0.0);
  }

  /// A backend that reloads instructions into a resumed conversation continues under a changed prompt hash; one that
  /// does not starts fresh. A missing anchor, another backend or another model starts fresh on both.
  #[test]
  fn manager_native_continuation_requires_anchor_backend_and_model_match() {
    let option = BackendOption {
      id: "synthetic-backend".to_string(),
      label: "Synthetic backend".to_string(),
      model: "synthetic-model".to_string(),
      prompt_overlay: None,
      billing: None,
      backend_type: "synthetic".to_string(),
      type_fields: Default::default(),
      visible: true,
    };
    let matches = |held: Option<&str>, hash: &str, backend: &str, model: &str, reloads: bool| {
      native_continuation_matches(held, Some(hash), Some(backend), Some(model), "snapshot-hash", &option, reloads)
    };
    let (held, backend, model) = (Some("native-session"), "synthetic-backend", "synthetic-model");
    for reloads in [false, true] {
      assert!(matches(held, "snapshot-hash", backend, model, reloads));
      assert!(!matches(None, "snapshot-hash", backend, model, reloads));
      assert!(!matches(held, "snapshot-hash", "other-backend", model, reloads));
      assert!(!matches(held, "snapshot-hash", backend, "other-model", reloads));
    }
    assert!(matches(held, "old-hash", backend, model, true));
    assert!(!matches(held, "old-hash", backend, model, false));
    assert!(native_continuation_matches(held, None, Some(backend), Some(model), "snapshot-hash", &option, true));
    assert!(!native_continuation_matches(held, None, Some(backend), Some(model), "snapshot-hash", &option, false));
  }

  #[tokio::test]
  async fn the_startup_step_inserts_the_master_queue_that_reports_an_idle_session() {
    use std::sync::Arc;

    use charliebot_core::credentials::load_credentials;
    use charliebot_core::hot_reload::HotReload;
    use charliebot_registry::store_hooks::store_hooks;
    use charliebot_registry::{FeatureContext, Registry, StartupState};
    use charliebot_store::Store;

    let home = tempfile::tempdir().expect("temporary directory exists");
    let registry = Arc::new(Registry::new());
    let loaded = registry.load_config(home.path()).expect("an empty home loads with the defaults");
    let reload_config = loaded.clone();
    let config = Arc::new(HotReload::new(
      loaded.config_file(),
      "execution_test_config_reload_failed",
      Box::new(move || Ok(reload_config.clone())),
    ));
    let store = Arc::new(
      Store::new(loaded, registry.metadata_slots(), store_hooks(Arc::clone(&registry))).expect("the store opens"),
    );
    let credential_home = home.path().to_path_buf();
    let credentials = Arc::new(HotReload::new(
      home.path().join("credentials.yaml"),
      "execution_test_credentials_reload_failed",
      Box::new(move || load_credentials(&credential_home)),
    ));
    let startup = Arc::new(StartupState::default());
    let features = Arc::new(FeatureContext { config, credentials, store, registry, startup });

    charliebot_agents::backend_pool::pre_recovery_step(Arc::clone(&features)).await.expect("the pool step runs");
    pre_recovery_step(Arc::clone(&features)).await.expect("the startup step runs");

    let busy = crate::master_queue::session_is_busy(&features, "synthetic-session").expect("the queue is in startup");
    assert!(!busy, "no turn runs in an idle queue");
  }

  #[tokio::test]
  async fn a_running_turn_reports_the_session_busy_and_acknowledges_a_delivered_input() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crate::master_queue::{MasterQueue, PersistAndBroadcastFn};
    use crate::master_state::{MasterTurnRequest, TaskRunBinding};
    use charliebot_core::credentials::load_credentials;
    use charliebot_core::hot_reload::HotReload;
    use charliebot_registry::store_hooks::store_hooks;
    use charliebot_registry::{FeatureContext, Registry, StartupState};
    use charliebot_store::Store;
    use charliebot_store::metadata::{SessionMetadata, TaskProfile};

    let home = tempfile::tempdir().expect("temporary directory exists");
    let registry = Arc::new(Registry::new());
    let loaded = registry.load_config(home.path()).expect("an empty home loads with the defaults");
    let reload_config = loaded.clone();
    let config = Arc::new(HotReload::new(
      loaded.config_file(),
      "execution_test_config_reload_failed",
      Box::new(move || Ok(reload_config.clone())),
    ));
    let store = Arc::new(
      Store::new(loaded, registry.metadata_slots(), store_hooks(Arc::clone(&registry))).expect("the store opens"),
    );
    let credential_home = home.path().to_path_buf();
    let credentials = Arc::new(HotReload::new(
      home.path().join("credentials.yaml"),
      "execution_test_credentials_reload_failed",
      Box::new(move || load_credentials(&credential_home)),
    ));
    let startup = Arc::new(StartupState::default());
    crate::test_fixtures::insert_checkout(&startup, home.path());
    let features = Arc::new(FeatureContext { config, credentials, store, registry, startup });

    charliebot_agents::backend_pool::pre_recovery_step(Arc::clone(&features)).await.expect("the pool step runs");
    pre_recovery_step(Arc::clone(&features)).await.expect("the startup step runs");
    let queue = features.startup.require::<MasterQueue>().expect("the startup step inserts the queue");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let first_persist = Arc::new(AtomicBool::new(true));
    let mut callbacks = queue.session_callbacks(Arc::clone(&features), Arc::new(|_| Ok((false, String::new()))));
    callbacks.persist_and_broadcast = {
      let entered = Arc::clone(&entered);
      let release = Arc::clone(&release);
      let first_persist = Arc::clone(&first_persist);
      let persist: PersistAndBroadcastFn = Arc::new(move |_session_id, _event| {
        let should_pause = first_persist.swap(false, Ordering::AcqRel);
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        Box::pin(async move {
          if should_pause {
            entered.notify_one();
            release.notified().await;
          }
          Ok(())
        })
      });
      persist
    };
    callbacks.after_round = None;

    let session_id = "synthetic-running-session";
    let request = MasterTurnRequest {
      cfg: features.config.get().expect("the config loads"),
      session_meta: SessionMetadata::new(session_id, "Synthetic running session", TaskProfile::Manager),
      user_content: "synthetic turn".to_string(),
      callbacks,
      user_event_ids: vec!["input-first".to_string(), "input-second".to_string()],
      task_instructions: String::new(),
      task_run: TaskRunBinding {
        session_id: session_id.to_string(),
        run_id: "synthetic-run".to_string(),
        transport_dir: home.path().join("transport"),
        fresh_native_context: false,
      },
      on_task_spawn: Arc::new(|_pid, _pid_start| Box::pin(async { Ok(()) })),
      on_task_finish: Arc::new(|_cc_session_id, _exit_code, _extras, _done_event, _run_error| {
        Box::pin(async { Ok(false) })
      }),
      backend_option: None,
      extra_claude_flags: None,
      uploaded_files: None,
      extra_env: None,
    };
    let queue_task = {
      let queue = Arc::clone(&queue);
      tokio::spawn(async move { queue.run_message(request).await })
    };

    tokio::time::timeout(Duration::from_secs(1), entered.notified())
      .await
      .expect("the running turn reaches its refusal callback");
    assert!(queue.session_is_busy(session_id), "the running turn makes the session busy");
    // A mid-turn delivery joins the live item's batch, which becomes the turn's master_done input ids.
    let mut acked = vec!["input-first".to_string(), "input-second".to_string()];
    crate::midturn_delivery::record_ack(
      &mut acked,
      "synthetic-run",
      &serde_json::json!({
        "type": charliebot_core::event_types::INPUT_DELIVERED,
        "input_event_id": "input-delivered",
        "run_id": "synthetic-run",
      }),
    )
    .expect("the delivered input is acknowledged");
    assert_eq!(acked, ["input-first", "input-second", "input-delivered"]);
    release.notify_one();
    queue_task.await.expect("the queue task joins").expect("the turn settles");
    queue.shutdown().await.expect("the queue shuts down");
    assert!(!queue.session_is_busy(session_id), "the settled turn leaves the session idle");
  }

  #[tokio::test]
  async fn await_terminal_reuses_one_node_state_fold_across_polls() {
    use std::sync::Arc;

    use crate::test_fixtures;
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let features = test_fixtures::claude_features(&home.path().join("home"), &test_fixtures::claude_config(None));
    charliebot_agents::backend_pool::pre_recovery_step(Arc::clone(&features)).await.expect("the pool step runs");
    pre_recovery_step(Arc::clone(&features)).await.unwrap();
    let meta = test_fixtures::manager_session(&features, "await-terminal-count", "fable", None, "claude-await").await;
    features.store.append_chat_event(&meta.id, json!({"type":"user","content":"synthetic input"})).await.unwrap();
    features
      .store
      .append_chat_event(&meta.id, json!({"type":"run_finished","run_id":"terminal-count","outcome":"success"}))
      .await
      .unwrap();
    let adapter = features.startup.require::<super::TaskExecutionAdapter>().unwrap();
    let event_count = features.store.load_chat_events_shared_sync(&meta.id).unwrap().len() as u64;
    let before = features.store.history_work();

    assert_eq!(adapter.await_terminal(&meta.id, "terminal-count").await.unwrap(), "success");
    assert_eq!(adapter.await_terminal(&meta.id, "terminal-count").await.unwrap(), "success");

    let after = features.store.history_work();
    assert_eq!(after.node_state_full_folds - before.node_state_full_folds, 1);
    assert_eq!(after.node_state_folded_events - before.node_state_folded_events, event_count);
  }

  #[tokio::test]
  async fn launch_history_helpers_reuse_one_facts_fold_and_shared_event_list() {
    use std::sync::Arc;

    use charliebot_core::config::BackendOption;
    use charliebot_store::HistoryWork;
    use charliebot_store::run_records::RunKind;
    use serde_json::json;

    use crate::prompts::PromptSnapshot;
    use crate::test_fixtures;

    let home = tempfile::tempdir().unwrap();
    let features = test_fixtures::claude_features(&home.path().join("home"), &test_fixtures::claude_config(None));
    charliebot_agents::backend_pool::pre_recovery_step(Arc::clone(&features)).await.expect("the pool step runs");
    pre_recovery_step(Arc::clone(&features)).await.unwrap();
    let meta = test_fixtures::manager_session(&features, "launch-history-count", "fable", None, "claude-launch").await;
    for (id, content) in [("input-a", "first input"), ("input-b", "second input")] {
      features.store.append_chat_event(&meta.id, json!({"id":id,"type":"user","content":content})).await.unwrap();
    }
    let guard = features.store.control_lock().await;
    let mut previous = super::worker_run_record(&meta.id, "run-a", "fable", None);
    previous.input_event_ids = vec!["input-a".to_string()];
    let mut current = super::worker_run_record(&meta.id, "run-b", "fable", None);
    current.input_event_ids = vec!["input-b".to_string()];
    features.store.register_run_locked(&guard, &meta.id, previous, None).await.unwrap();
    features.store.register_run_locked(&guard, &meta.id, current.clone(), None).await.unwrap();
    drop(guard);
    let event_count = features.store.load_chat_events_shared_sync(&meta.id).unwrap().len() as u64;
    features.store.evict_recovery_history(&meta.id);
    let adapter = features.startup.require::<super::TaskExecutionAdapter>().unwrap();
    let option = BackendOption {
      id: "fable".to_string(),
      label: "Fable".to_string(),
      model: "claude-fable-5-1".to_string(),
      prompt_overlay: None,
      billing: None,
      backend_type: "cc-claude".to_string(),
      type_fields: Default::default(),
      visible: true,
    };
    let snapshot = PromptSnapshot::default();
    let before: HistoryWork = features.store.history_work();
    let history = features.store.load_all_facts_view_sync(&meta.id).unwrap();
    let facts = features.store.node_state(&meta.id).unwrap();

    let mut inherited = current.clone();
    adapter.inherit_worker_continuation(&meta, &mut inherited).await.unwrap();
    assert!(adapter.run_continuation(&meta, &current, &option, &snapshot, &facts, &facts.runs).unwrap().is_some());
    assert_eq!(adapter.batch_only_context(&meta, &current, &history).await.unwrap(), "second input");
    assert_eq!(adapter.work_description(&meta, &current, &history).await.unwrap(), "second input");
    assert!(adapter.later_messages_section(&meta, &current, &history).await.unwrap().contains("second input"));

    let after = features.store.history_work();
    assert_eq!(after.full_folds - before.full_folds, 1, "the launch's repeated fact queries share one node fold");
    assert_eq!(after.event_history_views - before.event_history_views, 1, "all builders reuse one history view");
    assert_eq!(after.folded_events - before.folded_events, event_count);
    assert_eq!(after.owned_event_clones - before.owned_event_clones, 0, "builders select from the shared event list");
    assert_eq!(current.kind, RunKind::Work);
  }

  /// The replay looks for the retry a failover registers. The store gives that retry the stable run id of the request,
  /// so the id the replay compares is that stored id, not the request id.
  #[test]
  fn failover_retry_id_is_the_stored_id_of_the_failover_request() {
    let request = TaskExecutionAdapter::failover_request_id("session-id", "run-id");
    assert_eq!(
      TaskExecutionAdapter::failover_retry_id("session-id", "run-id"),
      control_events::stable_run_id("session-id", &request)
    );
  }
}
