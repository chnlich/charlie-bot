//! Runs held for disk headroom or for a readable prompt document. A queued worker run that the low-disk check or an
//! unreadable prompt document refuses stays in its queue with no stop request and no fact, so it shows as queued. The
//! held-run pass starts the held runs in queue order while the headroom returns, and gives the parent one wait report
//! for a run that has waited `REPORT_AFTER`. A repository-less script run takes no place in that order: it waits only
//! for its own floor, so it starts while an older run waits for the configured floor.
//!
//! A run that a sequence launches and awaits (an improve iteration, a cron step) keeps its launch entry while it is
//! held, so its settlement waiter keeps waiting. The pass starts such a run again from its persisted launch text, when
//! its launch had text. A held run that a durable stop ends launches once before the headroom check, and that launch is
//! withheld by the stop. When the run ends before it starts, the pass releases the waiter with the run's outcome or with
//! the reason it never started.

use std::collections::HashSet;
use std::io::ErrorKind;

use super::disk::{DiskShortfall, disk_headroom_shortfall, is_repo_less_script_run};
use super::held_reason::{blocking_count, blocks, held_reason_text};
use super::launch_types::LaunchSettlement;
use super::model::{LaunchKey, LaunchState, TaskExecutionAdapter};
use crate::completion_evidence::run_ref;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_store::run_records::RunRecord;
use charliebot_store::{ChatEvent, StoreError, StoreResult, control_events};
use serde_json::{Value, json};
use time::Duration;
use tokio::sync::watch;

/// How long a held run waits before its parent gets its one wait report.
const REPORT_AFTER: Duration = Duration::minutes(30);

/// The held runs that still wait, in queue order, and the tracked runs that no longer wait.
#[derive(Default)]
pub(super) struct HeldQueue {
  pub(super) waiting: Vec<(UtcDateTime, String, RunRecord)>,
  pub(super) gone: Vec<(String, String)>,
}

/// What one dispatch of a held run tells the pass.
#[derive(Debug, PartialEq, Eq)]
enum HeldDispatch {
  /// The dispatch scheduled the run's launch task.
  Started,
  /// The dispatch returned without a launch, so the run still waits.
  Declined,
  /// The dispatch is still running after the held-dispatch bound. The run keeps its reserve and holds no newer launch.
  Pending,
}

/// Removes a run from the dispatching set when its detached dispatch ends, also when the dispatch unwinds.
struct DispatchingGuard {
  adapter: TaskExecutionAdapter,
  key: LaunchKey,
}

impl Drop for DispatchingGuard {
  fn drop(&mut self) {
    self
      .adapter
      .launches
      .lock()
      .expect("task execution launch state is not poisoned")
      .dispatching
      .remove(&self.key);
  }
}

/// The settlement that releases the waiter of an awaited run which ended before it started: the run's terminal outcome
/// when it has one, and otherwise the reason it never started.
pub(super) fn ended_before_start(
  run_id: &str,
  terminal_outcome: Option<String>,
) -> LaunchSettlement {
  match terminal_outcome {
    Some(outcome) => LaunchSettlement { outcome: Some(outcome), withheld: None },
    None => LaunchSettlement {
      outcome: None,
      withheld: Some(format!("run {run_id} ended before it launched")),
    },
  }
}

/// Whether the held-run pass may start a task for a run now. No launch task may run the run, and no claim may be in
/// progress. A claim with no hold is in progress: a launch or a turn holds the run until its task is registered. An
/// awaited held run keeps its claim with a hold, so the pass starts it.
pub(super) fn held_start_allowed(state: &LaunchState, key: &LaunchKey) -> bool {
  !state.tasks.contains_key(key)
    && (!state.inflight.contains(key) || state.held.get(key) == Some(&true))
}

