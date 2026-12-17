//! Runs held for disk headroom. A queued worker run that the low-disk check refuses stays in its queue with no stop
//! request and no fact, so it shows as queued. The held-run pass starts the held runs in queue order while the headroom
//! returns, and gives the parent one wait report for a run that has waited `REPORT_AFTER`.
//!
//! A run that a sequence launches and awaits (an improve iteration, a cron step) keeps its launch entry while it is
//! held, so its settlement waiter keeps waiting. The pass starts such a run again from its persisted launch text, when
//! its launch had text. A held run that a durable stop ends launches once before the headroom check, and that launch is
//! withheld by the stop. When the run ends before it starts, the pass releases the waiter with the run's outcome or with
//! the reason it never started.

use std::collections::HashSet;

use super::disk::disk_headroom_withhold_reason;
use super::launch_types::LaunchSettlement;
use super::model::{LaunchKey, LaunchState, TaskExecutionAdapter};
use crate::prompts;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_store::run_records::RunRecord;
use charliebot_store::{ChatEvent, StoreError, StoreResult, control_events};
use serde_json::{Value, json};
use time::Duration;
use tokio::sync::watch;

/// How long a held run waits before its parent gets its one wait report.
const REPORT_AFTER: Duration = Duration::minutes(30);

/// The settlement that releases the waiter of an awaited run which ended before it started: the run's terminal outcome
/// when it has one, and otherwise the reason it never started.
pub(super) fn ended_before_start(run_id: &str, terminal_outcome: Option<String>) -> LaunchSettlement {
  match terminal_outcome {
    Some(outcome) => LaunchSettlement { outcome: Some(outcome), withheld: None },
    None => LaunchSettlement { outcome: None, withheld: Some(format!("run {run_id} ended before it launched")) },
  }
}

/// Whether the held-run pass may start a task for a run now. No launch task may run the run, and no claim may be in
/// progress. A claim with no hold is in progress: a launch or a turn holds the run until its task is registered. An
/// awaited held run keeps its claim with a hold, so the pass starts it.
pub(super) fn held_start_allowed(state: &LaunchState, key: &LaunchKey) -> bool {
  !state.tasks.contains_key(key) && (!state.inflight.contains(key) || state.held.get(key) == Some(&true))
}

impl TaskExecutionAdapter {
  /// Keep a queued run that the low-disk check held, so the held-run pass revisits it. `awaited` says a sequence awaits
  /// the run's settlement, so the run keeps its launch entry while it is held.
  pub(super) fn note_held(&self, session_id: &str, run_id: &str, awaited: bool) {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    self.launches.lock().expect("task execution launch state is not poisoned").held.insert(key, awaited);
  }

  /// The held runs this process tracks, as (session, run) pairs.
  pub fn held_runs(&self) -> HashSet<LaunchKey> {
    self.launches.lock().expect("task execution launch state is not poisoned").held.keys().cloned().collect()
  }

  /// One held-run pass at `now`. The held runs that still wait start in queue order. Before each start the headroom
  /// check runs, with each run this pass has started counted as unseen, because its disk use may not show yet. The pass
  /// stops at the first check that fails. Each waiting run from that point that has waited `REPORT_AFTER` gets its
  /// one wait report.
  pub async fn start_held_runs(&self, now: UtcDateTime) -> StoreResult<()> {
    let cfg = self.features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
    // A held run that a durable stop ended launches once before the headroom check. Its launch is withheld by the stop,
    // as a stopped queued run's launch is, so the stop does not wait for disk.
    for (session_id, run) in self.stopped_held_runs()? {
      self.schedule_held_run(&session_id, &run.id, run.sequence_ref.is_some())?;
    }
    let waiting = self.waiting_runs()?;
    let mut unseen_starts = 0;
    for (index, (_, session_id, run)) in waiting.iter().enumerate() {
      match disk_headroom_withhold_reason(&cfg, unseen_starts)? {
        None => {
          if run.sequence_ref.is_some() {
            if self.schedule_held_run(session_id, &run.id, true)? {
              unseen_starts += 1;
            }
          } else {
            let decision = self.dispatch.dispatch_pending(session_id).await?;
            if decision["launch"] == Value::Bool(true) {
              unseen_starts += 1;
            }
          }
        }
        Some(reason) => {
          for (held_since, session_id, run) in &waiting[index..] {
            self.report_long_wait(now, session_id, run, *held_since, &reason).await?;
          }
          return Ok(());
        }
      }
    }
    Ok(())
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
    state.settlements.entry(key).or_insert_with(|| watch::channel(None).0);
    self.schedule_locked(&mut state, session_id.to_string(), run_id.to_string(), launch_text, None);
    Ok(true)
  }

