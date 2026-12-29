//! When a run took a user message, as the page shows it.
//!
//! A message that a running turn receives takes the time of its delivery row (`input_receipts`). A message that waited
//! for the next run has no such row: the run took it when it started, and the launch announces that to open pages.
//! Page reads and socket replays do not repeat it.

use serde_json::{Value, json};

use crate::input_receipts::PICKED_UP_AT;
use crate::run_record::RunRecord;

/// The live frame that gives an open page one message's pick-up time.
const MESSAGE_PICKUP: &str = "message_pickup";

/// The frames that announce the inputs `run` took when it started.
pub(crate) fn pickup_frames_of(run: &RunRecord) -> Vec<Value> {
  let Some(started_at) = run.started_at else { return Vec::new() };
  run
    .input_event_ids
    .iter()
    .map(|id| json!({"type": MESSAGE_PICKUP, "id": id, (PICKED_UP_AT): started_at}))
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::store::test_support::make_test_store;
  use crate::streaming::session_channel;

  #[tokio::test]
  async fn a_launch_announces_its_queued_inputs() {
    let (_home, store) = make_test_store();
    let run = serde_json::from_value(json!({
      "id": "next-run", "session_id": "synthetic", "input_event_ids": ["asked"],
    }))
    .unwrap();
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, "synthetic", run, None).await.unwrap();
    guard.release().await.unwrap();

    let mut live = store.subscribe(&session_channel("synthetic"));
    let started = store.record_launch("synthetic", "next-run", 4242, "1").await.unwrap();
    let frame: Value = serde_json::from_str(&live.recv().await.unwrap()).unwrap();
    let at = started.started_at.unwrap();
    assert_eq!(frame, json!({"type": "message_pickup", "id": "asked", "picked_up_at": at}));
  }
}