impl TaskExecutionAdapter {
  /// Hold a queued run that a launch refused for `reason`: the held-run pass revisits it, and the run shows no fact and
  /// no stop request while it waits. The low-disk check and an unreadable prompt document both hold a run this way.
  pub(super) async fn hold_queued_run(
    &self,
    session_id: &str,
    run: &RunRecord,
    launch_prompt: Option<&str>,
    reason: &str,
  ) -> StoreResult<LaunchSettlement> {
    let awaited = run.sequence_ref.is_some();
    self.features.store.record_held_since(session_id, &run.id).await?;
    // The held-run pass starts an awaited run again from the text its launch had. A launch without text, as a
    // failover retry of a sequence run is, has none to keep, and starts without it.
    if awaited && let Some(text) = launch_prompt {
      self.persist_launch_text(session_id, &run.id, text)?;
    }
    self.note_held(session_id, &run.id, awaited);
    Ok(LaunchSettlement { outcome: None, withheld: Some(format!("held: {reason}")) })
  }

  /// Keep a queued run that a launch held, so the held-run pass revisits it. `awaited` says a sequence awaits the
  /// run's settlement, so the run keeps its launch entry while it is held.
  pub(super) fn note_held(&self, session_id: &str, run_id: &str, awaited: bool) {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    self
      .launches
      .lock()
      .expect("task execution launch state is not poisoned")
      .held
      .insert(key, awaited);
  }

  /// The held runs this process tracks, as (session, run) pairs.
  pub fn held_runs(&self) -> HashSet<LaunchKey> {
    self
      .launches
      .lock()
      .expect("task execution launch state is not poisoned")
      .held
      .keys()
      .cloned()
      .collect()
  }

  /// One held-run pass at `now`. The held runs that still wait start in queue order. Before each start the headroom
  /// check runs, with each run this pass has started counted as unseen, because its disk use may not show yet. Each
  /// waiting run that the check refuses and that has waited `REPORT_AFTER` gets its one wait report.
  pub async fn start_held_runs(&self, now: UtcDateTime) -> StoreResult<()> {
    let cfg = self.features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
    let _gate = self.held_run_pass.clone().lock_owned().await;
    self.visit_held_runs(&cfg, now, false).await?;
    Ok(())
  }

  /// Admit a new launch of a worker run. A repository-less script run takes no place behind the held runs: it starts
  /// when its own floor and reserve hold. Any other run is admitted behind the held runs that wait. They are visited
  /// first, so an older run starts before this one. Returns the reason the launch waits, or `None` when it may start
  /// now. A run the held pass started is admitted already: its reserve was checked then, so its own launch passes
  /// without a second visit.
  pub(super) async fn admit_new_launch(
    &self,
    key: &LaunchKey,
    repo_less_script: bool,
  ) -> StoreResult<Option<String>> {
    let cfg = self.features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
    let _gate = self.held_run_pass.clone().lock_owned().await;
    if self.pass_admitted(key) {
      return Ok(None);
    }
    if repo_less_script {
      let unseen = self.in_flight_starts()?;
      // A script run waits behind no held run, so its count of held runs ahead is 0.
      return Ok(
        disk_headroom_shortfall(&cfg, &self.free_disk, unseen.len(), true)?
          .map(|shortfall| held_reason_text(Some(&shortfall), true, 0)),
      );
    }
    self.visit_held_runs(&cfg, UtcDateTime::now(), true).await
  }

  /// Whether the held pass started the run, or a dispatch the pass left running may still start it.
  fn pass_admitted(&self, key: &LaunchKey) -> bool {
    let state = self.launches.lock().expect("task execution launch state is not poisoned");
    state.pass_starts.contains(key) || state.dispatching.contains(key)
  }

