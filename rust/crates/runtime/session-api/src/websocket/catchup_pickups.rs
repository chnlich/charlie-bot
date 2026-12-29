//! The pick-ups that a socket replay repeats ([`Store::pickup_frames_since`]): a launch's frames are live only, so a
//! page that was away when a run started reads them here.

use std::sync::Arc;

use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_store::{SharedChatEvent, Store, StoreResult};
use serde_json::Value;

use super::blocking_store;

/// The index of the newest event a page with `cursor` holds, in a history of `total` events.
fn seen_through(cursor: i128, total: usize) -> Option<usize> {
  usize::try_from(cursor.min(total as i128) - 1).ok()
}

/// The time of the newest event of `events` that a page with `cursor` holds.
pub(super) fn seen_in(events: &[SharedChatEvent], cursor: i128) -> Option<Value> {
  let index = seen_through(cursor, events.len())?;
  events[index].as_ref().to_value().get("timestamp").cloned()
}

/// [`seen_in`] for a session's log of `total` events, read for that one event alone. An unknown total names none.
pub(super) async fn seen_in_log(
  store: &Arc<Store>,
  session_id: &str,
  cursor: i128,
  total: Option<usize>,
) -> StoreResult<Option<Value>> {
  let Some(index) = total.and_then(|total| seen_through(cursor, total)) else { return Ok(None) };
  let store = Arc::clone(store);
  let session_id = session_id.to_string();
  let (events, _) =
    blocking_store(move || store.load_chat_events_range_indexed(&session_id, index, index + 1))
      .await?;
  Ok(events.first().and_then(|event| event.to_value().get("timestamp").cloned()))
}

