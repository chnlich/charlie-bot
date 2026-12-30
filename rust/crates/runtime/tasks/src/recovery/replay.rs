//! The follow-up replay of a boot pass and the repair of a terminal run's end metadata. Each step
//! is idempotent, so a repeated pass lands nothing twice.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, anyhow, bail};
use charliebot_agents::runs::run_alive_probe;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::run_gate;
use charliebot_agents::transport::turn_weight;
use charliebot_agents::transport::{identity, recovery as transport_recovery};
use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use charliebot_services::StartupStop;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::hooks::ReattachHold;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskType, UtcDateTime};
use charliebot_store::run_records::{
  RAW_LOG_NAME, RunKind, RunOutcome, RunOutcomeKind, RunRecord, run_not_found_in_task_text,
};
use charliebot_store::{StoreError, StoreResult};
use serde_json::Value;
use tokio::sync::oneshot::Receiver;

use super::shared::{
  PassCounters, controller_for_sequence, log_slow_recovery_step, sequence_tree, to_utc,
};
use crate::conditions_check;
use crate::dispatch::{self};
#[cfg(feature = "test-hooks")]
use crate::execution::RunEndPoint;
use crate::execution::{
  ResumeWait, ReviewSpawnOutcome, TaskExecutionAdapter, WorkerResume, is_out_of_space_error,
  replayed_reboot_cut,
};
use crate::later_run::{EndSource, replay_skips};
use crate::master_queue::SessionCallbacks;
use crate::master_run::{self, is_stop_return};
use crate::master_state::{
  MasterResumeRecord, MasterResumeRequest, ResumeLiveness, TaskRunBinding, TaskSpawnCallback,
};
use crate::spawner_prompt;

/// Whether this boot serves a run's follow-up from the last completed pass instead of re-running
/// it.
///
/// That pass replayed every run that ended before it started and completed every step, and each
/// follow-up lands its effects through stable ids. Two cases then have nothing to land again. A
/// manager turn that is not the session's newest run answers without acting: the owner-close
/// recheck returns an empty verdict for every run a later run supersedes. A worker or review run of
/// a task that is no longer open meets the completion refusal before any blocker check, so its
/// delivery line is the only write. The session's newest run keeps its full follow-up, because a
/// close request that arrived after it ended is actionable only there, and an open task's worker
/// run keeps its own.
pub(super) fn served_by_completed_pass(
  completed_before: Option<UtcDateTime>,
  run: &RunRecord,
  newest_run_id: Option<&str>,
  task_open: bool,
) -> bool {
  let ended_before_pass = completed_before
    .is_some_and(|pass_started| run.ended_at.is_some_and(|ended| ended < pass_started));
  ended_before_pass
    && newest_run_id != Some(run.id.as_str())
    && (run.kind == RunKind::ManagerTurn || !task_open)
}