  /// One pass over the held runs in queue order, under the pass gate the caller holds. The starts still in flight count
  /// as unseen, because their disk use may not show yet, and so does each run that a launch task or a dispatch runs.
  /// Each other run starts when the headroom check covers one more start. A run is checked against its own floor: the
  /// configured one, or `REPO_LESS_SCRIPT_RUN_MIN_FREE_GIB` for a repository-less script run. The first standard run
  /// that the check refuses holds back every later standard run, but not a script run. Each waiting run that cannot
  /// start and has waited `REPORT_AFTER` gets its one wait report, with the text `held_reason_text` gives its queue
  /// position. `joining` is a new standard launch, admitted after the held runs: the result is the reason it waits, or
  /// `None` when it may start.
  async fn visit_held_runs(
    &self,
    cfg: &CharlieBotConfig,
    now: UtcDateTime,
    joining: bool,
  ) -> StoreResult<Option<String>> {
    // A held run that a durable stop ended launches once before the headroom check. Its launch is withheld by the stop,
    // as a stopped queued run's launch is, so the stop does not wait for disk.
    for (session_id, run) in self.stopped_held_runs()? {
      self.schedule_held_run(&session_id, &run.id, run.sequence_ref.is_some())?;
    }
    let mut unseen = self.in_flight_starts()?;
    let waiting = self.waiting_runs()?;
    // The shortfall of the first standard run that the headroom check refused. No later standard run starts behind it.
    let mut standard_wait: Option<DiskShortfall> = None;
    // A run that nothing runs and that a dispatch declined keeps a joining launch behind it. A dispatch that declines for
    // its session's own live run holds back nothing: that run ends first, and the joining launch is another session's.
    // A script run takes no part in that order, so its decline holds back nothing either.
    let mut blocked = false;
    // The script flags of the runs queued ahead of each run, in queue order: a run's count is the held runs that block it.
    let mut older_scripts = Vec::with_capacity(waiting.len());
    for (held_since, session_id, run) in &waiting {
      let key: LaunchKey = (session_id.clone(), run.id.clone());
      let repo_less_script = self.is_repo_less_script(session_id, run)?;
      let ahead = blocking_count(&older_scripts, repo_less_script);
      older_scripts.push(repo_less_script);
      if blocks(false, repo_less_script)
        && let Some(shortfall) = standard_wait.as_ref()
      {
        let reason = held_reason_text(Some(shortfall), repo_less_script, ahead);
        self.report_long_wait(now, session_id, run, *held_since, &reason).await?;
        continue;
      }
      if let Some(shortfall) =
        disk_headroom_shortfall(cfg, &self.free_disk, unseen.len(), repo_less_script)?
      {
        let reason = held_reason_text(Some(&shortfall), repo_less_script, ahead);
        self.report_long_wait(now, session_id, run, *held_since, &reason).await?;
        if blocks(repo_less_script, false) {
          standard_wait = Some(shortfall);
        }
        continue;
      }
      if self.launch_in_progress(session_id, &run.id)
        || self.dispatch_in_progress(session_id, &run.id)
      {
        unseen.insert(key);
        continue;
      }
      let session_busy = self.session_busy(session_id)?;
      let outcome = if run.sequence_ref.is_some() {
        if self.schedule_held_run(session_id, &run.id, true)? {
          HeldDispatch::Started
        } else {
          HeldDispatch::Declined
        }
      } else {
        self.dispatch_held_run(session_id, &run.id).await?
      };
      match outcome {
        HeldDispatch::Started | HeldDispatch::Pending => {
          unseen.insert(key);
        }
        HeldDispatch::Declined => {
          // A process of the session may start or end during the dispatch, so the session is read before and after it.
          // Only a session with no process at either read holds back a launch of another session. A script run takes no
          // part in that order, so its decline holds back nothing.
          if !session_busy && blocks(repo_less_script, false) && !self.session_busy(session_id)? {
            blocked = true;
          }
        }
      }
    }
    if !joining {
      return Ok(None);
    }
    // A new standard launch waits behind every held standard run that is still queued.
    let ahead = blocking_count(&older_scripts, false);
    if let Some(shortfall) = standard_wait.as_ref() {
      return Ok(Some(held_reason_text(Some(shortfall), false, ahead)));
    }
    if blocked {
      return Ok(Some("waiting for an older held run to start".to_string()));
    }
    Ok(
      disk_headroom_shortfall(cfg, &self.free_disk, unseen.len(), false)?
        .map(|shortfall| held_reason_text(Some(&shortfall), false, ahead)),
    )
  }

