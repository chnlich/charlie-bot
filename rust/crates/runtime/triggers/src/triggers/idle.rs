//! One replaceable idle check per session. Each replacement gets a fresh input id so that
//! a waiter recovered from an earlier file can never deliver or overwrite its successor.
//!
//! A check does two things. Once the turn that armed it has ended in success, it looks at the
//! managers above its session and wakes the nearest one that is due. At `fire_at` it wakes its own
//! session if due. The pending file holds both, so a restart repeats the upward look; the fixed
//! input id of that wake and the due rule keep the repeat from waking twice.
//!
//! While the session only receives idle wakes and leaves its status unchanged, the time to `fire_at`
//! is 10, 20 and 40 minutes, then a day each. The replaced file's own two times hold the last
//! interval.

use std::sync::Arc;

use charliebot_core::event_types::{INPUT_DELIVERED, INPUT_EVENT_ID, RUN_FINISHED, WEB_STATUS};
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{TaskProfile, UtcDateTime};
use charliebot_store::trigger_files::{
  IDLE_CHECK_PREFIX, PendingTrigger, TriggerStatus, fresh_uuid,
};
use charliebot_store::{RunOutcomeKind, Store};
use time::Duration;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::sleep;

use super::{TriggerManager, WaitReason};

const FIRST_INTERVAL: Duration = Duration::minutes(10);
/// The life of a conversation's prompt cache. A wake after a longer gap writes the whole context
/// again, so an interval above it costs the same as a daily one.
const CACHE_LIFE: Duration = Duration::hours(1);
const LONGEST_INTERVAL: Duration = Duration::hours(24);

/// The time from arming a check of `session` to its own wake. `previous` is the check it replaces.
///
/// It grows only when a run started since `previous`, every input of the runs since then is an
/// idle wake, and the latest of those runs, the one now ending, recorded no status. An input that
/// joined a running turn is read from its `input_delivered` event: the run record claims it only
/// when the run finishes.
fn idle_interval(
  store: &Store,
  session: &str,
  previous: Option<&PendingTrigger>,
) -> anyhow::Result<Duration> {
  let Some(previous) = previous else {
    return Ok(FIRST_INTERVAL);
  };
  let since = previous.created_at;
  let runs = store.list_run_records_sync(session)?;
  let new_runs = || runs.iter().filter(|run| run.started_at.is_some_and(|started| started > since));
  let Some(ending_start) = new_runs().filter_map(|run| run.started_at).max() else {
    return Ok(FIRST_INTERVAL);
  };
  let idle_wake = |id: &str| id.starts_with(IDLE_CHECK_PREFIX);
  if !new_runs().flat_map(|run| &run.input_event_ids).all(|id| idle_wake(id)) {
    return Ok(FIRST_INTERVAL);
  }
  let types = [INPUT_DELIVERED, WEB_STATUS, RUN_FINISHED];
  let reset = store.newest_chat_fact_sync(session, &types, |event| {
    let text = |key: &str| event.get(key).and_then(CompactValue::as_str);
    let written = text("timestamp").and_then(|text| UtcDateTime::parse(text).ok());
    let kind = text("type");
    // A finish record is stamped under the lock that appends it, so no later fact lies before it.
    if written.is_some_and(|at| at < since) {
      return (kind == Some(RUN_FINISHED)).then_some(false);
    }
    let real_input = kind == Some(INPUT_DELIVERED) && !text(INPUT_EVENT_ID).is_some_and(idle_wake);
    let status_set = kind == Some(WEB_STATUS) && written.is_none_or(|at| at >= ending_start);
    (real_input || status_set).then_some(true)
  })?;
  if reset == Some(true) {
    return Ok(FIRST_INTERVAL);
  }
  let last = previous.fire_at.into_inner() - previous.created_at.into_inner();
  let doubled = last.saturating_mul(2);
  Ok(if doubled > CACHE_LIFE { LONGEST_INTERVAL } else { doubled })
}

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
    let id = format!("{IDLE_CHECK_PREFIX}{}", fresh_uuid());
    let old = match self.load_trigger(session, &id).await {
      Ok(old) => Some(old),
      Err(error) if super::is_not_found(&error) => None,
      Err(error) => return Err(error),
    };
    let (features, owner, previous) = (self.features.clone(), session.to_owned(), old.clone());
    let interval = tokio::task::spawn_blocking(move || {
      idle_interval(&features.store, &owner, previous.as_ref())
    })
    .await??;
    let created_at = UtcDateTime::now();
    let trigger = PendingTrigger {
      delegate: None,
      delegate_claimed_at: None,
      id,
      session_id: session.to_owned(),
      created_at,
      fire_at: (created_at.into_inner() + interval).into(),
      message: "Continue improving toward the goal. Take the next useful step now.".into(),
      status: TriggerStatus::Pending,
      fired_at: None,
      watch_targets: Vec::new(),
      fire_reason: None,
      renewed_at: Vec::new(),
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
