//! The startup reconcile of task-tree nodes, the end-landing retry, and the let-go step at
//! shutdown.
//!
//! The walk runs before the port opens. A node pass runs its steps in this order: an interrupted
//! prompt edit lands its fact; stop requests win; a launched run that is still alive re-attaches. A
//! dead run is returned to the launch steps, which run after the port opens (`recovery/launch.rs`):
//! they drain the dead runs, replay the follow-ups of terminal runs (a run whose backend or model
//! does not resolve closes failed here, `resume_refusal`), recover undelivered reports, dispatch
//! pending inputs, and start the held runs that a restart left (`adopt_held_runs`). The boot marker
//! is written only after the launches end, so a stop before then makes the next boot repeat them.

use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(feature = "test-hooks")]
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::Context;
use charliebot_agents::transport::identity;
use charliebot_core::event_types;
use charliebot_services::StartupStop;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::hooks::ReattachHold;
use charliebot_services::sequence::{SequenceController, StoreSequenceTree};
use charliebot_store::boot_proof::{BootProof, SkipProofRow, SkipProofSource};
use charliebot_store::metadata::{SessionMetadata, TaskType, UtcDateTime};
use charliebot_store::run_records::{RunKind, RunOutcomeKind, RunRecord};
use charliebot_store::{PromptScope, StoreError};
use futures_util::future::BoxFuture;

use crate::boot_marker::{BootMarker, read_boot_recovery_marker};
use crate::execution::{ResumeWait, TaskExecutionAdapter, is_out_of_space_error};
use crate::master_state::ResumeLiveness;