  /// The starts whose disk use may not show yet: the held runs the pass started until their process spawns, and the
  /// dispatches the pass left running. Each start is counted once, however many sets name it. A held run's read takes
  /// the same count for its disk verdict.
  pub(super) fn in_flight_starts(&self) -> StoreResult<HashSet<LaunchKey>> {
    self.prune_pass_starts()?;
    let state = self.launches.lock().expect("task execution launch state is not poisoned");
    Ok(state.pass_starts.union(&state.dispatching).cloned().collect())
  }

  /// Drop each pass start whose process has spawned, whose run record is gone, or whose launch and dispatch both ended
  /// without a process. A start whose launch still runs keeps its reserve.
  fn prune_pass_starts(&self) -> StoreResult<()> {
    let starts: Vec<LaunchKey> = self
      .launches
      .lock()
      .expect("task execution launch state is not poisoned")
      .pass_starts
      .iter()
      .cloned()
      .collect();
    for key in starts {
      let spawned =
        self.features.store.read_run_sync(&key.0, &key.1)?.is_none_or(|run| run.pid.is_some());
      let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
      let launching = state.tasks.contains_key(&key) || state.dispatching.contains(&key);
      if spawned || !launching {
        state.pass_starts.remove(&key);
      }
    }
    Ok(())
  }

  /// Whether a run of the session has a process and no terminal outcome. `dispatch_pending` declines the session's queued
  /// runs while one does.
  fn session_busy(&self, session_id: &str) -> StoreResult<bool> {
    let store = &self.features.store;
    let facts = store.node_state(session_id)?;
    for run in store.list_run_records_sync(session_id)? {
      if run.pid.is_some() && facts.runs.terminal_outcome(&run.id)?.is_none() {
        return Ok(true);
      }
    }
    Ok(false)
  }

  /// Whether a launch task already runs the run.
  fn launch_in_progress(&self, session_id: &str, run_id: &str) -> bool {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    self
      .launches
      .lock()
      .expect("task execution launch state is not poisoned")
      .tasks
      .contains_key(&key)
  }

  /// Whether a dispatch the held pass left running after its bounded wait still runs the run.
  fn dispatch_in_progress(&self, session_id: &str, run_id: &str) -> bool {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    self
      .launches
      .lock()
      .expect("task execution launch state is not poisoned")
      .dispatching
      .contains(&key)
  }

  /// Dispatch a held run that no sequence awaits. The dispatch runs in its own task, and the pass waits for it at most
  /// the held-dispatch bound. A dispatch that is still running then goes on in its task: the run is recorded as
  /// dispatching until it returns, so no pass dispatches it again meanwhile, and the pass goes on to the next run.
  async fn dispatch_held_run(&self, session_id: &str, run_id: &str) -> StoreResult<HeldDispatch> {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    self
      .launches
      .lock()
      .expect("task execution launch state is not poisoned")
      .dispatching
      .insert(key.clone());
    let adapter = self.clone();
    let session = session_id.to_string();
    let dispatch = tokio::spawn(async move {
      let _guard = DispatchingGuard { adapter: adapter.clone(), key };
      let result = match adapter.dispatch.dispatch_pending(&session).await {
        Ok(decision) => adapter.record_dispatched_start(&session, decision),
        Err(error) => Err(error),
      };
      if let Err(error) = &result {
        tracing::error!(target: "charliebot_tasks", session_id = %session, error = %error, "held_run_dispatch_failed");
      }
      result
    });
    match tokio::time::timeout(self.recovery.held_dispatch_wait(), dispatch).await {
      Ok(joined) => {
        let decision = joined.map_err(|error| StoreError::new(error.to_string()))??;
        Ok(if decision["launch"] == Value::Bool(true) {
          HeldDispatch::Started
        } else {
          HeldDispatch::Declined
        })
      }
      Err(_elapsed) => {
        tracing::warn!(target: "charliebot_tasks", session_id, run_id, "held_run_dispatch_still_running");
        Ok(HeldDispatch::Pending)
      }
    }
  }

