//! Once the port opens, drain every unseen exit before replaying any history. Nodes with inputs
//! or queued runs then take their own launch steps first. Other nodes replay last.
//!
//! Each step consumes its work under the control lock or applies it under a stable id, so a launch
//! that a live message for the same session already served lands nothing twice. The pass writes its
//! marker only after every launch ends. A server that stops before the port, or during the
//! launches, leaves the marker unwritten, and the next boot repeats the pass as it does after a
//! crash.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use charliebot_services::StartupStop;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::boot_proof::{BootProof, SkipProofRow};
use charliebot_store::metadata::UtcDateTime;

use super::replay::replay_followups_with_records;
use super::shared::{NodePassTimer, PassCounters, PassSteps, StepTotals, blocking_batch};
use crate::execution::{TaskExecutionAdapter, is_out_of_space_error};

/// A node whose launch steps wait for the port: the walk ran its state steps and found the node's
/// pass open. `dead_runs` are the node's runs whose process ended unseen; the launch drains each
/// one once the port is open.
pub(crate) struct DeferredLaunch {
  pub(crate) session_id: String,
  pub(crate) completed_before: Option<UtcDateTime>,
  /// The task is closed, every run has ended, and neither its log nor its metadata changed since the last completed
  /// pass, so its replay dispatches nothing and waits for the first session list (`startup_deferral`).
  pub(crate) quiet: bool,
  pub(crate) dead_runs: Vec<String>,
}

/// What the walk leaves for the launches: the counters, the nodes to launch, and the inputs of the
/// marker. `walk` is the walk's own time, and `walk_done` the instant it ended, so the launches can
/// report how long they waited for the port.
pub(crate) struct PassTail {
  pub(crate) home: PathBuf,
  pub(crate) started_at: UtcDateTime,
  pub(crate) walk: Duration,
  pub(crate) walk_done: Instant,
  pub(crate) counters: PassCounters,
  pub(crate) launches: Vec<DeferredLaunch>,
  pub(crate) failed_sessions: BTreeSet<String>,
  pub(crate) proven_skips: Vec<SkipProofRow>,
  /// The report recipients that no node pass covers, scanned once the port is open.
  pub(crate) recipients: Vec<String>,
}

/// What the recipient scans read and seal: the recipients scanned, their log bytes and their
/// checkpoint bytes.
#[derive(Default)]
struct RecipientScans {
  count: usize,
  read_bytes: u64,
  checkpoint_bytes: u64,
}

/// Scans and seals the report recipients, so the report checks of the launch steps read each one's
/// facts from its seal. A recipient that no scan seals is read whole by the check that needs it,
/// and that check meets any error there. `None` when the stop request ends the scans.
async fn scan_recipients(
  features: &Arc<FeatureContext>,
  recipients: Vec<String>,
  stop: &StartupStop,
) -> anyhow::Result<Option<RecipientScans>> {
  let costs: Vec<u64> = recipients
    .iter()
    .map(|recipient| {
      std::fs::metadata(features.store.chat_events_path(recipient))
        .map_or(0, |metadata| metadata.len())
    })
    .collect();
  let scan_features = Arc::clone(features);
  let (recipients, scans) =
    blocking_batch("recovery_recipient_scan", recipients, Some(costs), stop, move |recipient| {
      scan_features.store.scan_live_facts(recipient)
    })
    .await?;
  let Some(scans) = scans else {
    return Ok(None);
  };
  let mut totals = RecipientScans { count: recipients.len(), ..RecipientScans::default() };
  for (recipient, scan) in recipients.iter().zip(scans) {
    let sealed = scan.and_then(|scan| {
      scan.map_or(Ok(false), |scan| {
        totals.read_bytes += scan.read_bytes();
        totals.checkpoint_bytes += scan.checkpoint_bytes();
        features.store.seal_scanned_facts(recipient, &scan)
      })
    });
    if let Err(error) = sealed {
      tracing::warn!(
        target: "charliebot_tasks",
        session_id = %recipient,
        error = %error,
        "task_recovery_recipient_scan_failed"
      );
    }
  }
  Ok(Some(totals))
}

