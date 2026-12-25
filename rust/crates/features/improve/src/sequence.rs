//! The v2 improve loop: one worker child task, iteration Runs, one final report.
//!
//! The loop keeps its state under `sessions/<id>/loops/<loop_id>/` (`goal.md`, re-read at every iteration, the optional
//! `plan.md`, and `state.json`). Each iteration is one Run on the loop's worker child, `kind = iteration`, with
//! `sequence_ref = (improve, owner_ref = <loop dir>, position = <n>)`. Each judged iteration is delivered to the parent
//! as one child report. The loop's end is one final report.
//!
//! The close step closes the child once under `improve:<loop id>:close`. The status is `completed` for a landed
//! merge-back, `cancelled` for a user stop, and `blocked` when the iterations ran out without proof. It is `failed` for
//! a quota or loop failure, or a dead round (`dead_round`).
//!
//! Re-entry is stable: the child id derives from (parent, `improve:<loop id>`), and each iteration Run id from (child,
//! `improve:<loop id>:iter:<n>`). A replayed admission or finalization never duplicates either. That is what lets a
//! restarted server go on with a running loop (`resume`): it runs the newest iteration's steps again.
//!
//! A round waits for its job until it declares a stop or has no pending trigger (`round`). A round that reports
//! its goal's target as met starts a check, and a confirmed target ends the loop (`target_check`).
//!
//! An end writes its final report first and its terminal status after it, so a restart between the two finds the
//! report and finishes the end without a second one.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::quota_ledger::CooldownReason;
use charliebot_agents::slot_failure;
use charliebot_agents::slot_selector::SelectionContext;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::{self, RESULT_REFS, RUN_FINISHED, RUN_ID, RUN_IDS, TASK_CLOSED};
use charliebot_core::git::{GIT_DIR_NAME, strip_remote_ref};
use charliebot_core::repo_root::RepoRoot;
use charliebot_core::str_methods::take_chars;
use charliebot_services::sequence::SequenceTree;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{
  BASE_BRANCH_FIELD, REPO_PATH_FIELD, SessionMetadata, TaskApprover, TaskProfile, TaskSpec,
  TaskType, UtcDateTime,
};
use charliebot_store::run_logs;
use charliebot_store::run_records::{RUN_EVENTS_NAME, RunOutcomeKind, RunRecord, SequenceRef};
use charliebot_store::{
  CreateTask, SharedChatEvent, Store, StoreError, StoreResult, TaskCaller, control_events,
};
use charliebot_tasks::completion::{RUN_REF_PREFIX, SequenceCloseOutcome};
use charliebot_tasks::execution::TaskExecutionAdapter;
use charliebot_tasks::expected_outputs::TARGET_CHECK_REF_PREFIX;
use charliebot_tasks::{git, prompts, spawner_prompt, worker_blocker};
use serde_json::{Map, Value, json};

use crate::LOG_TARGET;
use crate::command::{self, ImproveState, LoopStatus};
use crate::crash_point;
use crate::dead_round::{RoundAttempts, dead_round_reason, is_dead_round};
use crate::judgment::{
  ITERATION_SUMMARIES_HEADING, LOOP_FAILURE_ERROR_PREFIX, RUNNER_FALLBACK_REPORT_MARKER,
  ReportValidity, WORKTREE_CREATE_ERROR_PREFIX, iteration_blocker,
};
use crate::landing;
use crate::launch::{Launcher, Pin, register_iteration_run};
pub use crate::launch::{LoopSpec, SEQUENCE_KIND, loop_owner_ref};
use crate::outside_stop::STOPPED_AGAIN_REASON;
use crate::reentry::{Resume, UNCOUNTED_REASON, deliver_final_report};
use crate::round::{self, Chain, ChainEnd};
use crate::target_check::{self, Check, CheckEnd};
use crate::wire;

/// The per-iteration progress event: chat visibility only.
pub const IMPROVE_ITERATION_COMPLETED: &str =
  charliebot_core::event_types::IMPROVE_ITERATION_COMPLETED;
/// The final report's type when the loop completed.
pub const IMPROVE_COMPLETED: &str = charliebot_core::event_types::IMPROVE_COMPLETED;
/// The final report's type when the loop failed or was blocked.
pub const IMPROVE_FAILED: &str = charliebot_core::event_types::IMPROVE_FAILED;
/// The final report's type when a stop request ended the loop.
pub const IMPROVE_STOPPED: &str = charliebot_core::event_types::IMPROVE_STOPPED;
/// Whether the loop reads as stopped now. A stopped loop launches no further iteration.
fn loop_stopped(cfg: &CharlieBotConfig, spec: &LoopSpec<'_>) -> anyhow::Result<bool> {
  Ok(command::require_loop_state(cfg, spec.session_id, spec.loop_id)?.status == LoopStatus::Stopped)
}

/// The prefix of every loop worker child's create request id.
const IMPROVE_CHILD_REQUEST_PREFIX: &str = "improve:";

/// The stable create request id of one loop's worker child.
pub fn improve_child_request_id(loop_id: i64) -> String {
  format!("{IMPROVE_CHILD_REQUEST_PREFIX}{loop_id}")
}

/// Whether `request_id` is a loop worker child's create request id.
pub fn is_improve_child_request(request_id: &str) -> bool {
  request_id.starts_with(IMPROVE_CHILD_REQUEST_PREFIX)
}

/// The stable run request id of one iteration: a replayed finalization binds to the same Run. A token-short attempt
/// starts no round, so the same iteration runs again on another member under `attempt` > 0. Attempt 0 keeps the id that
/// the loop's earlier runs already recorded.
pub fn iteration_run_request_id(loop_id: i64, iteration: i64, attempt: i64) -> String {
  if attempt == 0 {
    format!("improve:{loop_id}:iter:{iteration}")
  } else {
    format!("improve:{loop_id}:iter:{iteration}:attempt:{attempt}")
  }
}

/// The close request id every call of one loop's close step binds to.
pub fn improve_close_request_id(loop_id: i64) -> String {
  format!("improve:{loop_id}:close")
}

/// The stable id of one loop's worker child under its manager.
pub fn improve_child_id(session_id: &str, loop_id: i64) -> String {
  control_events::stable_task_id(Some(session_id), &improve_child_request_id(loop_id))
}