  /// Start a held run with a launch task. An awaited run's task runs it again from the launch text the hold persisted,
  /// when its launch had text; the launch entry the hold kept carries the settlement. A run that a task or a claim
  /// already holds is left to it. Returns whether a launch task was scheduled.
  fn schedule_held_run(&self, session_id: &str, run_id: &str, awaited: bool) -> StoreResult<bool> {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    let launch_text = if awaited { self.held_launch_text(session_id, run_id)? } else { None };
    // The check and the task's registration share one lock window, as `claim_launch` does.
    let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
    if !held_start_allowed(&state, &key) {
      return Ok(false);
    }
    state.inflight.insert(key.clone());
    state.pass_starts.insert(key.clone());
    state.settlements.entry(key).or_insert_with(|| watch::channel(None).0);
    self.schedule_locked(&mut state, session_id.to_string(), run_id.to_string(), launch_text, None);
    Ok(true)
  }

  /// Record the run a held dispatch launched as a pass start, so its reserve counts until its process spawns. The
  /// dispatch returns the launched run's id in `RUN_ID` when it launched one.
  fn record_dispatched_start(&self, session_id: &str, decision: Value) -> StoreResult<Value> {
    if decision["launch"] == Value::Bool(true) {
      let run_id = decision[event_types::RUN_ID].as_str().ok_or_else(|| {
        StoreError::new(format!("a launching dispatch of session {session_id} names no run"))
      })?;
      self
        .launches
        .lock()
        .expect("task execution launch state is not poisoned")
        .pass_starts
        .insert((session_id.to_string(), run_id.to_string()));
    }
    Ok(decision)
  }

  /// The launch text an awaited run persisted when its launch was held. A launch that had no text, as a failover retry
  /// of a sequence run has none, leaves no file, and the run starts without text.
  pub(super) fn held_launch_text(
    &self,
    session_id: &str,
    run_id: &str,
  ) -> StoreResult<Option<String>> {
    let path = self
      .features
      .store
      .run_dir(session_id, run_id)
      .join(charliebot_store::run_records::LAUNCH_TEXT_FILENAME);
    match std::fs::read_to_string(&path) {
      Ok(text) => Ok(Some(text)),
      Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
      Err(error) => Err(charliebot_store::path_error(&path, error)),
    }
  }

  /// The held runs that a durable stop ended while they wait in an open task, each with its session. The stop is the
  /// run's only state change, so the run still has no process and no terminal outcome.
  fn stopped_held_runs(&self) -> StoreResult<Vec<(String, RunRecord)>> {
    let store = &self.features.store;
    let mut stopped = Vec::new();
    for (session_id, run_id) in self.held_runs() {
      let facts = store.node_state(&session_id)?;
      if facts.task_state()? != "open" || store.closed_ancestor_blocker(&session_id)?.is_some() {
        continue;
      }
      if facts.runs.terminal_outcome(&run_id)?.is_some()
        || !facts.runs.stop_requested(&run_id, None)
      {
        continue;
      }
      let Some(run) = store.read_run_sync(&session_id, &run_id)? else { continue };
      let key: LaunchKey = (session_id.clone(), run_id);
      let launching = self
        .launches
        .lock()
        .expect("task execution launch state is not poisoned")
        .tasks
        .contains_key(&key);
      if run.pid.is_some() || launching {
        continue;
      }
      stopped.push((session_id, run));
    }
    Ok(stopped)
  }

  /// The held runs that still wait, each with its first hold time and session, in queue order. A tracked run that no
  /// longer waits leaves the held set: it started, ended, was stopped, or belongs to a closed task.
  fn waiting_runs(&self) -> StoreResult<Vec<(UtcDateTime, String, RunRecord)>> {
    let queue = self.held_queue()?;
    for (session_id, run_id) in &queue.gone {
      self.end_held(session_id, run_id)?;
    }
    Ok(queue.waiting)
  }

