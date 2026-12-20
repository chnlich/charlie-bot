//! The session's own half of the status read: an archived session with no waiting item answers its own task state from
//! the newest lifecycle fact, and folds no history for the answered marks it does not show.

use super::*;
use crate::test_support::Home;

/// A status read of a session whose history is archived, and which holds no waiting item, folds no history: its own
/// task state reads the newest lifecycle fact, and the answered marks are not read without a waiting item.
#[tokio::test]
async fn a_status_read_of_an_archived_session_without_waiting_items_folds_no_history() {
  let home = Home::status_only();
  home.seed_manager("own", None);
  let store = Arc::clone(&home.features.store);
  store.append_chat_event("own", json!({"type": "user", "content": "old"})).await.unwrap();
  let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
  store.archive_events_before("own", far_future).await.unwrap().unwrap();
  store.append_chat_event("own", json!({"type": "task_reopened"})).await.unwrap();
  store.clear_chat_events_cache("own");
  let scanned = store.scan_live_facts("own").unwrap().expect("recovery scans the archived task");
  assert!(
    store.seal_scanned_facts("own", &scanned).unwrap(),
    "recovery seals the exact task facts"
  );
  store.load_chat_events_shared_sync("own").unwrap();
  let folds = store.history_work().full_folds;
  let walked = store.history_fact_walk_archive_count();

  let read = read_status(&home.features, "own").await.expect("the status reads");

  assert_eq!(read["own_task_state"], json!("open"));
  assert_eq!(store.history_work().full_folds, folds, "no history is folded");
  assert_eq!(store.history_fact_walk_archive_count(), walked, "no archive is opened");
}