/// The loop's one worker child under the manager, created or re-admitted. The child records the loop's resolved
/// backend and carries the goal as its task text with no task type: the improve loop is its own deliverable kind.
pub async fn create_improve_child(
  store: &Store,
  session_id: &str,
  loop_id: i64,
  goal: &str,
  repo_path: Option<&str>,
  base_branch: Option<&str>,
  backend: Option<&str>,
) -> StoreResult<SessionMetadata> {
  let goal = crate::expected_outputs::task_goal(store, session_id, loop_id, goal, repo_path)?;
  let request = CreateTask {
    request_id: improve_child_request_id(loop_id),
    task_parent_id: Some(session_id.to_string()),
    profile: TaskProfile::Worker,
    task: Some(TaskSpec {
      goal,
      repo_path: repo_path.map(str::to_string),
      base_branch: base_branch.map(str::to_string),
      task_type: None,
      keep_worktree: false,
      cold_read: None,
      approver: TaskApprover::User,
      improve_host: None,
      needs_images: false,
      force_push_branch: None,
    }),
    name: Some(format!("Improve loop {loop_id}")),
    backend: backend.map(str::to_string),
    group: None,
    session_id: None,
  };
  // The creation fact's actor is "agent": the task is created through the agent caller. Its runtime gate passes
  // here because the route has checked the manager's authorization and the child's parent is that manager.
  store
    .create_task(request, TaskCaller::Agent { session_id: session_id.to_string() }, Map::new())
    .await
}

/// The iteration report contract, rendered from the worker prompt's `iteration_reports` section.
pub fn render_iteration_reports(
  repo_root: &RepoRoot,
  loop_dir: &str,
  iteration: i64,
) -> anyhow::Result<String> {
  let sections = spawner_prompt::load_marker_sections(
    repo_root,
    spawner_prompt::WORKER_PROMPT_PATH,
    &[spawner_prompt::ITERATION_REPORTS_SECTION],
    spawner_prompt::WORKER_PROMPT_EXTRACTION,
  )?;
  let tokens = vec![
    ("{{loop_dir}}", loop_dir.to_string()),
    ("{{iteration_number_padded}}", format!("{iteration:04}")),
    ("{{iteration_number}}", iteration.to_string()),
  ];
  Ok(spawner_prompt::substitute_tokens(
    &sections[spawner_prompt::ITERATION_REPORTS_SECTION],
    &tokens,
  ))
}