/// Replay the session's ended runs.
///
/// `list_runs` lists the run records. The replay calls it after it read the outcomes and the open run
/// ends, so each record and the list are at least as new as the outcome it judges. A run whose end is
/// open in this process is left to that end, which writes its record, continues it or reports it.
///
/// Each follow-up (`task_execution._replay_followups`) is idempotent, so a repeated pass lands
/// nothing twice: its effects carry stable ids, and a cold-read retry registers only for the newest
/// failed attempt of an open task (`after_cold_read_run`).
///
/// `completed_before` is the start of the last pass that completed every step for this session. A
/// run that ended before it had its follow-up applied there, and [`served_by_completed_pass`] names
/// the runs whose follow-up has nothing left to land: this boot serves those and replays the rest.
/// The step still runs, still counts every run it serves, and still logs the line an implement or
/// cold-read delivery logs, so the walk's counters and log items are a full replay's.
pub async fn replay_followups(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  counters: &mut PassCounters,
  list_runs: impl FnOnce() -> StoreResult<Vec<RunRecord>>,
  completed_before: Option<UtcDateTime>,
  stop: Option<&StartupStop>,
) -> anyhow::Result<()> {
  let store = &features.store;
  let Some(meta) = store.load_meta(session_id).await? else {
    return Ok(());
  };
  #[cfg(feature = "test-hooks")]
  adapter.pause_at_run_end_for_test(session_id, RunEndPoint::ReplayBeforeFacts).await;
  // Every run's outcome comes from this snapshot, taken where `_replay_followups` loads its event
  // list. A follow-up that lands a later run's fact does not change that run's replay.
  let Some(node_facts) = (match stop {
    Some(stop) => store.node_facts_until(session_id, &mut || stop.is_cancelled())?,
    None => Some(store.node_facts(session_id)?),
  }) else {
    return Ok(());
  };
  let task_facts = node_facts.task()?;
  // The stop requests that decide whether a later run can still start, read where the replay reads
  // each run's outcome.
  let run_facts = store.run_facts(session_id)?;
  let completion = Arc::clone(&adapter.completion);
  // In this order: facts, open ends, records. An end opens before it writes its terminal fact and
  // closes after its last write.
  let open_ends = adapter.open_run_ends(session_id);
  let run_records = &list_runs()?;
  // The snapshot is in the listing's `(started_at, id)` order, so its last run is the session's
  // newest run.
  let newest_run_id = run_records.last().map(|run| run.id.as_str());
  let Some(review_facts) =
    replay_review_facts_until(run_records, &mut || stop.is_some_and(StartupStop::is_cancelled))
  else {
    return Ok(());
  };
  for run in run_records {
    if stop.is_some_and(StartupStop::is_cancelled) {
      return Ok(());
    }
    if store.skip_foreign_run(session_id, run)? {
      continue;
    }
    let outcome = task_facts.terminal_run_outcome(&run.id)?;
    if outcome.is_some() && open_ends.contains(&run.id) {
      continue;
    }
    // A terminal run whose end metadata write failed gets its ended_at and exit_code re-derived
    // from the raw log.
    if let Some(outcome) = outcome
      && run.ended_at.is_none()
    {
      repair_end_metadata(adapter, session_id, run, outcome).await?;
    }
    // `ended_at` without a terminal fact: the fact's sync rolled back after the record write. The
    // run did finish, so its finish is recorded again and the follow-up below replays once.
    let outcome = match outcome {
      Some(kind) => Some(kind),
      // The run finished after the facts were read: its own end follows it up.
      None
        if run.ended_at.is_some()
          && store.node_state(session_id)?.runs.terminal_outcome(&run.id)?.is_some() =>
      {
        continue;
      }
      None if run.ended_at.is_some() => restore_lost_finish(features, session_id, run).await?,
      None => None,
    };
    if let Some(sequence) = &run.sequence_ref {
      match controller_for_sequence(features, &sequence.kind) {
        None => {
          // The interrupted finish below handles a package that is gone. A
          // registered-but-unlaunched run would sit queued forever, so it lands an interrupted
          // finish.
          if outcome.is_none() && run.pid.is_none() {
            store
              .record_finish(session_id, &run.id, RunOutcome::new(RunOutcomeKind::Interrupted))
              .await?;
          }
          if outcome.is_some() || run.pid.is_none() {
            tracing::warn!(
              target: "charliebot_tasks",
              session_id,
              run_id = %run.id,
              owner_ref = %sequence.owner_ref,
              "sequence_run_without_controller"
            );
          }
        }
        Some(controller) => {
          let tree = sequence_tree(features, adapter)?;
          if controller
            .recover_run(session_id, run, outcome.map(RunOutcomeKind::as_str), &tree)
            .await?
          {
            counters.followups += 1;
          }
        }
      }
      continue;
    }
    let Some(outcome) = outcome else {
      continue;
    };
    if meta.profile != TaskProfile::Worker && run.kind != RunKind::ManagerTurn {
      continue;
    }
    if served_by_completed_pass(
      completed_before,
      run,
      newest_run_id,
      task_facts.task_state == "open",
    ) {
      counters.followups += 1;
      counters.replay_served += 1;
      if outcome == RunOutcomeKind::Success && run.kind == RunKind::Work {
        // The lines `after_run_finished` writes before it returns for these task types: a full
        // replay's items.
        match meta.task.as_ref().and_then(|task| task.task_type) {
          Some(TaskType::Implement) => {
            tracing::info!(target: "charliebot_tasks", session_id, run_id = %run.id, "worker_delivery_awaits_review");
          }
          Some(TaskType::ColdRead) => {
            tracing::info!(
              target: "charliebot_tasks",
              session_id,
              run_id = %run.id,
              "cold_read_delivery_awaits_report"
            );
          }
          _ => {}
        }
      }
      continue;
    }
    // A `master_done` lost to a rolled-back sync is written back from the copy the finish kept in
    // the run directory, so the turn's boundary and receipts read as they did.
    if meta.profile == TaskProfile::Manager && run.kind == RunKind::ManagerTurn {
      restore_master_done(features, session_id, run).await?;
    }
    if meta.profile == TaskProfile::Manager && run.kind == RunKind::ManagerTurn {
      // The durable write landed and the crash came before after_run_finished: the owner-close
      // recheck replays once.
      counters.followups += 1;
      match stop {
        Some(stop) => {
          let newest =
            newest_run_id.expect("a manager turn replays inside a session that holds it");
          if completion
            .recheck_close_requests_newest_until(session_id, &run.id, newest, stop)
            .await?
            .is_none()
          {
            return Ok(());
          }
        }
        None => {
          completion.recheck_close_requests(session_id, &run.id).await?;
        }
      }
      continue;
    }
    // An ended run that waits for a later run of its task, or that a later review supersedes, owes
    // no replayed report:
    // see `replay_skips`.
    if replay_skips(
      store,
      &meta,
      run,
      run_records,
      outcome,
      |id| task_facts.terminal_run_outcome(id),
      |id| run_facts.stop_requested(id, None),
    )? {
      continue;
    }
    // A continuation that a reboot cut reports through the chain of its live end, for every run kind.
    if let Some(stop) = replayed_reboot_cut(store, session_id, run)? {
      counters.followups += 1;
      adapter
        .after_worker_run(&meta, run, outcome.as_str(), Some(stop), EndSource::Recovered)
        .await?;
      continue;
    }
    let task_type = meta.task.as_ref().and_then(|task| task.task_type);
    if run.kind == RunKind::Work {
      counters.followups += 1;
      // A declared stop takes the worker's chain, as its live end does: that chain sends the blocker report and starts
      // no review and no delivery. `after_run_finished` runs first for the saved close requests.
      if outcome == RunOutcomeKind::Success
        && crate::worker_blocker::read_report(&store.run_dir(session_id, &run.id))?.is_some()
      {
        completion.after_run_finished(session_id, &run.id).await?;
        adapter.after_worker_run(&meta, run, outcome.as_str(), None, EndSource::Recovered).await?;
        continue;
      }
      if task_type == Some(TaskType::ColdRead) {
        // The execution layer owns a cold-read run's delivery, and `after_cold_read_run` decides
        // whether the attempt still takes a retry; the generic completion skips this task type. An
        // interrupted run reports through the generic failure entry, never the next-backend retry.
        match outcome {
          RunOutcomeKind::Success => {
            let follow_up_started = Instant::now();
            completion.after_run_finished(session_id, &run.id).await?;
            log_slow_recovery_step(session_id, "after_run_finished", follow_up_started);
            adapter.after_cold_read_run(&meta, run, outcome.as_str()).await?;
          }
          RunOutcomeKind::Failed => {
            adapter.after_cold_read_run(&meta, run, outcome.as_str()).await?;
          }
          RunOutcomeKind::Interrupted => {
            adapter.report_failure_to_parent(session_id, run, outcome.as_str(), None).await?;
          }
        }
        continue;
      }
      if outcome == RunOutcomeKind::Success {
        // The delivery can wait for the parent turn that it launches, so that wait is logged by
        // this step's name.
        let follow_up_started = Instant::now();
        completion.after_run_finished(session_id, &run.id).await?;
        log_slow_recovery_step(session_id, "after_run_finished", follow_up_started);
        // A declared blocker owns the run's end, as at the live end: no check and no review follow it.
        if adapter.report_declared_blocker_to_parent(&meta, run, EndSource::Recovered).await? {
          continue;
        }
        // The conditions check that the newest work run still owes: the worker's chain applies the live end's rule.
        if conditions_check::requires_check(meta.task.as_ref()).map_err(anyhow::Error::msg)?
          && review_facts.owes_review(task_facts.task_state == "open", run)
        {
          adapter
            .after_worker_run(&meta, run, outcome.as_str(), None, EndSource::Recovered)
            .await?;
        }
        // A registered review, a failed one included, takes its own follow-up in the review branch below.
        if meta.task.is_some()
          && spawner_prompt::reviewer_run_follows(meta.task.as_ref())
          && !run_records
            .iter()
            .any(|candidate| candidate.review_of_run_id.as_deref() == Some(run.id.as_str()))
          && completion.pause_delivery(session_id, &run.id)?.is_none()
          && review_facts.owes_review(task_facts.task_state == "open", run)
          && let ReviewSpawnOutcome::NoReviewer(reason) =
            adapter.maybe_spawn_review(session_id, run, None).await?
        {
          adapter.report_no_reviewer_to_parent(&meta, run, &reason, EndSource::Recovered).await?;
        }
        continue;
      }
      // A run that an outside SIGTERM stopped and that its continuation continues owns no follow-up
      // of its own: the live end leaves the parent to the continuation's end, and so does the
      // replay.
      let outside_stop_id = TaskExecutionAdapter::outside_stop_continuation_id(session_id, &run.id);
      if run_records.iter().any(|candidate| candidate.id == outside_stop_id) {
        continue;
      }
      // A failed run whose failover registered its retry already took its follow-up: replaying it
      // would report the parent alongside the retry. An operator's retry is not the follow-up, and
      // its record carries a caller-chosen id, so only the failover's own stable record skips the
      // report.
      let failover_retry_id = TaskExecutionAdapter::failover_retry_id(session_id, &run.id);
      if run_records.iter().any(|candidate| {
        candidate.retry_of_run_id.as_deref() == Some(run.id.as_str())
          && candidate.id == failover_retry_id
      }) {
        continue;
      }
      adapter.after_worker_run(&meta, run, outcome.as_str(), None, EndSource::Recovered).await?;
    } else if run.kind == RunKind::ConditionsCheck {
      counters.followups += 1;
      adapter.after_worker_run(&meta, run, outcome.as_str(), None, EndSource::Recovered).await?;
    } else if run.kind == RunKind::Review {
      counters.followups += 1;
      let failover_retry_id = TaskExecutionAdapter::failover_retry_id(session_id, &run.id);
      if run_records.iter().any(|candidate| {
        candidate.retry_of_run_id.as_deref() == Some(run.id.as_str())
          && candidate.id == failover_retry_id
      }) {
        continue;
      }
      adapter
        .after_review_run(
          &meta,
          run,
          outcome.as_str(),
          None,
          Vec::new(),
          true,
          EndSource::Recovered,
        )
        .await?;
    }
  }
  // Every follow-up has registered its review by now. A replay that crashed before a run's end
  // reached the worktree target removal, so the session's newest run gets it here.
  if let Some(newest) = run_records.last()
    && task_facts.terminal_run_outcome(&newest.id)?.is_some()
    && !open_ends.contains(&newest.id)
    && !store.skip_foreign_run(session_id, newest)?
  {
    adapter.remove_idle_worktree_target(session_id, newest).await;
  }
  Ok(())
}

