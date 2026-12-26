use serde_json::{Value, json};

use super::*;
use crate::ChatEvent;
use crate::metadata::{TaskProfile, UtcDateTime};
use crate::task_tree::tests::{create_node, make_store};

const TYPES: [&str; 2] = ["draft_registered", "clone_start"];

fn values<'a>(events: impl Iterator<Item = &'a ChatEvent>) -> Vec<Value> {
  events.map(ChatEvent::to_value).collect()
}

async fn append(store: &Store, id: &str, range: std::ops::Range<usize>) {
  for index in range {
    let kind = ["assistant", "draft_registered", "user", "clone_start"][index % 4];
    let event = json!({"type": kind, "id": format!("e{index}"), "content": [index]});
    store.append_chat_event(id, event).await.unwrap();
  }
}

/// The checkpoint answers a cold and a cached read, and each equals the full read filtered by type.
fn assert_checkpoint_equals_full_read(store: &Store, id: &str) {
  store.clear_chat_events_cache(id);
  let archived = store.read_archive_offset(id).unwrap();
  let answer = |cached: Option<&CachedChatEvents>| {
    store.typed_history_from_checkpoint(id, cached, archived, &TYPES).unwrap().unwrap()
  };
  let cold = values(answer(None).iter());
  let full = store.load_all_facts_view_sync(id).unwrap();
  let expected = values(full.iter().filter(|event| has_type(event, &TYPES)));
  assert_eq!(cold, expected);
  // The full read filled the cache.
  let entry = store.events_cache_entry(id);
  assert_eq!(values(answer(entry.lock().unwrap().as_ref()).iter()), expected);
}

#[tokio::test]
async fn a_checkpoint_answers_a_typed_read_as_the_logs_do_and_not_after_the_history_moves() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let id = &create_node(&store, "typed", None, TaskProfile::Manager).await.id;
  append(&store, id, 0..8).await;
  let events = store.load_chat_events_sync(id).unwrap();
  let cut = events.iter().find(|event| event.get("id").and_then(|id| id.as_str()) == Some("e5"));
  let time = cut.and_then(|event| event.get("timestamp")).and_then(|time| time.as_str()).unwrap();
  store.archive_events_before(id, UtcDateTime::parse(time).unwrap()).await.unwrap().unwrap();
  store.clear_chat_events_cache(id);
  assert!(store.scan_live_facts(id).unwrap().unwrap().checkpoint_persisted());
  // A tail past the checkpoint.
  append(&store, id, 8..12).await;
  assert_checkpoint_equals_full_read(&store, id);

  // An archive that moved after the checkpoint leaves the logs to answer.
  store
    .archive_events_before(id, UtcDateTime::parse("2999-01-01T00:00:00Z").unwrap())
    .await
    .unwrap()
    .unwrap();
  store.clear_chat_events_cache(id);
  let archived = store.read_archive_offset(id).unwrap();
  assert!(store.typed_history_from_checkpoint(id, None, archived, &TYPES).unwrap().is_none());
}