  /// The launch text an awaited run persisted when its launch was held. A launch that had no text, as a failover retry
  /// of a sequence run has none, leaves no file, and the run starts without text.
  fn held_launch_text(&self, session_id: &str, run_id: &str) -> StoreResult<Option<String>> {
    let path = self.features.store.run_dir(session_id, run_id).join(prompts::LAUNCH_TEXT_FILENAME);
    match std::fs::read_to_string(&path) {
      Ok(text) => Ok(Some(text)),
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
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
      if facts.runs.terminal_outcome(&run_id)?.is_some() || !facts.runs.stop_requested(&run_id, None) {
        continue;
      }
      let Some(run) = store.read_run_sync(&session_id, &run_id)? else { continue };
      let key: LaunchKey = (session_id.clone(), run_id);
      let launching =
        self.launches.lock().expect("task execution launch state is not poisoned").tasks.contains_key(&key);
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
    let mut waiting = Vec::new();
    for (session_id, run_id) in self.held_runs() {
      match self.waiting_run(&session_id, &run_id)? {
        Some((held_since, run)) => waiting.push((held_since, session_id, run)),
        None => self.end_held(&session_id, &run_id)?,
      }
    }
    // Queue order is the input claim time of a run with inputs. A run with no input, such as a review, has its first
    // hold instead.
    waiting.sort_by_key(|(held_since, _, run)| (run.claimed_at.unwrap_or(*held_since), run.id.clone()));
    Ok(waiting)
  }

  /// The first hold time and the run when the run still waits in the queue: it is held and not stopped.
  fn waiting_run(&self, session_id: &str, run_id: &str) -> StoreResult<Option<(UtcDateTime, RunRecord)>> {
    if self.features.store.node_state(session_id)?.runs.stop_requested(run_id, None) {
      return Ok(None);
    }
    self.held_run(session_id, run_id)
  }

  /// The first hold time and the run of a held run in an open task, with no process and no terminal outcome. A durable
  /// stop does not end this hold: the pass withholds a stopped run, so a restart must keep its hold too.
  fn held_run(&self, session_id: &str, run_id: &str) -> StoreResult<Option<(UtcDateTime, RunRecord)>> {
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
    let held_since = run.held_since.ok_or_else(|| StoreError::new(format!("held run {run_id} has no hold time")))?;
    Ok(Some((held_since, run)))
  }

  /// Drop a held run that the pass no longer finds. An awaited run with no launch task left releases its settlement
  /// waiter with `settlement`, built from the run's facts.
  fn end_held(&self, session_id: &str, run_id: &str) -> StoreResult<()> {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    let sender = {
      let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
      let Some(awaited) = state.held.remove(&key) else { return Ok(()) };
      if !awaited || state.tasks.contains_key(&key) {
        return Ok(());
      }
      state.inflight.remove(&key);
      state.settlements.remove(&key)
    };
    let Some(sender) = sender else { return Ok(()) };
    let outcome = self.features.store.node_state(session_id)?.runs.terminal_outcome(run_id)?;
    sender.send_replace(Some(ended_before_start(run_id, outcome.map(|outcome| outcome.as_str().to_string()))));
    Ok(())
  }

  /// Hold again the awaited runs that a restart left queued after a held start, stopped ones included. Their hold time
  /// is durable, so the boot sweep of a node finds them; the held-run pass then starts them, or withholds a stopped
  /// one. A run that never held has no hold time and is not touched here.
  pub(crate) fn adopt_held_runs(&self, session_id: &str) -> StoreResult<()> {
    for run in self.features.store.list_run_records_sync(session_id)? {
      if run.sequence_ref.is_none() || run.held_since.is_none() {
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
  async fn report_long_wait(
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
    let summary = format!("run has waited {} minutes for disk headroom: {reason}", REPORT_AFTER.whole_minutes());
    let parent_epoch = self.features.store.prime_aggregator(parent).await?;
    let (report, created) = {
      let guard = self.features.store.control_lock().await;
      // The source id is derived from the run, so the report's stable id dedupes every later wait report of this run.
      let source = ChatEvent::from(json!({ "id": control_events::stable_run_wait_id(&run.id) }));
      self
        .dispatch
        .deliver_child_report_locked(
          &guard,
          session_id,
          source,
          "waiting",
          &summary,
          Some(&[format!("run:{}", run.id)]),
          Some(parent),
        )
        .await?
    };
    if created {
      self.features.store.announce_appended_event(parent, &report, parent_epoch).await?;
      self.dispatch.wake_parent(parent, &report).await?;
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
    assert_eq!(settlement, LaunchSettlement { outcome: Some("interrupted".to_string()), withheld: None });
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
    assert!(!held_start_allowed(&state, &key), "a hold that no sequence awaits does not keep the claim");

    state.held.insert(key.clone(), true);
    assert!(held_start_allowed(&state, &key), "an awaited hold keeps its claim for the pass to start");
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