/// Runs the launches of a pass, then writes its marker, closes its lifecycle pass and writes its
/// skip proof. A node whose launch fails is recorded the way the walk records a failed state pass.
/// A stop request ends the launches before the next node, and then nothing is written: the marker
/// stays unwritten and the lifecycle pass stays open, so the next boot repeats the pass.
pub(crate) async fn run(
  adapter: &TaskExecutionAdapter,
  tail: PassTail,
) -> anyhow::Result<PassCounters> {
  let features = Arc::clone(&adapter.features);
  let stop = features.services.startup_stop.clone();
  let PassTail {
    home,
    started_at,
    walk,
    walk_done,
    mut counters,
    launches,
    mut failed_sessions,
    proven_skips,
    recipients,
  } = tail;
  // The launches start once the port is open, so the time since the walk ended is the wait for the
  // port.
  let port_wait = walk_done.elapsed();
  let launch_started = Instant::now();
  let mut launch_steps = StepTotals::default();
  let launch_nodes = launches.len();
  let mut ready = Vec::with_capacity(launch_nodes);
  for launch in launches {
    if stop.is_cancelled() {
      return Ok(counters);
    }
    if !launch.dead_runs.is_empty() {
      let mut timer = NodePassTimer::start(&features.store, launch.session_id.clone());
      let result = charliebot_store::hold_tree_index_age(drain_runs(
        adapter,
        &launch.session_id,
        &launch.dead_runs,
        &mut counters,
        &mut timer.steps,
      ))
      .await;
      launch_steps.add(&timer.steps);
      if let Err(error) = result {
        record_pass_failure(adapter, &launch.session_id, error, &mut failed_sessions)?;
        continue;
      }
    }
    ready.push(launch);
  }
  if stop.is_cancelled() {
    return Ok(counters);
  }
  // Seal report recipients after drains, which can themselves deliver child reports.
  let recipient_started = Instant::now();
  let Some(recipient_scans) = scan_recipients(&features, recipients, &stop).await? else {
    return Ok(counters);
  };
  let recipient_scan_ms = recipient_started.elapsed().as_millis() as u64;
  let mut history = Vec::new();
  let mut waiting = Vec::new();
  let mut quiet = Vec::new();
  for launch in ready {
    if stop.is_cancelled() {
      return Ok(counters);
    }
    if launch.quiet {
      quiet.push(launch);
      continue;
    }
    match has_waiting_work(adapter, &launch.session_id) {
      Ok(true) => waiting.push(launch),
      Ok(false) => history.push(launch),
      Err(error) => record_pass_failure(adapter, &launch.session_id, error, &mut failed_sessions)?,
    }
  }
  let mut quiet_wait_ms = 0;
  let quiet_nodes = quiet.len();
  let mut ordered: Vec<(DeferredLaunch, bool)> =
    waiting.into_iter().chain(history).map(|launch| (launch, false)).collect();
  ordered.extend(quiet.into_iter().enumerate().map(|(index, launch)| (launch, index == 0)));
  for (launch, first_quiet) in ordered {
    if stop.is_cancelled() {
      return Ok(counters);
    }
    if first_quiet && features.services.port_is_open() {
      // The landing reads held for the launches can dispatch, so they are released before the wait.
      crate::deferred_landing::release_after_launches(Arc::new(adapter.clone()));
      let wait_started = Instant::now();
      if !features.services.wait_deferred_reads().await {
        return Ok(counters);
      }
      quiet_wait_ms = wait_started.elapsed().as_millis() as u64;
    }
    let mut timer = NodePassTimer::start(&features.store, launch.session_id.clone());
    // The walk's reads hold the index's age, so the index it built serves every node of the pass.
    // The launch holds it too, per node, so a launch after the port does not rebuild an index that
    // has aged past its TTL. It holds no aggregator builds: after the port a live subscriber may be
    // waiting on a session's stream deltas.
    let result = charliebot_store::hold_tree_index_age(reconcile_node_launch(
      &features,
      adapter,
      &launch.session_id,
      &mut counters,
      launch.completed_before,
      &mut timer.steps,
    ))
    .await;
    launch_steps.add(&timer.steps);
    if let Err(error) = result {
      record_pass_failure(adapter, &launch.session_id, error, &mut failed_sessions)?;
    }
  }
  if stop.is_cancelled() {
    return Ok(counters);
  }
  let launch_ms = launch_started.elapsed().as_millis() as u64;
  // The marker advances for every node that the pass completed. A node that failed with another
  // error stays in `failed_sessions`, so the next boot runs its full pass again. A refused node
  // stays in the refused set, which the next boot skips.
  adapter.write_pass_marker(&home, started_at, &failed_sessions)?;
  match features.store.end_boot_lifecycle_pass() {
    Ok(carried) => {
      if let Err(error) = BootProof::write(&home, &proven_skips, &carried) {
        tracing::warn!(target: "charliebot_tasks", error = %error, "skip_proof_write_failed");
      }
    }
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", error = %error, "skip_proof_close_failed")
    }
  }
  let (launch_step_ms, launch_step_file_reads, launch_step_file_read_bytes) = launch_steps.texts();
  tracing::info!(
    target: "charliebot_tasks",
    nodes = launch_nodes,
    launch_ms,
    quiet_nodes,
    quiet_wait_ms,
    launch_step_ms = %launch_step_ms,
    file_read_scope = "store",
    launch_step_file_reads = %launch_step_file_reads,
    launch_step_file_read_bytes = %launch_step_file_read_bytes,
    replay_served = counters.replay_served,
    recipient_fact_scans = recipient_scans.count,
    recipient_scan_ms,
    recipient_fact_scan_bytes = recipient_scans.read_bytes,
    recipient_fact_checkpoint_bytes = recipient_scans.checkpoint_bytes,
    "task_tree_launch_phases"
  );
  log_pass_done(&counters, walk, port_wait, features.store.foreign_run_count());
  Ok(counters)
}