  /// The queue the held runs form, read without changing the held set: the runs that still wait in queue order, and the
  /// tracked runs that no longer wait. The pass and each held run's read both take their order from here.
  pub(super) fn held_queue(&self) -> StoreResult<HeldQueue> {
    let mut queue = HeldQueue::default();
    for (session_id, run_id) in self.held_runs() {
      match self.waiting_run(&session_id, &run_id)? {
        Some((held_since, run)) => queue.waiting.push((held_since, session_id, run)),
        None => queue.gone.push((session_id, run_id)),
      }
    }
    // Queue order is the first hold time, oldest first, so a run that waited longer starts before a newer one.
    queue.waiting.sort_by_key(|(held_since, session_id, run)| {
      (*held_since, session_id.clone(), run.id.clone())
    });
    Ok(queue)
  }

  /// Whether a held run is a repository-less script run, read from its session's task.
  pub(super) fn is_repo_less_script(&self, session_id: &str, run: &RunRecord) -> StoreResult<bool> {
    let meta = self
      .features
      .store
      .get_session_cached_or_read_sync(session_id)?
      .ok_or_else(|| StoreError::not_found(format!("task {session_id} not found")))?;
    Ok(is_repo_less_script_run(&meta, run))
  }

  /// The first hold time and the run when the run still waits in the queue: it is held and not stopped.
  fn waiting_run(
    &self,
    session_id: &str,
    run_id: &str,
  ) -> StoreResult<Option<(UtcDateTime, RunRecord)>> {
    if self.features.store.node_state(session_id)?.runs.stop_requested(run_id, None) {
      return Ok(None);
    }
    self.held_run(session_id, run_id)
  }

  /// The first hold time and the run of a held run in an open task, with no process and no terminal outcome. A durable
  /// stop does not end this hold: the pass withholds a stopped run, so a restart must keep its hold too.
  fn held_run(
    &self,
    session_id: &str,
    run_id: &str,
  ) -> StoreResult<Option<(UtcDateTime, RunRecord)>> {
    let store = &self.features.store;
    let facts = store.node_state(session_id)?;
    if facts.task_state()? != "open" || store.closed_ancestor_blocker(session_id)?.is_some() {
      return Ok(None);
    }
    if facts.runs.terminal_outcome(run_id)?.is_some() {
      return Ok(None);
    }
    let Some(run) = store.read_run_sync(session_id, run_id)? else {
      return Ok(None);
    };
    if run.pid.is_some() {
      return Ok(None);
    }
    let held_since = run
      .held_since
      .ok_or_else(|| StoreError::new(format!("held run {run_id} has no hold time")))?;
    Ok(Some((held_since, run)))
  }

  /// Drop a held run that the pass no longer finds. An awaited run with no launch task left releases its settlement
  /// waiter with `settlement`, built from the run's facts.
  fn end_held(&self, session_id: &str, run_id: &str) -> StoreResult<()> {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    let sender = {
      let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
      state.prompt_refusals.remove(&key);
      let Some(awaited) = state.held.remove(&key) else { return Ok(()) };
      if !awaited || state.tasks.contains_key(&key) {
        return Ok(());
      }
      state.inflight.remove(&key);
      state.settlements.remove(&key)
    };
    let Some(sender) = sender else { return Ok(()) };
    let outcome = self.features.store.node_state(session_id)?.runs.terminal_outcome(run_id)?;
    sender.send_replace(Some(ended_before_start(
      run_id,
      outcome.map(|outcome| outcome.as_str().to_string()),
    )));
    Ok(())
  }