/// One iteration's full launch context: the session facts, the shared-worktree bindings, the loop's description and the
/// report contract. A Run without its pinned worktree facts is refused rather than given a worktree of its own.
pub fn iteration_context(
  repo_root: &RepoRoot,
  meta: &SessionMetadata,
  run: &RunRecord,
  seq: &SequenceRef,
  description: &str,
) -> anyhow::Result<String> {
  let (Some(repo_path), Some(base_branch), Some(branch), Some(worktree)) =
    (&run.repo_path, &run.base_branch, &run.branch_name, &run.worktree_path)
  else {
    bail!(
      "iteration run {} is missing its pinned shared-worktree provenance (repo/base/branch/worktree); refusing to create a divergent worktree",
      run.id
    );
  };
  let mut parts = vec![prompts::render_session_info(repo_root, &meta.name)?];
  parts.push(prompts::render_worktree_bindings(
    repo_root,
    TaskType::Implement,
    &prompts::binding_intro(repo_root, run)?,
    branch,
    &format!("`{base_branch}`"),
    worktree,
    repo_path,
  )?);
  parts.push(prompts::render_task_body(repo_root, description)?);
  parts.push(render_iteration_reports(repo_root, &seq.owner_ref, seq.position)?);
  Ok(parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n"))
}

/// The iteration description: the goal, the plan when one exists, and the previous iterations' summaries.
pub fn compose_iteration_description(
  goal: &str,
  plan: Option<&str>,
  previous_summaries: &[String],
) -> String {
  let mut parts = vec![goal.to_string()];
  if let Some(plan) = plan {
    parts.push(format!("Plan:\n{plan}"));
  }
  if !previous_summaries.is_empty() {
    parts.push(format!("{ITERATION_SUMMARIES_HEADING}{}", previous_summaries.join("\n\n")));
  }
  parts.join("\n")
}

/// The one iteration's mechanical judgment and the evidence its report carries.
struct IterationJudgment {
  summary: String,
  validity: ReportValidity,
  tip: String,
  commits_added: i64,
  report_path: PathBuf,
}

/// The loop's progress the controller carries through its iterations.
struct Progress {
  goal: String,
  previous_summaries: Vec<String>,
  /// The blocked iteration, its reason and its summary.
  blocked: Option<(i64, String, String)>,
  completed_iterations: i64,
  /// The check report that confirmed the goal's target.
  target_check: Option<PathBuf>,
}

/// The improve sequence on the loop's child. Every iteration launches through the shared adapter and is awaited to
/// its terminal fact. A failure ends the loop with a final report that names it. The close step runs at every end.
pub async fn run_improve_sequence(
  spec: &LoopSpec<'_>,
  cfg: &CharlieBotConfig,
  tree: &dyn SequenceTree,
  repo_root: &RepoRoot,
  pool: &BackendPool,
  adapter: &TaskExecutionAdapter,
) {
  resume_improve_sequence(spec, Resume::default(), cfg, tree, repo_root, pool, adapter).await;
}

/// [`run_improve_sequence`] from the point `resume` names.
pub(crate) async fn resume_improve_sequence(
  spec: &LoopSpec<'_>,
  resume: Resume,
  cfg: &CharlieBotConfig,
  tree: &dyn SequenceTree,
  repo_root: &RepoRoot,
  pool: &BackendPool,
  adapter: &TaskExecutionAdapter,
) {
  let mut progress = Progress {
    goal: spec.goal.to_string(),
    previous_summaries: resume.summaries.clone(),
    blocked: None,
    completed_iterations: resume.iteration - 1,
    target_check: None,
  };
  if let Err(error) =
    run_loop(spec, &resume, cfg, tree, repo_root, pool, adapter, &mut progress).await
  {
    // A server that is going down ends its waits with errors. The loop stays `running` for the next server.
    if adapter.is_letting_go() || tree.startup_stop().is_cancelled() {
      return;
    }
    tracing::error!(
      target: LOG_TARGET,
      session = spec.session_id,
      loop_id = spec.loop_id,
      error = format!("{error:#}").as_str(),
      "improve_sequence_failed"
    );
    settle_failure(spec, cfg, tree, &progress, &error).await;
  }
}

/// The failure path: the state is marked failed with the controller's error, the lock is released, the final report
/// names the error, and the close step runs.
async fn settle_failure(
  spec: &LoopSpec<'_>,
  cfg: &CharlieBotConfig,
  tree: &dyn SequenceTree,
  progress: &Progress,
  error: &anyhow::Error,
) {
  let report = json!({
    "type": IMPROVE_FAILED,
    "goal": progress.goal,
    "error": format!("{LOOP_FAILURE_ERROR_PREFIX}{error:#}"),
    "iterations_completed": progress.completed_iterations,
  });
  if let Err(report_error) = deliver_final_report(tree, spec.session_id, spec.loop_id, report).await
  {
    tracing::error!(target: LOG_TARGET, session = spec.session_id, error = %report_error, "improve_sequence_failure_report_failed");
  }
  let loaded = command::load_loop_state(cfg, spec.session_id, spec.loop_id);
  match loaded {
    Ok(Some(mut state)) => {
      state.status = LoopStatus::Failed;
      let controller_error = format!("Controller error: {error:#}");
      state.end_error = Some(match state.end_error.take() {
        Some(end_error) if !end_error.is_empty() => format!("{end_error} {controller_error}"),
        _ => controller_error,
      });
      if let Err(save_error) = command::save_loop_state(cfg, spec.session_id, &state) {
        tracing::error!(target: LOG_TARGET, session = spec.session_id, error = format!("{save_error:#}").as_str(), "improve_sequence_state_save_failed");
      }
    }
    Ok(None) => {}
    Err(load_error) => {
      tracing::error!(target: LOG_TARGET, session = spec.session_id, error = format!("{load_error:#}").as_str(), "improve_sequence_state_load_failed");
    }
  }
  if let Err(clear_error) = command::clear_active_loop_lock(cfg, spec.session_id) {
    tracing::error!(target: LOG_TARGET, session = spec.session_id, error = format!("{clear_error:#}").as_str(), "improve_sequence_lock_clear_failed");
  }
  close_ended_loop_child(tree, cfg, spec.session_id, spec.loop_id).await;
}

/// The controller's main path. Each early return has settled the loop before it returns.
#[allow(clippy::too_many_arguments)]
async fn run_loop(
  spec: &LoopSpec<'_>,
  resume: &Resume,
  cfg: &CharlieBotConfig,
  tree: &dyn SequenceTree,
  repo_root: &RepoRoot,
  pool: &BackendPool,
  adapter: &TaskExecutionAdapter,
  progress: &mut Progress,
) -> anyhow::Result<()> {
  let state = command::require_loop_state(cfg, spec.session_id, spec.loop_id)?;
  let loop_dir = command::loop_dir(cfg, spec.session_id, spec.loop_id);
  let resolved_repo = PathBuf::from(&state.repo_path);
  let work_branch = state.work_branch.clone();
  let merge_back = state.merge_back;
  let executor = tree
    .executor()
    .context("task execution adapter is not installed; cannot run an improve sequence")?;

  let wt_path =
    PathBuf::from(&cfg.paths.worktree_dir).join(git::git_worktree_dir_name(&work_branch));
  let base_branch = match create_worktree(
    cfg,
    spec,
    &state,
    &resolved_repo,
    &wt_path,
    resume.taken_over,
  )
  .await
  {
    Ok(canonical) => canonical,
    Err(error) => {
      tracing::error!(target: LOG_TARGET, session = spec.session_id, loop_id = spec.loop_id, error = format!("{error:#}").as_str(), "improve_sequence_worktree_failed");
      deliver_final_report(
        tree,
        spec.session_id,
        spec.loop_id,
        json!({
          "type": IMPROVE_FAILED,
          "goal": spec.goal,
          "error": format!("{WORKTREE_CREATE_ERROR_PREFIX}{error:#}"),
        }),
      )
      .await?;
      // The report's await gave a stop its window: the state is read again with no await before the write.
      let mut failed = command::require_loop_state(cfg, spec.session_id, spec.loop_id)?;
      failed.status = LoopStatus::Failed;
      failed.end_error = Some(format!("{WORKTREE_CREATE_ERROR_PREFIX}{error:#}"));
      command::save_loop_state(cfg, spec.session_id, &failed)?;
      command::clear_active_loop_lock(cfg, spec.session_id)?;
      close_ended_loop_child(tree, cfg, spec.session_id, spec.loop_id).await;
      return Ok(());
    }
  };

  let mut next_pool_member = None;
  let mut blocker_status = LoopStatus::Failed;
  // The members this round left for a token shortage or a dead attempt. Such a member records nothing out, and the
  // round's other attempts keep off it. The round ends with its judgment, which starts the next round's state.
  let mut round = RoundAttempts::default();
  // A token-short or first dead attempt is no round: its number runs again on another member.
  let mut iteration = resume.iteration - 1;
  let mut attempt = resume.attempt;
  while iteration < spec.iterations {
    iteration += 1;
    let state = command::require_loop_state(cfg, spec.session_id, spec.loop_id)?;
    // A run that an earlier server registered for this attempt. It is followed and judged even under a stop, as
    // the controller that launched it would have.
    let run_id = control_events::stable_run_id(
      spec.child_id,
      &iteration_run_request_id(spec.loop_id, iteration, attempt),
    );
    let registered = tree.get_run(spec.child_id, &run_id).await?;
    if state.status == LoopStatus::Stopped && registered.is_none() {
      break;
    }
    // The live goal and plan are re-read every iteration, so a mid-loop edit steers the next one.
    progress.goal = command::read_loop_goal(&loop_dir)?;
    let plan = command::read_loop_plan(&loop_dir)?;
    let description =
      compose_iteration_description(&progress.goal, plan.as_deref(), &progress.previous_summaries);
    let tip_before = match registered.as_ref().and_then(|run| run.started_at) {
      Some(started_at) => landing::tip_at(&wt_path, &work_branch, started_at).await,
      None => git::git_rev_parse(&wt_path, "HEAD").await.unwrap_or_default(),
    };

    let backend_id = state.backend.as_deref().expect("an improve loop records its backend id");
    let selector = pool.selector(cfg);
    let now = UtcDateTime::now();
    let recorded =
      registered.as_ref().and_then(|run| Some((run.backend.clone()?, run.model.clone())));
    let (iteration_backend, iteration_model) = match recorded {
      Some(recorded) => recorded,
      None => {
        let member = match next_pool_member.take() {
          Some(member) => Some(member),
          None => selector.select(backend_id, &SelectionContext::new(now))?.choice,
        };
        match member {
          Some(member) => (member.option.id, Some(member.option.model)),
          None => {
            progress.blocked = Some((
              iteration,
              selector.exhausted_message(backend_id, &SelectionContext::new(now))?,
              String::new(),
            ));
            break;
          }
        }
      }
    };
    let launcher = Launcher {
      spec,
      cfg,
      tree,
      executor: executor.as_ref(),
      adapter,
      pool,
      pool_id: state.backend.as_deref().filter(|id| cfg.backends.pool(id).is_some()),
    };
    let base = base_branch.clone();
    let worktree = wt_path.to_string_lossy().into_owned();
    let repo = resolved_repo.to_string_lossy().into_owned();
    let pin = Pin {
      backend: &iteration_backend,
      model: iteration_model.as_deref(),
      repo_path: &repo,
      base_branch: &base,
      work_branch: &work_branch,
      worktree_path: &worktree,
    };
    crash_point::reach("before_admit", iteration).await;
    let request_id = iteration_run_request_id(spec.loop_id, iteration, attempt);
    let run = register_iteration_run(&launcher, &request_id, iteration, Vec::new(), &pin).await?;
    crash_point::reach("admitted", iteration).await;
    // The iteration's full context is composed here, where the repo root is in hand: the controller's launch hook
    // receives no startup state.
    let context = {
      let meta =
        tree.load_meta(spec.child_id).await?.context("the loop's child has no metadata")?;
      let seq = run.sequence_ref.as_ref().context("an iteration run carries its sequence_ref")?;
      iteration_context(repo_root, &meta, &run, seq, &description)?
    };
    let mut outcome = tree.terminal_outcome_of(spec.child_id, &run.id).await?;
    if outcome.is_none() {
      // The loop may have been stopped after its top check and before this registration. Its stop's second pass lists
      // the iterations before it runs, so an iteration registered after that pass is ended here, unlaunched.
      if run.pid.is_none() && loop_stopped(cfg, spec)? {
        break;
      }
      // A replayed registration of a live Run is followed, never relaunched.
      let settlement = executor.launch_and_settle(spec.child_id, &run.id, Some(&context)).await?;
      if let Some(reason) = settlement.withheld {
        // A stop of the loop releases the iteration that never started: the loop ends as stopped, as before the launch.
        if loop_stopped(cfg, spec)? {
          break;
        }
        settle_withheld_iteration(spec, cfg, tree, progress, iteration, &run.id, &reason).await?;
        return Ok(());
      }
      outcome = settlement.outcome;
    }
    let outcome = outcome.context("the iteration's launch settled with no outcome")?;
    let run = tree
      .read_run_sync(spec.child_id, &run.id)?
      .context("the iteration run disappeared after its launch settled")?;
    let chain =
      Chain { request_id, position: iteration, prompt: &context, relaunches_first: false };
    // Once the round's check is registered the round has been judged, and later triggers are the check's.
    let check_id = control_events::stable_run_id(
      spec.child_id,
      &target_check::check_request_id(spec.loop_id, iteration),
    );
    let may_wait = tree.get_run(spec.child_id, &check_id).await?.is_none();
    let (run, outcome) = match round::follow(&launcher, &chain, run, outcome, may_wait).await? {
      ChainEnd::Judged { run, outcome } => (*run, outcome),
      ChainEnd::Withheld { run_id, reason } => {
        // The continuing run is released the way an iteration withheld at its launch is: a loop
        // stop ends it, and any other reason blocks the iteration.
        if loop_stopped(cfg, spec)? {
          break;
        }
        settle_withheld_iteration(spec, cfg, tree, progress, iteration, &run_id, &reason).await?;
        return Ok(());
      }
      ChainEnd::Exhausted { reason } => {
        progress.blocked = Some((iteration, reason, String::new()));
        break;
      }
      ChainEnd::StoppedAgain { run } => {
        // A second outside stop of the iteration ends the loop as failed, with the failure
        // reported as for any blocker.
        progress.completed_iterations = iteration;
        let (_, summary) = iteration_blocker(
          tree,
          spec.child_id,
          &run.id,
          iteration,
          RunOutcomeKind::Failed.as_str(),
        )?;
        progress.blocked = Some((iteration, STOPPED_AGAIN_REASON.to_string(), summary));
        break;
      }
    };
    // A continuing run may have moved to another member of the pool.
    let iteration_backend = run.backend.clone().unwrap_or(iteration_backend);
    progress.completed_iterations = iteration;

    if outcome != RunOutcomeKind::Success.as_str() {
      let (blocker_reason, failed_summary) =
        iteration_blocker(tree, spec.child_id, &run.id, iteration, &outcome)?;
      let quota_failure = adapter.take_quota_failure(spec.child_id, &run.id);
      let mut member_recorded_out = false;
      if let Some(pool_id) = state.backend.as_deref().filter(|id| cfg.backends.pool(id).is_some()) {
        // A token shortage records no member out: its round never started, and the member's login may serve other
        // rounds. The same iteration moves to another member, and the attempt completes no iteration.
        if quota_failure.as_ref().is_some_and(|failure| failure.reason.is_none()) {
          round.left.push(iteration_backend.clone());
          progress.completed_iterations = iteration - 1;
          let selector = pool.selector(cfg);
          let now = UtcDateTime::now();
          match selector.select(pool_id, &SelectionContext::new(now).excluding(&round.left))?.choice
          {
            Some(member) => next_pool_member = Some(member),
            None => {
              progress.blocked = Some((
                iteration,
                selector.exhausted_message(pool_id, &SelectionContext::new(now))?,
                failed_summary,
              ));
              break;
            }
          }
          iteration -= 1;
          attempt += 1;
          continue;
        }
        // The adapter's member failure records its member even when the transcript names no blocker text. A
        // refusal's transcript names none.
        let member_failure = quota_failure.as_ref().and_then(|failure| {
          let reason = failure.reason.as_deref()?;
          CooldownReason::from_event_reason(reason).is_some().then_some((failure, reason))
        });
        if let Some(reason) = blocker_reason
          .clone()
          .or_else(|| member_failure.map(|(failure, _)| failure.message.clone()))
        {
          let (resets_at, cooling_reason, message) = match member_failure {
            Some((failure, cooling_reason)) => {
              (failure.resets_at, cooling_reason, failure.message.clone())
            }
            None => (None, CooldownReason::IterationFailure.event_reason(), reason.clone()),
          };
          member_recorded_out = true;
          let meta =
            tree.load_meta(spec.child_id).await?.context("the loop's child has no metadata")?;
          let selector = pool.selector(cfg);
          slot_failure::record_session_failure(
            &selector,
            &meta,
            &iteration_backend,
            member_failure.and_then(|(failure, _)| failure.account_label.as_deref()),
            cooling_reason,
            &message,
            resets_at,
            UtcDateTime::now(),
          )?;
          if member_failure.is_some() && run.pid.is_none() && iteration < spec.iterations {
            match pool
              .selector(cfg)
              .select(pool_id, &SelectionContext::new(UtcDateTime::now()))?
              .choice
            {
              Some(member) => next_pool_member = Some(member),
              None => {
                progress.blocked = Some((iteration, reason, failed_summary));
                break;
              }
            }
          }
        }
      } else if let Some(reason) = blocker_reason {
        tracing::warn!(
          target: LOG_TARGET,
          session = spec.session_id,
          loop_id = spec.loop_id,
          iteration,
          reason = reason.as_str(),
          "improve_sequence_blocked"
        );
        progress.blocked = Some((iteration, reason, failed_summary));
        break;
      }
      if !member_recorded_out
        && !loop_stopped(cfg, spec)?
        && is_dead_round(tree, spec.child_id, &run, &outcome, registered.as_ref(), &run_id)?
      {
        if let Some(member) =
          round.retry_member(&pool.selector(cfg), launcher.pool_id, &iteration_backend)?
        {
          next_pool_member = Some(member);
          progress.completed_iterations = iteration - 1;
          iteration -= 1;
          attempt += 1;
          continue;
        }
        progress.blocked = Some((iteration, dead_round_reason(iteration, &run), failed_summary));
        break;
      }
    }

    attempt = 0;
    round = RoundAttempts::default();
    crash_point::reach("run_ended", iteration).await;
    let judgment =
      judge_iteration(tree, spec, &run.id, iteration, &wt_path, &loop_dir, &tip_before).await?;
    crash_point::reach("judged", iteration).await;
    progress.previous_summaries.push(judgment.summary.clone());
    broadcast_iteration_progress(tree, spec, &run.id, iteration, &outcome, &judgment).await?;
    deliver_iteration_report(tree, spec, &run, iteration, &outcome, &judgment).await?;
    crash_point::reach("reported", iteration).await;

    if judgment.validity.is_valid()
      && target_check::reports_met(&judgment.report_path)?
      && !loop_stopped(cfg, spec)?
    {
      let check = Check {
        iteration,
        goal: &progress.goal,
        loop_dir: &loop_dir,
        repo_root,
        backend_id,
        repo_path: &repo,
        base_branch: &base_branch,
        work_branch: &work_branch,
      };
      let end = target_check::run_check(&launcher, &check).await?;
      if let Some(summary) = progress.previous_summaries.last_mut() {
        *summary = target_check::with_check_report(summary, &loop_dir, iteration)?;
      }
      match end {
        CheckEnd::Confirmed(report) => {
          progress.target_check = Some(report);
          break;
        }
        CheckEnd::NotConfirmed => {}
        CheckEnd::DeclaredStop(reason) => {
          blocker_status = LoopStatus::Blocked;
          progress.blocked = Some((iteration, reason, String::new()));
          break;
        }
        CheckEnd::Blocked(reason) => {
          progress.blocked = Some((iteration, reason, String::new()));
          break;
        }
        CheckEnd::StoppedAgain => {
          progress.blocked = Some((iteration, STOPPED_AGAIN_REASON.to_string(), String::new()));
          break;
        }
        CheckEnd::Withheld { run_id, reason } => {
          settle_withheld_iteration(spec, cfg, tree, progress, iteration, &run_id, &reason).await?;
          return Ok(());
        }
      }
    }
  }

  let state = command::require_loop_state(cfg, spec.session_id, spec.loop_id)?;
  let stopped_by_user = state.status == LoopStatus::Stopped;
  if stopped_by_user {
    progress.target_check = None;
  }
  if resume.uncounted
    && progress.target_check.is_none()
    && progress.blocked.is_none()
    && !stopped_by_user
  {
    progress.blocked = Some((spec.iterations, UNCOUNTED_REASON.to_string(), String::new()));
  }
  crash_point::reach("before_landing", spec.iterations).await;
  let mut merge_result = None;
  let mut end_error = None;
  if progress.blocked.is_none() && !stopped_by_user {
    let landing = landing::land_work_branch_after_loop(
      &resolved_repo,
      &work_branch,
      &base_branch,
      merge_back,
      stopped_by_user,
      progress.previous_summaries.len(),
      spec.session_id,
    )
    .await;
    merge_result = landing.merge_result;
    end_error = landing.end_error;
  }

  crash_point::reach("landed", spec.iterations).await;
  let mut state = state;
  if let Some((iteration, reason, _)) = &progress.blocked {
    state.status = blocker_status;
    state.blocked_iteration = Some(*iteration);
    state.blocked_reason = Some(reason.clone());
  } else if stopped_by_user {
    state.status = LoopStatus::Stopped;
  } else if merge_result.as_ref().and_then(|merge| merge.get("merged")) == Some(&Value::Bool(true))
    || (progress.target_check.is_some() && !merge_back)
  {
    state.status = LoopStatus::Completed;
  } else {
    // Exhausted iterations without proven delivery: never a fabricated success.
    state.status = LoopStatus::Blocked;
  }
  if let Some(end_error) = end_error {
    state.end_error = Some(end_error);
  }
  // The details the close step reads are saved ahead of the report, under the old status.
  let status = state.status;
  state.status = command::require_loop_state(cfg, spec.session_id, spec.loop_id)?.status;
  command::save_loop_state(cfg, spec.session_id, &state)?;
  state.status = status;

  let payload_type = match state.status {
    LoopStatus::Completed => IMPROVE_COMPLETED,
    LoopStatus::Stopped => IMPROVE_STOPPED,
    LoopStatus::Failed | LoopStatus::Blocked => IMPROVE_FAILED,
    LoopStatus::Running | LoopStatus::Interrupted => {
      bail!("improve loop {} ended without a terminal status {:?}", spec.loop_id, state.status)
    }
  };
  let mut payload =
    build_summary_payload(payload_type, &progress.goal, &progress.previous_summaries);
  if let Some((iteration, reason, summary)) = &progress.blocked {
    payload.insert("blocked_iteration".to_string(), json!(iteration));
    if status == LoopStatus::Blocked {
      // Recovery treats a reason without a withheld launch as a failed loop.
      payload.insert("blocked_summary".to_string(), json!(reason));
    } else {
      payload.insert("reason".to_string(), json!(reason));
      payload.insert("blocked_summary".to_string(), json!(take_chars(summary, 500)));
    }
  }
  if let Some(report) = &progress.target_check {
    payload.insert("target_check_report".to_string(), json!(report.to_string_lossy()));
  }
  payload.insert(wire::WORK_BRANCH.to_string(), json!(work_branch));
  payload.insert(BASE_BRANCH_FIELD.to_string(), json!(base_branch));
  if let Some(merge) = merge_result {
    payload.insert("merge_result".to_string(), merge);
  }
  deliver_final_report(tree, spec.session_id, spec.loop_id, Value::Object(payload)).await?;
  crash_point::reach("final_reported", spec.iterations).await;
  command::save_loop_state(cfg, spec.session_id, &state)?;
  crash_point::reach("status_saved", spec.iterations).await;
  command::clear_active_loop_lock(cfg, spec.session_id)?;
  crash_point::reach("unlocked", spec.iterations).await;
  close_ended_loop_child(tree, cfg, spec.session_id, spec.loop_id).await;
  Ok(())
}

/// The loop's one worktree, created with its canonical base pinned on the state. Returns the canonical base branch.
async fn create_worktree(
  cfg: &CharlieBotConfig,
  spec: &LoopSpec<'_>,
  state: &ImproveState,
  resolved_repo: &Path,
  wt_path: &Path,
  taken_over: bool,
) -> anyhow::Result<String> {
  std::fs::create_dir_all(&cfg.paths.worktree_dir).context("create the worktree directory")?;
  let base = match state.base_branch.as_deref().filter(|branch| !branch.is_empty()) {
    Some(branch) => branch.to_string(),
    None => git::git_current_branch(resolved_repo).await?,
  };
  // A restart can find the worktree before the first save replaced origin/<branch> with the plain name.
  // Recover that name locally even when the branch needs attaching again and origin is unreachable.
  let resumed_base = || strip_remote_ref(&base).unwrap_or(&base).to_string();
  let canonical = if taken_over && wt_path.join(GIT_DIR_NAME).exists() {
    resumed_base()
  } else if taken_over && git::git_rev_parse(resolved_repo, &state.work_branch).await.is_some() {
    git::git_attach_worktree(resolved_repo, &state.work_branch, wt_path).await?;
    resumed_base()
  } else {
    git::git_create_worktree(resolved_repo, &base, &state.work_branch, wt_path, None)
      .await?
      .canonical
  };
  crash_point::pause("state_save", 0).await;
  // The git calls awaited: a stop may have been written meanwhile. The state is read again with no await before the
  // write, so the save keeps that status.
  let mut saved = command::require_loop_state(cfg, spec.session_id, spec.loop_id)?;
  saved.base_branch = Some(canonical.clone());
  command::save_loop_state(cfg, spec.session_id, &saved)?;
  Ok(canonical)
}

/// The settlement of a loop whose iteration launch was withheld. No terminal fact will arrive, so the state is
/// blocked, the lock is released and the failed report names the reason. The close step then stops the queued Run
/// and closes the child.
async fn settle_withheld_iteration(
  spec: &LoopSpec<'_>,
  cfg: &CharlieBotConfig,
  tree: &dyn SequenceTree,
  progress: &Progress,
  iteration: i64,
  run_id: &str,
  reason: &str,
) -> anyhow::Result<()> {
  tracing::warn!(
    target: LOG_TARGET,
    session = spec.session_id,
    loop_id = spec.loop_id,
    iteration,
    run_id,
    reason,
    "improve_sequence_launch_withheld"
  );
  let mut payload =
    build_summary_payload(IMPROVE_FAILED, &progress.goal, &progress.previous_summaries);
  payload.insert("blocked_iteration".to_string(), json!(iteration));
  payload.insert("reason".to_string(), json!(reason));
  payload.insert("withheld_run_id".to_string(), json!(run_id));
  payload.insert("iterations_requested".to_string(), json!(spec.iterations));
  deliver_final_report(tree, spec.session_id, spec.loop_id, Value::Object(payload)).await?;
  let mut state = command::require_loop_state(cfg, spec.session_id, spec.loop_id)?;
  state.status = LoopStatus::Blocked;
  command::save_loop_state(cfg, spec.session_id, &state)?;
  command::clear_active_loop_lock(cfg, spec.session_id)?;
  close_ended_loop_child(tree, cfg, spec.session_id, spec.loop_id).await;
  Ok(())
}

/// The payload the final report and the failure reports share.
fn build_summary_payload(
  payload_type: &str,
  goal: &str,
  summaries: &[String],
) -> Map<String, Value> {
  let mut payload = Map::new();
  payload.insert("type".to_string(), json!(payload_type));
  payload.insert("goal".to_string(), json!(goal));
  payload.insert("iterations_completed".to_string(), json!(summaries.len()));
  payload.insert("summaries".to_string(), json!(summaries));
  payload
}

/// The mechanical iteration judgment: report validity over the commit delta the iteration added to the worktree.
/// When the worker wrote no report, the verdict is decided first and the fallback file is written after it.
async fn judge_iteration(
  tree: &dyn SequenceTree,
  spec: &LoopSpec<'_>,
  run_id: &str,
  iteration: i64,
  wt_path: &Path,
  loop_dir: &Path,
  tip_before: &str,
) -> anyhow::Result<IterationJudgment> {
  let report_path = command::iteration_report_path(loop_dir, iteration);
  let (tip_after, commits_added) = landing::commit_delta(wt_path, tip_before).await;
  if !report_path.exists() {
    let mut fallback = format!("Iteration {iteration} finished without a report file.");
    let events_path = tree.run_dir(spec.child_id, run_id).join(RUN_EVENTS_NAME);
    if run_logs::existing_path(&events_path).is_some() {
      fallback = crate::judgment::extract_iteration_summary_from_events(
        crate::judgment::newest_first_event_iter(&events_path)?,
        iteration,
        "finished",
      )?;
    }
    std::fs::write(&report_path, format!("{RUNNER_FALLBACK_REPORT_MARKER}{fallback}"))
      .with_context(|| format!("write {}", report_path.display()))?;
    return Ok(IterationJudgment {
      summary: fallback,
      validity: ReportValidity::Invalid("no report file"),
      tip: tip_after,
      commits_added,
      report_path,
    });
  }
  let written = std::fs::read_to_string(&report_path)
    .with_context(|| format!("read {}", report_path.display()))?;
  // The fallback that an earlier server wrote for this iteration reads as the missing report it stands for.
  if let Some(fallback) = written.strip_prefix(RUNNER_FALLBACK_REPORT_MARKER) {
    return Ok(IterationJudgment {
      summary: fallback.to_string(),
      validity: ReportValidity::Invalid("no report file"),
      tip: tip_after,
      commits_added,
      report_path,
    });
  }
  let validity = crate::judgment::iter_report_validity(&report_path, iteration, commits_added)?;
  let summary = if validity.is_valid() {
    take_chars(
      &std::fs::read_to_string(&report_path)
        .with_context(|| format!("read {}", report_path.display()))?,
      500,
    )
  } else {
    crate::judgment::invalid_iteration_summary(
      iteration,
      validity.reason().unwrap_or_default(),
      commits_added,
      tip_before,
      &tip_after,
      &report_path,
    )
  };
  Ok(IterationJudgment { summary, validity, tip: tip_after, commits_added, report_path })
}

/// The per-iteration progress event: chat visibility only. The parent's input is the child report.
async fn broadcast_iteration_progress(
  tree: &dyn SequenceTree,
  spec: &LoopSpec<'_>,
  run_id: &str,
  iteration: i64,
  status: &str,
  judgment: &IterationJudgment,
) -> anyhow::Result<()> {
  let total = spec.iterations;
  let announced = tree.load_events_sync(spec.session_id)?.iter().any(|event| {
    event.get("type").and_then(CompactValue::as_str) == Some(IMPROVE_ITERATION_COMPLETED)
      && event.get(wire::CHILD_SESSION_ID).and_then(CompactValue::as_str) == Some(spec.child_id)
      && event.get("iteration").and_then(CompactValue::as_i64) == Some(iteration)
  });
  if announced {
    return Ok(());
  }
  tree
    .deliver_to_successor(
      spec.session_id,
      json!({
        "type": IMPROVE_ITERATION_COMPLETED,
        "iteration": iteration,
        "total_iterations": total,
        "status": status,
        "summary": take_chars(&judgment.summary, 200),
        "report_path": judgment.report_path.to_string_lossy(),
        (wire::CHILD_SESSION_ID): spec.child_id,
        (RUN_ID): run_id,
      }),
    )
    .await?;
  Ok(())
}

/// The one per-iteration report: the parent's wake and audit input. Its source event carries the `improve-iteration:`
/// prefix over this Run's own `run_finished` event id, so it never collides with the final report's id.
async fn deliver_iteration_report(
  tree: &dyn SequenceTree,
  spec: &LoopSpec<'_>,
  run: &RunRecord,
  iteration: i64,
  outcome: &str,
  judgment: &IterationJudgment,
) -> anyhow::Result<()> {
  let Some(meta) = tree.load_meta(spec.child_id).await? else {
    tracing::warn!(target: LOG_TARGET, session = spec.session_id, child = spec.child_id, "improve_sequence_report_no_parent");
    return Ok(());
  };
  let Some(parent) = meta.task_parent_id.clone() else {
    tracing::warn!(target: LOG_TARGET, session = spec.session_id, child = spec.child_id, "improve_sequence_report_no_parent");
    return Ok(());
  };
  let events = tree.load_events_sync(spec.child_id)?;
  // The first such fact: the report's id stays the same if a later one lands.
  let finished = events
    .iter()
    .find(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(RUN_FINISHED)
        && event.get(RUN_ID).and_then(CompactValue::as_str) == Some(run.id.as_str())
    })
    .with_context(|| {
      format!(
        "improve loop {} iteration {iteration} (run {}) has no run_finished event to source its report from",
        spec.loop_id, run.id
      )
    })?;
  let finished_id = finished.get("id").and_then(CompactValue::as_str).unwrap_or_default();
  let mut header = format!(
    "[Improve loop {} · iteration {iteration}/{}] report_valid={}",
    spec.loop_id,
    spec.iterations,
    if judgment.validity.is_valid() { "true" } else { "false" }
  );
  if let Some(reason) = judgment.validity.reason() {
    header.push_str(&format!(" [invalid: {reason}]"));
  }
  header.push_str(&format!(
    " tip={} commits_added={} report={} Audit per the improve-goal skill.",
    judgment.tip,
    judgment.commits_added,
    judgment.report_path.display()
  ));
  let result_refs = vec![format!("loop:{}", spec.loop_id), format!("{RUN_REF_PREFIX}{}", run.id)];
  // An iteration that declared a stop reports `blocked` in the worker's own words; the loop goes on.
  let declared = worker_blocker::read_report(&tree.run_dir(spec.child_id, &run.id))?;
  let (outcome, body) = match &declared {
    Some(report) => {
      (SequenceCloseOutcome::Blocked.as_str(), format!("{}\n\n{report}", judgment.summary))
    }
    None => (outcome, judgment.summary.clone()),
  };
  tree
    .dispatch()
    .deliver_child_report(
      spec.child_id,
      json!({"id": format!("improve-iteration:{finished_id}")}).into(),
      outcome,
      &format!("{header}\n\n{body}"),
      Some(result_refs.as_slice()),
      Some(&parent),
    )
    .await?;
  tracing::info!(
    target: LOG_TARGET,
    session = spec.session_id,
    child = spec.child_id,
    loop_id = spec.loop_id,
    iteration,
    outcome,
    "improve_sequence_iteration_report_delivered"
  );
  Ok(())
}