/// Logs `task_tree_recovery_done`: the counters of a pass that ran to its end, the walk's time
/// (`elapsed_ms`), the time the launches waited for the port (`port_wait_ms`, zero when no launch
/// waited), and the runs another home launched that the pass left alone (`foreign_runs`).
pub(crate) fn log_pass_done(
  counters: &PassCounters,
  walk: Duration,
  port_wait: Duration,
  foreign_runs: usize,
) {
  tracing::info!(
    target: "charliebot_tasks",
    elapsed_ms = walk.as_millis() as u64,
    port_wait_ms = port_wait.as_millis() as u64,
    foreign_runs,
    nodes = counters.nodes,
    resumed = counters.resumed,
    drained = counters.drained,
    followups = counters.followups,
    full = counters.full,
    skipped = counters.skipped,
    marker = ?counters.marker,
    keep_reasons = ?counters.keep_reasons,
    "task_tree_recovery_done"
  );
}

/// Classify after drains so a manager's receipts and a child's report count. This is only a
/// scheduling hint. Dispatch reads the inputs again under its usual claim protocol.
fn has_waiting_work(adapter: &TaskExecutionAdapter, session_id: &str) -> anyhow::Result<bool> {
  let store = &adapter.features.store;
  let facts = store.node_state(session_id)?;
  if facts.task_state()? != "open" {
    return Ok(false);
  }
  let _lists = store.hold_session_run_lists(session_id);
  if !adapter.dispatch.pending_inputs(session_id)?.is_empty() {
    return Ok(true);
  }
  for run in store.list_run_records_sync(session_id)? {
    if run.pid.is_none()
      && !facts.runs.stop_requested(&run.id, None)
      && facts.runs.terminal_outcome(&run.id)?.is_none()
    {
      return Ok(true);
    }
  }
  Ok(false)
}

