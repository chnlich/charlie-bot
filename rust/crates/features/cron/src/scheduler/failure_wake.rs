//! The wake of a bound session when one of its scheduled tasks fails.
//!
//! A failure also admits a scheduled-trigger input, which starts a turn in the bound session. A handler failure and a
//! cut handler run wake the session once per cause and episode: the task's entry in `TASK_SCHEDULE_SLOTS` holds the
//! causes that already woke it since its last success, and a successful run clears them. A cause is the first line of the
//! failure text with each whitespace-separated token that holds a digit replaced, so a changing time, size, status code
//! or identifier with a digit in it does not make a new cause, and neither does a run report that follows the error
//! line. The stored causes live in session metadata, so the rule holds across a server restart.
//!
//! The notice of a broken task file stores no cause: `BrokenFiles` tells a file once while it stays broken, and a server
//! does not start while a task file is broken.

use charliebot_store::metadata::{SessionMetadata, TASK_SCHEDULE_SLOTS};
use serde_json::{Value, json};

use super::CronScheduler;
use super::wake_input::{admit_wake, dispatch_wake};
use crate::task_slots::update_task_slot;

/// The key, in a task's entry of `TASK_SCHEDULE_SLOTS`, holding the causes of the task's failures that already woke the
/// bound session since its last success, as [`cause_key`] gives them. A successful run clears it.
pub(crate) const FAILURE_CAUSES: &str = "failure_causes";

impl CronScheduler {
  /// Wakes `session_id` with `content`, the text of one failure of `task_name`, unless a failure with the same cause
  /// already woke it since the task's last success. The cause is recorded once the input is stored, so a session that
  /// cannot start a turn now keeps that one input pending and takes no second one.
  pub(super) async fn wake_once(
    &self,
    session_id: &str,
    task_name: &str,
    cause_text: &str,
    input_id: &str,
    content: &str,
  ) -> anyhow::Result<()> {
    let cause = cause_key(cause_text);
    let meta = self.features.store.get_session(session_id).await?.ok_or_else(|| {
      anyhow::anyhow!("scheduled task '{task_name}' bound session {session_id} does not exist")
    })?;
    let mut causes = failure_causes(&meta, task_name);
    if causes.contains(&cause) || !admit_wake(&self.tasks, session_id, input_id, content).await? {
      return Ok(());
    }
    causes.push(cause);
    update_task_slot(&self.features, session_id, task_name, json!({FAILURE_CAUSES: causes}))
      .await?;
    dispatch_wake(&self.tasks, session_id).await;
    Ok(())
  }

  /// Ends the task's failure episode, so its next failure wakes the session again.
  pub(super) async fn clear_handler_failures(
    &self,
    session_id: &str,
    task_name: &str,
  ) -> anyhow::Result<()> {
    update_task_slot(&self.features, session_id, task_name, json!({FAILURE_CAUSES: null})).await
  }
}

/// The causes that already woke `task_name`'s session in the current episode.
fn failure_causes(meta: &SessionMetadata, task_name: &str) -> Vec<String> {
  meta
    .extra
    .get(TASK_SCHEDULE_SLOTS)
    .and_then(|slots| slots.get(task_name))
    .and_then(|entry| entry.get(FAILURE_CAUSES))
    .and_then(Value::as_array)
    .map(|causes| causes.iter().filter_map(Value::as_str).map(str::to_string).collect())
    .unwrap_or_default()
}

/// The cause key of a failure text: in its first line, each whitespace-separated token that holds an ASCII digit
/// becomes `#`, a run of them becomes one, and the tokens join with one space. A time, a size, a status code, a list of
/// process ids or an identifier that holds a digit is a changing detail, not a new cause. The later lines are left out:
/// a `disk_sweep` error ends with the run's whole report, whose lines come and go between runs.
fn cause_key(text: &str) -> String {
  let mut tokens: Vec<&str> = text
    .lines()
    .next()
    .unwrap_or_default()
    .split_whitespace()
    .map(|token| if token.bytes().any(|byte| byte.is_ascii_digit()) { "#" } else { token })
    .collect();
  tokens.dedup_by(|next, kept| *next == "#" && *kept == "#");
  tokens.join(" ")
}

#[cfg(test)]
mod tests {
  use super::cause_key;

  #[test]
  fn a_changing_time_size_or_identifier_is_not_a_new_cause() {
    let first =
      "backup failed at 2026-12-25T03:13:00+08:00: the copy needs 1234 bytes, 567 are free";
    let second =
      "backup failed at 2026-12-26T03:13:02+08:00: the copy needs 9876 bytes, 12 are free";
    assert_eq!(cause_key(first), cause_key(second));

    let run = "capturing run 35f85aba-5ddb-5fde-a290-b7ba5c2ff001: the store refused the key";
    let other = "capturing run 0c1f2d3e-4a5b-6c7d-8e9f-001122334455: the store refused the key";
    assert_eq!(cause_key(run), cause_key(other));
  }

  #[test]
  fn a_changing_report_or_id_list_is_not_a_new_cause() {
    let first = "synthetic_sweep stopped: could not read process ids: 12\nskipped\tin-use\t1";
    let second = "synthetic_sweep stopped: could not read process ids: 34, 56\ntotal\t0\t0";
    assert_eq!(cause_key(first), cause_key(second));
  }

  #[test]
  fn a_different_failure_is_a_new_cause() {
    let disk = "the synthetic store refused the key: no space left on device";
    let auth = "the synthetic store refused the key: permission denied";
    assert_ne!(cause_key(disk), cause_key(auth));
  }
}