#[derive(Default)]
pub(super) struct ReplayWorkFacts {
  count: usize,
  unstarted_count: usize,
  latest_started_at: Option<UtcDateTime>,
}

#[derive(Default)]
pub(super) struct ReplayReviewFacts<'a> {
  work_count: usize,
  unstarted_work_count: usize,
  work_by_id: HashMap<&'a str, ReplayWorkFacts>,
  latest_started_work: Option<(UtcDateTime, &'a str)>,
  second_latest_started_work: Option<(UtcDateTime, &'a str)>,
}

impl ReplayReviewFacts<'_> {
  /// Whether the startup replay owes a successful implement work run its review
  /// (`_replay_owes_review`). The live finish path's verdict, re-derived: the task is still open, and
  /// no other work run followed this one. A work run with no `started_at` followed too, since the
  /// live path read its reservation as a pause.
  pub(super) fn owes_review(&self, task_open: bool, run: &RunRecord) -> bool {
    if !task_open {
      return false;
    }
    let own = self.work_by_id.get(run.id.as_str());
    let own_work_count = own.map_or(0, |facts| facts.count);
    let Some(started_at) = run.started_at else {
      return self.work_count == own_work_count;
    };
    let own_unstarted_count = own.map_or(0, |facts| facts.unstarted_count);
    if self.unstarted_work_count > own_unstarted_count {
      return false;
    }
    let latest_other = if self.latest_started_work.is_some_and(|latest| latest.1 == run.id) {
      self.second_latest_started_work
    } else {
      self.latest_started_work
    };
    if latest_other.is_some_and(|latest| latest > (started_at, run.id.as_str())) {
      return false;
    }
    true
  }
}