pub(super) async fn drain_runs(
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  dead_runs: &[String],
  counters: &mut PassCounters,
  steps: &mut PassSteps<'_>,
) -> anyhow::Result<()> {
  for run_id in dead_runs {
    if adapter.features.services.startup_stop.is_cancelled() {
      break;
    }
    drain_dead_run(adapter, session_id, run_id, counters, steps).await?;
  }
  Ok(())
}

/// Replay before dispatch on this node. Manager replay restores receipts and checks the newest
/// turn for close requests. Worker replay can schedule a review or retry, and sequence controllers
/// recover queued runs before held-run adoption.
pub(crate) async fn reconcile_node_launch(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  counters: &mut PassCounters,
  completed_before: Option<UtcDateTime>,
  steps: &mut PassSteps<'_>,
) -> anyhow::Result<()> {
  let run_records = features.store.list_run_records_sync(session_id)?;
  steps.end("list_run_records");
  // The replay takes the startup stop, so a stop request ends it.
  replay_followups_with_records(
    features,
    adapter,
    session_id,
    counters,
    &run_records,
    completed_before,
    Some(&features.services.startup_stop),
  )
  .await?;
  steps.end("replay_followups");
  if features.services.startup_stop.is_cancelled() {
    return Ok(());
  }
  adapter.dispatch.recover_pending_reports(session_id).await?;
  steps.end("recover_pending_reports");
  adapter.dispatch.dispatch_pending(session_id).await?;
  steps.end("dispatch_pending");
  // The held-run pass starts the awaited runs that a restart left held; the pass's next round finds
  // them.
  adapter.adopt_held_runs(session_id)?;
  steps.end("adopt_held_runs");
  Ok(())
}

/// Drains one dead run: its process ended unseen, so the resume lands the run's outcome from its
/// raw log. `resume_drained_run` returns once the run's follow has started: a manager follow is
/// queued on the session queue, and a worker follow runs in its own task, which the resume waits on
/// only until it has begun. Either way the drain never waits for an agent turn to end. A run that
/// already has a terminal outcome takes no second follow. A stop before this step leaves the marker
/// unwritten, so the next boot finds the run dead again.
async fn drain_dead_run(
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  run_id: &str,
  counters: &mut PassCounters,
  steps: &mut PassSteps<'_>,
) -> anyhow::Result<()> {
  counters.drained += 1;
  tracing::warn!(target: "charliebot_tasks", session_id, run_id, "task_recovery_drain");
  let drain_started = Instant::now();
  adapter.resume_drained_run(session_id, run_id).await?;
  let elapsed_ms = drain_started.elapsed().as_millis() as u64;
  tracing::info!(target: "charliebot_tasks", session_id, run_id, elapsed_ms, "task_recovery_drained");
  steps.end("drain_resume_run");
  Ok(())
}

/// Records one node's failed pass. An upstream refusal goes to the refused set, which the next boot
/// skips; any other failure takes a full pass on the next boot. An out-of-space failure enters the
/// end-landing retry.
pub(crate) fn record_pass_failure(
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  error: anyhow::Error,
  failed_sessions: &mut BTreeSet<String>,
) -> anyhow::Result<()> {
  let text = format!("{error:#}");
  tracing::error!(target: "charliebot_tasks", session_id = %session_id, error = %text, "task_recovery_node_failed");
  if !adapter.record_node_failure(session_id, &text)? {
    failed_sessions.insert(session_id.to_string());
  }
  if is_out_of_space_error(error.as_ref()) {
    adapter.start_run_end_landing_retry(session_id, None);
  }
  Ok(())
}
