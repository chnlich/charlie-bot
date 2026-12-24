//! One replaceable idle check per session. Each replacement gets a fresh input id so that
//! a waiter recovered from an earlier file can never deliver or overwrite its successor.
//!
//! A check does two things. Once the turn that armed it has ended in success, it looks at the
//! managers above its session and wakes the nearest one that is due. At `fire_at` it wakes its own
//! session if due. The pending file holds both, so a restart repeats the upward look; the fixed
//! input id of that wake and the due rule keep the repeat from waking twice.

use std::sync::Arc;

use charliebot_store::RunOutcomeKind;
use charliebot_store::metadata::{TaskProfile, UtcDateTime};
use charliebot_store::trigger_files::{
  IDLE_CHECK_PREFIX, PendingTrigger, TriggerStatus, fresh_uuid,
};
use time::Duration;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::sleep;

use super::{TriggerManager, WaitReason};

impl TriggerManager {
  pub(super) async fn creation_lock(&self, session: &str) -> OwnedMutexGuard<()> {
    let lock = {
      let mut locks = self.create_locks.lock().expect("trigger create lock map is not poisoned");
      locks.entry(session.to_owned()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    };
    lock.lock_owned().await
  }

  pub(crate) async fn arm_idle(self: &Arc<Self>, session: &str) -> anyhow::Result<()> {
    let _guard = self.creation_lock(session).await;
    let created_at = UtcDateTime::now();
    let trigger = PendingTrigger {
      id: format!("{IDLE_CHECK_PREFIX}{}", fresh_uuid()),
      session_id: session.to_owned(),
      created_at,
      fire_at: (created_at.into_inner() + Duration::minutes(10)).into(),
      message: "Continue improving toward the goal. Take the next useful step now.".into(),
      status: TriggerStatus::Pending,
      fired_at: None,
      watch_targets: Vec::new(),
      fire_reason: None,
      renewed_at: Vec::new(),
    };
    let old = match self.load_trigger(session, &trigger.id).await {
      Ok(old) => Some(old),
      Err(error) if super::is_not_found(&error) => None,
      Err(error) => return Err(error),
    };
    self.save_trigger(&trigger).await?;
    if let Some(old) = old
      && let Some(task) =
        self.tasks.lock().expect("trigger task map is not poisoned").remove(&old.id)
    {
      task.abort();
    }
    self.start_task(trigger, false);
    Ok(())
  }

  /// Waits for the end of the turn that armed `check`, then answers whether it succeeded. The
  /// check is armed inside that turn's end, where the session still counts as running. Answers
  /// false when a later turn has started, or when the turn is still open at `fire_at`.
  async fn armed_turn_succeeded(&self, check: &PendingTrigger) -> anyhow::Result<bool> {
    let mut pause = std::time::Duration::from_millis(10);
    loop {
      let runs = self.features.store.list_run_records_sync(&check.session_id)?;
      if runs.iter().any(|run| run.started_at.is_some_and(|start| start > check.created_at)) {
        return Ok(false);
      }
      let Some(run) =
        runs.iter().filter(|run| run.started_at.is_some()).max_by_key(|run| run.started_at)
      else {
        return Ok(false);
      };
      if run.ended_at.is_some() {
        let facts = self.features.store.node_state(&check.session_id)?;
        return Ok(facts.runs.terminal_outcome(&run.id)? == Some(RunOutcomeKind::Success));
      }
      if UtcDateTime::now() >= check.fire_at {
        return Ok(false);
      }
      sleep(pause).await;
      pause = (pause * 2).min(std::time::Duration::from_secs(1));
    }
  }

  /// Wakes the nearest manager above `check`'s session that is due, and none above that one: it is
  /// running from then on and holds the wake of those above it.
  async fn wake_above(&self, check: &PendingTrigger) -> anyhow::Result<()> {
    let input_id = format!("{}-above", check.id);
    let mut next = self.features.store.load_task_meta(&check.session_id).await?.task_parent_id;
    while let Some(id) = next {
      let meta = self.features.store.load_task_meta(&id).await?;
      next = meta.task_parent_id;
      if meta.profile == TaskProfile::Worker {
        continue;
      }
      let _guard = self.creation_lock(&id).await;
      // Admission deduplicates within one session. After a restart the previous recipient
      // may have finished its run and no longer be due. Stop before crossing it.
      if self.features.store.stored_event_sync(&id, &input_id)?.is_some() {
        return Ok(());
      }
      if self.is_due(&id, check.created_at).await? {
        let message = "The sessions below you have stopped. Take the next useful step now.";
        self.admit_wake(&id, &input_id, message).await?;
        return Ok(());
      }
    }
    Ok(())
  }

  async fn is_due(&self, session: &str, created: UtcDateTime) -> anyhow::Result<bool> {
    let features = self.features.clone();
    let due = features.hooks.idle_due()?;
    let session = session.to_owned();
    tokio::task::spawn_blocking(move || due(&features, &session, created)).await?
  }

  async fn check_above(&self, trigger: &PendingTrigger) -> anyhow::Result<()> {
    if self.armed_turn_succeeded(trigger).await?
      && self.reload_pending(trigger).await?.is_some_and(|current| current.id == trigger.id)
    {
      self.wake_above(trigger).await?;
    }
    Ok(())
  }

  pub(super) async fn wait_for_idle(&self, mut trigger: PendingTrigger) -> anyhow::Result<()> {
    if let Err(error) = self.check_above(&trigger).await {
      tracing::error!(trigger_id = %trigger.id, %error, "idle_check_above_failed");
    }
    self.wait_for_trigger(&trigger).await?;
    let session = trigger.session_id.clone();
    let _guard = self.creation_lock(&session).await;
    if self.reload_pending(&trigger).await?.is_none_or(|current| current.id != trigger.id) {
      return Ok(());
    }
    if !self.is_due(&session, trigger.created_at).await? {
      trigger.status = TriggerStatus::Cancelled;
      return self.save_trigger(&trigger).await;
    }
    let message = trigger.message.clone();
    self.fire_task_tree(&mut trigger, &message).await?;
    if trigger.status == TriggerStatus::Pending {
      self.stamp_fired(&mut trigger, WaitReason::Timeout, None).await?;
    }
    Ok(())
  }
}
