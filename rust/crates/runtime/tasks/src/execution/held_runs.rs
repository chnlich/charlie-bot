//! Runs held for disk headroom. A queued work or review run that the low-disk check refuses stays in its queue with no
//! stop request and no fact, so it shows as queued. The held-run pass starts the held runs in queue order while the
//! headroom returns, and gives the parent one wait report for a run that has waited `REPORT_AFTER`.

use std::collections::HashSet;
use std::sync::Arc;

use super::disk::disk_headroom_withhold_reason;
use super::model::{LaunchKey, TaskExecutionAdapter};
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{ChatEvent, StoreError, StoreResult, control_events};
use serde_json::json;
use time::Duration;
use tokio::sync::{OwnedMutexGuard, watch};

/// How long a held run waits before its parent gets its one wait report.
const REPORT_AFTER: Duration = Duration::minutes(30);

/// Whether the low-disk check holds a queued run of `kind`. A work or review run waits in its queue. An iteration or a
/// scheduled step is launched and awaited by its sequence, so the check still withholds it with a stop.
pub(super) fn holds_on_low_disk(kind: RunKind) -> bool {
  matches!(kind, RunKind::Work | RunKind::Review)
}

pub(super) enum HeldRunAdmission {
  Start { unseen_starts: usize, gate: OwnedMutexGuard<()> },
  Held(String),
  Queued,
}

impl TaskExecutionAdapter {
  /// Keep a queued run that the low-disk check held, so the held-run pass revisits it.
  pub(super) fn note_held(&self, session_id: &str, run_id: &str) {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    self.launches.lock().expect("task execution launch state is not poisoned").held.insert(key);
  }

  /// The held runs this process tracks, as (session, run) pairs.
  pub fn held_runs(&self) -> HashSet<LaunchKey> {
    self.launches.lock().expect("task execution launch state is not poisoned").held.clone()
  }

  pub(super) fn kick_held_runs(&self, unseen_starts: usize) {
    if self.held_runs().is_empty() {
      return;
    }
    let adapter = self.clone();
    tokio::spawn(async move {
      if let Err(error) = adapter.start_held_runs_with_reserve(UtcDateTime::now(), unseen_starts).await {
        tracing::error!(target: "charliebot_tasks", error = %error, "held_run_pass_failed");
      }
    });
  }

  /// One held-run pass at `now`. The held runs that still wait start in queue order. Before each start the headroom
  /// check runs, with each run this pass has started counted at its measured reserve until its process start is
  /// recorded. The pass stops at the first check that fails. Each waiting run from that point that has waited
  /// `REPORT_AFTER` gets its one wait report.
  pub async fn start_held_runs(&self, now: UtcDateTime) -> StoreResult<()> {
    self.start_held_runs_with_reserve(now, 0).await
  }

  async fn start_held_runs_with_reserve(&self, now: UtcDateTime, unseen_starts: usize) -> StoreResult<()> {
    let cfg = self.features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
    let gate = Arc::clone(&self.held_run_pass).lock_owned().await;
    self.visit_held_runs(&cfg, now, None, gate, unseen_starts).await?;
    Ok(())
  }

  pub(super) async fn start_held_runs_for_launch(
    &self,
    now: UtcDateTime,
    current: &LaunchKey,
  ) -> StoreResult<HeldRunAdmission> {
    let cfg = self.features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
    let gate = Arc::clone(&self.held_run_pass).lock_owned().await;
    Ok(
      self
        .visit_held_runs(&cfg, now, Some(current), gate, 0)
        .await?
        .expect("a pass with a current launch returns its admission"),
    )
  }

  async fn visit_held_runs(
    &self,
    cfg: &charliebot_core::config::CharlieBotConfig,
    now: UtcDateTime,
    current: Option<&LaunchKey>,
    gate: OwnedMutexGuard<()>,
    mut unseen_starts: usize,
  ) -> StoreResult<Option<HeldRunAdmission>> {
    let waiting = self.waiting_runs()?;
    for (index, (_, session_id, run)) in waiting.iter().enumerate() {
      let key = (session_id.clone(), run.id.clone());
      if current == Some(&key) {
        return self.admit_current(cfg, now, &waiting[index..], unseen_starts, gate).await;
      }
      if let Some(reason) = disk_headroom_withhold_reason(cfg, unseen_starts)? {
        self.report_waiting_runs(now, &waiting[index..], &reason).await?;
        return Ok(current.map(|_| HeldRunAdmission::Held(reason)));
      }
      match self.schedule_held_launch(session_id, &run.id, unseen_starts)? {
        HeldLaunch::Inflight(started) => match *started.borrow() {
          Some(true) => unseen_starts += 1,
          Some(false) => continue,
          None => return Ok(current.map(|_| HeldRunAdmission::Queued)),
        },
        HeldLaunch::Scheduled(started) => {
          if self.wait_for_launch_start(started).await? {
            unseen_starts += 1;
          }
        }
      }
    }
    match current {
      Some(_) => self.admit_current(cfg, now, &[], unseen_starts, gate).await,
      None => Ok(None),
    }
  }

