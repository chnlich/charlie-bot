//! Tests for the parsed-log cache bound in [`crate::event_cache`].

use std::sync::Arc;

use serde_json::json;

use crate::Store;
use crate::events::LiveHistory;
use crate::store::test_support::make_test_store;

/// Writes a live log of `count` events with the ids `<session_id>-<index>`, the layout a whole-log read parses.
fn write_live_log(store: &Store, session_id: &str, count: usize) {
  let path = store.chat_events_path(session_id);
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  let body: String = (0..count)
    .map(|index| format!("{{\"id\":\"{session_id}-{index}\",\"text\":{index}}}\n"))
    .collect();
  std::fs::write(&path, body).unwrap();
}

fn set_event_cache_bound(store: &Store, bound: usize) {
  store.event_cache_test_bound.store(bound, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the session's parsed log is cached. Unlike a read, this does not count as a use for the LRU order.
fn is_cached(store: &Store, session_id: &str) -> bool {
  store.cached_chat_events(session_id).is_some()
}

#[test]
fn the_least_recently_used_session_is_evicted_first_and_reloads_to_its_log() {
  let (_home, store) = make_test_store();
  set_event_cache_bound(&store, 6);
  for session_id in ["bound-a", "bound-b", "bound-c"] {
    write_live_log(&store, session_id, 3);
  }
  let a_cached = store.load_chat_events_sync("bound-a").unwrap();
  store.load_chat_events_sync("bound-b").unwrap();
  assert_eq!(
    store.load_chat_events_sync("bound-a").unwrap(),
    a_cached,
    "a hit returns the cached events"
  );
  store.load_chat_events_sync("bound-c").unwrap();
  assert!(!is_cached(&store, "bound-b"), "b, the least recently used, is evicted past the bound");
  assert!(is_cached(&store, "bound-a"), "a was used after b, so it stays");
  assert_eq!(store.events_cache_totals(), (2, 6));

  let b_reloaded = store.load_chat_events_sync("bound-b").unwrap();
  assert_eq!(b_reloaded.len(), 3);
  assert_eq!(
    b_reloaded[2]["id"].as_str(),
    Some("bound-b-2"),
    "the reload reads the whole log from disk"
  );
  assert!(
    !is_cached(&store, "bound-a"),
    "reloading b evicts a, the least recently used of the rest"
  );
  assert!(is_cached(&store, "bound-c"));
  assert_eq!(
    store.load_chat_events_sync("bound-a").unwrap(),
    a_cached,
    "a reload equals the cache hit it replaces"
  );
  assert!(!is_cached(&store, "bound-c"));
  assert_eq!(store.events_cache_totals(), (2, 6));
  assert_eq!(
    store.event_cache_ledger.lock().unwrap().events(),
    6,
    "the ledger counts the cached events"
  );
}

#[test]
fn a_session_in_use_is_skipped_and_the_session_being_loaded_is_kept() {
  let (_home, store) = make_test_store();
  set_event_cache_bound(&store, 3);
  for session_id in ["busy-a", "busy-b", "busy-c"] {
    write_live_log(&store, session_id, 3);
  }
  store.load_chat_events_sync("busy-a").unwrap();
  let in_use = store.events_cache_entry("busy-a");
  let holder = in_use.lock().unwrap();
  store.load_chat_events_sync("busy-b").unwrap();
  assert!(holder.is_some(), "a is the least recently used, but its holder keeps it cached");
  drop(holder);
  assert!(is_cached(&store, "busy-b"), "the session being loaded is never a victim");

  store.load_chat_events_sync("busy-c").unwrap();
  assert!(!is_cached(&store, "busy-a"), "a is idle again and goes first");
  assert!(!is_cached(&store, "busy-b"));
  assert!(is_cached(&store, "busy-c"));
}

#[test]
fn the_session_being_loaded_stays_cached_even_when_it_alone_exceeds_the_bound() {
  let (_home, store) = make_test_store();
  set_event_cache_bound(&store, 2);
  write_live_log(&store, "large", 5);
  assert_eq!(store.load_chat_events_sync("large").unwrap().len(), 5);
  assert!(
    is_cached(&store, "large"),
    "nothing else is left to evict, and the read's session is kept"
  );
}

#[tokio::test]
async fn an_append_and_an_async_fill_both_count_toward_the_bound() {
  let (_home, store) = make_test_store();
  set_event_cache_bound(&store, 5);
  write_live_log(&store, "app-a", 3);
  write_live_log(&store, "app-b", 2);
  store.load_chat_events_sync("app-a").unwrap();
  assert_eq!(store.load_chat_events_shared_async("app-b").await.unwrap().events.len(), 2);
  assert_eq!(store.event_cache_ledger.lock().unwrap().events(), 5, "the async fill is recorded");

  store.append_chat_event("app-a", json!({"type": "user", "content": "appended"})).await.unwrap();
  assert!(
    !is_cached(&store, "app-b"),
    "the append takes the total past the bound, so b, the other session, goes"
  );
  assert_eq!(store.load_chat_events_sync("app-a").unwrap().len(), 4);
  assert_eq!(store.events_cache_totals(), (1, 4));
}

#[test]
fn eviction_frees_the_parsed_list_the_run_facts_memo_retained() {
  let (_home, store) = make_test_store();
  write_live_log(&store, "freed", 3);
  let list = store.load_chat_events_shared_sync("freed").unwrap();
  let identity = match store.live_history("freed").unwrap() {
    LiveHistory::Cached { identity, .. } => identity,
    LiveHistory::Cold(_) => panic!("the loaded list is cached"),
  };
  store.run_facts_memo.lock().unwrap().insert(crate::run_facts::CachedRunFacts {
    identity,
    events: Arc::clone(&list),
    covered: 3,
    facts: Arc::new(crate::run_facts::RunFacts::default()),
  });
  let parsed = Arc::downgrade(&list);
  drop(list);
  assert!(parsed.upgrade().is_some(), "the cache and the memo still hold the list");

  store.evict_recovery_history("freed");
  assert!(parsed.upgrade().is_none(), "eviction releases the cache's and the memo's references");
  assert_eq!(
    store.load_chat_events_sync("freed").unwrap().len(),
    3,
    "the next read reloads the log"
  );
}
