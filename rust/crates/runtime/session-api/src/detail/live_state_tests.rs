//! The live state the first screen carries: the page memo compares it by value, and the trigger tray's list rides the
//! bootstrap body.

use std::sync::Arc;

use charliebot_store::trigger_files::TriggerStatus;
use serde_json::{Value, json};

use super::tests::{
  TRIGGER_SESSION_ID, add_trigger_session, bootstrap_body, pending_triggers_response,
  trigger_record, write_trigger,
};
use super::*;
use crate::detail::live_state::usage_needs_long_read;
use crate::test_support::{create_node, feature_context};

/// The page's first screen carries the live state (usage and pending triggers), and the memo compares that state by
/// value: a change rebuilds the text, and an unchanged state keeps it.
#[tokio::test]
async fn a_page_bootstrap_carries_the_live_state_and_rebuilds_when_it_changes() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "page-bootstrap-live", None, TaskProfile::Manager).await;
  features
    .store
    .append_chat_event(&meta.id, json!({"type": "user", "content": "a question"}))
    .await
    .unwrap();
  let memo = PageBootstrapMemo::default();
  let cfg = features.config.get().expect("the test config loads");
  let live = LiveState::new(json!({"context_tokens": 10}), json!([]));

  let first =
    page_bootstrap_timed(&memo, &features.store, &features.hooks, &cfg, &meta, &live, None)
      .unwrap();
  let carried: Value = serde_json::from_str(first.text.as_str()).unwrap();
  assert_eq!(carried["usage"], json!({"context_tokens": 10}));
  assert_eq!(carried["pending_triggers"], json!([]));

  let same =
    page_bootstrap_timed(&memo, &features.store, &features.hooks, &cfg, &meta, &live, None)
      .unwrap();
  assert!(Arc::ptr_eq(&first.text, &same.text), "an unchanged live state keeps the text");

  let moved = LiveState::new(json!({"context_tokens": 11}), json!([{"id": "t1"}]));
  let after =
    page_bootstrap_timed(&memo, &features.store, &features.hooks, &cfg, &meta, &moved, None)
      .unwrap();
  assert!(!Arc::ptr_eq(&first.text, &after.text), "a changed live state rebuilds the text");
  let carried_after: Value = serde_json::from_str(after.text.as_str()).unwrap();
  assert_eq!(carried_after["usage"], json!({"context_tokens": 11}));
  assert_eq!(carried_after["pending_triggers"], json!([{"id": "t1"}]));
}

/// The bootstrap body carries the records `pending-triggers` answers, in the same order, so a first screen paints the
/// tray without a second request. A trigger that arrives after the body was built reaches the next body.
#[tokio::test]
async fn the_bootstrap_body_carries_the_pending_triggers_the_tray_lists() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  add_trigger_session(&features);
  for trigger in [
    trigger_record("late", TriggerStatus::Pending, "2026-10-18T12:00:00Z", "2026-10-18T09:30:00Z"),
    trigger_record("soon", TriggerStatus::Pending, "2026-10-18T10:30:00Z", "2026-10-18T09:00:00Z"),
    trigger_record("fired", TriggerStatus::Fired, "2026-10-18T10:00:00Z", "2026-10-18T09:20:00Z"),
  ] {
    write_trigger(&features, &trigger);
  }
  let (_status, listed) = pending_triggers_response(&handles, TRIGGER_SESSION_ID).await;
  let carried: Value =
    serde_json::from_slice(&bootstrap_body(&handles, TRIGGER_SESSION_ID, false).await).unwrap();
  assert_eq!(carried["pending_triggers"], listed);
  assert_eq!(carried["pending_triggers"].as_array().map(Vec::len), Some(2));
  assert!(
    carried["usage"].is_object(),
    "the bootstrap body carries the session usage the header row paints"
  );

  write_trigger(
    &features,
    &trigger_record("next", TriggerStatus::Pending, "2026-10-18T10:45:00Z", "2026-10-18T09:50:00Z"),
  );
  let later: Value =
    serde_json::from_slice(&bootstrap_body(&handles, TRIGGER_SESSION_ID, false).await).unwrap();
  assert_eq!(
    later["pending_triggers"].as_array().map(Vec::len),
    Some(3),
    "a new trigger reaches the next body"
  );
  assert_eq!(
    later["pending_triggers"][1]["id"],
    json!("next"),
    "the carried list keeps fire order"
  );
}

/// A long log that no fold covers yet leaves the usage out of the first screen, and a kept fold
/// puts it back.
#[tokio::test]
async fn a_long_log_without_a_kept_fold_leaves_the_usage_to_its_route() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "long-log-usage", None, TaskProfile::Manager).await;
  features
    .store
    .append_chat_event(&meta.id, json!({"type": "user", "content": "q"}))
    .await
    .unwrap();
  let needs_long_read = || usage_needs_long_read(&handles.usage, &features.store, &meta, 1);
  assert!(needs_long_read());

  handles.usage.resolve_session_usage(&meta.id, &meta).unwrap();
  assert!(!needs_long_read(), "a kept fold reads the appended bytes alone");
}