/// The loop's worker child, closed once the loop has ended. It returns while the loop can still progress, and when a
/// launched iteration still owes its terminal fact. That Run's finish runs the step again. A failure is logged and the
/// child stays open for the next call point.
pub async fn close_ended_loop_child(
  tree: &dyn SequenceTree,
  cfg: &CharlieBotConfig,
  session_id: &str,
  loop_id: i64,
) {
  if let Err(error) = close_ended_loop_child_inner(tree, cfg, session_id, loop_id).await {
    tracing::error!(
      target: LOG_TARGET,
      session = session_id,
      loop_id,
      error = format!("{error:#}").as_str(),
      "improve_sequence_close_failed"
    );
  }
}

async fn close_ended_loop_child_inner(
  tree: &dyn SequenceTree,
  cfg: &CharlieBotConfig,
  session_id: &str,
  loop_id: i64,
) -> anyhow::Result<()> {
  let Some(state) = command::load_loop_state(cfg, session_id, loop_id)? else {
    return Ok(());
  };
  if state.status == LoopStatus::Running {
    return Ok(());
  }
  if state.server_pid == Some(i64::from(std::process::id())) {
    let active = command::active_lock_path(cfg, session_id);
    let named = if active.is_file() { std::fs::read_to_string(&active)? } else { String::new() };
    if named.trim() == loop_id.to_string() {
      // This process's controller still owns the loop: its own end path runs this step when the loop ends.
      return Ok(());
    }
  }
  let child_id = improve_child_id(session_id, loop_id);
  if tree.load_meta(&child_id).await?.is_none() {
    return Ok(());
  }
  if tree.task_state(&child_id)? != "open" {
    return Ok(());
  }
  let request_id = improve_close_request_id(loop_id);
  let events = tree.load_events_sync(&child_id)?;
  if has_close_fact(&events, &request_id) {
    return Ok(());
  }
  let run_records = tree.list_run_records_sync(&child_id)?;
  for run in &run_records {
    if tree.run_has_terminal_fact(run, &events) || run.pid.is_some() {
      continue;
    }
    if run.held_since.is_some() && state.status == LoopStatus::Interrupted {
      // A restart left this iteration held. The held-run pass starts it once the headroom returns, and its finish runs
      // this step again. A loop that ends any other way stops the held iteration here, as a queued one.
      return Ok(());
    }
    // A queued iteration never launches on its own, so the durable stop request settles what would block the close.
    tree.request_stop(&child_id, &run.id, &request_id).await?;
  }
  for run in &run_records {
    if run.pid.is_some() && !tree.run_has_terminal_fact(run, &events) {
      // A launched iteration still owes its terminal fact. Its finish runs after_run, which runs this step again.
      return Ok(());
    }
  }
  let (outcome, evidence) =
    loop_close_verdict(tree, cfg, session_id, &state, &child_id, &run_records, &events).await?;
  match tree
    .completion()
    .close_sequence_child(&child_id, &request_id, outcome.as_str(), &evidence)
    .await
  {
    Ok(_) => {}
    Err(error) => {
      // A raced close either landed under this request id (the loser returns quietly) or met a changed node.
      let events = tree.load_events_sync(&child_id)?;
      if matches!(error, StoreError::Conflict(_)) && has_close_fact(&events, &request_id) {
        return Ok(());
      }
      return Err(error.into());
    }
  }
  tracing::info!(
    target: LOG_TARGET,
    session = session_id,
    child = child_id.as_str(),
    loop_id,
    outcome = outcome.as_str(),
    "improve_sequence_child_closed"
  );
  Ok(())
}

