//! The append of a child's close report into its recipient's history, at most once for each close.

use charliebot_core::event_types;
use charliebot_store::compact::CompactValue;
use charliebot_store::{ChatEvent, ControlGuard, StoreError, StoreResult, control_events};
use serde_json::{Value, json};

use super::{ChildReportInput, Dispatcher, deferred_delivery};

impl Dispatcher {
  fn source_event_id(source_event: &ChatEvent) -> String {
    source_event.get("id").and_then(CompactValue::as_str).map_or("None".to_string(), str::to_string)
  }

  pub(super) fn child_report_id(
    child_session_id: &str,
    source_event: &ChatEvent,
    recipient: &str,
  ) -> String {
    control_events::stable_child_report_id(
      child_session_id,
      &Self::source_event_id(source_event),
      recipient,
    )
  }

  pub(super) async fn deliver_child_report_locked_as(
    &self,
    guard: &ControlGuard,
    report_input: ChildReportInput<'_>,
  ) -> StoreResult<(ChatEvent, bool)> {
    let Some(recipient) = report_input.recipient else { return Ok((ChatEvent::Null, false)) };
    let report_id =
      Self::child_report_id(report_input.child_session_id, &report_input.source_event, recipient);
    if let Some(existing) = self.store.stored_event_sync(recipient, &report_id)? {
      return Ok((existing, false));
    }
    self.append_child_report_locked(guard, report_input, recipient, &report_id).await
  }

  /// Append the report `report_id`, which the recipient's history does not hold.
  pub(super) async fn append_child_report_locked(
    &self,
    guard: &ControlGuard,
    report_input: ChildReportInput<'_>,
    recipient: &str,
    report_id: &str,
  ) -> StoreResult<(ChatEvent, bool)> {
    let ChildReportInput {
      child_session_id,
      source_event,
      outcome,
      summary,
      result_refs,
      recipient: _,
      actor,
      deferred,
    } = report_input;
    if self.store.load_meta(recipient).await?.is_none() {
      return Err(StoreError::not_found(format!("report recipient task {recipient} not found")));
    }
    let report = charliebot_store::control_events::build_control_event(
      event_types::CHILD_REPORT,
      actor,
      child_session_id,
      Some(report_id),
      None,
      [
        (event_types::CHILD_SESSION_ID.to_string(), Value::String(child_session_id.to_string())),
        (
          event_types::CHILD_EVENT_ID.to_string(),
          Value::String(Self::source_event_id(&source_event)),
        ),
        ("outcome".to_string(), Value::String(outcome.to_string())),
        ("summary".to_string(), Value::String(summary.to_string())),
        (event_types::RESULT_REFS.to_string(), json!(result_refs.unwrap_or(&[]))),
      ]
      .into_iter()
      .chain(deferred.then(deferred_delivery::deferred_field)),
    );
    let report = self.store.append_control_fact(guard, recipient, report).await?;
    Ok((report, true))
  }
}

#[cfg(test)]
mod tests {
  use charliebot_store::ChatEvent;
  use serde_json::json;

  use crate::completion::TaskCompletion;
  use crate::test_fixtures;

  /// A repeated delivery of a child report folds the recipient's cold log before it waits for the control lock, so
  /// the locked part reads only what was appended since.
  #[tokio::test]
  async fn a_repeated_child_report_folds_the_recipients_log_outside_the_control_lock() {
    let home = tempfile::tempdir().unwrap();
    let features = test_fixtures::claude_features(
      &home.path().join("home"),
      &test_fixtures::claude_config(None),
    );
    let dispatch = TaskCompletion::with_dispatcher(std::sync::Arc::clone(&features)).1;
    let meta = test_fixtures::manager_session(
      &features,
      "report-replay",
      "fable",
      None,
      "claude-report-replay",
    )
    .await;
    let source = ChatEvent::from(json!({"id": "close-1"}));
    let report_id =
      charliebot_store::control_events::stable_child_report_id("child", "close-1", &meta.id);
    features
      .store
      .append_chat_event(&meta.id, json!({"id": report_id, "type": "child_report"}))
      .await
      .unwrap();
    features.store.clear_chat_events_cache(&meta.id);
    let guard = features.store.control_lock().await;
    let before = features.store.history_work().node_state_full_folds;
    // Builds are held, so the first poll runs up to the wait for the lock.
    let mut delivery = std::pin::pin!(charliebot_store::hold_aggregator_builds(
      dispatch.deliver_child_report("child", source, "completed", "done", None, Some(&meta.id)),
    ));
    assert!(futures_util::poll!(&mut delivery).is_pending(), "the delivery waits for the lock");
    let folded = features.store.history_work();
    assert!(folded.node_state_full_folds > before, "the fold runs before the lock is free");
    drop(guard);
    delivery.await.unwrap();
    let after = features.store.history_work();
    assert_eq!(
      (after.file_reads, after.full_folds, after.node_state_full_folds),
      (folded.file_reads, folded.full_folds, folded.node_state_full_folds)
    );
  }
}
