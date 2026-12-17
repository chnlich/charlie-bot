//! The startup reconcile of task-tree nodes, the end-landing retry, and the let-go step at shutdown.
//!
//! A node pass runs its steps in this order: an interrupted prompt edit lands its fact; stop requests win; a
//! launched run re-attaches (live) or drains (dead), and closes failed when its backend or model does not resolve
//! (`resume_refusal`); the follow-ups of terminal runs replay once; undelivered reports are recovered; pending inputs
//! dispatch.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(feature = "test-hooks")]
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use charliebot_agents::runs::run_alive_probe;
use charliebot_agents::transport::{identity, recovery as transport_recovery};
use charliebot_core::config::BackendOption;
use charliebot_core::parallel_walk;
use charliebot_services::StartupStop;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::hooks::ReattachHold;
use charliebot_services::sequence::{
  SequenceCompletion, SequenceController, SequenceDispatch, SequenceExecutor, SequenceSessionEvents,
  SequenceTreeRuntime, StoreSequenceTree,
};
use charliebot_store::ChatEvent;
use charliebot_store::boot_proof::{BootProof, SkipProofRow, SkipProofSource};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskType, UtcDateTime};
use charliebot_store::run_records::{
  RAW_LOG_NAME, RunKind, RunOutcome, RunOutcomeKind, RunRecord, run_not_found_in_task_text,
};
use charliebot_store::{HistoryWork, PromptScope, Store, StoreError, StoreResult};
use futures_util::future::BoxFuture;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::oneshot::Receiver;

use crate::boot_marker::{BootMarker, read_boot_recovery_marker};
use crate::dispatch::{self, Dispatcher};
use crate::execution::{ReviewSpawnOutcome, TaskExecutionAdapter, is_out_of_space_error};
use crate::later_run::{EndSource, replay_skips};
use crate::master_queue::SessionCallbacks;
use crate::master_run::{self, TurnCancelled, TurnLetGo};
use crate::master_state::{MasterResumeRecord, MasterResumeRequest, ResumeLiveness, TaskRunBinding, TaskSpawnCallback};
use crate::spawner_prompt;

pub use crate::execution::{RUN_END_LANDING_RETRY_INTERVAL, closed_task_stop_request_id};
const DRIVEN_RUN_RELEASE_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// A durable file whose mtime is no earlier than the marker minus this slack keeps its node.
/// The kernel stamps `st_mtime` from its coarse clock,
/// which can lag the fine-clock pass start by about two ticks (~2 ms at 500 Hz), so the slack must exceed that lag.
const MARKER_MTIME_SLACK_SECONDS: f64 = 1.0;

/// The boot marker's verdict on one node.
enum SkipCheck {
  /// The node takes its full pass for this keep reason.
  Keep(&'static str),
  /// The node skips its pass. The newest run's backend warms the display-backend map.
  Skip { newest_backend: Option<String> },
}

fn boot_skip_check(
  features: &FeatureContext,
  session_id: &str,
  meta: &SessionMetadata,
  marker: &BootMarker,
  source: Option<&SkipProofSource>,
) -> anyhow::Result<SkipCheck> {
  let marker_instant = marker.pass_started_at.into_inner();
  let marker_ns =
    charliebot_core::timefmt::file_time_ns(marker_instant.unix_timestamp(), i64::from(marker_instant.nanosecond()));
  let slack_ns = (MARKER_MTIME_SLACK_SECONDS as i128) * 1_000_000_000;
  // A node without a log or metadata file cannot be skipped: the check treats it as changed.
  let file_after_marker = match source {
    None => true,
    Some(source) => source.log_changed_since(marker_ns, slack_ns) || source.meta_changed_since(marker_ns, slack_ns),
  };

  // The state decides a keep before any file's age does.
  if features.store.task_state_fast(session_id)? == "open" {
    return Ok(SkipCheck::Keep("state_open"));
  }
  if file_after_marker {
    return Ok(SkipCheck::Keep("file_after_marker"));
  }

  let runs = features.store.list_run_records_sync(session_id)?;
  for run in &runs {
    if run.ended_at.is_none() {
      return Ok(SkipCheck::Keep("run_unended"));
    }
    if run.sequence_ref.is_some() {
      return Ok(SkipCheck::Keep("sequence_ref"));
    }
    if let Some(worktree_path) = run.worktree_path.as_deref().filter(|path| !path.is_empty()) {
      // A path that cannot be stat'ed counts as absent, so the pass continues past it. An error other than
      // not-found logs a warning, which keeps that error visible.
      match std::fs::symlink_metadata(worktree_path) {
        Ok(_) => return Ok(SkipCheck::Keep("worktree_exists")),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(
          target: "charliebot_tasks",
          session_id,
          path = worktree_path,
          error = %error,
          "task_recovery_worktree_stat_failed"
        ),
      }
    }
  }

  if meta.task.as_ref().is_some_and(|task| task.task_type == Some(TaskType::ColdRead))
    && let Some(last_work_run) = runs.iter().rfind(|run| run.kind == RunKind::Work)
    && features.store.node_state(session_id)?.runs.terminal_outcome(&last_work_run.id)? == Some(RunOutcomeKind::Failed)
  {
    return Ok(SkipCheck::Keep("cold_read_failed"));
  }
  // The listing is in `(started_at, id)` order, so its last record is the session's newest run.
  Ok(SkipCheck::Skip { newest_backend: runs.last().and_then(|run| run.backend.clone()) })
}

/// The counters of one boot pass, logged with `task_tree_recovery_done`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PassCounters {
  pub nodes: u64,
  pub resumed: u64,
  pub drained: u64,
  pub followups: u64,
  /// The follow-up replays this pass served from the last completed pass instead of re-running them.
  pub replay_served: u64,
  pub full: u64,
  pub skipped: u64,
  pub marker: Option<String>,
  pub keep_reasons: BTreeMap<String, u64>,
}

/// Test hooks over the recovery state (feature `test-hooks`): a shorter end-landing retry interval, and read access to
/// the nodes with a live retry task and to the resume follows this process holds.
#[cfg(feature = "test-hooks")]
impl TaskExecutionAdapter {
  /// Count direct node-pass calls, including calls made by an end-landing retry.
  pub fn reconcile_node_calls(&self) -> usize {
    self.recovery.reconcile_node_calls.load(Ordering::SeqCst)
  }

  /// Start an end-landing retry for a node from an integration test.
  pub fn start_landing_retry_for_test(&self, session_id: &str) {
    self.start_run_end_landing_retry(session_id, None);
  }

  /// Replace the end-landing retry interval for every retry this adapter starts from now on.
  pub fn set_landing_retry_interval(&self, interval: Duration) {
    *self.recovery.landing_retry_interval.lock().expect("landing retry interval is not poisoned") = Some(interval);
  }

  /// Replace the bound a held-run pass puts on each held run's dispatch, for every pass this adapter runs from now on.
  pub fn set_held_dispatch_wait(&self, wait: Duration) {
    *self.recovery.held_dispatch_wait.lock().expect("held dispatch wait is not poisoned") = Some(wait);
  }

  /// The nodes that have a live end-landing retry task.
  pub fn landing_retry_nodes(&self) -> HashSet<String> {
    self.recovery.landing_retries.lock().expect("landing retry set is not poisoned").clone()
  }

  /// The (session, run) pairs whose resume follow this process holds.
  pub fn resume_follows(&self) -> HashSet<(String, String)> {
    self.recovery.resume_follows.lock().expect("resume follow set is not poisoned").clone()
  }
}

/// The adapter operations the recovery owns, as instance accessors: the launch and after-run paths reach them through
/// the adapter they hold, without naming this module.
impl TaskExecutionAdapter {
  /// Re-attach one launched run, or drain it when its process is dead. A manager turn re-enters the per-session queue;
  /// the follow is tracked and this call returns before it ends. `hold` is the login reservation a reattach took for
  /// the run; the follow holds it until the run's follow ends. A run whose backend or model does not resolve closes
  /// failed instead, and its parent hears why (`land_resume_refusal`).
  pub async fn resume_run(
    &self,
    session_id: &str,
    run_id: &str,
    is_alive: Option<ResumeLiveness>,
    hold: ReattachHold,
  ) -> anyhow::Result<()> {
    let key = (session_id.to_string(), run_id.to_string());
    if self.skip_refused_resume(session_id, run_id) {
      return Ok(());
    }
    self.recovery.resume_follows.lock().expect("resume follow set is not poisoned").insert(key.clone());
    let result = resume_run_checked(self, session_id, run_id, is_alive, hold).await;
    if let Err(error) = &result {
      self.record_resume_refusal(session_id, run_id, error);
    }
    // Ownership passes to the manager follow's tracker only on success; every other exit releases the pair here.
    if !matches!(result, Ok(true)) {
      self.recovery.resume_follows.lock().expect("resume follow set is not poisoned").remove(&key);
    }
    result.map(|_| ())
  }