fn has_close_fact(events: &[SharedChatEvent], request_id: &str) -> bool {
  events.iter().any(|event| {
    event.get("type").and_then(CompactValue::as_str) == Some(TASK_CLOSED)
      && event.get(event_types::REQUEST_ID).and_then(CompactValue::as_str) == Some(request_id)
  })
}

/// The loop's outcome and the close evidence, derived from durable records only.
async fn loop_close_verdict(
  tree: &dyn SequenceTree,
  cfg: &CharlieBotConfig,
  session_id: &str,
  state: &ImproveState,
  child_id: &str,
  run_records: &[RunRecord],
  events: &[SharedChatEvent],
) -> anyhow::Result<(SequenceCloseOutcome, Value)> {
  let loop_id = state.loop_id;
  let mut terminal = Vec::new();
  for run in run_records {
    if let Some(outcome) = tree.terminal_outcome(events, &run.id) {
      terminal.push((run, outcome));
    }
  }
  let position = |run: &RunRecord| run.sequence_ref.as_ref().map(|seq| seq.position);
  // A round that waited has several runs, and a target check is a run of its round's position.
  let positions: BTreeSet<i64> = terminal.iter().filter_map(|(run, _)| position(run)).collect();
  let iteration_count = positions.len();
  let is_check = |run: &RunRecord| {
    position(run).is_some_and(|position| {
      let worktree =
        target_check::check_worktree(&cfg.paths.worktree_dir, &state.work_branch, position);
      run.worktree_path.as_deref().is_some_and(|path| Path::new(path) == worktree)
    })
  };
  let successful_ids: Vec<String> = terminal
    .iter()
    .filter(|(run, outcome)| outcome == RunOutcomeKind::Success.as_str() && !is_check(run))
    .map(|(run, _)| run.id.clone())
    .collect();
  let loop_dir = command::loop_dir(cfg, session_id, loop_id);
  let mut confirmed_check = None;
  if state.status == LoopStatus::Completed
    && let Some(last) = positions.last()
  {
    let report = target_check::check_report_path(&loop_dir, *last);
    if target_check::reports_met(&report)? {
      confirmed_check = Some(report);
    }
  }
  // The blocked iteration the controller recorded. A failed state the controller never stamped falls back to the
  // quota-blocked iteration that the records still prove.
  let mut blocked_iter: Option<(i64, String)> = None;
  if matches!(state.status, LoopStatus::Failed | LoopStatus::Blocked) {
    if let Some(reason) = &state.blocked_reason {
      blocked_iter = Some((state.blocked_iteration.unwrap_or(0), reason.clone()));
    } else if state.status == LoopStatus::Failed {
      for (run, outcome) in &terminal {
        if outcome == RunOutcomeKind::Success.as_str() {
          continue;
        }
        let position = run.sequence_ref.as_ref().map_or(0, |seq| seq.position);
        let (reason, _summary) = iteration_blocker(tree, child_id, &run.id, position, outcome)?;
        if let Some(reason) = reason {
          blocked_iter = Some((position, reason));
          break;
        }
      }
    }
  }
  let sentence = match state.status {
    LoopStatus::Completed if confirmed_check.is_some() => format!(
      "Improve loop ended at its target after {iteration_count} iteration(s): the check confirmed it, check report {}. Work branch {} {}.",
      confirmed_check.as_deref().unwrap_or(Path::new("")).display(),
      state.work_branch,
      if state.merge_back {
        format!("landed on {}", state.base_branch.as_deref().unwrap_or_default())
      } else {
        "is not merged back".to_string()
      }
    ),
    LoopStatus::Completed => format!(
      "Improve loop completed {iteration_count} iteration(s); work branch {} landed on {}.",
      state.work_branch,
      state.base_branch.as_deref().unwrap_or_default()
    ),
    LoopStatus::Failed | LoopStatus::Blocked if blocked_iter.is_some() => {
      let (iteration, reason) = blocked_iter.as_ref().expect("a blocked iteration is present");
      landing::blocked_loop_summary(*iteration, reason)
    }
    LoopStatus::Blocked => format!(
      "Improve loop ran {iteration_count} iteration(s) on branch {}; the goal is not proven and the sequence delivered no landing. Decide whether to land the branch, continue iterating, or close the task.",
      state.work_branch
    ),
    LoopStatus::Stopped => format!(
      "Improve loop stopped by user after {iteration_count} iteration(s); evidence retained on the loop's task, no further iterations will run."
    ),
    LoopStatus::Failed => "Improve loop failed.".to_string(),
    LoopStatus::Interrupted => {
      "Improve loop interrupted by a server restart; the loop is NOT resumed automatically."
        .to_string()
    }
    LoopStatus::Running => bail!("improve loop {loop_id} has the non-terminal status running"),
  };
  let mut summaries = Vec::new();
  let mut summarized = BTreeSet::new();
  for (run, _outcome) in &terminal {
    let Some(seq) = run.sequence_ref.as_ref() else { continue };
    if !summarized.insert(seq.position) {
      continue;
    }
    if blocked_iter.as_ref().is_some_and(|(iteration, _)| *iteration == seq.position) {
      continue;
    }
    let report_path = command::iteration_report_path(&loop_dir, seq.position);
    if !report_path.is_file() {
      // An iteration the loop never judged has no summary.
      continue;
    }
    let text = std::fs::read_to_string(&report_path)
      .with_context(|| format!("read {}", report_path.display()))?;
    summaries
      .push(take_chars(text.strip_prefix(RUNNER_FALLBACK_REPORT_MARKER).unwrap_or(&text), 500));
  }
  let detail = if summaries.is_empty() {
    String::new()
  } else {
    format!("\n\nIteration summaries:\n{}", summaries.join("\n\n"))
  };
  // The end error rides after the outcome sentence, before the iteration summaries, verbatim.
  let end_error_part = state
    .end_error
    .as_deref()
    .filter(|text| !text.is_empty())
    .map_or(String::new(), |text| format!(" {text}"));
  // A loop that ended at its target without a merge-back landed nothing.
  let landed =
    state.status == LoopStatus::Completed && (state.merge_back || confirmed_check.is_none());
  let base_to_land = state.base_branch.as_deref().filter(|_| landed);
  let landing = match base_to_land {
    Some(base) => {
      git::git_rev_parse(Path::new(&state.repo_path), &state.work_branch).await.map(|commit| {
        json!({
          "branch": charliebot_core::git::remote_ref(base),
          "commit": commit,
          (REPO_PATH_FIELD): state.repo_path,
        })
      })
    }
    None => None,
  };
  let mut result_refs = vec![format!("loop:{loop_id}")];
  if let Some(report) = &confirmed_check {
    result_refs.push(format!("{TARGET_CHECK_REF_PREFIX}{}", report.display()));
  }
  let evidence = json!({
    "summary": format!("[Improve loop {loop_id}] {sentence}{end_error_part}{detail}"),
    (RESULT_REFS): result_refs,
    (RUN_IDS): successful_ids,
    "review_run_ids": [],
    "landing": landing,
  });
  let outcome = match state.status {
    LoopStatus::Completed => SequenceCloseOutcome::Completed,
    LoopStatus::Blocked => SequenceCloseOutcome::Blocked,
    LoopStatus::Failed | LoopStatus::Interrupted => SequenceCloseOutcome::Failed,
    LoopStatus::Stopped => SequenceCloseOutcome::Cancelled,
    LoopStatus::Running => bail!("improve loop {loop_id} has the non-terminal status running"),
  };
  Ok((outcome, evidence))
}
