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

  use super::super::prepare_catchup;
  use super::super::tests::{seed_manager_session, test_context};
  use super::*;

  #[tokio::test]
  async fn a_launch_announces_its_queued_inputs_and_page_reads_and_replays_repeat_the_time() {
    let (_home, handles) = test_context();
    let features = Arc::clone(&handles.features);
    seed_manager_session(&features, "synthetic", 0).await;
    let store = &features.store;
    let asked = store.append_chat_event("synthetic", json!({"type": "user", "content": "queued"}));
    let asked = asked.await.unwrap()["id"].as_str().unwrap().to_string();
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
      prepare_catchup(Arc::clone(store), "synthetic".to_string(), 4, meta).await.unwrap();
    assert_eq!(replayed.frames, [frame]);
  }
}