  /// Start the node's end-landing retry task; a second request for the node is a no-op.
  pub(crate) fn start_run_end_landing_retry(&self, session_id: &str, run_id: Option<&str>) {
    start_end_landing_retry(self.clone(), session_id, run_id)
  }

  /// The registered controller that owns a sequence kind, or `None` when no registered controller claims it (its
  /// package was deleted).
  pub(crate) fn owning_controller(&self, kind: &str) -> Option<Arc<dyn SequenceController>> {
    controller_for_sequence(&self.features, kind)
  }

  /// The task-tree handle the sequence controllers use: the dispatcher, the completion owner, the store's session
  /// events, and this adapter as the launch executor.
  pub(crate) fn sequence_tree(&self) -> anyhow::Result<StoreSequenceTree> {
    sequence_tree(&self.features, self)
  }
}

/// The startup recovery step: a pass error is logged and the server starts anyway. The adapter is a wiring fact, so its
/// absence fails startup.
pub fn recovery_step(adapter: Arc<TaskExecutionAdapter>) -> BoxFuture<'static, anyhow::Result<()>> {
  Box::pin(async move {
    let features = Arc::clone(&adapter.features);
    #[cfg(debug_assertions)]
    wait_test_recovery_gate(&features).await?;
    let started = Instant::now();
    let outcome = reconcile_task_tree(&features, &adapter).await;
    crate::deferred_landing::spawn_drain(Arc::clone(&adapter));
    crate::offer_drain::spawn_drain(Arc::clone(&adapter));
    match outcome {
      Ok(counters) if !features.services.startup_stop.is_cancelled() => {
        tracing::info!(
          target: "charliebot_tasks",
          elapsed_ms = started.elapsed().as_millis() as u64,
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
      Ok(_) => {}
      Err(error) => {
        tracing::error!(target: "charliebot_tasks", error = %format!("{error:#}"), "task_tree_recovery_failed")
      }
    }
    Ok(())
  })
}

#[cfg(debug_assertions)]
async fn wait_test_recovery_gate(features: &FeatureContext) -> anyhow::Result<()> {
  const DELAY_ENV: &str = "CHARLIEBOT_TEST_TASK_RECOVERY_DELAY_MS";
  let Some(value) = std::env::var_os(DELAY_ENV) else {
    return Ok(());
  };
  let value = value.into_string().map_err(|_| anyhow!("{DELAY_ENV} is not Unicode"))?;
  let delay_ms = value.parse::<u64>().with_context(|| format!("parsing {DELAY_ENV}"))?;
  tracing::info!(target: "charliebot_tasks", delay_ms, "task_tree_recovery_test_gate");
  let stop = features.services.startup_stop.clone();
  tokio::select! {
    _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
    _ = stop.cancelled() => {}
  }
  Ok(())
}

/// On SIGINT and bind failure, cancel each run launch and then each session consumer. A cancelled launch leaves its run
/// for the next boot (`TaskExecutionAdapter::let_go_launches`); each running turn detaches when its record is durable
/// and terminates otherwise. The launches go first so that a manager launch never reaches the stopped queue. SIGTERM
/// skips this step: the server restores the default disposition and raises SIGTERM again. A failure of the first half
/// still runs the second.
pub fn let_go_step(adapter: Arc<TaskExecutionAdapter>) -> BoxFuture<'static, anyhow::Result<()>> {
  Box::pin(async move {
    let launches = adapter.let_go_launches().await;
    let consumers = adapter.queue.shutdown().await;
    match (launches, consumers) {
      (Ok(()), result) | (result, Ok(())) => result,
      (Err(launch_error), Err(consumer_error)) => {
        Err(consumer_error.context(format!("cancelling the run launches also failed: {launch_error:#}")))
      }
    }
  })
}

/// One session that reached the walk's full pass, with the metadata its absence proof reads.
struct FullPassSession {
  session_id: String,
  meta: SessionMetadata,
  /// The start of the last pass that completed every step for this node, when the boot marker names one. A run whose
  /// end is older had its follow-up applied by that pass, so this boot's replay serves it instead of re-running it.
  completed_before: Option<UtcDateTime>,
}

