//! What a session's saved close request and worker delivery do around a listened pull request (`listener_hold`): the
//! answer while the request waits, and the recheck when the last pull request leaves.

use charliebot_store::{StoreError, StoreResult};
use serde_json::{Value, json};

use crate::completion::TaskCompletion;
use crate::{listener_hold, user_finished};

/// The archive answer's `pending` text for a session that waits for its listened pull requests.
const PENDING_UNTIL_PULL_REQUESTS_END: &str = "closes when the pull requests it listens to end";

impl TaskCompletion {
  /// The answer while a saved close request waits: for the session's pull requests, else what the user-finished rules
  /// name.
  pub(crate) fn pending_close_answer(
    &self,
    session_id: &str,
    request_id: &str,
  ) -> StoreResult<Value> {
    if listener_hold::reason(&self.features, session_id)?.is_some() {
      return Ok(json!({"archived": [], "pending": PENDING_UNTIL_PULL_REQUESTS_END}));
    }
    user_finished::pending_close_answer(self.store(), session_id, request_id)
  }

  /// Complete what waited for a session's pull requests, after one left it: its saved close request, or a worker's
  /// delivery. Nothing runs while the session still waits for anything, so the recheck posts no blocker notice and
  /// starts no run.
  pub async fn recheck_after_listener_left(&self, session_id: &str) -> Result<(), StoreError> {
    if self.store().task_state(session_id)? != "open" || self.pause_reason(session_id)?.is_some() {
      return Ok(());
    }
    let Some(newest) = self.store().newest_run_record_sync(session_id)? else {
      return Ok(());
    };
    self.after_run_finished(session_id, &newest.id).await
  }
}
