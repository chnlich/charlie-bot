use serde_json::{Value, json};

use super::*;
use crate::metadata::{TaskProfile, UtcDateTime};
use crate::task_tree::tests::{create_node, make_store};

const TYPES: [&str; 2] = ["child_report", "clone_start"];

fn values<'a>(events: impl Iterator<Item = &'a ChatEvent>) -> Vec<Value> {
  events.map(ChatEvent::to_value).collect()
}

/// Each typed read equals the full read filtered by type, cold and cached.
fn assert_equals_full_read(store: &Store, session_id: &str) -> usize {
  store.clear_chat_events_cache(session_id);
  let typed_live = store.load_typed_events_sync(session_id, &TYPES).unwrap();
  let typed = store.load_typed_facts_view_sync(session_id, &TYPES).unwrap();

  let full = store.load_all_facts_view_sync(session_id).unwrap();
  let live = store.load_chat_events_shared_sync(session_id).unwrap();
  let expected = values(full.iter().filter(|event| has_type(event, &TYPES)));
  let expected_live = values(live.iter().map(Arc::as_ref).filter(|event| has_type(event, &TYPES)));
  assert_eq!(values(typed.iter()), expected);
  assert_eq!(values(typed_live.iter().map(Arc::as_ref)), expected_live);
  // The full reads filled the cache.
  let cached = store.load_typed_facts_view_sync(session_id, &TYPES).unwrap();
  assert_eq!(values(cached.iter()), expected);
  expected.len()
}

#[tokio::test]
async fn typed_reads_equal_the_full_read_with_archives_and_a_cleared_chat() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let id = &create_node(&store, "typed", None, TaskProfile::Manager).await.id;
  let base = assert_equals_full_read(&store, id);

  for index in 0..12 {
    let kind = ["assistant", "child_report", "user", "clone_start"][index % 4];
    store
      .append_chat_event(id, json!({"type": kind, "id": format!("e{index}"), "n": index}))
      .await
      .unwrap();
  }
  assert_eq!(assert_equals_full_read(&store, id), base + 6);

  // Part of the log moves to an archive, then all of it: the cleared chat.
  for (cutoff, live) in [(json!("e5"), true), (Value::Null, false)] {
    let events = store.load_chat_events_sync(id).unwrap();
    let cutoff = match cutoff.as_str() {
      Some(event_id) => {
        let event = events
          .iter()
          .find(|event| event.get("id").and_then(CompactValue::as_str) == Some(event_id));
        let time = event.and_then(|event| event.get("timestamp")).and_then(CompactValue::as_str);
        UtcDateTime::parse(time.unwrap()).unwrap()
      }
      None => UtcDateTime::parse("2999-01-01T00:00:00Z").unwrap(),
    };
    store.archive_events_before(id, cutoff).await.unwrap().unwrap();
    assert_eq!(!store.load_chat_events_sync(id).unwrap().is_empty(), live);
    assert_eq!(assert_equals_full_read(&store, id), base + 6);
  }

  // A malformed line consumes no archive offset, even when it precedes the last match.
  let paths = store.archive_paths(id).unwrap();
  let path = paths.last().unwrap();
  let mut bytes = b"{broken\n".to_vec();
  bytes.extend(std::fs::read(path).unwrap());
  std::fs::write(path, bytes).unwrap();
  assert_eq!(assert_equals_full_read(&store, id), base + 6);
}