/// One session directory's verdict from the walk's skip check.
enum WalkEntry {
  /// No node: the directory, its metadata file or its metadata is missing.
  Absent,
  /// The boot marker or its skip proof skips the node's pass.
  Skipped { session_id: String, newest_backend: Option<String>, source: Option<SkipProofSource> },
  /// The node takes its full pass; the keep reason is absent when no marker was read.
  Kept { reason: Option<&'static str>, session: Box<FullPassSession> },
}

/// Reconcile every node this home owns, in sorted directory order (`task_recovery.reconcile_task_tree`). The sequence
/// controllers mark their interrupted state first.
///
/// A pass that runs to its end logs `task_tree_recovery_phases`, the milliseconds of each phase in run order: the
/// sequence controllers' reconcile, the session listing, the skip checks, the absence proofs, the fact scans with their
/// seals, the node passes and the marker write; the whole-log reads and run-record reads the node passes made; and
/// `recipient_fact_scans`, the report recipients outside the passes that the fact scans covered. Three fields split the
/// node passes by step ([`StepTotals`]): `node_pass_step_ms`, `node_pass_step_file_reads` and
/// `node_pass_step_file_read_bytes`. A run follow that an earlier pass started in the background can read while a later
/// pass runs; its reads count toward that later pass's running step.
///
/// A node pass serves most of its replay from the pass the marker names: a run that ended before that pass started
/// already had its follow-up applied there, so re-running it would land nothing. Only the session's newest run keeps
/// its full follow-up, which is the one place a close request that arrived later acts.
pub async fn reconcile_task_tree(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
) -> anyhow::Result<PassCounters> {
  let mut phase_started = Instant::now();
  let mut phase_ms = || {
    let elapsed_ms = phase_started.elapsed().as_millis() as u64;
    phase_started = Instant::now();
    elapsed_ms
  };
  let stop = features.services.startup_stop.clone();
  let cfg = features.config.get().context("reading the configuration for task recovery")?;
  let mut counters = PassCounters::default();
  if stop.is_cancelled() {
    return Ok(counters);
  }
  let sessions_dir = cfg.sessions_dir();
  if !sessions_dir.is_dir() {
    return Ok(counters);
  }
  let started_at = UtcDateTime::now();
  let marker = read_boot_recovery_marker(&cfg.charliebot_home)?;
  let marker_text = marker.as_ref().map(|marker| marker.pass_started_at.to_isoformat_text());
  adapter.replace_refused_nodes(marker.as_ref().map_or_else(BTreeSet::new, |marker| marker.refused_sessions.clone()));
  // The last pass's skip verdicts, each valid only while its node's log and metadata keep the identities it recorded.
  let skip_proof = BootProof::read(&cfg.charliebot_home);
  let mut failed_sessions = BTreeSet::new();
  let mut proven_skips: Vec<SkipProofRow> = Vec::new();

  let tree = sequence_tree(features, adapter)?;
  for controller in features.hooks.sequence_controllers() {
    if stop.is_cancelled() {
      return Ok(counters);
    }
    controller.reconcile_interrupted(&tree).await?;
  }
  let sequence_reconcile_ms = phase_ms();

  let mut session_dirs = std::fs::read_dir(&sessions_dir)
    .with_context(|| format!("listing {}", sessions_dir.display()))?
    .map(|entry| entry.map(|entry| entry.path()))
    .collect::<io::Result<Vec<PathBuf>>>()
    .with_context(|| format!("listing {}", sessions_dir.display()))?;
  session_dirs.sort();
  let listing_ms = phase_ms();
  tracing::info!(target: "charliebot_tasks", sessions = session_dirs.len(), "task_tree_recovery_walk_started");
  // The skip checks may serve their lifecycle verdicts from the proof, so the pass opens before them.
  features.store.begin_boot_lifecycle_pass(skip_proof.lifecycle_rows());
  // The skip checks only read, and no node pass has run yet, so the checks run in parallel and their verdicts are
  // applied in the walk's order: the first failing session in that order fails the walk.
  let check_features = Arc::clone(features);
  let (_, entries) = blocking_batch(session_dirs, None, &stop, move |session_dir| {
    examine_session_dir(&check_features, session_dir, marker.as_ref(), &skip_proof)
  })
  .await?;
  let Some(entries) = entries else {
    return Ok(counters);
  };
  let mut candidates: Vec<FullPassSession> = Vec::new();
  for entry in entries {
    match entry? {
      WalkEntry::Absent => {}
      WalkEntry::Skipped { session_id, newest_backend, source } => {
        counters.nodes += 1;
        if let Some(backend) = newest_backend.as_deref() {
          features.store.note_run_backend(&session_id, backend);
        }
        if let Some(source) = source {
          proven_skips.push(SkipProofRow {
            session_id: session_id.clone(),
            source,
            newest_backend: newest_backend.clone(),
          });
        }
        counters.skipped += 1;
      }
      WalkEntry::Kept { reason, session } => {
        counters.nodes += 1;
        if let Some(reason) = reason {
          *counters.keep_reasons.entry(reason.to_string()).or_default() += 1;
        }
        counters.full += 1;
        candidates.push(*session);
      }
    }
  }
  if stop.is_cancelled() {
    return Ok(counters);
  }
  let skip_checks_ms = phase_ms();
  // A session with no task boundary, no run directory and no prompt ref has nothing to reconcile: its pass can only
  // report the absence. `has_no_task_node` proves that from the raw event bytes, so the pass here reports the same
  // absence without folding the log. Each proof reads only its own session's files, so the whole batch proves in
  // parallel before the passes run in the walk's order. A probe that cannot read the session's files fails the node,
  // as a node pass that cannot read them does. Each proof also takes its log's size, the scan's cost below; a log that
  // cannot be stat'ed costs nothing there, and its scan reports the error.
  let proof_features = Arc::clone(features);
  let (candidates, proofs) = blocking_batch(candidates, None, &stop, move |candidate| {
    let _session_timer = SessionTimer { session_id: candidate.session_id.clone(), started: Instant::now() };
    let log_bytes = std::fs::metadata(proof_features.store.chat_events_path(&candidate.session_id))
      .map_or(0, |metadata| metadata.len());
    (proof_features.store.has_no_task_node(&candidate.meta), log_bytes)
  })
  .await?;
  let Some(proofs) = proofs else {
    return Ok(counters);
  };
  let (no_nodes, log_bytes): (Vec<_>, Vec<_>) = proofs.into_iter().unzip();
  let absence_proofs_ms = phase_ms();
  // Each node pass reads its node's facts, which a full read folds from the whole log, and lists its run records several
  // times. The fact scans and the run listings read only their own session's files, so they run in parallel here: each
  // pass starts from its scanned facts sealed to the log's identity and reads its runs from the held listing, and it
  // loads the log only where a step needs its chat content. A seal checks the log's identity, so a log that an earlier
  // pass appended to after its scan is read by its own pass; a run-record write drops its session's held listing. The
  // largest logs start first, so the phase ends close to its total work spread across the threads.
  let _run_lists = features.store.hold_all_run_lists();
  let pass_nodes: Vec<(String, bool)> = candidates
    .iter()
    .zip(&no_nodes)
    .map(|(candidate, no_node)| (candidate.session_id.clone(), matches!(no_node, Ok(false))))
    .collect();
  let scan_features = Arc::clone(features);
  let (_, scans) = blocking_batch(pass_nodes, Some(log_bytes), &stop, move |(session_id, takes_pass)| {
    takes_pass.then(|| {
      scan_features.store.list_run_records_sync(session_id)?;
      scan_features.store.scan_live_facts(session_id)
    })
  })
  .await?;
  let Some(scans) = scans else {
    return Ok(counters);
  };
  // Every scan is sealed before the first pass, so a pass that reads another node's facts answers from that node's
  // scan. A read that failed, or a scan that changed under its read, seals nothing. That node's pass then reads its
  // files itself and fails the node on an error that persists.
  let candidate_ids: HashSet<&str> = candidates.iter().map(|candidate| candidate.session_id.as_str()).collect();
  let mut recipients = BTreeSet::new();
  let mut fact_scan_bytes = 0u64;
  let mut fact_scan_checkpoint_bytes = 0u64;
  let candidate_scan_pairs = candidates.iter().zip(scans);
  for (candidate, scan) in candidate_scan_pairs {
    let sealed = scan.map(|scan| match scan? {
      Some(scan) => {
        fact_scan_bytes += scan.read_bytes();
        fact_scan_checkpoint_bytes += scan.checkpoint_bytes();
        let others = scan.report_recipients().filter(|recipient| !candidate_ids.contains(recipient));
        recipients.extend(others.map(str::to_string));
        Ok::<bool, StoreError>(features.store.seal_scanned_facts(&candidate.session_id, &scan)?)
      }
      None => Ok(false),
    });
    if let Some(Err(error)) = sealed {
      tracing::warn!(target: "charliebot_tasks", session_id = %candidate.session_id, error = %error, "task_recovery_read_ahead_failed");
    }
  }
  // A pass checks each close report against its recipient's facts, so the recipients that no pass covers are scanned
  // and sealed here as well. A recipient that no scan seals is read whole by the pass that checks it, and that pass
  // meets any error there.
  let recipients: Vec<String> = recipients.into_iter().collect();
  let recipient_bytes = recipients
    .iter()
    .map(|recipient| std::fs::metadata(features.store.chat_events_path(recipient)).map_or(0, |metadata| metadata.len()))
    .collect();
  let recipient_features = Arc::clone(features);
  let (recipients, recipient_scans) = blocking_batch(recipients, Some(recipient_bytes), &stop, move |recipient| {
    recipient_features.store.scan_live_facts(recipient)
  })
  .await?;
  let Some(recipient_scans) = recipient_scans else {
    return Ok(counters);
  };
  let recipient_scan_pairs = recipients.iter().zip(recipient_scans);
  for (recipient, scan) in recipient_scan_pairs {
    let sealed = scan.and_then(|scan| {
      scan.map_or(Ok(false), |scan| {
        fact_scan_bytes += scan.read_bytes();
        fact_scan_checkpoint_bytes += scan.checkpoint_bytes();
        features.store.seal_scanned_facts(recipient, &scan)
      })
    });
    if let Err(error) = sealed {
      tracing::warn!(target: "charliebot_tasks", session_id = %recipient, error = %error, "task_recovery_recipient_scan_failed");
    }
  }
  let recipient_fact_scans = recipients.len();
  let fact_scans_ms = phase_ms();
  let file_reads_before_passes = features.store.history_work().file_reads;
  let run_record_reads_before_passes = features.store.run_record_read_count();
  let mut step_totals = StepTotals::default();
  let candidate_no_node_pairs = candidates.into_iter().zip(no_nodes);
  for (candidate, no_node) in candidate_no_node_pairs {
    if stop.is_cancelled() {
      return Ok(counters);
    }
    let session_id = candidate.session_id;
    let mut pass_timer = NodePassTimer::start(&features.store, session_id.clone());
    let result = match no_node {
      Ok(true) => Some(Err(anyhow::Error::new(charliebot_store::task_node_absence::not_a_task_tree_node(&session_id)))),
      Ok(false) => {
        // No session channel has a subscriber before the server binds, so the pass builds no aggregator for one.
        let node_pass = reconcile_node_inner(
          features,
          adapter,
          &session_id,
          &mut counters,
          None,
          candidate.completed_before,
          Some(&stop),
          &mut pass_timer.steps,
        );
        reconcile_node_until_stopped(
          &stop,
          charliebot_store::hold_tree_index_age(crate::offer_deferral::in_boot_walk_pass(
            charliebot_store::hold_aggregator_builds(node_pass),
          )),
        )
        .await
      }
      Err(error) => Some(Err(anyhow::Error::new(error))),
    };
    let Some(result) = result else {
      return Ok(counters);
    };
    step_totals.add(&pass_timer.steps);
    if let Err(error) = result {
      let text = format!("{error:#}");
      tracing::error!(target: "charliebot_tasks", session_id = %session_id, error = %text, "task_recovery_node_failed");
      // An upstream refusal goes to the refused set, which the next boot skips; any other failure takes a full pass.
      if !adapter.record_node_failure(&session_id, &text)? {
        failed_sessions.insert(session_id.clone());
      }
      // An out-of-space pass enters the end-landing retry: it re-runs the pass until a round survives.
      if is_out_of_space_error(error.as_ref()) {
        adapter.start_run_end_landing_retry(&session_id, None);
      }
      continue;
    }
  }
  let node_passes_ms = phase_ms();
  let node_pass_file_reads = features.store.history_work().file_reads - file_reads_before_passes;
  let node_pass_run_record_reads = features.store.run_record_read_count() - run_record_reads_before_passes;
  let (node_pass_step_ms, node_pass_step_file_reads, node_pass_step_file_read_bytes) = step_totals.texts();
  // The marker advances for every node that the pass completed. A node that failed with another error stays in
  // `failed_sessions`, so the next boot runs its full pass again. A refused node stays in the refused set, which the
  // next boot skips. The other nodes keep the marker's rule or the proof's verdict.
  if !stop.is_cancelled() {
    adapter.write_pass_marker(&cfg.charliebot_home, started_at, &failed_sessions)?;
    match features.store.end_boot_lifecycle_pass() {
      Ok(carried) => {
        if let Err(error) = BootProof::write(&cfg.charliebot_home, &proven_skips, &carried) {
          tracing::warn!(target: "charliebot_tasks", error = %error, "skip_proof_write_failed");
        }
      }
      Err(error) => tracing::warn!(target: "charliebot_tasks", error = %error, "skip_proof_close_failed"),
    }
  }
  let marker_ms = phase_ms();
  tracing::info!(
    target: "charliebot_tasks",
    sequence_reconcile_ms,
    listing_ms,
    skip_checks_ms,
    absence_proofs_ms,
    fact_scans_ms,
    node_passes_ms,
    marker_ms,
    node_pass_file_reads,
    node_pass_run_record_reads,
    recipient_fact_scans,
    fact_scan_bytes,
    fact_scan_checkpoint_bytes,
    node_pass_step_ms = %node_pass_step_ms,
    node_pass_step_file_reads = %node_pass_step_file_reads,
    node_pass_step_file_read_bytes = %node_pass_step_file_read_bytes,
    replay_served = counters.replay_served,
    "task_tree_recovery_phases"
  );
  counters.marker = marker_text;
  Ok(counters)
}

/// The skip check of one session directory: whether it holds a node, and whether the boot marker or its skip proof
/// skips that node.
fn examine_session_dir(
  features: &FeatureContext,
  session_dir: &Path,
  marker: Option<&BootMarker>,
  proof: &BootProof,
) -> anyhow::Result<WalkEntry> {
  // The metadata file's stat answers both "this directory holds a node" and the proof's metadata identity, and the
  // log's stat completes the proof's identity. A served node therefore costs two stats, not four.
  let Some(meta_identity) = SkipProofSource::metadata_file(session_dir) else {
    return Ok(WalkEntry::Absent);
  };
  let session_id = session_dir
    .file_name()
    .and_then(|name| name.to_str())
    .with_context(|| format!("session directory name is not UTF-8: {}", session_dir.display()))?
    .to_string();
  let _session_timer = SessionTimer { session_id: session_id.clone(), started: Instant::now() };
  let source =
    SkipProofSource::read(session_dir, meta_identity).with_context(|| format!("stating {}", session_dir.display()))?;
  if let Some(marker) = marker {
    // A node whose failure was an upstream refusal takes no pass, whatever its files say, until a manual retry clears
    // it: repeating the refused call would fail the same way.
    if marker.refused_sessions.contains(&session_id) {
      tracing::info!(target: "charliebot_tasks", session_id, "task_recovery_refused_skip");
      return Ok(WalkEntry::Skipped { session_id, newest_backend: None, source: None });
    }
    // A node whose last pass failed takes its full pass, whatever the marker or the proof says about its files.
    if marker.failed_sessions.contains(&session_id) {
      let Some(meta) = features.store.get_session_cached_or_read_sync(&session_id)? else {
        return Ok(WalkEntry::Absent);
      };
      return Ok(WalkEntry::Kept {
        reason: Some("failed_pass"),
        session: Box::new(FullPassSession { session_id, meta: meta.as_ref().clone(), completed_before: None }),
      });
    }
    // A row whose identities still hold answers the node's verdict without reading a tail, a run listing or a
    // worktree path, so the boot's skip-check cost follows the nodes that changed since the proof was written.
    if let Some(source) = source
      && let Some(newest_backend) = proof.served(&session_id, &source)
    {
      return Ok(WalkEntry::Skipped { session_id, newest_backend, source: Some(source) });
    }
  }
  let Some(meta) = features.store.get_session_cached_or_read_sync(&session_id)? else {
    return Ok(WalkEntry::Absent);
  };
  let reason = match marker {
    None => None,
    Some(marker) => match boot_skip_check(features, &session_id, &meta, marker, source.as_ref())? {
      SkipCheck::Keep(reason) => Some(reason),
      SkipCheck::Skip { newest_backend } => return Ok(WalkEntry::Skipped { session_id, newest_backend, source }),
    },
  };
  let completed_before = marker.map(|marker| marker.pass_started_at);
  Ok(WalkEntry::Kept {
    reason,
    session: Box::new(FullPassSession { session_id, meta: meta.as_ref().clone(), completed_before }),
  })
}

/// [`parallel_walk::map_until`] on the blocking pool, ended by the startup stop; the items come back with the results.
/// With `costs`, the items are claimed costliest first ([`parallel_walk::map_until_costliest_first`]).
///
/// A batch reads for seconds on a large home. Run in place, it would hold one of the async runtime's threads for that
/// long, and the stop request arrives through a runtime task: on a host with one runtime thread, the stop would wait for
/// the batch to end. A batch below [`parallel_walk::MIN_ITEMS`] runs on the calling thread, as the walk's reads did
/// before they were batched.
async fn blocking_batch<T, R>(
  items: Vec<T>,
  costs: Option<Vec<u64>>,
  stop: &StartupStop,
  job: impl Fn(&T) -> R + Send + Sync + 'static,
) -> anyhow::Result<(Vec<T>, Option<Vec<R>>)>
where
  T: Send + Sync + 'static,
  R: Send + 'static,
{
  let map = move |items: &[T], stop: &StartupStop| match &costs {
    Some(costs) => parallel_walk::map_until_costliest_first(items, costs, &|| stop.is_cancelled(), &job),
    None => parallel_walk::map_until(items, &|| stop.is_cancelled(), &job),
  };
  if items.len() < parallel_walk::MIN_ITEMS {
    let results = map(&items, stop);
    return Ok((items, results));
  }
  let stop = stop.clone();
  tokio::task::spawn_blocking(move || {
    let results = map(&items, &stop);
    (items, results)
  })
  .await
  .context("a startup walk batch task failed")
}

async fn reconcile_node_until_stopped<T>(stop: &StartupStop, node_pass: impl Future<Output = T>) -> Option<T> {
  tokio::select! {
    result = node_pass => Some(result),
    _ = stop.cancelled() => None,
  }
}

/// The boot-walk step time over which a session logs, so a slow boot names the session it waited in without growing
/// the log on a healthy one.
const SLOW_RECOVERY_STEP_MS: u64 = 200;

/// Logs one boot-walk step of one session that took [`SLOW_RECOVERY_STEP_MS`] or more. One line per slow step: the
/// log never grows with the number of events a healthy boot folds.
fn log_slow_recovery_step(session_id: &str, step: &str, started: Instant) {
  let elapsed_ms = started.elapsed().as_millis() as u64;
  if elapsed_ms >= SLOW_RECOVERY_STEP_MS {
    tracing::info!(target: "charliebot_tasks", session_id, step, elapsed_ms, "task_recovery_step_slow");
  }
}

/// Times one session's skip check or absence proof and logs it at [`SLOW_RECOVERY_STEP_MS`] or more, so a slow boot
/// names each session it waited in. A node pass logs the same line through [`NodePassTimer`].
struct SessionTimer {
  session_id: String,
  started: Instant,
}

impl Drop for SessionTimer {
  fn drop(&mut self) {
    let elapsed_ms = self.started.elapsed().as_millis() as u64;
    if elapsed_ms >= SLOW_RECOVERY_STEP_MS {
      tracing::info!(target: "charliebot_tasks", session_id = %self.session_id, elapsed_ms, "task_recovery_session_slow");
    }
  }
}

/// What one step cost: its elapsed time, and the whole-log reads the store made while it ran and their bytes. The time
/// keeps its full precision, so a sum over many sub-millisecond steps loses nothing to rounding.
#[derive(Clone, Copy, Default)]
struct StepCost {
  elapsed: Duration,
  file_reads: u64,
  file_read_bytes: u64,
}

impl StepCost {
  fn add(&mut self, other: StepCost) {
    self.elapsed += other.elapsed;
    self.file_reads += other.file_reads;
    self.file_read_bytes += other.file_read_bytes;
  }
}

/// The steps one node pass ran, in run order: each step's name and [`StepCost`]. A step runs from the end of the step
/// before it, so the steps cover the pass without gaps. A name is the store or adapter call the step makes. The read
/// counts come from the store's in-memory counters, so the record makes no file call.
struct PassSteps<'a> {
  store: &'a Store,
  step_started: Instant,
  reads_at_step_start: HistoryWork,
  steps: Vec<(&'static str, StepCost)>,
}

impl<'a> PassSteps<'a> {
  fn start(store: &'a Store) -> Self {
    PassSteps { store, step_started: Instant::now(), reads_at_step_start: store.history_work(), steps: Vec::new() }
  }

