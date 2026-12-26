use serde_json::{Value, json};

use super::*;
use crate::metadata::TaskProfile;
use crate::task_tree::tests::{create_node, make_store};

fn values(events: &[SharedChatEvent]) -> Vec<Value> {
  events.iter().map(|event| event.to_value()).collect()
}

#[tokio::test]
async fn a_cold_turn_read_equals_the_cached_one_and_leaves_the_cache_cold() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let id = &create_node(&store, "turn", None, TaskProfile::Manager).await.id;
  // No turn has ended, so the whole log is the turn; then each end starts a new one.
  for kinds in [&["user", "assistant"][..], &["master_done"], &["user", "master_done", "user"]] {
    for kind in kinds {
      store.append_chat_event(id, json!({"type": kind, "content": "x"})).await.unwrap();
    }
    store.clear_chat_events_cache(id);
    let cold = values(&store.load_live_turn_sync(id).unwrap());
    assert!(!store.holds_cached_history(id));
    let full = store.load_chat_events_shared_sync(id).unwrap();
    let end = full.iter().rposition(ends_turn).map_or(0, |index| index + 1);
    assert_eq!(cold, values(&full[end..]));
    assert_eq!(values(&store.load_live_turn_sync(id).unwrap()), cold);
  }
}
