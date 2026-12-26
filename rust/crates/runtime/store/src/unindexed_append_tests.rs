use serde_json::json;

use crate::metadata::TaskProfile;
use crate::task_tree::tests::{create_node, make_store};

#[tokio::test]
async fn a_cold_append_of_an_unreturned_event_counts_no_log() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let id = &create_node(&store, "unindexed", None, TaskProfile::Manager).await.id;
  store.append_chat_event(id, json!({"type": "user", "id": "e0"})).await.unwrap();
  store.clear_chat_events_cache(id);
  let counted = store.event_read_caches.lock().unwrap().count_bytes_read;

  store.persist_unreturned(id, json!({"type": "draft_withdrawn", "id": "e1"})).await.unwrap();

  assert_eq!(store.event_read_caches.lock().unwrap().count_bytes_read, counted);
  let events = store.load_chat_events_sync(id).unwrap();
  assert_eq!(events.last().unwrap().get("id").and_then(|id| id.as_str()), Some("e1"));
}