pub(super) fn replay_review_facts_until<'a>(
  run_records: &'a [RunRecord],
  should_stop: &mut impl FnMut() -> bool,
) -> Option<ReplayReviewFacts<'a>> {
  let mut facts = ReplayReviewFacts::default();
  for run in run_records {
    if should_stop() {
      return None;
    }
    if run.kind != RunKind::Work {
      continue;
    }
    facts.work_count += 1;
    let by_id = facts.work_by_id.entry(run.id.as_str()).or_default();
    by_id.count += 1;
    if let Some(started_at) = run.started_at {
      if by_id.latest_started_at.is_none_or(|latest| latest < started_at) {
        by_id.latest_started_at = Some(started_at);
      }
    } else {
      facts.unstarted_work_count += 1;
      by_id.unstarted_count += 1;
    }
  }
  if should_stop() {
    return None;
  }
  for (run_id, by_id) in &facts.work_by_id {
    if should_stop() {
      return None;
    }
    let Some(started_at) = by_id.latest_started_at else {
      continue;
    };
    let latest = (started_at, *run_id);
    if facts.latest_started_work.is_none_or(|current| current < latest) {
      facts.second_latest_started_work = facts.latest_started_work;
      facts.latest_started_work = Some(latest);
    } else if facts.second_latest_started_work.is_none_or(|current| current < latest) {
      facts.second_latest_started_work = Some(latest);
    }
  }
  if should_stop() {
    return None;
  }
  Some(facts)
}