pub use crate::execution::{RUN_END_LANDING_RETRY_INTERVAL, closed_task_stop_request_id};
const DRIVEN_RUN_RELEASE_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// A durable file whose mtime is no earlier than the marker minus this slack keeps its node. The
/// kernel stamps `st_mtime` from its coarse clock, which can lag the fine-clock pass start by about
/// two ticks (~2 ms at 500 Hz), so the slack must exceed that lag.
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
  let marker_ns = charliebot_core::timefmt::file_time_ns(
    marker_instant.unix_timestamp(),
    i64::from(marker_instant.nanosecond()),
  );
  let slack_ns = (MARKER_MTIME_SLACK_SECONDS as i128) * 1_000_000_000;
  // A node without a log or metadata file cannot be skipped: the check treats it as changed.
  let file_after_marker = match source {
    None => true,
    Some(source) => {
      source.log_changed_since(marker_ns, slack_ns)
        || source.meta_changed_since(marker_ns, slack_ns)
    }
  };

  // The state decides a keep before any file's age does.
  if features.store.task_state_fast(session_id)? == "open" {
    return Ok(SkipCheck::Keep("state_open"));
  }
  if file_after_marker {
    return Ok(SkipCheck::Keep("file_after_marker"));
  }

  // The walk holds every session's run listings, so this listing is kept for the node's pass, which
  // would otherwise read the same run records again.
  let runs = features.store.list_run_records_sync(session_id)?;
  // Asked of every run first: the other two reasons then hold only for a session whose runs have all ended.
  if runs.iter().any(|run| run.ended_at.is_none()) {
    return Ok(SkipCheck::Keep("run_unended"));
  }
  for run in &runs {
    if run.sequence_ref.is_some() {
      return Ok(SkipCheck::Keep("sequence_ref"));
    }
    if let Some(worktree_path) = run.worktree_path.as_deref().filter(|path| !path.is_empty()) {
      // A path that cannot be stat'ed counts as absent, so the pass continues past it. An error
      // other than not-found logs a warning, which keeps that error visible.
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
    && features.store.node_state(session_id)?.runs.terminal_outcome(&last_work_run.id)?
      == Some(RunOutcomeKind::Failed)
  {
    return Ok(SkipCheck::Keep("cold_read_failed"));
  }
  // The listing is in `(started_at, id)` order, so its last record is the session's newest run.
  Ok(SkipCheck::Skip { newest_backend: runs.last().and_then(|run| run.backend.clone()) })
}

/// Test hooks over the recovery state (feature `test-hooks`): a shorter end-landing retry interval,
/// and read access to the nodes with a live retry task and to the resume follows this process
/// holds.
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
    *self.recovery.landing_retry_interval.lock().expect("landing retry interval is not poisoned") =
      Some(interval);
  }

  /// Replace the bound a held-run pass puts on each held run's dispatch, for every pass this
  /// adapter runs from now on.
  pub fn set_held_dispatch_wait(&self, wait: Duration) {
    *self.recovery.held_dispatch_wait.lock().expect("held dispatch wait is not poisoned") =
      Some(wait);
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

/// The adapter operations the recovery owns, as instance accessors: the launch and after-run paths
/// reach them through the adapter they hold, without naming this module.
impl TaskExecutionAdapter {
  /// Re-attach one launched run, a live one that the pass follows. The call returns once the run's
  /// follow has ended; a manager turn is the exception, and its call returns once the turn is queued.
  /// `hold` is the login reservation the reattach took for the run; the follow holds it until the
  /// run's follow ends. A run whose backend or model does not resolve closes failed instead, and its
  /// parent hears why (`land_resume_refusal`).
  pub async fn resume_run(
    &self,
    session_id: &str,
    run_id: &str,
    is_alive: Option<ResumeLiveness>,
    hold: ReattachHold,
  ) -> anyhow::Result<()> {
    self.resume_run_waiting(session_id, run_id, is_alive, hold, ResumeWait::UntilFollowEnds).await
  }

  /// Drain one dead run for the after-port pass: its process ended unseen, so the resume lands the
  /// run's end from its raw log. A worker run's call returns once its follow has started, and the
  /// follow records the end when the relaunched turn ends. The pass never waits for an agent turn.
  pub async fn resume_drained_run(&self, session_id: &str, run_id: &str) -> anyhow::Result<()> {
    let ended = Arc::new(|| false) as ResumeLiveness;
    self
      .resume_run_waiting(
        session_id,
        run_id,
        Some(ended),
        ReattachHold::none(),
        ResumeWait::UntilFollowStarts,
      )
      .await
  }

  /// The checks, the resume and the release of the registered pair, with the worker run's `wait`.
  async fn resume_run_waiting(
    &self,
    session_id: &str,
    run_id: &str,
    is_alive: Option<ResumeLiveness>,
    hold: ReattachHold,
    wait: ResumeWait,
  ) -> anyhow::Result<()> {
    let key = (session_id.to_string(), run_id.to_string());
    if self.skip_refused_resume(session_id, run_id) {
      return Ok(());
    }
    self
      .recovery
      .resume_follows
      .lock()
      .expect("resume follow set is not poisoned")
      .insert(key.clone());
    let result = resume_run_checked(self, session_id, run_id, is_alive, hold, wait).await;
    if let Err(error) = &result {
      self.record_resume_refusal(session_id, run_id, error);
    }
    // Ownership passes to a follow task (the manager follow's tracker, or a worker follow that the
    // call returned before) only on success; every other exit releases the pair here.
    if !matches!(result, Ok(true)) {
      self.recovery.resume_follows.lock().expect("resume follow set is not poisoned").remove(&key);
    }
    result.map(|_| ())
  }

  /// Start the node's end-landing retry task; a second request for the node is a no-op.
  pub(crate) fn start_run_end_landing_retry(&self, session_id: &str, run_id: Option<&str>) {
    start_end_landing_retry(self.clone(), session_id, run_id)
  }

  /// The registered controller that owns a sequence kind, or `None` when no registered controller
  /// claims it (its package was deleted).
  pub(crate) fn owning_controller(&self, kind: &str) -> Option<Arc<dyn SequenceController>> {
    controller_for_sequence(&self.features, kind)
  }

  /// The task-tree handle the sequence controllers use: the dispatcher, the completion owner, the
  /// store's session events, and this adapter as the launch executor.
  pub(crate) fn sequence_tree(&self) -> anyhow::Result<StoreSequenceTree> {
    sequence_tree(&self.features, self)
  }
}

pub(crate) mod launch;
mod replay;
mod shared;

use replay::{reattach_hold, resume_run_checked};
pub use replay::{replay_followups, replay_owes_review};
use shared::{
  NodePassTimer, PassSteps, SessionTimer, StepTotals, blocking_batch, controller_for_sequence,
  reconcile_node_until_stopped,
};
pub use shared::{PassCounters, sequence_tree};

use charliebot_services::lifespan::spawn_after_port;
use launch::{DeferredLaunch, PassTail, record_pass_failure};

/// The startup recovery step: a pass error is logged and the server starts anyway. The adapter is a
/// wiring fact, so its absence fails startup. The walk's launches wait for the port: the step's
/// walk is what a page or a write reads, and the launches run once the port is open.
pub fn recovery_step(adapter: Arc<TaskExecutionAdapter>) -> BoxFuture<'static, anyhow::Result<()>> {
  Box::pin(async move {
    let features = Arc::clone(&adapter.features);
    #[cfg(debug_assertions)]
    wait_test_recovery_gate(&features).await?;
    let started = Instant::now();
    let outcome = walk_task_tree(&features, &adapter).await;
    crate::deferred_landing::spawn_drain(Arc::clone(&adapter));
    match outcome {
      Ok(PassEnd::Launch(tail)) => {
        crate::deferred_landing::hold_for_launches(&adapter);
        spawn_after_port(
          "task_tree_launches",
          Box::pin(async move {
            let result = launch::run(&adapter, tail).await;
            crate::deferred_landing::release_after_launches(adapter);
            result.map(|_| ())
          }),
          features,
        )
      }
      Ok(PassEnd::Done(counters)) if !features.services.startup_stop.is_cancelled() => {
        launch::log_pass_done(
          &counters,
          started.elapsed(),
          Duration::ZERO,
          features.store.foreign_run_count(),
        );
      }
      Ok(PassEnd::Done(_)) => {}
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
  let value = value.into_string().map_err(|_| anyhow::anyhow!("{DELAY_ENV} is not Unicode"))?;
  let delay_ms = value.parse::<u64>().with_context(|| format!("parsing {DELAY_ENV}"))?;
  tracing::info!(target: "charliebot_tasks", delay_ms, "task_tree_recovery_test_gate");
  let stop = features.services.startup_stop.clone();
  tokio::select! {
    _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
    _ = stop.cancelled() => {}
  }
  Ok(())
}

/// On SIGINT and bind failure, cancel each run launch and then each session consumer. A cancelled
/// launch leaves its run for the next boot (`TaskExecutionAdapter::let_go_launches`); each running
/// turn detaches when its record is durable and terminates otherwise. The launches go first so that
/// a manager launch never reaches the stopped queue. SIGTERM skips this step: the server restores
/// the default disposition and raises SIGTERM again. A failure of the first half still runs the
/// second.
pub fn let_go_step(adapter: Arc<TaskExecutionAdapter>) -> BoxFuture<'static, anyhow::Result<()>> {
  Box::pin(async move {
    let launches = adapter.let_go_launches().await;
    let consumers = adapter.queue.shutdown().await;
    match (launches, consumers) {
      (Ok(()), result) | (result, Ok(())) => result,
      (Err(launch_error), Err(consumer_error)) => Err(
        consumer_error
          .context(format!("cancelling the run launches also failed: {launch_error:#}")),
      ),
    }
  })
}

/// One session that reached the walk's full pass, with the metadata its absence proof reads.
struct FullPassSession {
  session_id: String,
  meta: SessionMetadata,
  /// The start of the last pass that completed every step for this node, when the boot marker names
  /// one. A run whose end is older had its follow-up applied by that pass, so this boot's replay
  /// serves it instead of re-running it.
  completed_before: Option<UtcDateTime>,
  /// See [`DeferredLaunch::quiet`].
  quiet: bool,
}

/// One session directory's verdict from the walk's skip check.
enum WalkEntry {
  /// No node: the directory, its metadata file or its metadata is missing.
  Absent,
  /// The check failed on this session's own files.
  Failed { session_id: String, error: anyhow::Error },
  /// The boot marker or its skip proof skips the node's pass.
  Skipped { session_id: String, newest_backend: Option<String>, source: Option<SkipProofSource> },
  /// The node takes its full pass; the keep reason is absent when no marker was read.
  Kept { reason: Option<&'static str>, session: Box<FullPassSession> },
}

/// Reconcile every node this home owns, in sorted directory order
/// (`task_recovery.reconcile_task_tree`). The sequence controllers repair their state first: the
/// improve controller takes over its running loops.
///
/// A pass that runs to its end logs `task_tree_recovery_phases`, the milliseconds of each phase in
/// run order: the sequence controllers' reconcile, the session listing, the skip checks, the
/// absence proofs, the fact scans with their seals and the node passes; the whole-log reads and
/// run-record reads the node passes made. The launch steps log their own phases after the port
/// opens (`task_tree_launch_phases`), the report recipients' scans among them. Three fields split
/// the node passes by step ([`StepTotals`]): `node_pass_step_ms`, `node_pass_step_file_reads` and
/// `node_pass_step_file_read_bytes`. A run follow that an earlier pass started in the background
/// can read while a later pass runs; its reads count toward that later pass's running step.
///
/// A node pass serves most of its replay from the pass the marker names: a run that ended before
/// that pass started already had its follow-up applied there, so re-running it would land nothing.
/// Only the session's newest run keeps its full follow-up, which is the one place a close request
/// that arrived later acts. The whole pass, its launches included: the walk, then the launches at
/// once. The boot step runs the launches after the port opens instead, through [`walk_task_tree`].
pub async fn reconcile_task_tree(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
) -> anyhow::Result<PassCounters> {
  match walk_task_tree(features, adapter).await? {
    PassEnd::Done(counters) => Ok(counters),
    PassEnd::Launch(tail) => launch::run(adapter, tail).await,
  }
}

/// How the walk ends: a pass with nothing to launch, or the launches that wait for the port.
pub(crate) enum PassEnd {
  Done(PassCounters),
  Launch(PassTail),
}

/// The walk of a boot pass, before the port opens: the state steps of each node. Its launch steps
/// are left in the returned [`PassTail`].
pub(crate) async fn walk_task_tree(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
) -> anyhow::Result<PassEnd> {
  let started = Instant::now();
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
    return Ok(PassEnd::Done(counters));
  }
  let sessions_dir = cfg.sessions_dir();
  if !sessions_dir.is_dir() {
    return Ok(PassEnd::Done(counters));
  }
  let started_at = UtcDateTime::now();
  let marker = read_boot_recovery_marker(&cfg.charliebot_home)?;
  let marker_text = marker.as_ref().map(|marker| marker.pass_started_at.to_isoformat_text());
  adapter.replace_refused_nodes(
    marker.as_ref().map_or_else(BTreeSet::new, |marker| marker.refused_sessions.clone()),
  );
  // The last pass's skip verdicts, each valid only while its node's log and metadata keep the
  // identities it recorded.
  let skip_proof = BootProof::read(&cfg.charliebot_home);
  let mut failed_sessions = BTreeSet::new();
  let mut proven_skips: Vec<SkipProofRow> = Vec::new();

  let tree = sequence_tree(features, adapter)?;
  for controller in features.hooks.sequence_controllers() {
    if stop.is_cancelled() {
      return Ok(PassEnd::Done(counters));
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
  // The skip checks may serve their lifecycle verdicts from the proof, so the pass opens before
  // them. The run listings are held from the first check on, so a kept node's runs are read once
  // for its check and its pass.
  features.store.begin_boot_lifecycle_pass(skip_proof.lifecycle_rows());
  let _run_lists = features.store.hold_all_run_lists();
  // The skip checks only read, and no node pass has run yet, so the checks run in parallel and
  // their verdicts are applied in the walk's order. A check reads one session's files, so its
  // error fails that session alone.
  let check_features = Arc::clone(features);
  let (_, entries) =
    blocking_batch("recovery_skip_check", session_dirs, None, &stop, move |session_dir| {
      examine_session_dir(&check_features, session_dir, marker.as_ref(), &skip_proof)
        .unwrap_or_else(|error| WalkEntry::Failed {
          session_id: session_dir.file_name().unwrap_or_default().to_string_lossy().into_owned(),
          error,
        })
    })
    .await?;
  let Some(entries) = entries else {
    return Ok(PassEnd::Done(counters));
  };
  let mut candidates: Vec<FullPassSession> = Vec::new();
  for entry in entries {
    match entry {
      WalkEntry::Absent => {}
      WalkEntry::Failed { session_id, error } => {
        counters.nodes += 1;
        record_pass_failure(adapter, &session_id, error, &mut failed_sessions)?;
      }
      WalkEntry::Skipped { session_id, newest_backend, source } => {
        counters.nodes += 1;
        if let Some(backend) = newest_backend.as_deref() {
          features.store.note_run_backend(&session_id, backend);
        }
        if let Some(source) = source {
          // A proven skip certifies an idle node, so its activity verdict is filled before the
          // port opens. A refused skip proves nothing and fills nothing.
          features.store.note_recovery_idle(&session_id);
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
    return Ok(PassEnd::Done(counters));
  }
  let skip_checks_ms = phase_ms();
  // A session with no task boundary, no run directory and no prompt ref has nothing to reconcile:
  // its pass can only report the absence. `has_no_task_node` proves that from the raw event bytes,
  // so the pass here reports the same absence without folding the log. Each proof reads only its
  // own session's files, so the whole batch proves in parallel before the passes run in the walk's
  // order. A probe that cannot read the session's files fails the node, as a node pass that cannot
  // read them does. Each proof also takes its log's size, the scan's cost below; a log that cannot
  // be stat'ed costs nothing there, and its scan reports the error.
  let proof_features = Arc::clone(features);
  let (candidates, proofs) =
    blocking_batch("recovery_absence_proof", candidates, None, &stop, move |candidate| {
      let _session_timer =
        SessionTimer { session_id: candidate.session_id.clone(), started: Instant::now() };
      let log_bytes =
        std::fs::metadata(proof_features.store.chat_events_path(&candidate.session_id))
          .map_or(0, |metadata| metadata.len());
      (proof_features.store.has_no_task_node(&candidate.meta), log_bytes)
    })
    .await?;
  let Some(proofs) = proofs else {
    return Ok(PassEnd::Done(counters));
  };
  let (no_nodes, log_bytes): (Vec<_>, Vec<_>) = proofs.into_iter().unzip();
  let absence_proofs_ms = phase_ms();
  // Each node pass reads its node's facts, which a full read folds from the whole log, and lists
  // its run records several times. The fact scans and the run listings read only their own
  // session's files, so they run in parallel here: each pass starts from its scanned facts sealed
  // to the log's identity and reads its runs from the held listing, and it loads the log only where
  // a step needs its chat content. A seal checks the log's identity, so a log that an earlier pass
  // appended to after its scan is read by its own pass; a run-record write drops its session's held
  // listing. The largest logs start first, so the phase ends close to its total work spread across
  // the threads.
  let pass_nodes: Vec<(String, bool)> = candidates
    .iter()
    .zip(&no_nodes)
    .map(|(candidate, no_node)| (candidate.session_id.clone(), matches!(no_node, Ok(false))))
    .collect();
  let scan_features = Arc::clone(features);
  let (_, scans) = blocking_batch(
    "recovery_fact_scan",
    pass_nodes,
    Some(log_bytes),
    &stop,
    move |(session_id, takes_pass)| {
      takes_pass.then(|| {
        scan_features.store.list_run_records_sync(session_id)?;
        scan_features.store.scan_live_facts(session_id)
      })
    },
  )
  .await?;
  let Some(scans) = scans else {
    return Ok(PassEnd::Done(counters));
  };
  // Every scan is sealed before the first pass, so a pass that reads another node's facts answers
  // from that node's scan. A read that failed, or a scan that changed under its read, seals
  // nothing. That node's pass then reads its files itself and fails the node on an error that
  // persists.
  let candidate_ids: HashSet<&str> =
    candidates.iter().map(|candidate| candidate.session_id.as_str()).collect();
  let mut recipients = BTreeSet::new();
  let mut fact_scan_bytes = 0u64;
  let mut fact_scan_checkpoint_bytes = 0u64;
  let candidate_scan_pairs = candidates.iter().zip(scans);
  for (candidate, scan) in candidate_scan_pairs {
    let sealed = scan.map(|scan| match scan? {
      Some(scan) => {
        fact_scan_bytes += scan.read_bytes();
        fact_scan_checkpoint_bytes += scan.checkpoint_bytes();
        let others =
          scan.report_recipients().filter(|recipient| !candidate_ids.contains(recipient));
        recipients.extend(others.map(str::to_string));
        Ok::<bool, StoreError>(features.store.seal_scanned_facts(&candidate.session_id, &scan)?)
      }
      None => Ok(false),
    });
    if let Some(Err(error)) = sealed {
      tracing::warn!(target: "charliebot_tasks", session_id = %candidate.session_id, error = %error, "task_recovery_read_ahead_failed");
    }
  }
  // The report recipients that no pass covers are scanned after the port: only the report checks of
  // the launch steps read their facts, and the launch scans them before its first node.
  let recipients: Vec<String> = recipients.into_iter().collect();
  let fact_scans_ms = phase_ms();
  let file_reads_before_passes = features.store.history_work().file_reads;
  let run_record_reads_before_passes = features.store.run_record_read_count();
  let mut step_totals = StepTotals::default();
  let mut launches: Vec<DeferredLaunch> = Vec::new();
  let candidate_no_node_pairs = candidates.into_iter().zip(no_nodes);
  for (candidate, no_node) in candidate_no_node_pairs {
    if stop.is_cancelled() {
      return Ok(PassEnd::Done(counters));
    }
    let session_id = candidate.session_id;
    let completed_before = candidate.completed_before;
    let quiet = candidate.quiet;
    let mut pass_timer = NodePassTimer::start(&features.store, session_id.clone());
    let result = match no_node {
      Ok(true) => Some(Err(anyhow::Error::new(
        charliebot_store::task_node_absence::not_a_task_tree_node(&session_id),
      ))),
      Ok(false) => {
        // No session channel has a subscriber before the server binds, so the pass builds no
        // aggregator for one.
        let state = reconcile_node_state(
          features,
          adapter,
          &session_id,
          &mut counters,
          None,
          Some(&stop),
          &mut pass_timer.steps,
        );
        reconcile_node_until_stopped(
          &stop,
          charliebot_store::hold_tree_index_age(charliebot_store::hold_aggregator_builds(state)),
        )
        .await
      }
      Err(error) => Some(Err(anyhow::Error::new(error))),
    };
    let Some(result) = result else {
      return Ok(PassEnd::Done(counters));
    };
    step_totals.add(&pass_timer.steps);
    match result {
      Ok(Some(dead_runs)) => {
        launches.push(DeferredLaunch { session_id, completed_before, quiet, dead_runs })
      }
      Ok(None) => {}
      Err(error) => record_pass_failure(adapter, &session_id, error, &mut failed_sessions)?,
    }
  }
  let node_passes_ms = phase_ms();
  let node_pass_file_reads = features.store.history_work().file_reads - file_reads_before_passes;
  let node_pass_run_record_reads =
    features.store.run_record_read_count() - run_record_reads_before_passes;
  let (node_pass_step_ms, node_pass_step_file_reads, node_pass_step_file_read_bytes) =
    step_totals.texts();
  tracing::info!(
    target: "charliebot_tasks",
    sequence_reconcile_ms,
    listing_ms,
    skip_checks_ms,
    absence_proofs_ms,
    fact_scans_ms,
    node_passes_ms,
    node_pass_file_reads,
    node_pass_run_record_reads,
    fact_scan_bytes,
    fact_scan_checkpoint_bytes,
    node_pass_step_ms = %node_pass_step_ms,
    node_pass_step_file_reads = %node_pass_step_file_reads,
    node_pass_step_file_read_bytes = %node_pass_step_file_read_bytes,
    "{}",
    event_types::TASK_TREE_RECOVERY_PHASES_EVENT
  );
  if stop.is_cancelled() {
    return Ok(PassEnd::Done(counters));
  }
  counters.marker = marker_text;
  Ok(PassEnd::Launch(PassTail {
    home: cfg.charliebot_home.clone(),
    started_at,
    walk: started.elapsed(),
    walk_done: Instant::now(),
    counters,
    launches,
    failed_sessions,
    proven_skips,
    recipients,
  }))
}

/// The skip check of one session directory: whether it holds a node, and whether the boot marker or
/// its skip proof skips that node.
fn examine_session_dir(
  features: &FeatureContext,
  session_dir: &Path,
  marker: Option<&BootMarker>,
  proof: &BootProof,
) -> anyhow::Result<WalkEntry> {
  // The metadata file's stat answers both "this directory holds a node" and the proof's metadata
  // identity, and the log's stat completes the proof's identity. A served node therefore costs two
  // stats, not four.
  let Some(meta_identity) = SkipProofSource::metadata_file(session_dir) else {
    return Ok(WalkEntry::Absent);
  };
  let session_id = session_dir
    .file_name()
    .and_then(|name| name.to_str())
    .with_context(|| format!("session directory name is not UTF-8: {}", session_dir.display()))?
    .to_string();
  let _session_timer = SessionTimer { session_id: session_id.clone(), started: Instant::now() };
  let source = SkipProofSource::read(session_dir, meta_identity)
    .with_context(|| format!("stating {}", session_dir.display()))?;
  if let Some(marker) = marker {
    // A node whose failure was an upstream refusal takes no pass, whatever its files say, until its
    // refusal is cleared (`recovery_refusal`): repeating the refused call would fail the same way.
    if marker.refused_sessions.contains(&session_id) {
      tracing::info!(target: "charliebot_tasks", session_id, "task_recovery_refused_skip");
      return Ok(WalkEntry::Skipped { session_id, newest_backend: None, source: None });
    }
    // A node whose last pass failed takes its full pass, whatever the marker or the proof says
    // about its files.
    if marker.failed_sessions.contains(&session_id) {
      let Some(meta) = features.store.get_session_cached_or_read_sync(&session_id)? else {
        return Ok(WalkEntry::Absent);
      };
      return Ok(WalkEntry::Kept {
        reason: Some("failed_pass"),
        session: Box::new(FullPassSession {
          session_id,
          meta: meta.as_ref().clone(),
          completed_before: None,
          quiet: false,
        }),
      });
    }
    // A row whose identities still hold answers the node's verdict without reading a tail, a run
    // listing or a worktree path, so the boot's skip-check cost follows the nodes that changed
    // since the proof was written.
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
      SkipCheck::Skip { newest_backend } => {
        return Ok(WalkEntry::Skipped { session_id, newest_backend, source });
      }
    },
  };
  let completed_before = marker.map(|marker| marker.pass_started_at);
  // Both reasons follow the checks that keep an open task, a changed file and an unended run.
  let quiet =
    completed_before.is_some() && matches!(reason, Some("sequence_ref" | "worktree_exists"));
  Ok(WalkEntry::Kept {
    reason,
    session: Box::new(FullPassSession {
      session_id,
      meta: meta.as_ref().clone(),
      completed_before,
      quiet,
    }),
  })
}

/// One node's pass (`task_execution._reconcile_node`). `is_driven` marks the runs this process
/// already drives: the end-landing retry passes it so that steps 1 and 2 never start a second
/// driver, and the boot pass passes None.
pub async fn reconcile_node(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  counters: &mut PassCounters,
  is_driven: Option<&(dyn Fn(&RunRecord) -> bool + Sync)>,
) -> anyhow::Result<()> {
  let mut steps = PassSteps::start(&features.store);
  if let Some(dead_runs) =
    reconcile_node_state(features, adapter, session_id, counters, is_driven, None, &mut steps)
      .await?
  {
    launch::drain_runs(adapter, session_id, &dead_runs, counters, &mut steps).await?;
    launch::reconcile_node_launch(features, adapter, session_id, counters, None, &mut steps)
      .await?;
  }
  Ok(())
}

/// The state steps of one node pass, which a page or a write reads to be correct, so the boot walk
/// runs them before the port opens: an interrupted prompt edit lands its fact, a stop request takes
/// precedence over any launch or follow, a closed node stops its open runs, and a launched run
/// re-attaches or closes. A run another home launched is skipped by every state step, so a copied
/// store leaves it as it is (`Store::skip_foreign_run` logs it once). Returns None when the node
/// has no metadata or a read ended the pass; its launch steps then do not run. Otherwise returns
/// the ids of the node's dead runs: their drain waits for the port, in the launch steps.
async fn reconcile_node_state(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  counters: &mut PassCounters,
  is_driven: Option<&(dyn Fn(&RunRecord) -> bool + Sync)>,
  stop: Option<&StartupStop>,
  steps: &mut PassSteps<'_>,
) -> anyhow::Result<Option<Vec<String>>> {
  #[cfg(feature = "test-hooks")]
  adapter.recovery.reconcile_node_calls.fetch_add(1, Ordering::SeqCst);
  #[cfg(feature = "test-hooks")]
  adapter.fail_if_injected_for_test(session_id)?;

  let store = &features.store;
  let has_meta = store.load_meta(session_id).await?.is_some();
  steps.end("load_meta");
  if !has_meta {
    return Ok(None);
  }
  // Steps 1 and 2 read Run facts from this snapshot. Only the closed-task stop refreshes it, where
  // `_reconcile_node` reloads its event list.
  let runs =
    store.run_facts_until(session_id, &mut || stop.is_some_and(StartupStop::is_cancelled))?;
  steps.end("run_facts");
  let Some(mut runs) = runs else {
    return Ok(None);
  };
  let run_records = store
    .list_run_records_until(session_id, &mut || stop.is_some_and(StartupStop::is_cancelled))?;
  steps.end("list_run_records");
  let Some(run_records) = run_records else {
    return Ok(None);
  };
  if stop.is_some() && store.hold_foreign_session(session_id, &run_records)? {
    for run in &run_records {
      store.skip_foreign_run(session_id, run)?;
    }
    return Ok(None);
  }
  // Warm the display-backend map: a fresh boot has seen no liveness notification.
  if let Some(newest) = run_records.last()
    && let Some(backend) = newest.backend.as_deref()
  {
    store.note_run_backend(session_id, backend);
  }
  let driven = |run: &RunRecord| is_driven.is_some_and(|driven| driven(run));

  // --- 0. an interrupted prompt edit lands its missing fact ---------------
  {
    let guard = store.control_lock().await;
    steps.end("control_lock");
    if let Some(locked_meta) = store.load_meta(session_id).await? {
      for scope in [PromptScope::Subtree, PromptScope::Node] {
        store.ensure_prompt_changed_fact_locked(&guard, session_id, &locked_meta, scope).await?;
      }
    }
    guard.release().await?;
    steps.end("ensure_prompt_changed_fact");
  }

  // --- 1. stop requests take precedence over any launch or follow ---------
  for run in &run_records {
    if driven(run)
      || store.skip_foreign_run(session_id, run)?
      || runs.terminal_outcome(&run.id)?.is_some()
    {
      continue;
    }
    if runs.stop_requested(&run.id, None) {
      store.reconcile_stop_request(session_id, &run.id).await?;
      steps.end("reconcile_stop_request");
    }
  }
  // A run on a non-open node without a stop fact cannot continue dispatch or hold the node open.
  let task_open = store.node_facts(session_id)?.task()?.task_state == "open";
  steps.end("node_facts");
  if !task_open {
    for run in &run_records {
      if runs.terminal_outcome(&run.id)?.is_some()
        || runs.stop_requested(&run.id, None)
        || store.skip_foreign_run(session_id, run)?
      {
        continue;
      }
      store.request_stop(session_id, &run.id, &closed_task_stop_request_id(&run.id)).await?;
      steps.end("request_stop");
      let updated_runs =
        store.run_facts_until(session_id, &mut || stop.is_some_and(StartupStop::is_cancelled))?;
      steps.end("run_facts");
      let Some(updated_runs) = updated_runs else {
        return Ok(None);
      };
      runs = updated_runs;
    }
  }

  // --- 2. launched, non-terminal runs re-attach, drain, or close when refused -------------------
  // A re-attach stays before the port: it follows the run without a dedupe, and a live message for
  // the node could start the same follow, so only the boot walk runs it. A dead run's drain waits
  // for the port: the walk returns its id, and the launch steps drain it once the port is open.
  let mut dead_runs = Vec::new();
  for run in &run_records {
    if driven(run) || run.pid.is_none() || store.skip_foreign_run(session_id, run)? {
      continue;
    }
    if runs.terminal_outcome(&run.id)?.is_some() || runs.stop_requested(&run.id, None) {
      continue;
    }
    let boot =
      identity::read_host_boot_time().context("reading the host boot time for task recovery")?;
    let alive = identity::is_run_alive(
      run.pid,
      run.pid_start.as_deref(),
      run.started_at.map(UtcDateTime::into_inner),
      boot,
    );
    if alive {
      counters.resumed += 1;
      tracing::info!(target: "charliebot_tasks", session_id, run_id = %run.id, "{}", event_types::TASK_RECOVERY_RESUME_EVENT);
      // The follow holds the login reservation the run's process took, taken before the follow
      // starts so the next placement's selection sees the reattached run.
      let meta =
        store.load_meta(session_id).await?.context("reading the session for a re-attach hold")?;
      let hold = reattach_hold(features, adapter, &meta, run);
      adapter.follow_run_in_background(session_id, &run.id, hold);
      steps.end("follow_run_in_background");
    } else {
      dead_runs.push(run.id.clone());
    }
  }
  Ok(Some(dead_runs))
}

/// Start the node's end-landing retry task (`start_run_end_landing_retry`). A second request for
/// the node is a no-op, and the task is process-local: the next boot's pass takes over after a
/// stop.
pub(crate) fn start_end_landing_retry(
  adapter: TaskExecutionAdapter,
  session_id: &str,
  run_id: Option<&str>,
) {
  let session = session_id.to_string();
  let run = run_id.map(str::to_string);
  let inserted = adapter
    .recovery
    .landing_retries
    .lock()
    .expect("landing retry set is not poisoned")
    .insert(session.clone());
  if !inserted {
    return;
  }
  let interval = adapter.recovery.landing_retry_interval();
  tokio::spawn(async move {
    wait_for_triggering_run_release(|| {
      run.as_deref().is_some_and(|run_id| adapter.drives_run(&session, run_id))
    })
    .await;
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
    adapter
      .recovery
      .landing_retries
      .lock()
      .expect("landing retry set is not poisoned")
      .remove(&session);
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

/// Run `pass` until a round completes (`_run_end_landing_retry`). A round that fails for lack of
/// space waits `interval` and runs again. Any other error ends the retry and is returned.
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

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
