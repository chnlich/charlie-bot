//! The helpers that the boot walk, the launch steps and the follow-up replay share: the pass
//! counters, the step timers, the batched reads, the log of slow steps, and the sequence tree
//! handle.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use charliebot_core::io_ledger;
use charliebot_core::parallel_walk;
use charliebot_services::StartupStop;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::sequence::{
  SequenceCompletion, SequenceController, SequenceDispatch, SequenceExecutor,
  SequenceSessionEvents, SequenceTreeRuntime, StoreSequenceTree,
};
use charliebot_store::ChatEvent;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::{HistoryWork, ScannedLiveFacts, Store, StoreError, StoreResult};
use futures_util::future::BoxFuture;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::dispatch::Dispatcher;
use crate::execution::TaskExecutionAdapter;

/// The counters of one boot pass, logged with `task_tree_recovery_done`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PassCounters {
  pub nodes: u64,
  pub resumed: u64,
  pub drained: u64,
  pub followups: u64,
  /// The follow-up replays this pass served from the last completed pass instead of re-running
  /// them.
  pub replay_served: u64,
  pub full: u64,
  pub skipped: u64,
  pub marker: Option<String>,
  pub keep_reasons: BTreeMap<String, u64>,
}

/// [`parallel_walk::map_until`] on the blocking pool, ended by the startup stop; the items come
/// back with the results. With `costs`, the items are claimed costliest first
/// ([`parallel_walk::map_until_costliest_first`]).
///
/// A batch reads for seconds on a large home. Run in place, it would hold one of the async
/// runtime's threads for that long, and the stop request arrives through a runtime task: on a host
/// with one runtime thread, the stop would wait for the batch to end. A batch below
/// [`parallel_walk::MIN_ITEMS`] runs on the calling thread, as the walk's reads did before they
/// were batched.
pub(super) async fn blocking_batch<T, R>(
  category: &'static str,
  items: Vec<T>,
  costs: Option<Vec<u64>>,
  stop: &StartupStop,
  job: impl Fn(&T) -> R + Send + Sync + 'static,
) -> anyhow::Result<(Vec<T>, Option<Vec<R>>)>
where
  T: Send + Sync + 'static,
  R: Send + 'static,
{
  let map = move |items: &[T], stop: &StartupStop| {
    io_ledger::measured(category, || match &costs {
      Some(costs) => {
        parallel_walk::map_until_costliest_first(items, costs, &|| stop.is_cancelled(), &job)
      }
      None => parallel_walk::map_until(items, &|| stop.is_cancelled(), &job),
    })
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

/// What a kept node's pass starts from: its run listing and its live log's facts.
pub(super) fn scan_node(
  store: &Store,
  session_id: &str,
) -> Result<Option<ScannedLiveFacts>, StoreError> {
  store.list_run_records_sync(session_id)?;
  store.scan_live_facts(session_id)
}

pub(super) async fn reconcile_node_until_stopped<T>(
  stop: &StartupStop,
  node_pass: impl Future<Output = T>,
) -> Option<T> {
  tokio::select! {
    result = node_pass => Some(result),
    _ = stop.cancelled() => None,
  }
}

/// The boot-walk step time over which a session logs, so a slow boot names the session it waited in
/// without growing the log on a healthy one.
pub(super) const SLOW_RECOVERY_STEP_MS: u64 = 200;

/// Logs one boot-walk step of one session that took [`SLOW_RECOVERY_STEP_MS`] or more. One line per
/// slow step: the log never grows with the number of events a healthy boot folds.
pub(super) fn log_slow_recovery_step(session_id: &str, step: &str, started: Instant) {
  let elapsed_ms = started.elapsed().as_millis() as u64;
  if elapsed_ms >= SLOW_RECOVERY_STEP_MS {
    tracing::info!(target: "charliebot_tasks", session_id, step, elapsed_ms, "task_recovery_step_slow");
  }
}

/// Times one session's skip check or absence proof and logs it at [`SLOW_RECOVERY_STEP_MS`] or
/// more, so a slow boot names each session it waited in. A node pass logs the same line through
/// [`NodePassTimer`].
pub(super) struct SessionTimer {
  pub(super) session_id: String,
  pub(super) started: Instant,
}

impl Drop for SessionTimer {
  fn drop(&mut self) {
    let elapsed_ms = self.started.elapsed().as_millis() as u64;
    if elapsed_ms >= SLOW_RECOVERY_STEP_MS {
      tracing::info!(
        target: "charliebot_tasks",
        session_id = %self.session_id,
        elapsed_ms,
        "task_recovery_session_slow"
      );
    }
  }
}

/// What one step cost: its elapsed time, and the whole-log reads the store made while it ran and
/// their bytes. The time keeps its full precision, so a sum over many sub-millisecond steps loses
/// nothing to rounding.
#[derive(Clone, Copy, Default)]
pub(super) struct StepCost {
  elapsed: Duration,
  file_reads: u64,
  file_read_bytes: u64,
}

impl StepCost {
  pub(super) fn add(&mut self, other: StepCost) {
    self.elapsed += other.elapsed;
    self.file_reads += other.file_reads;
    self.file_read_bytes += other.file_read_bytes;
  }
}

/// The steps one node pass ran, in run order: each step's name and [`StepCost`]. A step runs from
/// the end of the step before it, so the steps cover the pass without gaps. A name is the store or
/// adapter call the step makes. The read counts come from the store's in-memory counters, so the
/// record makes no file call.
pub(crate) struct PassSteps<'a> {
  store: &'a Store,
  step_started: Instant,
  reads_at_step_start: HistoryWork,
  steps: Vec<(&'static str, StepCost)>,
}

impl<'a> PassSteps<'a> {
  pub(super) fn start(store: &'a Store) -> Self {
    PassSteps {
      store,
      step_started: Instant::now(),
      reads_at_step_start: store.history_work(),
      steps: Vec::new(),
    }
  }

  /// Ends the running step as `name`. A step that repeats the one before it adds to that entry, so
  /// a pass over many runs keeps a short line.
  pub(super) fn end(&mut self, name: &'static str) {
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
  pub(super) fn text(&self) -> String {
    self
      .steps
      .iter()
      .map(|(name, cost)| format!("{name}={}", cost.elapsed.as_millis()))
      .collect::<Vec<_>>()
      .join(" ")
  }
}

/// The [`StepCost`] of each step name summed over every node pass of the walk, so the phase line
/// names where all the passes spent their time and reads, the passes under
/// [`SLOW_RECOVERY_STEP_MS`] included.
#[derive(Default)]
pub(super) struct StepTotals(Vec<(&'static str, StepCost)>);

impl StepTotals {
  pub(super) fn add(&mut self, pass: &PassSteps<'_>) {
    for (name, cost) in &pass.steps {
      match self.0.iter_mut().find(|(total_name, _)| total_name == name) {
        Some((_, total)) => total.add(*cost),
        None => self.0.push((name, *cost)),
      }
    }
  }

  /// The totals as three texts of `name=value` pairs, one each for the ms, the whole-log reads and
  /// their bytes. Every text lists every step, in descending order of ms.
  pub(super) fn texts(&self) -> (String, String, String) {
    let mut totals = self.0.clone();
    totals.sort_by_key(|(_, cost)| Reverse(cost.elapsed));
    let text = |value: fn(&StepCost) -> u64| {
      totals
        .iter()
        .map(|(name, cost)| format!("{name}={}", value(cost)))
        .collect::<Vec<_>>()
        .join(" ")
    };
    (
      text(|cost| cost.elapsed.as_millis() as u64),
      text(|cost| cost.file_reads),
      text(|cost| cost.file_read_bytes),
    )
  }
}

/// Logs slow node passes and their step times. Whole-log read deltas include concurrent
/// requests and background work on the same store after the port opens.
pub(super) struct NodePassTimer<'a> {
  store: &'a Store,
  session_id: String,
  pub(super) started: Instant,
  reads_before: HistoryWork,
  pub(super) steps: PassSteps<'a>,
}

impl<'a> NodePassTimer<'a> {
  pub(super) fn start(store: &'a Store, session_id: String) -> Self {
    let reads_before = store.history_work();
    NodePassTimer {
      store,
      session_id,
      started: Instant::now(),
      reads_before,
      steps: PassSteps::start(store),
    }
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
        file_read_scope = "store",
        file_reads = reads.file_reads - self.reads_before.file_reads,
        file_read_bytes = reads.file_read_bytes - self.reads_before.file_read_bytes,
        "task_recovery_session_slow"
      );
    }
  }
}

pub(super) fn controller_for_sequence(
  features: &FeatureContext,
  kind: &str,
) -> Option<Arc<dyn SequenceController>> {
  features
    .hooks
    .sequence_controllers()
    .find(|controller| controller.sequence_kind() == kind)
    .cloned()
}

/// The task-tree handle the sequence controllers use: the dispatcher, the completion owner, the
/// store's session events, and the adapter as the launch executor.
pub fn sequence_tree(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
) -> anyhow::Result<StoreSequenceTree> {
  let dispatch: Arc<dyn SequenceDispatch> = Arc::<Dispatcher>::clone(&adapter.dispatch);
  let completion: Arc<dyn SequenceCompletion> = adapter.completion.clone();
  let session_events: Arc<dyn SequenceSessionEvents> =
    Arc::new(StoreSessionEvents(Arc::clone(&features.store)));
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
pub(super) struct StoreSessionEvents(Arc<Store>);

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
pub(super) fn to_utc(value: OffsetDateTime) -> anyhow::Result<UtcDateTime> {
  let micros = value.replace_nanosecond(value.nanosecond() / 1_000 * 1_000)?;
  let text = micros.format(&Rfc3339)?;
  UtcDateTime::parse(&text).with_context(|| format!("converting the file time {text}"))
}