/// The reattach hold of a live run's process: its backend lifecycle reserves the login the process
/// already uses, read from the process's environment. The lifecycle is the one of the member the
/// run's process runs on, as the resume resolves it. A run whose backend names no lifecycle that
/// takes one — or whose backend the config no longer resolves — follows without a hold.
pub(super) fn reattach_hold(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
  meta: &SessionMetadata,
  run: &RunRecord,
) -> ReattachHold {
  let Some(pid) = run.pid else {
    return ReattachHold::none();
  };
  let hold = || -> anyhow::Result<ReattachHold> {
    let cfg = features.config.get().context("reading the configuration for a re-attach hold")?;
    let option = adapter.resolve_reattached_run_backend(&cfg, meta, run)?;
    let lifecycle = features.hooks.lifecycle_for(&option.backend_type)?;
    Ok(lifecycle.reattach_hold(&cfg, pid, &run.id, meta.improve_host().is_some()))
  }();
  match hold {
    Ok(hold) => hold,
    Err(error) => {
      tracing::warn!(
        target: "charliebot_tasks",
        run_id = %run.id,
        pid,
        error = %error,
        "task_recovery_reattach_hold_skipped"
      );
      ReattachHold::none()
    }
  }
}

/// `resume_run`'s checks and enqueue. True when a follow task took over the registered pair: the
/// manager follow's tracker, or a worker follow task that `wait` lets the call return before, releases
/// it when the follow ends. `wait` decides only a worker run's return; a manager's call returns once
/// its turn is queued.
pub(super) async fn resume_run_checked(
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  run_id: &str,
  is_alive: Option<ResumeLiveness>,
  hold: ReattachHold,
  wait: ResumeWait,
) -> anyhow::Result<bool> {
  #[cfg(feature = "test-hooks")]
  adapter.fail_if_injected_for_test(session_id)?;
  let store = &adapter.features.store;
  let run = store
    .read_run_sync(session_id, run_id)?
    .ok_or_else(|| StoreError::not_found(run_not_found_in_task_text(run_id, session_id)))?;
  let (Some(pid), Some(pid_start)) = (run.pid, run.pid_start.clone()) else {
    bail!("run {run_id} records no launched process identity; nothing to re-attach");
  };
  if store.run_has_terminal_outcome(session_id, run_id)? {
    return Ok(false);
  }
  let recorded_start = pid_start.clone();
  let is_alive = match is_alive {
    Some(is_alive) => is_alive,
    None => {
      let boot =
        identity::read_host_boot_time().context("reading the host boot time for a re-attach")?;
      let probe = run_alive_probe(
        Some(pid),
        Some(pid_start),
        run.started_at.map(UtcDateTime::into_inner),
        boot,
      );
      Arc::new(probe) as ResumeLiveness
    }
  };
  let meta = store
    .load_meta(session_id)
    .await?
    .ok_or_else(|| StoreError::not_found(format!("task {session_id} not found")))?;
  let live = is_alive();
  // A process that is no longer live ended unseen: the recovery pass drains it and settles its end.
  let source = if live { EndSource::Observed } else { EndSource::Recovered };
  let ended_at = if live {
    dispatch::note_run_liveness(store, session_id, &run).await;
    None
  } else {
    // The drain rule: the process ended unseen, so its end time is the raw log's last write.
    let raw_path = store.run_dir(session_id, run_id).join(RAW_LOG_NAME);
    transport_recovery::raw_completion_time(&raw_path).map(to_utc).transpose()?
  };
  let cfg = adapter.features.config.get().context("reading the configuration for a re-attach")?;
  // The process, live or drained, ran on the member its session recorded for the turn, so the
  // resume keeps that member's login. A run the restart launches anew takes the pool's present pick
  // instead, in the launch path.
  let option = match adapter.resolve_reattached_run_backend(&cfg, &meta, &run) {
    Ok(option) => option,
    Err(error) => {
      adapter.land_resume_refusal(&meta, &run, &error, &is_alive).await?;
      turn_weight::reset(&SessionCgroupConfig::from_config(&cfg), session_id);
      return Ok(false);
    }
  };
  // A server that ended mid-launch left the process stopped at the spawn gate, and only this re-attach can resume it.
  if live {
    run_gate::resume_if_held(pid, &recorded_start)
      .with_context(|| format!("resuming the held process of run {run_id}"))?;
  }
  if meta.profile == TaskProfile::Worker
    && crate::prompts::WORKER_KINDS.contains(&run.kind.as_str())
  {
    let resume = WorkerResume { meta, run, option, is_alive, ended_at, source };
    return adapter.resume_worker_run(resume, hold, wait).await;
  }
  if meta.profile != TaskProfile::Manager || run.kind != RunKind::ManagerTurn {
    bail!(
      "run {run_id} (profile={}, kind={}) has no resume adapter",
      meta.profile.as_str(),
      run.kind.as_str()
    );
  }
  let receiver = enqueue_manager_resume(adapter, &meta, &run, &option, is_alive, ended_at).await?;
  track_manager_follow(adapter, session_id, run_id, receiver, hold);
  Ok(true)
}

