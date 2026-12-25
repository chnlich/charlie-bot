//! The retry of a trigger's wake after a failed wait or fire. A failed `wait_and_fire` leaves the
//! trigger pending, so its waiter tries again every `WAKE_RETRY_EVERY`, as `walk_retry.rs` retries
//! the boot walk. The retry ends when the wait succeeds — the trigger fired, was cancelled, or its
//! session was archived — or when the server shuts down. The first failure logs at error; a later
//! one logs at warn, at most once an hour.

use std::sync::Arc;
use std::time::Duration;

use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_store::trigger_files::PendingTrigger;
use tokio::time::Instant;

use crate::triggers::TriggerManager;

/// The pause between a failed wake attempt and the next one.
pub(crate) const WAKE_RETRY_EVERY: Duration = Duration::from_secs(60);
/// The least pause between two logged failures of one trigger's wake.
const WAKE_RETRY_LOG_EVERY: Duration = Duration::from_secs(60 * 60);

impl TriggerManager {
  /// `wait_and_fire` until it succeeds, retrying every `WAKE_RETRY_EVERY` after each failure. Each
  /// attempt reads the trigger file again first, so a trigger that fired or was cancelled since the
  /// last try ends the retry, and the fresh record carries the renewals a failed attempt stamped.
  /// An archived session ends it through `wait_and_fire`'s own dormancy check, which also cancels
  /// the trigger.
  pub(super) async fn wait_and_fire_with_retry(
    self: &Arc<Self>,
    trigger: PendingTrigger,
    recovered: bool,
  ) {
    let stop = self.features.services.startup_stop.clone();
    let mut trigger = trigger;
    let mut logged_at: Option<Instant> = None;
    loop {
      match self.reload_pending(&trigger).await {
        Ok(Some(fresh)) => trigger = fresh,
        Ok(None) => return,
        Err(_) => {}
      }
      let error = match self.wait_and_fire(trigger.clone(), recovered).await {
        Ok(()) => return,
        Err(error) => error,
      };
      let now = Instant::now();
      if logged_at.is_none_or(|at| now.duration_since(at) >= WAKE_RETRY_LOG_EVERY) {
        if logged_at.is_some() {
          tracing::warn!(
            target: TRIGGERS_LOG_TARGET,
            trigger_id = %trigger.id,
            session = %trigger.session_id,
            error = %format!("{error:#}"),
            "trigger_wait_failed"
          );
        } else {
          tracing::error!(
            target: TRIGGERS_LOG_TARGET,
            trigger_id = %trigger.id,
            session = %trigger.session_id,
            error = %format!("{error:#}"),
            "trigger_wait_failed"
          );
        }
        logged_at = Some(now);
      }
      tokio::select! {
        () = tokio::time::sleep(WAKE_RETRY_EVERY) => {}
        () = stop.cancelled() => return,
      }
    }
  }
}