/// The pick-ups a page may have missed: those of the runs that started since `seen`, the time of the newest event the
/// page holds, and every run's for a page that holds none.
pub(super) async fn missed(
  store: &Arc<Store>,
  session_id: &str,
  seen: Option<Value>,
) -> StoreResult<Vec<Value>> {
  let since = seen.as_ref().and_then(Value::as_str).and_then(|text| UtcDateTime::parse(text).ok());
  let store = Arc::clone(store);
  let session_id = session_id.to_string();
  blocking_store(move || store.pickup_frames_since(&session_id, since)).await
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::super::TaskProfile;
  use super::super::prepare_catchup;
  use super::super::tests::{seed_manager_session, test_context, write_session};
  use super::*;
  use crate::detail::tests::append_all;

  #[tokio::test]
  async fn a_launch_announces_its_queued_inputs_and_page_reads_and_replays_repeat_the_time() {
    let (_home, handles) = test_context();
    let features = Arc::clone(&handles.features);
    seed_manager_session(&features, "synthetic", 0).await;
    let store = &features.store;
    let asked = store.append_chat_event("synthetic", json!({"type": "user", "content": "queued"}));
    let asked = asked.await.unwrap()["id"].as_str().unwrap().to_string();
    // The turn that ran while the message waited.
    let end = json!({"type": "master_done", "run_id": "previous-run"});
    store.append_chat_event("synthetic", end).await.unwrap();
    let run = serde_json::from_value(json!({
      "id": "next-run", "session_id": "synthetic", "input_event_ids": [&asked],
    }))
    .unwrap();
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, "synthetic", run, None).await.unwrap();
    guard.release().await.unwrap();

    let mut live = store.subscribe(&charliebot_store::streaming::session_channel("synthetic"));
    let started = store.record_launch("synthetic", "next-run", 4242, "1").await.unwrap();
    let at = json!(started.started_at.unwrap());
    let frame: Value = serde_json::from_str(&live.recv().await.unwrap()).unwrap();
    assert_eq!(frame, json!({"type": "message_pickup", "id": &asked, "picked_up_at": &at}));

    let mut page = json!({"messages": [{"role": "user", "id": &asked,
      "timestamp": "2026-01-01T00:00:00Z"}]});
    store.insert_pickups("synthetic", &mut page, &["messages"]).unwrap();
    assert_eq!(page["messages"][0]["picked_up_at"], at);

    // A page whose cursor already covers the whole log missed only the launch.
    let meta = store.get_session("synthetic").await.unwrap();
    let replayed =
      prepare_catchup(Arc::clone(store), "synthetic".to_string(), 5, meta).await.unwrap();
    assert_eq!(replayed.frames, [frame]);
  }

  /// A run that took `input` at its start, with its record on disk, and the row that ends its turn.
  fn turn_end(store: &Store, run_id: &str, input: &str, started: bool) -> Value {
    let mut record = json!({"id": run_id, "session_id": "synthetic", "input_event_ids": [input]});
    if started {
      record["started_at"] = json!(UtcDateTime::now());
    }
    let path = store.run_metadata_path("synthetic", run_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, record.to_string()).unwrap();
    json!({"type": "master_done", "run_id": run_id, "input_event_ids": [input]})
  }

  async fn turn(store: &Store, run_id: &str, input: &str, started: bool) {
    let end = turn_end(store, run_id, input, started);
    store.append_chat_event("synthetic", end).await.unwrap();
  }

  async fn ask(store: &Store) -> Value {
    let event = json!({"type": "user", "content": "asked"});
    let stored = store.append_chat_event("synthetic", event).await.unwrap();
    let mut message = stored.to_value();
    message["role"] = json!("user");
    message
  }

  /// The run records a page read of `messages` opens, and the messages it marks.
  fn read_page(store: &Store, messages: &[Value]) -> (u64, usize) {
    let before = store.run_record_read_count();
    let mut page = json!({"messages": messages});
    store.insert_pickups("synthetic", &mut page, &["messages"]).unwrap();
    let marked = page["messages"].as_array().unwrap().iter();
    let marked = marked.filter(|message| message.get("picked_up_at").is_some()).count();
    (store.run_record_read_count() - before, marked)
  }

  /// The run records a catch-up from `cursor` opens, and the pick-ups it repeats.
  async fn catch_up(store: &Arc<Store>, cursor: i128) -> (u64, usize) {
    let meta = store.get_session("synthetic").await.unwrap();
    let before = store.run_record_read_count();
    let replayed =
      prepare_catchup(Arc::clone(store), "synthetic".to_string(), cursor, meta).await.unwrap();
    let marked = replayed.frames.iter().filter(|frame| frame["type"] == "message_pickup").count();
    (store.run_record_read_count() - before, marked)
  }

  #[tokio::test]
  async fn page_reads_and_catch_ups_open_only_the_records_of_waited_messages() {
    let (_home, handles) = test_context();
    let features = Arc::clone(&handles.features);
    write_session(&features, "synthetic", TaskProfile::Manager, 0);
    let store = &features.store;
    let mut asked = Vec::new();
    let mut events = Vec::new();
    for index in 0..200 {
      let id = format!("ask-{index}");
      let mut event = json!({
        "type": "user", "id": id, "content": "asked", "timestamp": UtcDateTime::now()
      });
      events.push(event.clone());
      event["role"] = json!("user");
      asked.push(event);
      let mut end = turn_end(store, &format!("run-{index}"), &id, true);
      end["timestamp"] = json!(UtcDateTime::now());
      events.push(end);
    }
    append_all(&features, "synthetic", events);
    assert_eq!(read_page(store, &asked[190..]), (0, 0), "a page without a waited message");
    assert_eq!(read_page(store, &asked[..10]), (0, 0), "an older page without one");
    assert_eq!(catch_up(store, 1).await, (0, 0), "a catch-up without one");

    // Both arrive while a turn runs; the first one's run starts, the second one's run never does.
    let cursor = 2 * asked.len() as i128;
    let waited = ask(store).await;
    let dropped = ask(store).await;
    turn(store, "running-then", "none", true).await;
    turn(store, "took", waited["id"].as_str().unwrap(), true).await;
    turn(store, "never-took", dropped["id"].as_str().unwrap(), false).await;
    assert_eq!(read_page(store, &[waited, dropped]), (2, 1));
    assert_eq!(catch_up(store, cursor).await, (2, 1));
  }

  #[tokio::test]
  async fn retries_read_at_most_three_records_in_log_order() {
    for (never_started, expected) in [(2, (3, 1)), (19, (3, 0))] {
      let (_home, handles) = test_context();
      let features = &handles.features;
      write_session(features, "synthetic", TaskProfile::Manager, 0);
      let store = &features.store;
      let retried = question();
      let mut events = vec![retried.clone(), turn_end(store, "before", "none", true)];
      for retry in 0..never_started {
        events.push(turn_end(store, &format!("failed-{retry}"), "asked", false));
      }
      events.push(turn_end(store, "at-last", "asked", true));
      append_all(features, "synthetic", events);
      assert_eq!(read_page(store, &[retried]), expected);
      assert_eq!(catch_up(store, 1).await, expected);
    }
  }

  fn question() -> Value {
    json!({"type": "user", "role": "user", "id": "asked", "content": "asked",
      "timestamp": UtcDateTime::now(), "event_index": 0})
  }

  fn later_events() -> impl Iterator<Item = Value> {
    (0..600).map(|_| json!({"type": "user", "content": "later"}))
  }

  /// A deep page reads a stretch of the log forward; a retry that started beyond that stretch still gives the time.
  #[test]
  fn an_older_page_finds_a_retry_beyond_its_forward_lines() {
    let (_home, handles) = test_context();
    let features = &handles.features;
    write_session(features, "synthetic", TaskProfile::Manager, 0);
    let store = &features.store;
    let retried = question();
    let mut events = vec![
      retried.clone(),
      turn_end(store, "before", "none", true),
      turn_end(store, "failed", "asked", false),
    ];
    events.extend(later_events());
    events.push(turn_end(store, "at-last", "asked", true));
    events.extend(later_events());
    append_all(features, "synthetic", events);
    assert_eq!(read_page(store, &[retried]), (2, 1));
  }

  /// Without a turn end between a message and its own turn, only the live launch frame marks it.
  #[tokio::test]
  async fn a_message_without_a_turn_end_between_shows_no_time_after_a_reload() {
    let (_home, handles) = test_context();
    let features = Arc::clone(&handles.features);
    seed_manager_session(&features, "synthetic", 0).await;
    let store = &features.store;
    turn(store, "earlier", "none", true).await;
    let mut asked = ask(store).await;
    asked["event_index"] = json!(1);
    let id = asked["id"].as_str().unwrap().to_string();

    let run = serde_json::from_value(json!({
      "id": "taking", "session_id": "synthetic", "input_event_ids": [&id],
    }))
    .unwrap();
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, "synthetic", run, None).await.unwrap();
    guard.release().await.unwrap();
    store.record_launch("synthetic", "taking", 4242, "1").await.unwrap();
    assert_eq!(read_page(store, std::slice::from_ref(&asked)), (0, 0), "while its turn runs");
    assert_eq!(catch_up(store, 2).await, (0, 0), "a catch-up while its turn runs");

    let end = json!({"type": "master_done", "run_id": "taking", "input_event_ids": [&id]});
    store.append_chat_event("synthetic", end).await.unwrap();
    assert_eq!(read_page(store, std::slice::from_ref(&asked)), (0, 0), "a page");
    assert_eq!(catch_up(store, 2).await, (0, 0), "a catch-up");
  }

  #[test]
  fn an_older_page_skips_a_message_without_an_intervening_turn_end() {
    let (_home, handles) = test_context();
    let features = &handles.features;
    write_session(features, "synthetic", TaskProfile::Manager, 0);
    let store = &features.store;
    let asked = question();
    let mut events = vec![asked.clone(), turn_end(store, "taking", "asked", true)];
    events.extend(later_events());
    append_all(features, "synthetic", events);
    assert_eq!(read_page(store, &[asked]), (0, 0), "an older page");
  }
}