/// The spawn callback of a re-attached manager turn. The follow's relay runs the turn on another
/// login as a new process of the same run, so its launch is recorded like a fresh turn's: a later
/// restart re-attaches to that process, not the one the follow replaced.
pub(super) fn resume_spawn_callback(
  features: Arc<FeatureContext>,
  session_id: String,
  run_id: String,
) -> TaskSpawnCallback {
  Arc::new(move |pid, pid_start| {
    let features = Arc::clone(&features);
    let session_id = session_id.clone();
    let run_id = run_id.clone();
    Box::pin(async move {
      let pid_start =
        pid_start.ok_or_else(|| anyhow!("run {run_id} spawned without a pinned pid_start"))?;
      features.store.record_launch(&session_id, &run_id, pid, &pid_start).await?;
      Ok(())
    })
  })
}

/// Hands a live or drained manager turn to the per-session queue. The queue's consumer runs the
/// follow before any queued turn spawns, and resolves the returned receiver with the turn's result.
pub(super) async fn enqueue_manager_resume(
  adapter: &TaskExecutionAdapter,
  meta: &SessionMetadata,
  run: &RunRecord,
  option: &BackendOption,
  is_alive: ResumeLiveness,
  ended_at: Option<UtcDateTime>,
) -> anyhow::Result<Receiver<anyhow::Result<Option<String>>>> {
  let session_id = meta.id.as_str();
  let transport_dir = adapter.features.store.run_dir(session_id, &run.id);
  let raw_log = transport_dir.join(RAW_LOG_NAME);
  let started_at = run.started_at.with_context(|| {
    format!("run {} records a process but no started_at; nothing to re-attach", run.id)
  })?;
  let (Some(pid), Some(pid_start)) = (run.pid, run.pid_start.clone()) else {
    bail!("run {} records no launched process identity; nothing to re-attach", run.id);
  };
  let callbacks: SessionCallbacks = adapter.turn_callbacks();
  let on_task_spawn =
    resume_spawn_callback(Arc::clone(&adapter.features), session_id.to_string(), run.id.clone());
  let on_task_finish =
    adapter.manager_finish_recorder(meta, &run.id, option, raw_log.clone(), ended_at);
  let cfg = adapter.features.config.get().context("reading the configuration for a re-attach")?;
  let extra_env = adapter.child_env(session_id, &run.id, &meta.name, run)?;
  let receiver = adapter
    .queue
    .enqueue_master_resume(MasterResumeRequest {
      cfg,
      session_meta: meta.clone(),
      record: MasterResumeRecord {
        pid: Some(pid),
        pid_start: Some(pid_start),
        started_at,
        raw_log,
        native_session_id: run.native_session_id.clone(),
        // A resumed turn records no input ids: its MasterRunRecord is built without them, and
        // master_done input ids are set only when the item has them.
        user_event_ids: Vec::new(),
      },
      callbacks,
      is_alive,
      task_run: TaskRunBinding {
        session_id: session_id.to_string(),
        run_id: run.id.clone(),
        transport_dir,
        fresh_native_context: false,
      },
      on_task_spawn,
      on_task_finish,
      extra_env: Some(extra_env),
      backend_option: option.clone(),
    })
    .await?;
  Ok(receiver)
}

