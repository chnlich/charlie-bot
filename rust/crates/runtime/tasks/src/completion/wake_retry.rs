//! The retry of a parent wake whose first dispatch failed. `TaskCompletion` spawns it after a
//! `wake_parent` error: the child's report stays pending in the parent's input queue, so
//! `dispatch_pending` runs again every `WAKE_RETRY_EVERY` until it answers without error — a
//! launched run, an archived parent, or inputs another run claimed — or the server shuts down.
//! The call site logs the first failure; a later one logs at warn, at most once an hour.

use std::time::Duration;

use tokio::time::Instant;

use super::TaskCompletion;

/// The pause between a failed parent-wake dispatch and the next one.
const WAKE_RETRY_EVERY: Duration = Duration::from_secs(60);
/// The least pause between two logged retries of one parent wake, counted from the first failure.
const WAKE_RETRY_LOG_EVERY: Duration = Duration::from_secs(60 * 60);

impl TaskCompletion {
  /// Spawn the retry of one failed `wake_parent`: `dispatch_pending` on the parent every
  /// `WAKE_RETRY_EVERY` until it succeeds or the startup stop cancels. `wake` names the call site's
  /// log event, and `session_id` the session whose close produced the report.
  pub(crate) fn retry_parent_wake(&self, parent_id: &str, session_id: &str, wake: &'static str) {
    let dispatcher = self.dispatcher().expect("the completion owner is built with its dispatcher");
    let stop = self.features.services.startup_stop.clone();
    let parent_id = parent_id.to_string();
    let session_id = session_id.to_string();
    // The call site's warn is less than one interval old, so the throttle counts from it: the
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
