//! The catch-up of a session whose chat log is not cached: the replay reads a window below the page's cursor
//! (`charliebot_store`'s `replay_window`) instead of the whole log.

use std::sync::Arc;

use charliebot_store::metadata::TaskProfile;
use charliebot_store::{ReplayWindow, Store, StoreResult};

use crate::route_support::blocking_store;

/// Load the log that the catch-up will replay whole, before the caller takes the session's event lock: the appends
/// that take that lock under the control lock then do not wait for the read. A catch-up that replays a window, or none,
/// loads nothing here. A failure is logged and left to the catch-up, which reads the same log and reports it.
pub(super) async fn load_before_event_lock(store: &Arc<Store>, session_id: &str, cursor: i128) {
  if let Err(error) = load_whole_log(store, session_id, cursor).await {
    tracing::warn!(session_id, error = %error, "session_ws_early_load_failed");
  }
}

async fn load_whole_log(store: &Arc<Store>, session_id: &str, cursor: i128) -> StoreResult<()> {
  // A worker's catch-up replays its run transcript, not this log.
  let meta = store.get_session(session_id).await?;
  if !meta.is_some_and(|meta| meta.profile != TaskProfile::Worker) {
    return Ok(());
  }
  let Ok(position) = usize::try_from(cursor) else { return Ok(()) };
  let window_store = Arc::clone(store);
  let window_session_id = session_id.to_string();
  let whole = blocking_store(move || {
    if window_store.holds_cached_history(&window_session_id) {
      return Ok(false);
    }
    let count = window_store.get_chat_event_count_sync(&window_session_id)?;
    Ok(
      position < count
        && window_store.cold_replay_window(&window_session_id, position, count)?.is_none(),
    )
  })
  .await?;
  if whole {
    store.cache_chat_events(session_id).await?;
  }
  Ok(())
}

/// The window to replay, or `None` when the caller replays the cached log.
pub(super) async fn load_window(
  store: &Arc<Store>,
  session_id: &str,
  cursor: i128,
  count: usize,
) -> StoreResult<Option<ReplayWindow>> {
  let Ok(position) = usize::try_from(cursor) else { return Ok(None) };
  let window_store = Arc::clone(store);
  let window_session_id = session_id.to_string();
  // A window leaves the log uncached: a later reader that needs the whole log loads it then.
  blocking_store(move || window_store.cold_replay_window(&window_session_id, position, count)).await
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_store::metadata::TaskProfile;
  use serde_json::json;

  use super::super::prepare_catchup;
  use super::super::tests::{test_context, write_session};

  #[tokio::test]
  async fn a_cold_catchup_window_sends_the_frames_of_a_whole_log_replay() {
    let (_home, handles) = test_context();
    let features = Arc::clone(&handles.features);
    write_session(&features, "windowed", TaskProfile::Manager, 0);
    let text = |text: &str| json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}});
    let tool = |id: &str| json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": "Bash", "input": {}}]}});
    let mut events = Vec::new();
    for turn in 0..6 {
      let run = format!("run-{turn}");
      events.push(json!({"type": "session_attached", "session_id": "s"}));
      events.push(json!({"type": "user", "id": format!("u{turn}"), "content": "ask"}));
      events.push(tool(&format!("call-{turn}")));
      // The input that arrived during the turn before is received by this one.
      if turn > 0 {
        let input = format!("late{}", turn - 1);
        events.push(json!({"type": "input_delivered", "input_event_id": input, "run_id": run}));
      }
      events.push(
        json!({"type": "tool_result", "tool_use_id": format!("call-{turn}"), "content": "ok"}),
      );
      events.push(json!({"type": "user", "id": format!("late{turn}"), "content": "more"}));
      let mut answer = text("answer");
      if turn >= 4 {
        answer["continues_text"] = json!(true);
      }
      events.push(answer);
      events.push(json!({"type": "result", "result": "answer"}));
      events.push(json!({"type": "master_done", "run_id": run}));
    }
    let mut continuation = text("tail");
    continuation["continues_text"] = json!(true);
    events.push(continuation);
    events.push(text("open draft"));
    for event in events {
      features.store.append_chat_event("windowed", event).await.expect("append event");
    }
    // A malformed first line takes an index and no event, so an event's place in a window is not its index.
    let log = features.store.chat_events_path("windowed");
    let lines = std::fs::read_to_string(&log).unwrap();
    std::fs::write(&log, format!("{{malformed line\n{lines}")).unwrap();
    features.store.clear_chat_events_cache("windowed");
    let meta = features.store.get_session("windowed").await.unwrap();
    let frames = async |cursor: usize| {
      let store = Arc::clone(&features.store);
      prepare_catchup(store, "windowed".to_string(), cursor as i128, meta.clone())
        .await
        .unwrap()
        .frames
    };
    let count = features.store.get_chat_event_count_sync("windowed").unwrap();
    let mut windowed = 0;
    for cursor in 0..count {
      features.store.clear_chat_events_cache("windowed");
      if features.store.cold_replay_window("windowed", cursor, count).unwrap().is_none() {
        continue;
      }
      windowed += 1;
      let cold = frames(cursor).await;
      features.store.load_chat_events_shared_with_extent_sync("windowed").unwrap();
      assert_eq!(cold, frames(cursor).await, "cursor {cursor}");
    }
    assert!(windowed > count / 3, "{windowed} of {count} cursors replayed a window");
  }
}