  /// Hold again the awaited runs that a restart left queued after a held start, stopped ones included. Their hold time
  /// is durable, so the boot sweep of a node finds them; the held-run pass then starts them, or withholds a stopped
  /// one. A run that never held has no hold time and is not touched here.
  pub(crate) fn adopt_held_runs(&self, session_id: &str) -> StoreResult<()> {
    for run in self.features.store.list_run_records_sync(session_id)? {
      if run.sequence_ref.is_none()
        || run.held_since.is_none()
        || self.features.store.skip_foreign_run(session_id, &run)?
      {
        continue;
      }
      if self.held_run(session_id, &run.id)?.is_some() {
        self.note_held(session_id, &run.id, true);
      }
    }
    Ok(())
  }

  /// Deliver the run's wait report once it has waited `REPORT_AFTER` since its first hold. A later pass finds the report
  /// and delivers nothing.
  pub(super) async fn report_long_wait(
    &self,
    now: UtcDateTime,
    session_id: &str,
    run: &RunRecord,
    held_since: UtcDateTime,
    reason: &str,
  ) -> StoreResult<()> {
    if now.into_inner() - held_since.into_inner() < REPORT_AFTER {
      return Ok(());
    }
    let meta = self.features.store.load_task_meta(session_id).await?;
    let Some(parent) = meta.task_parent_id.as_deref() else {
      return Ok(());
    };
    let summary = format!(
      "run has waited {} minutes in the held queue: {reason}",
      REPORT_AFTER.whole_minutes()
    );
    let parent_epoch = self.features.store.prime_aggregator(parent).await?;
    let (report, created) = {
      let guard = self.features.store.control_lock_with_facts(&[session_id, parent]).await?;
      // The source id is derived from the run, so the report's stable id dedupes every later wait report of this run.
      let source = ChatEvent::from(json!({ "id": control_events::stable_run_wait_id(&run.id) }));
      let out = self
        .dispatch
        .deliver_child_report_locked(
          &guard,
          session_id,
          source,
          "waiting",
          &summary,
          Some(&[run_ref(&run.id)]),
          Some(parent),
        )
        .await?;
      guard.release().await?;
      out
    };
    if created {
      self.features.store.announce_appended_event(parent, &report, parent_epoch).await?;
      self.dispatch.wake_parent_or_retry(parent, &report, "held_wait_report").await;
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_run_that_ended_with_an_outcome_releases_its_waiter_with_that_outcome() {
    let settlement = ended_before_start("run-1", Some("interrupted".to_string()));
    assert_eq!(
      settlement,
      LaunchSettlement { outcome: Some("interrupted".to_string()), withheld: None }
    );
  }

  #[test]
  fn a_run_that_ended_without_an_outcome_releases_its_waiter_with_the_reason_it_never_started() {
    let settlement = ended_before_start("run-1", None);
    assert_eq!(settlement.outcome, None);
    assert_eq!(settlement.withheld.as_deref(), Some("run run-1 ended before it launched"));
  }

  #[test]
  fn an_unclaimed_held_run_may_start() {
    let key: LaunchKey = ("session".to_string(), "run".to_string());
    assert!(held_start_allowed(&LaunchState::default(), &key));
  }

  #[test]
  fn a_claim_in_progress_refuses_a_held_start_until_a_hold_keeps_it() {
    let key: LaunchKey = ("session".to_string(), "run".to_string());
    let mut state = LaunchState::default();
    state.inflight.insert(key.clone());
    assert!(!held_start_allowed(&state, &key), "a claim with no hold is still in progress");

    state.held.insert(key.clone(), false);
    assert!(
      !held_start_allowed(&state, &key),
      "a hold that no sequence awaits does not keep the claim"
    );

    state.held.insert(key.clone(), true);
    assert!(
      held_start_allowed(&state, &key),
      "an awaited hold keeps its claim for the pass to start"
    );
  }

  #[tokio::test]
  async fn a_registered_launch_task_refuses_a_held_start() {
    let key: LaunchKey = ("session".to_string(), "run".to_string());
    let mut state = LaunchState::default();
    state.inflight.insert(key.clone());
    state.held.insert(key.clone(), true);
    state.tasks.insert(key.clone(), tokio::spawn(async {}));
    assert!(!held_start_allowed(&state, &key));
  }
}