  async fn admit_current(
    &self,
    cfg: &charliebot_core::config::CharlieBotConfig,
    now: UtcDateTime,
    waiting: &[(UtcDateTime, String, RunRecord)],
    unseen_starts: usize,
    gate: OwnedMutexGuard<()>,
  ) -> StoreResult<Option<HeldRunAdmission>> {
    match disk_headroom_withhold_reason(cfg, unseen_starts)? {
      None => Ok(Some(HeldRunAdmission::Start { unseen_starts, gate })),
      Some(reason) => {
        self.report_waiting_runs(now, waiting, &reason).await?;
        Ok(Some(HeldRunAdmission::Held(reason)))
      }
    }
  }

  async fn report_waiting_runs(
    &self,
    now: UtcDateTime,
    waiting: &[(UtcDateTime, String, RunRecord)],
    reason: &str,
  ) -> StoreResult<()> {
    for (held_since, session_id, run) in waiting {
      self.report_long_wait(now, session_id, run, *held_since, reason).await?;
    }
    Ok(())
  }

  async fn wait_for_launch_start(&self, mut started: watch::Receiver<Option<bool>>) -> StoreResult<bool> {
    loop {
      if let Some(started) = *started.borrow() {
        return Ok(started);
      }
      started.changed().await.map_err(|error| StoreError::new(format!("held run start signal closed: {error}")))?;
    }
  }

  /// The held runs that still wait, each with its first hold time and session, in queue order. A tracked run that no
  /// longer waits leaves the held set: it started, ended, was stopped, or belongs to a closed task.
  fn waiting_runs(&self) -> StoreResult<Vec<(UtcDateTime, String, RunRecord)>> {
    let mut waiting = Vec::new();
    for (session_id, run_id) in self.held_runs() {
      match self.waiting_run(&session_id, &run_id)? {
        Some((held_since, run)) => waiting.push((held_since, session_id, run)),
        None => self.forget_held(&session_id, &run_id),
      }
    }
    sort_waiting_runs(&mut waiting);
    Ok(waiting)
  }

  /// The first hold time and the run when the run still waits in the queue.
  fn waiting_run(&self, session_id: &str, run_id: &str) -> StoreResult<Option<(UtcDateTime, RunRecord)>> {
    let store = &self.features.store;
    let facts = store.node_state(session_id)?;
    if facts.task_state()? != "open" || store.closed_ancestor_blocker(session_id)?.is_some() {
      return Ok(None);
    }
    if facts.runs.terminal_outcome(run_id)?.is_some() || facts.runs.stop_requested(run_id, None) {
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

  pub(super) fn forget_held(&self, session_id: &str, run_id: &str) {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    self.launches.lock().expect("task execution launch state is not poisoned").held.remove(&key);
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

pub(super) enum HeldLaunch {
  Scheduled(watch::Receiver<Option<bool>>),
  Inflight(watch::Receiver<Option<bool>>),
}

fn sort_waiting_runs(waiting: &mut [(UtcDateTime, String, RunRecord)]) {
  waiting.sort_by_key(|(held_since, session_id, run)| (*held_since, session_id.clone(), run.id.clone()));
}

#[cfg(test)]
mod tests {
  use super::super::support::worker_run_record;
  use super::*;

  #[test]
  fn only_work_and_review_runs_wait_for_the_headroom() {
    assert!(holds_on_low_disk(RunKind::Work));
    assert!(holds_on_low_disk(RunKind::Review));
    assert!(!holds_on_low_disk(RunKind::Iteration));
    assert!(!holds_on_low_disk(RunKind::ScheduledStep));
    assert!(!holds_on_low_disk(RunKind::ManagerTurn));
  }

  #[test]
  fn waiting_runs_sort_by_first_hold_even_when_claim_order_differs() {
    let mut older_hold = worker_run_record("older", "run-older", "backend", None);
    older_hold.claimed_at = Some(UtcDateTime::parse("2026-12-16T00:03:00Z").unwrap());
    let mut newer_hold = worker_run_record("newer", "run-newer", "backend", None);
    newer_hold.claimed_at = Some(UtcDateTime::parse("2026-12-16T00:01:00Z").unwrap());
    let mut waiting = vec![
      (UtcDateTime::parse("2026-12-16T00:02:00Z").unwrap(), "newer".to_string(), newer_hold),
      (UtcDateTime::parse("2026-12-16T00:01:00Z").unwrap(), "older".to_string(), older_hold),
    ];

    sort_waiting_runs(&mut waiting);

    assert_eq!(waiting[0].2.id, "run-older");
    assert_eq!(waiting[1].2.id, "run-newer");
  }
}