/// Release a manager follow's registry pair when the queue resolves it, and hand an out-of-space
/// failure to the end-landing retry. The follow is never awaited: the boot pass must not wait on
/// the queue.
pub(super) fn track_manager_follow(
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  run_id: &str,
  receiver: Receiver<anyhow::Result<Option<String>>>,
  hold: ReattachHold,
) {
  let adapter = adapter.clone();
  let session_id = session_id.to_string();
  let run_id = run_id.to_string();
  tokio::spawn(async move {
    // The reattach hold lasts until the follow's result arrives, like the reservation's own bound.
    let _hold = hold;
    let result = receiver.await;
    adapter
      .recovery
      .resume_follows
      .lock()
      .expect("resume follow set is not poisoned")
      .remove(&(session_id.clone(), run_id.clone()));
    match result {
      Ok(Ok(_)) => {}
      Ok(Err(error)) => {
        if !is_stop_return(&error) {
          land_manager_resume_failure(&adapter, &session_id, &run_id, &error).await;
        }
        if is_out_of_space_error(error.as_ref()) {
          adapter.start_run_end_landing_retry(&session_id, Some(&run_id));
        }
      }
      Err(_) => tracing::error!(
        target: "charliebot_tasks",
        session_id,
        run_id,
        "manager_resume_follow_dropped"
      ),
    }
  });
}

/// Land a manager resume's error as its turn's end, the way a first launch lands the same failure:
/// a failed end record, the "Turn failed" notice and the node's pending inputs. A run that already
/// ended keeps its record.
pub(super) async fn land_manager_resume_failure(
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  run_id: &str,
  error: &anyhow::Error,
) {
  let store = &adapter.features.store;
  let landing = async {
    if store.run_has_terminal_outcome(session_id, run_id)? {
      return Ok(());
    }
    let Some(meta) = store.load_meta(session_id).await? else { return Ok(()) };
    let Some(run) = store.read_run_sync(session_id, run_id)? else { return Ok(()) };
    adapter.land_launch_failure(&meta, &run, error, "RuntimeError").await;
    Ok::<(), anyhow::Error>(())
  }
  .await;
  if let Err(landing_error) = landing {
    tracing::error!(
      target: "charliebot_tasks",
      session_id,
      run_id,
      error = %landing_error,
      "manager_resume_failure_landing_failed"
    );
  }
}