  /// Ends the running step as `name`. A step that repeats the one before it adds to that entry, so a pass over many
  /// runs keeps a short line.
  fn end(&mut self, name: &'static str) {
    let now = Instant::now();
    let reads = self.store.history_work();
    let cost = StepCost {
      elapsed: now.duration_since(self.step_started),
      file_reads: reads.file_reads - self.reads_at_step_start.file_reads,
      file_read_bytes: reads.file_read_bytes - self.reads_at_step_start.file_read_bytes,
    };
    self.step_started = now;
    self.reads_at_step_start = reads;
    match self.steps.last_mut() {
      Some((last, total)) if *last == name => total.add(cost),
      _ => self.steps.push((name, cost)),
    }
  }

  /// The steps as `name=ms` pairs joined by spaces.
  fn text(&self) -> String {
    self.steps.iter().map(|(name, cost)| format!("{name}={}", cost.elapsed.as_millis())).collect::<Vec<_>>().join(" ")
  }
}

/// The [`StepCost`] of each step name summed over every node pass of the walk, so the phase line names where all the
/// passes spent their time and reads, the passes under [`SLOW_RECOVERY_STEP_MS`] included.
#[derive(Default)]
struct StepTotals(Vec<(&'static str, StepCost)>);

impl StepTotals {
  fn add(&mut self, pass: &PassSteps<'_>) {
    for (name, cost) in &pass.steps {
      match self.0.iter_mut().find(|(total_name, _)| total_name == name) {
        Some((_, total)) => total.add(*cost),
        None => self.0.push((name, *cost)),
      }
    }
  }

  /// The totals as three texts of `name=value` pairs, one each for the ms, the whole-log reads and their bytes. Every
  /// text lists every step, in descending order of ms.
  fn texts(&self) -> (String, String, String) {
    let mut totals = self.0.clone();
    totals.sort_by_key(|(_, cost)| Reverse(cost.elapsed));
    let text = |value: fn(&StepCost) -> u64| {
      totals.iter().map(|(name, cost)| format!("{name}={}", value(cost))).collect::<Vec<_>>().join(" ")
    };
    (text(|cost| cost.elapsed.as_millis() as u64), text(|cost| cost.file_reads), text(|cost| cost.file_read_bytes))
  }
}

/// Times one boot-walk node pass and, at [`SLOW_RECOVERY_STEP_MS`] or more, logs `task_recovery_session_slow` with:
/// - `session_id` and `elapsed_ms`, as [`SessionTimer`] logs them;
/// - `step_ms`: the pass's [`PassSteps`];
/// - `file_reads` and `file_read_bytes`: the whole-log reads that the store made while the pass ran.
///
/// The walk runs one node pass at a time, so the store's read counters change only for that pass and for any run
/// follow an earlier pass started. The timer keeps its record in memory and makes no file call.
struct NodePassTimer<'a> {
  store: &'a Store,
  session_id: String,
  started: Instant,
  reads_before: HistoryWork,
  steps: PassSteps<'a>,
}

impl<'a> NodePassTimer<'a> {
  fn start(store: &'a Store, session_id: String) -> Self {
    let reads_before = store.history_work();
    NodePassTimer { store, session_id, started: Instant::now(), reads_before, steps: PassSteps::start(store) }
  }
}

impl Drop for NodePassTimer<'_> {
  fn drop(&mut self) {
    let elapsed_ms = self.started.elapsed().as_millis() as u64;
    if elapsed_ms >= SLOW_RECOVERY_STEP_MS {
      let reads = self.store.history_work();
      tracing::info!(
        target: "charliebot_tasks",
        session_id = %self.session_id,
        elapsed_ms,
        step_ms = %self.steps.text(),
        file_reads = reads.file_reads - self.reads_before.file_reads,
        file_read_bytes = reads.file_read_bytes - self.reads_before.file_read_bytes,
        "task_recovery_session_slow"
      );
    }
  }
}

/// One node's pass (`task_execution._reconcile_node`). `is_driven` marks the runs this process already drives: the
/// end-landing retry passes it so that steps 1 and 2 never start a second driver, and the boot pass passes None.
pub async fn reconcile_node(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  counters: &mut PassCounters,
  is_driven: Option<&(dyn Fn(&RunRecord) -> bool + Sync)>,
) -> anyhow::Result<()> {
  reconcile_node_inner(
    features,
    adapter,
    session_id,
    counters,
    is_driven,
    None,
    None,
    &mut PassSteps::start(&features.store),
  )
  .await
}

/// The node pass, ending each step in `steps`. `completed_before` is the start of the last pass that completed every
/// step for this node, when this boot knows one; the replay serves a run that ended before it.
#[allow(clippy::too_many_arguments)] // the pass takes its node, its counters, the replay inputs, the stop and the steps
async fn reconcile_node_inner(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  counters: &mut PassCounters,
  is_driven: Option<&(dyn Fn(&RunRecord) -> bool + Sync)>,
  completed_before: Option<UtcDateTime>,
  stop: Option<&StartupStop>,
  steps: &mut PassSteps<'_>,
) -> anyhow::Result<()> {
  #[cfg(feature = "test-hooks")]
  adapter.recovery.reconcile_node_calls.fetch_add(1, Ordering::SeqCst);
  #[cfg(feature = "test-hooks")]
  adapter.fail_if_injected_for_test(session_id)?;

  let store = &features.store;
  let has_meta = store.load_meta(session_id).await?.is_some();
  steps.end("load_meta");
  if !has_meta {
    return Ok(());
  }
  // Steps 1 and 2 read Run facts from this snapshot. Only the closed-task stop refreshes it, where `_reconcile_node`
  // reloads its event list.
  let runs = store.run_facts_until(session_id, &mut || stop.is_some_and(StartupStop::is_cancelled))?;
  steps.end("run_facts");
  let Some(mut runs) = runs else {
    return Ok(());
  };
  let run_records = store.list_run_records_until(session_id, &mut || stop.is_some_and(StartupStop::is_cancelled))?;
  steps.end("list_run_records");
  let Some(run_records) = run_records else {
    return Ok(());
  };
  // Warm the display-backend map: a fresh boot has seen no liveness notification.
  if let Some(newest) = run_records.last()
    && let Some(backend) = newest.backend.as_deref()
  {
    store.note_run_backend(session_id, backend);
  }
  let driven = |run: &RunRecord| is_driven.is_some_and(|driven| driven(run));
  let mut run_records_changed = false;

  // --- 0. an interrupted prompt edit lands its missing fact ---------------
  {
    let guard = store.control_lock().await;
    steps.end("control_lock");
    if let Some(locked_meta) = store.load_meta(session_id).await? {
      for scope in [PromptScope::Subtree, PromptScope::Node] {
        store.ensure_prompt_changed_fact_locked(&guard, session_id, &locked_meta, scope).await?;
      }
    }
    steps.end("ensure_prompt_changed_fact");
  }

  // --- 1. stop requests take precedence over any launch or follow ---------
  for run in &run_records {
    if driven(run) || runs.terminal_outcome(&run.id)?.is_some() {
      continue;
    }
    if runs.stop_requested(&run.id, None) {
      store.reconcile_stop_request(session_id, &run.id).await?;
      steps.end("reconcile_stop_request");
      run_records_changed = true;
    }
  }
  // A run on a non-open node without a stop fact cannot continue dispatch or hold the node open.
  let task_open = store.node_facts(session_id)?.task()?.task_state == "open";
  steps.end("node_facts");
  if !task_open {
    for run in &run_records {
      if runs.terminal_outcome(&run.id)?.is_some() || runs.stop_requested(&run.id, None) {
        continue;
      }
      store.request_stop(session_id, &run.id, &closed_task_stop_request_id(&run.id)).await?;
      steps.end("request_stop");
      let updated_runs = store.run_facts_until(session_id, &mut || stop.is_some_and(StartupStop::is_cancelled))?;
      steps.end("run_facts");
      let Some(updated_runs) = updated_runs else {
        return Ok(());
      };
      runs = updated_runs;
      run_records_changed = true;
    }
  }

  // --- 2. launched, non-terminal runs re-attach, drain, or close when refused -------------------
  for run in &run_records {
    if driven(run) || run.pid.is_none() {
      continue;
    }
    if runs.terminal_outcome(&run.id)?.is_some() || runs.stop_requested(&run.id, None) {
      continue;
    }
    let boot = identity::read_host_boot_time().context("reading the host boot time for task recovery")?;
    let alive =
      identity::is_run_alive(run.pid, run.pid_start.as_deref(), run.started_at.map(UtcDateTime::into_inner), boot);
    if alive {
      counters.resumed += 1;
      tracing::info!(target: "charliebot_tasks", session_id, run_id = %run.id, "task_recovery_resume");
      // The follow holds the login reservation the run's process took, taken before the follow starts so the next
      // placement's selection sees the reattached run.
      let meta = store.load_meta(session_id).await?.context("reading the session for a re-attach hold")?;
      let hold = reattach_hold(features, adapter, &meta, run);
      adapter.follow_run_in_background(session_id, &run.id, hold);
      steps.end("follow_run_in_background");
    } else {
      counters.drained += 1;
      tracing::warn!(target: "charliebot_tasks", session_id, run_id = %run.id, "task_recovery_drain");
      let ended = Arc::new(|| false) as ResumeLiveness;
      let drain_started = Instant::now();
      adapter.resume_run(session_id, &run.id, Some(ended), ReattachHold::none()).await?;
      log_slow_recovery_step(session_id, "drain_resume_run", drain_started);
      steps.end("drain_resume_run");
      run_records_changed = true;
    }
  }

  // --- 3. terminal runs replay their missing follow-up once ----------------
  if run_records_changed {
    let refreshed_run_records =
      store.list_run_records_until(session_id, &mut || stop.is_some_and(StartupStop::is_cancelled))?;
    steps.end("list_run_records");
    let Some(refreshed_run_records) = refreshed_run_records else {
      return Ok(());
    };
    replay_followups_with_records(
      features,
      adapter,
      session_id,
      counters,
      &refreshed_run_records,
      completed_before,
      stop,
    )
    .await?;
  } else {
    // Reusing this sorted snapshot is equivalent when steps 1 and 2 made no record changes, and it avoids another
    // run-directory scan per node.
    replay_followups_with_records(features, adapter, session_id, counters, &run_records, completed_before, stop)
      .await?;
  }
  steps.end("replay_followups");
  if stop.is_some_and(StartupStop::is_cancelled) {
    return Ok(());
  }
  // --- 4. pending reports and pending inputs --------------------------------
  adapter.dispatch.recover_pending_reports(session_id).await?;
  steps.end("recover_pending_reports");
  adapter.dispatch.dispatch_pending(session_id).await?;
  steps.end("dispatch_pending");
  // The held-run pass starts the awaited runs that a restart left held; the pass's next round finds them.
  adapter.adopt_held_runs(session_id)?;
  steps.end("adopt_held_runs");
  Ok(())
}

/// Re-drive every terminal run's follow-up that its crash window lost (`task_execution._replay_followups`). Each
/// follow-up is idempotent, so a repeated pass lands nothing twice: its effects carry stable ids, and a cold-read retry
/// registers only for the newest failed attempt of an open task (`after_cold_read_run`).
pub async fn replay_followups(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  counters: &mut PassCounters,
) -> anyhow::Result<()> {
  let run_records = features.store.list_run_records_sync(session_id)?;
  replay_followups_with_records(features, adapter, session_id, counters, &run_records, None, None).await?;
  Ok(())
}

/// Whether this boot serves a run's follow-up from the last completed pass instead of re-running it.
///
/// That pass replayed every run that ended before it started and completed every step, and each follow-up lands its
/// effects through stable ids. Two cases then have nothing to land again. A manager turn that is not the session's
/// newest run answers without acting: the owner-close recheck returns an empty verdict for every run a later run
/// supersedes. A worker or review run of a task that is no longer open meets the completion refusal before any blocker
/// check, so its delivery line is the only write. The session's newest run keeps its full follow-up, because a close
/// request that arrived after it ended is actionable only there, and an open task's worker run keeps its own.
fn served_by_completed_pass(
  completed_before: Option<UtcDateTime>,
  run: &RunRecord,
  newest_run_id: Option<&str>,
  task_open: bool,
) -> bool {
  let ended_before_pass =
    completed_before.is_some_and(|pass_started| run.ended_at.is_some_and(|ended| ended < pass_started));
  ended_before_pass && newest_run_id != Some(run.id.as_str()) && (run.kind == RunKind::ManagerTurn || !task_open)
}

/// Replay from the current run-record snapshot, shared with the preceding reconcile steps when they changed no
/// records. `replay_followups` loads this list itself.
///
/// `completed_before` is the start of the last pass that completed every step for this session. A run that ended
/// before it had its follow-up applied there, and [`served_by_completed_pass`] names the runs whose follow-up has
/// nothing left to land: this boot serves those and replays the rest. The step still runs, still counts every run it
/// serves, and still logs the line an implement or cold-read delivery logs, so the walk's counters and log items are a
/// full replay's.
async fn replay_followups_with_records(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  counters: &mut PassCounters,
  run_records: &[RunRecord],
  completed_before: Option<UtcDateTime>,
  stop: Option<&StartupStop>,
) -> anyhow::Result<()> {
  let store = &features.store;
  let Some(meta) = store.load_meta(session_id).await? else {
    return Ok(());
  };
  // Every run's outcome comes from this snapshot, taken where `_replay_followups` loads its event list. A follow-up
  // that lands a later run's fact does not change that run's replay.
  let Some(node_facts) = (match stop {
    Some(stop) => store.node_facts_until(session_id, &mut || stop.is_cancelled())?,
    None => Some(store.node_facts(session_id)?),
  }) else {
    return Ok(());
  };
  let task_facts = node_facts.task()?;
  // The stop requests that decide whether a later run can still start, read where the replay reads each run's outcome.
  let run_facts = store.run_facts(session_id)?;
  let completion = Arc::clone(&adapter.completion);
  // The snapshot is in the listing's `(started_at, id)` order, so its last run is the session's newest run.
  let newest_run_id = run_records.last().map(|run| run.id.as_str());
  let Some(review_facts) = replay_review_facts_until(run_records, &mut || stop.is_some_and(StartupStop::is_cancelled))
  else {
    return Ok(());
  };
  for run in run_records {
    if stop.is_some_and(StartupStop::is_cancelled) {
      return Ok(());
    }
    let outcome = task_facts.terminal_run_outcome(&run.id)?;
    // A terminal run whose end metadata write failed gets its ended_at and exit_code re-derived from the raw log.
    if let Some(outcome) = outcome
      && run.ended_at.is_none()
    {
      repair_end_metadata(adapter, session_id, run, outcome).await?;
    }
    if let Some(sequence) = &run.sequence_ref {
      match controller_for_sequence(features, &sequence.kind) {
        None => {
          // The interrupted finish below handles a package that is gone.
          // A registered-but-unlaunched run would sit queued forever, so it lands an interrupted finish.
          if outcome.is_none() && run.pid.is_none() {
            let guard = store.control_lock().await;
            store
              .record_finish_locked(&guard, session_id, &run.id, RunOutcome::new(RunOutcomeKind::Interrupted))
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
          if controller.recover_run(session_id, run, outcome.map(RunOutcomeKind::as_str), &tree).await? {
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
    if served_by_completed_pass(completed_before, run, newest_run_id, task_facts.task_state == "open") {
      counters.followups += 1;
      counters.replay_served += 1;
      if outcome == RunOutcomeKind::Success && run.kind == RunKind::Work {
        // The lines `after_run_finished` writes before it returns for these task types: a full replay's items.
        match meta.task.as_ref().and_then(|task| task.task_type) {
          Some(TaskType::Implement) => {
            tracing::info!(target: "charliebot_tasks", session_id, run_id = %run.id, "worker_delivery_awaits_review");
          }
          Some(TaskType::ColdRead) => {
            tracing::info!(target: "charliebot_tasks", session_id, run_id = %run.id, "cold_read_delivery_awaits_report");
          }
          _ => {}
        }
      }
      continue;
    }
    if meta.profile == TaskProfile::Manager && run.kind == RunKind::ManagerTurn {
      // The durable write landed and the crash came before after_run_finished: the owner-close recheck replays once.
      counters.followups += 1;
      match stop {
        Some(stop) => {
          let newest = newest_run_id.expect("a manager turn replays inside a session that holds it");
          if completion.recheck_close_requests_newest_until(session_id, &run.id, newest, stop).await?.is_none() {
            return Ok(());
          }
        }
        None => {
          completion.recheck_close_requests(session_id, &run.id).await?;
        }
      }
      continue;
    }
    // An ended run that waits for a later run of its task, or that a later review supersedes, owes no replayed report:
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
    let task_type = meta.task.as_ref().and_then(|task| task.task_type);
    if run.kind == RunKind::Work {
      counters.followups += 1;
      if task_type == Some(TaskType::ColdRead) {
        // The execution layer owns a cold-read run's delivery, and `after_cold_read_run` decides whether the attempt
        // still takes a retry; the generic completion skips this task type. An interrupted run reports through the
        // generic failure entry, never the next-backend retry.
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
        // The delivery can wait for the parent turn that it launches, so that wait is logged by this step's name.
        let follow_up_started = Instant::now();
        completion.after_run_finished(session_id, &run.id).await?;
        log_slow_recovery_step(session_id, "after_run_finished", follow_up_started);
        if meta.task.is_some()
          && spawner_prompt::reviewer_run_follows(meta.task.as_ref())
          && run.repo_path.is_some()
          && completion.pause_delivery(session_id, &run.id)?.is_none()
          && review_facts.owes_review(task_facts.task_state == "open", run)
          && let ReviewSpawnOutcome::NoReviewer(reason) = adapter.maybe_spawn_review(session_id, run, None).await?
        {
          let summary = format!("review of work run {} found no available reviewer backend; {reason}", run.id);
          adapter.report_failure_to_parent(session_id, run, "blocked", Some(&summary)).await?;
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
        candidate.retry_of_run_id.as_deref() == Some(run.id.as_str()) && candidate.id == failover_retry_id
      }) {
        continue;
      }
      adapter.after_worker_run(&meta, run, outcome.as_str(), false, EndSource::Recovered).await?;
    } else if run.kind == RunKind::Review {
      counters.followups += 1;
      let failover_retry_id = TaskExecutionAdapter::failover_retry_id(session_id, &run.id);
      if run_records.iter().any(|candidate| {
        candidate.retry_of_run_id.as_deref() == Some(run.id.as_str()) && candidate.id == failover_retry_id
      }) {
        continue;
      }
      adapter.after_review_run(&meta, run, outcome.as_str(), None, Vec::new(), true).await?;
    }
  }
  // Every follow-up has registered its review by now. A replay that crashed before a run's end reached the worktree
  // target removal, so the session's newest run gets it here.
  if let Some(newest) = run_records.last()
    && task_facts.terminal_run_outcome(&newest.id)?.is_some()
  {
    adapter.remove_idle_worktree_target(session_id, newest).await;
  }
  Ok(())
}

/// Whether the startup replay owes a successful implement work run its review (`_replay_owes_review`). The live finish
/// path's verdict, re-derived: the task is still open, and no other work run followed this one. A work run with no
/// `started_at` followed too, since the live path read its reservation as a pause.
pub fn replay_owes_review(task_open: bool, run_records: &[RunRecord], run: &RunRecord) -> bool {
  if !task_open {
    return false;
  }
  for other in run_records {
    if other.kind != RunKind::Work || other.id == run.id {
      continue;
    }
    let Some(other_started) = other.started_at else {
      return false;
    };
    if run.started_at.is_none_or(|run_started| (other_started, &other.id) > (run_started, &run.id)) {
      return false;
    }
  }
  true
}

#[derive(Default)]
struct ReplayWorkFacts {
  count: usize,
  unstarted_count: usize,
  latest_started_at: Option<UtcDateTime>,
}

#[derive(Default)]
struct ReplayReviewFacts<'a> {
  work_count: usize,
  unstarted_work_count: usize,
  work_by_id: HashMap<&'a str, ReplayWorkFacts>,
  latest_started_work: Option<(UtcDateTime, &'a str)>,
  second_latest_started_work: Option<(UtcDateTime, &'a str)>,
}

impl ReplayReviewFacts<'_> {
  fn owes_review(&self, task_open: bool, run: &RunRecord) -> bool {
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

fn replay_review_facts_until<'a>(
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

/// The reattach hold of a live run's process: its backend lifecycle reserves the login the process already uses,
/// read from the process's environment. The lifecycle is the one of the member the run's process runs on, as the
/// resume resolves it. A run whose backend names no lifecycle that takes one — or whose backend the config no longer
/// resolves — follows without a hold.
fn reattach_hold(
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
      tracing::warn!(target: "charliebot_tasks", run_id = %run.id, pid, error = %error, "task_recovery_reattach_hold_skipped");
      ReattachHold::none()
    }
  }
}

/// `resume_run`'s checks and enqueue. True when the manager follow's tracker took over the registered pair.
async fn resume_run_checked(
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  run_id: &str,
  is_alive: Option<ResumeLiveness>,
  hold: ReattachHold,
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
  let is_alive = match is_alive {
    Some(is_alive) => is_alive,
    None => {
      let boot = identity::read_host_boot_time().context("reading the host boot time for a re-attach")?;
      let probe = run_alive_probe(Some(pid), Some(pid_start), run.started_at.map(UtcDateTime::into_inner), boot);
      Arc::new(probe) as ResumeLiveness
    }
  };
  let meta =
    store.load_meta(session_id).await?.ok_or_else(|| StoreError::not_found(format!("task {session_id} not found")))?;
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
  // The process, live or drained, ran on the member its session recorded for the turn, so the resume keeps that
  // member's login. A run the restart launches anew takes the pool's present pick instead, in the launch path.
  let option = match adapter.resolve_reattached_run_backend(&cfg, &meta, &run) {
    Ok(option) => option,
    Err(error) => {
      adapter.land_resume_refusal(&meta, &run, &error, &is_alive).await?;
      return Ok(false);
    }
  };
  if meta.profile == TaskProfile::Worker && crate::prompts::WORKER_KINDS.contains(&run.kind.as_str()) {
    adapter.resume_worker_run(&meta, &run, &option, is_alive, ended_at, source).await?;
    return Ok(false);
  }
  if meta.profile != TaskProfile::Manager || run.kind != RunKind::ManagerTurn {
    bail!("run {run_id} (profile={}, kind={}) has no resume adapter", meta.profile.as_str(), run.kind.as_str());
  }
  let receiver = enqueue_manager_resume(adapter, &meta, &run, &option, is_alive, ended_at).await?;
  track_manager_follow(adapter, session_id, run_id, receiver, hold);
  Ok(true)
}

/// Hand a live or drained manager turn to the per-session queue (`_resume_manager_turn`). The queue's consumer runs the
/// follow before any queued turn spawns, and resolves the returned receiver with the turn's result.
/// The spawn callback of a re-attached manager turn. The follow's relay runs the turn on another login as a new
/// process of the same run, so its launch is recorded like a fresh turn's: a later restart re-attaches to that
/// process, not the one the follow replaced.
fn resume_spawn_callback(features: Arc<FeatureContext>, session_id: String, run_id: String) -> TaskSpawnCallback {
  Arc::new(move |pid, pid_start| {
    let features = Arc::clone(&features);
    let session_id = session_id.clone();
    let run_id = run_id.clone();
    Box::pin(async move {
      let pid_start = pid_start.ok_or_else(|| anyhow!("run {run_id} spawned without a pinned pid_start"))?;
      features.store.record_launch(&session_id, &run_id, pid, &pid_start).await?;
      Ok(())
    })
  })
}

async fn enqueue_manager_resume(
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
  let started_at = run
    .started_at
    .with_context(|| format!("run {} records a process but no started_at; nothing to re-attach", run.id))?;
  let (Some(pid), Some(pid_start)) = (run.pid, run.pid_start.clone()) else {
    bail!("run {} records no launched process identity; nothing to re-attach", run.id);
  };
  let callbacks: SessionCallbacks = adapter.turn_callbacks();
  let on_task_spawn = resume_spawn_callback(Arc::clone(&adapter.features), session_id.to_string(), run.id.clone());
  let on_task_finish = adapter.manager_finish_recorder(
    meta,
    &run.id,
    option,
    raw_log.clone(),
    ended_at,
    Arc::clone(&callbacks.persist_and_broadcast),
  );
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
        // A resumed turn records no input ids: its MasterRunRecord is built without them, and master_done input ids
        // are set only when the item has them.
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

/// Release a manager follow's registry pair when the queue resolves it, and hand an out-of-space failure to the
/// end-landing retry. The follow is never awaited: the boot pass must not wait on the queue.
fn track_manager_follow(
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
        if error.downcast_ref::<TurnLetGo>().is_none() && error.downcast_ref::<TurnCancelled>().is_none() {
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

/// Land a manager resume's error as its turn's end, the way a first launch lands the same failure: a failed end record,
/// the "Turn failed" notice and the node's pending inputs. A run that already ended keeps its record.
async fn land_manager_resume_failure(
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
    tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %landing_error, "manager_resume_failure_landing_failed");
  }
}

/// Land a terminal run's end metadata from its raw log (`repair_end_metadata`). The terminal fact is authoritative; the
/// write fills only the empty fields.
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
    let cfg = adapter.features.config.get().context("reading the configuration for a metadata repair")?;
    let option = adapter.resolve_run_backend(&cfg, run)?;
    let meta = adapter
      .features
      .store
      .get_session(session_id)
      .await?
      .with_context(|| format!("run {} repairs end metadata but session {session_id} has no metadata", run.id))?;
    let log_dir = raw_path.parent().context("run raw log has no parent directory")?;
    let translate =
      master_run::build_fresh_translate(&adapter.features, &cfg, Some(&option), &meta, run.kind, &run.id, log_dir)?;
    let (_, _, scanned) = transport_recovery::scan_result_exit(&raw_path, translate)?;
    exit_code = scanned;
  }
  let mut finish = RunOutcome::new(outcome);
  finish.exit_code = Some(exit_code);
  finish.ended_at = ended_at;
  adapter.dispatch.finish_run(session_id, &run.id, finish).await?;
  Ok(())
}

/// Start the node's end-landing retry task (`start_run_end_landing_retry`). A second request for the node is a no-op,
/// and the task is process-local: the next boot's pass takes over after a stop.
pub(crate) fn start_end_landing_retry(adapter: TaskExecutionAdapter, session_id: &str, run_id: Option<&str>) {
  let session = session_id.to_string();
  let run = run_id.map(str::to_string);
  let inserted =
    adapter.recovery.landing_retries.lock().expect("landing retry set is not poisoned").insert(session.clone());
  if !inserted {
    return;
  }
  let interval = adapter.recovery.landing_retry_interval();
  tokio::spawn(async move {
    wait_for_triggering_run_release(|| run.as_deref().is_some_and(|run_id| adapter.drives_run(&session, run_id))).await;
    let pass_adapter = adapter.clone();
    let pass_session = session.clone();
    let result = retry_while_out_of_space(interval, &session, run.as_deref(), move || {
      let adapter = pass_adapter.clone();
      let session = pass_session.clone();
      async move {
        let drives = |candidate: &RunRecord| adapter.drives_run(&session, &candidate.id);
        let mut counters = PassCounters::default();
        reconcile_node(&adapter.features, &adapter, &session, &mut counters, Some(&drives)).await
      }
    })
    .await;
    adapter.recovery.landing_retries.lock().expect("landing retry set is not poisoned").remove(&session);
    if let Err(error) = result {
      tracing::error!(target: "charliebot_tasks", session_id = %session, error = %format!("{error:#}"), "task_recovery_node_failed");
    }
  });
}

async fn wait_for_triggering_run_release(mut is_driven: impl FnMut() -> bool) {
  while is_driven() {
    tokio::time::sleep(DRIVEN_RUN_RELEASE_POLL_INTERVAL).await;
  }
}

/// Run `pass` until a round completes (`_run_end_landing_retry`). A round that fails for lack of space waits
/// `interval` and runs again. Any other error ends the retry and is returned.
pub(crate) async fn retry_while_out_of_space<F, Fut>(
  interval: Duration,
  session_id: &str,
  run_id: Option<&str>,
  mut pass: F,
) -> anyhow::Result<()>
where
  F: FnMut() -> Fut,
  Fut: Future<Output = anyhow::Result<()>>,
{
  loop {
    match pass().await {
      Ok(()) => return Ok(()),
      Err(error) if is_out_of_space_error(error.as_ref()) => {
        tracing::warn!(
          target: "charliebot_tasks",
          session_id,
          run_id,
          error = %format!("{error:#}"),
          "run_end_landing_retry"
        );
        tokio::time::sleep(interval).await;
      }
      Err(error) => return Err(error),
    }
  }
}

fn controller_for_sequence(features: &FeatureContext, kind: &str) -> Option<Arc<dyn SequenceController>> {
  features.hooks.sequence_controllers().find(|controller| controller.sequence_kind() == kind).cloned()
}

/// The task-tree handle the sequence controllers use: the dispatcher, the completion owner, the store's session events,
/// and the adapter as the launch executor.
pub fn sequence_tree(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
) -> anyhow::Result<StoreSequenceTree> {
  let dispatch: Arc<dyn SequenceDispatch> = Arc::<Dispatcher>::clone(&adapter.dispatch);
  let completion: Arc<dyn SequenceCompletion> = adapter.completion.clone();
  let session_events: Arc<dyn SequenceSessionEvents> = Arc::new(StoreSessionEvents(Arc::clone(&features.store)));
  let executor: Arc<dyn SequenceExecutor> = Arc::new(adapter.clone());
  Ok(StoreSequenceTree::new(
    Arc::clone(&features.store),
    SequenceTreeRuntime {
      dispatch,
      completion,
      session_events,
      executor: Some(executor),
      startup_stop: features.services.startup_stop.clone(),
    },
  ))
}

/// The store's session-event aggregation, as the sequence tree reads it.
struct StoreSessionEvents(Arc<Store>);

impl SequenceSessionEvents for StoreSessionEvents {
  fn prime_aggregator<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, StoreResult<u64>> {
    Box::pin(async move { self.0.prime_aggregator(session_id).await })
  }

  fn announce_appended_event<'a>(
    &'a self,
    session_id: &'a str,
    event: &'a ChatEvent,
    epoch: u64,
  ) -> BoxFuture<'a, StoreResult<()>> {
    Box::pin(async move { self.0.announce_appended_event(session_id, event, epoch).await })
  }
}

/// A file time as the store's UTC timestamp, truncated to microseconds.
fn to_utc(value: OffsetDateTime) -> anyhow::Result<UtcDateTime> {
  let micros = value.replace_nanosecond(value.nanosecond() / 1_000 * 1_000)?;
  let text = micros.format(&Rfc3339)?;
  UtcDateTime::parse(&text).with_context(|| format!("converting the file time {text}"))
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
