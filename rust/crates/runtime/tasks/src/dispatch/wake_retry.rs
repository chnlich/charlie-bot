//! A parent wake that fails is tried again here. The child's report is already stored and stays pending in the
//! parent's input queue, so `dispatch_pending` runs again every `WAKE_RETRY_EVERY` until it answers without error
//! — a launched run, an archived parent, or inputs another run claimed — or the server shuts down. A restart ends
//! the retry, and the boot pass dispatches the pending input.
//! A send's dispatch that fails after the send was answered (`chat_send`) is tried again the same way.
//! The first failure is logged by whoever saw it; a later one logs at warn, at most once an hour.

use std::time::Duration;

use charliebot_core::event_types;
use charliebot_store::{ChatEvent, CompactValue};
use tokio::time::Instant;

use super::Dispatcher;

/// The pause between a failed wake and the next try, for a parent wake here and a trigger's wake in
/// `charliebot-triggers`.
pub const WAKE_RETRY_EVERY: Duration = Duration::from_secs(60);
/// The least pause between two logged failures of one wake.
pub const WAKE_RETRY_LOG_EVERY: Duration = Duration::from_secs(60 * 60);

impl Dispatcher {
  /// `wake_parent` for a caller that goes on after the report is stored: a failure is logged under `wake` and
  /// retried, never returned.
  pub async fn wake_parent_or_retry(
    &self,
    parent_id: &str,
    report: &ChatEvent,
    wake: &'static str,
  ) {
    let Err(error) = self.wake_parent(parent_id, report).await else { return };
    let child =
      report.get(event_types::CHILD_SESSION_ID).and_then(CompactValue::as_str).unwrap_or_default();
    tracing::warn!(
      target: "charliebot_tasks",
      session_id = %child,
      parent = %parent_id,
      wake = wake,
      report = ?report.get("id"),
      error = %format!("{error:#}"),
      "parent_wake_failed"
    );
    self.retry_parent_wake(parent_id, child, wake);
  }

  /// Spawn the retry of one failed parent wake. `wake` names the call site in the log, and `session_id` the session
  /// that the report is about.
  pub(crate) fn retry_parent_wake(&self, parent_id: &str, session_id: &str, wake: &'static str) {
    let dispatcher = self.clone();
    let stop = self.features.services.startup_stop.clone();
    let parent_id = parent_id.to_string();
    let session_id = session_id.to_string();
    // The first failure's warn is less than one interval old, so the throttle counts from it: the
    // retry's first log waits out the hour that failure already covered.
    let mut logged_at = Instant::now();
    tokio::spawn(async move {
      loop {
        tokio::select! {
          () = tokio::time::sleep(WAKE_RETRY_EVERY) => {}
          () = stop.cancelled() => return,
        }
        match dispatcher.dispatch_pending(&parent_id).await {
          Ok(_) => return,
          Err(error) => {
            let now = Instant::now();
            if now.duration_since(logged_at) >= WAKE_RETRY_LOG_EVERY {
              tracing::warn!(
                target: "charliebot_tasks",
                session_id = %session_id,
                parent = %parent_id,
                wake = wake,
                error = %format!("{error:#}"),
                "parent_wake_retry_failed"
              );
              logged_at = now;
            }
          }
        }
      }
    });
  }
}