/// Record a run's finish again when its record carries `ended_at` but its terminal fact is gone: the
/// fact's sync rolled back after the record write. The restored fact makes the run terminal, so the
/// replay's follow-up below delivers once through the same stable ids.
async fn restore_lost_finish(
  features: &Arc<FeatureContext>,
  session_id: &str,
  run: &RunRecord,
) -> anyhow::Result<Option<RunOutcomeKind>> {
  let store = &features.store;
  let kind =
    if run.exit_code == Some(0) { RunOutcomeKind::Success } else { RunOutcomeKind::Failed };
  let mut outcome = RunOutcome::new(kind);
  outcome.exit_code = run.exit_code;
  outcome.ended_at = run.ended_at;
  outcome.error = run.error.clone();
  store.record_finish(session_id, &run.id, outcome).await?;
  Ok(store.node_state(session_id)?.runs.terminal_outcome(&run.id)?)
}

/// Write a manager turn's `master_done` back when the fact is gone but the run finished: the finish
/// recorder keeps the event in the run directory, so the restore appends that same event. The check
/// repeats under the control lock, so a finish that lands the fact meanwhile is not written twice.
async fn restore_master_done(
  features: &Arc<FeatureContext>,
  session_id: &str,
  run: &RunRecord,
) -> anyhow::Result<()> {
  let store = &features.store;
  // The kept file is read first: a run without one has nothing to restore, and the fact lookup below
  // walks the history.
  let path = store.run_dir(session_id, &run.id).join(crate::prompts::DONE_EVENT_FILENAME);
  let text = match std::fs::read_to_string(&path) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
    Err(error) => {
      return Err(anyhow!("reading the kept done event {}: {error}", path.display()));
    }
  };
  let has_done = || -> anyhow::Result<bool> {
    Ok(!store.run_turn_facts_sync(session_id, &run.id, &[event_types::MASTER_DONE])?.is_empty())
  };
  if has_done()? {
    return Ok(());
  }
  let event: Value = serde_json::from_str(&text)
    .map_err(|error| anyhow!("the kept done event {} does not parse: {error}", path.display()))?;
  let guard = store.control_lock().await;
  if has_done()? {
    guard.release().await?;
    return Ok(());
  }
  store.append_chat_event_locked(&guard, session_id, event)?;
  guard.release().await?;
  Ok(())
}

/// Land a terminal run's end metadata from its raw log (`repair_end_metadata`). The terminal fact
/// is authoritative; the write fills only the empty fields.
pub async fn repair_end_metadata(
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  run: &RunRecord,
  outcome: RunOutcomeKind,
) -> anyhow::Result<()> {
  let raw_path = adapter.features.store.run_dir(session_id, &run.id).join(RAW_LOG_NAME);
  let ended_at = transport_recovery::raw_completion_time(&raw_path).map(to_utc).transpose()?;
  let mut exit_code = -1;
  if raw_path.is_file() {
    let cfg =
      adapter.features.config.get().context("reading the configuration for a metadata repair")?;
    let meta = adapter.features.store.get_session(session_id).await?.with_context(|| {
      format!("run {} repairs end metadata but session {session_id} has no metadata", run.id)
    })?;
    let option = adapter.resolve_run_backend(&cfg, &meta, run)?;
    let log_dir = raw_path.parent().context("run raw log has no parent directory")?;
    let translate = master_run::build_fresh_translate(
      &adapter.features,
      &cfg,
      Some(&option),
      &meta,
      run.kind,
      &run.id,
      log_dir,
    )?;
    let (_, _, scanned) = transport_recovery::scan_result_exit(&raw_path, translate)?;
    exit_code = scanned;
  }
  let mut finish = RunOutcome::new(outcome);
  finish.exit_code = Some(exit_code);
  finish.ended_at = ended_at;
  adapter.dispatch.finish_run(session_id, &run.id, finish).await?;
  Ok(())
}
