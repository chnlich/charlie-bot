//! One replaceable idle check per session. Each replacement gets a fresh input id so that
//! a waiter recovered from an earlier file can never deliver or overwrite its successor.

use std::sync::Arc;

use charliebot_store::metadata::UtcDateTime;
use charliebot_store::trigger_files::{
  IDLE_CHECK_PREFIX, PendingTrigger, TriggerStatus, fresh_uuid,
};
use time::Duration;
use tokio::sync::{Mutex, OwnedMutexGuard};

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
      fire_at: (created_at.into_inner() + Duration::hours(1)).into(),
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

  pub(super) async fn wait_for_idle(&self, mut trigger: PendingTrigger) -> anyhow::Result<()> {
    self.wait_for_trigger(&trigger).await?;
    let session = trigger.session_id.clone();
    let _guard = self.creation_lock(&session).await;
    if self.reload_pending(&trigger).await?.is_none_or(|current| current.id != trigger.id) {
      return Ok(());
    }
    let features = self.features.clone();
    let due = features.hooks.idle_due()?;
    let created = trigger.created_at;
    if !tokio::task::spawn_blocking(move || due(&features, &session, created)).await?? {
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
