//! A worker's stored model switch on the two socket paths: the live broadcast and the catch-up replay.

use std::sync::Arc;

use charliebot_core::event_types;
use charliebot_store::Store;
use charliebot_store::metadata::TaskProfile;
use charliebot_store::run_records::RunRecord;
use charliebot_store::streaming;
use serde_json::{Value, json};
use tokio::time::{self, Duration};

use super::prepare_catchup;
use super::tests::write_session;

/// The backends of the worker-switch test: two options on different models and the pool the switch names.
const SWITCH_CONFIG: &str = concat!(
  "backends:\n",
  "  options:\n",
  "    - {id: synthetic-a, label: Synthetic A, type: synthetic, billing: payg, model: model-a}\n",
  "    - {id: synthetic-b, label: Synthetic B, type: synthetic, billing: payg, model: model-b}\n",
  "  pools:\n",
  "    - {id: synthetic-pool, label: Synthetic Pool, members: [synthetic-a, synthetic-b]}\n",
  "  calls:\n",
  "    new_session: synthetic-a\n",
);

/// A run registered and finished, as the worker's run records read once its `run_finished` fact lands.
async fn finished_worker_run(
  store: &Store,
  run_id: &str,
  backend: &str,
  started: &str,
  ended: &str,
) {
  let run: RunRecord = serde_json::from_value(json!({
    "id": run_id,
    "session_id": "worker-synthetic",
    "kind": "work",
    "backend": backend,
    "started_at": started,
  }))
  .unwrap();
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, "worker-synthetic", run, None).await.unwrap();
  store
    .record_finish_locked(
      &guard,
      "worker-synthetic",
      run_id,
      charliebot_store::run_records::RunOutcome {
        outcome: charliebot_store::run_records::RunOutcomeKind::Success,
        input_event_ids: Vec::new(),
        exit_code: Some(0),
        ended_at: Some(charliebot_store::metadata::UtcDateTime::parse(ended).unwrap()),
        error: None,
      },
    )
    .await
    .unwrap();
}

/// A worker's stored `quota_failover` reaches the page once across the live broadcast and a catch-up replay: the
/// live `message` frame and the replayed one carry the same id, so the page's dedup holds the notice a single
/// time, in the transcript's order between the run blocks.
#[tokio::test]
async fn a_worker_model_switch_reaches_the_page_once_across_live_and_reconnect() {
  let (_home, handles) = crate::test_support::feature_context_with_config(SWITCH_CONFIG);
  let features = Arc::clone(&handles.features);
  write_session(&features, "worker-synthetic", TaskProfile::Worker, 0);
  let store = Arc::clone(&features.store);

  finished_worker_run(
    &store,
    "run-first",
    "synthetic-a",
    "2026-10-17T09:00:00Z",
    "2026-10-17T09:00:10Z",
  )
  .await;
  // The live aggregator a launched worker holds feeds the stored switch into the broadcast.
  store.prime_aggregator("worker-synthetic").await.unwrap();
  let mut subscription = store.subscribe(&streaming::session_channel("worker-synthetic"));
  store
    .persist_and_broadcast(
      "worker-synthetic",
      json!({
        "type": "quota_failover",
        "set": "synthetic-pool",
        "from": "synthetic-a",
        "to": "synthetic-b",
        "reason": event_types::QUOTA_REASON_QUOTA_ERROR,
        "recovers_at": "2026-10-17T10:00:00Z",
        "timestamp": "2026-10-17T09:00:12Z",
      }),
    )
    .await
    .unwrap();
  let mut live_frames = Vec::new();
  while let Ok(Some(frame)) = time::timeout(Duration::from_millis(1), subscription.recv()).await {
    live_frames.push(serde_json::from_str::<Value>(&frame).unwrap());
  }
  let live_notices: Vec<&Value> = live_frames
    .iter()
    .filter_map(|frame| {
      (frame["type"] == "message" && frame["message"]["role"] == event_types::MODEL_FALLBACK_NOTICE)
        .then_some(&frame["message"])
    })
    .collect();
  assert_eq!(live_notices.len(), 1, "the live path broadcasts the notice once");
  let live_id = live_notices[0]["id"].clone();

  // The retry run registers after the switch, as the failover's launch does.
  finished_worker_run(
    &store,
    "run-second",
    "synthetic-b",
    "2026-10-17T09:00:20Z",
    "2026-10-17T09:00:30Z",
  )
  .await;

  let meta = store.get_session("worker-synthetic").await.unwrap();
  let catchup =
    prepare_catchup(Arc::clone(&store), "worker-synthetic".to_string(), 0, meta).await.unwrap();
  let notice_at: Vec<usize> = catchup
    .frames
    .iter()
    .enumerate()
    .filter_map(|(index, frame)| {
      (frame["type"] == "message" && frame["message"]["role"] == event_types::MODEL_FALLBACK_NOTICE)
        .then_some(index)
    })
    .collect();
  assert_eq!(notice_at.len(), 1, "the reconnect replay carries the notice once");
  let headers: Vec<usize> = catchup
    .frames
    .iter()
    .enumerate()
    .filter_map(|(index, frame)| (frame["type"] == "run_header").then_some(index))
    .collect();
  assert_eq!(headers.len(), 2);
  assert!(
    headers[0] < notice_at[0] && notice_at[0] < headers[1],
    "the notice replays between the run blocks"
  );
  // The live frame and the replay name the same stored event, so the page's id dedup shows it once.
  assert_eq!(catchup.frames[notice_at[0]]["message"]["id"], live_id);
}
