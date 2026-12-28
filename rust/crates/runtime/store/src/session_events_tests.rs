use std::sync::{Arc, mpsc};

use super::*;
use crate::hooks::{EmptyRuntimeEventHooks, EventRenderer, RuntimeEventHooks};
use crate::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use crate::store::test_support::{
  TestStoreBuilder, assistant_event, assistant_text_event, make_test_store,
  make_test_store_with_runtime, open_test_store, pool_failover_backends,
};
use crate::streaming::Subscription;

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn aggregator_seed_history_load_runs_on_the_blocking_pool() {
  let (_home, store) = make_test_store();
  let store = Arc::new(store);
  store.append_chat_event("synthetic", json!({"type": "user", "content": "seed"})).await.unwrap();
  let runtime_thread = std::thread::current().id();
  let (thread_tx, thread_rx) = mpsc::channel();
  *store.event_read_hook.lock().unwrap() = Some(Arc::new(move || {
    thread_tx.send(std::thread::current().id()).unwrap();
  }));

  let reads = store.history_work().file_reads;
  store.prime_aggregator("synthetic").await.unwrap();
  let read_thread = thread_rx.recv().unwrap();
  assert_ne!(read_thread, runtime_thread);
  assert_eq!(
    store.history_work().file_reads,
    reads + 1,
    "aggregator seeding reads the live history once"
  );
  store.prime_aggregator("synthetic").await.unwrap();
  assert_eq!(
    store.history_work().file_reads,
    reads + 1,
    "a cached aggregator does not read history again"
  );
}

/// A held prime builds no aggregator and reads no history, so its announce skips the session. A task that the held
/// future spawns builds as usual, and so does the first prime after the hold, from a log that holds the held append.
#[tokio::test]
async fn a_held_prime_builds_no_aggregator_and_a_spawned_task_is_not_held() {
  let (_home, store) = make_test_store();
  let store = Arc::new(store);
  for session_id in ["held", "spawned"] {
    store.append_chat_event(session_id, json!({"type": "user", "content": "seed"})).await.unwrap();
  }
  let mut subscription = store.subscribe(&streaming::session_channel("held"));
  let reads = store.history_work().file_reads;

  let spawn_store = Arc::clone(&store);
  crate::hold_aggregator_builds(async {
    let epoch = store.prime_aggregator("held").await.unwrap();
    let event = store
      .append_chat_event("held", json!({"type": "task_input_acknowledged", "input_ids": []}))
      .await;
    store.announce_appended_event("held", &event.unwrap(), epoch).await.unwrap();
    tokio::spawn(async move { spawn_store.prime_aggregator("spawned").await.unwrap() })
      .await
      .unwrap();
  })
  .await;

  assert!(
    !store.session_events.aggregators.lock().unwrap().contains_key("held"),
    "the held prime built none"
  );
  assert!(
    store.session_events.aggregators.lock().unwrap().contains_key("spawned"),
    "the spawned task is not held"
  );
  assert_eq!(
    store.history_work().file_reads,
    reads + 1,
    "only the spawned task's prime read its log"
  );
  let frame = tokio::time::timeout(std::time::Duration::from_millis(1), subscription.recv()).await;
  assert!(frame.is_err(), "the announce skips a session without an aggregator");
  store.prime_aggregator("held").await.unwrap();
  assert_eq!(
    store.history_work().file_reads,
    reads + 2,
    "the first prime after the hold reads the log"
  );
  let seeded = store.cached_chat_events("held").unwrap();
  assert_eq!(seeded.len(), 2, "the aggregator seed holds the held append");
}

/// Renderers under the given event types, each rendering nothing. The other hooks stay empty.
struct RendererHook(Vec<&'static str>);

impl RuntimeEventHooks for RendererHook {
  fn copy_on_fork(
    &self,
    _parent_dir: &std::path::Path,
    _child_dir: &std::path::Path,
  ) -> StoreResult<()> {
    Ok(())
  }

  fn is_operator_sender(&self, _platform: &str, _sender: &str) -> StoreResult<bool> {
    Ok(false)
  }

  fn event_renderers(&self) -> StoreResult<Vec<(String, Arc<dyn EventRenderer>)>> {
    Ok(
      self
        .0
        .iter()
        .map(|name| (name.to_string(), Arc::new(|_: &Value| Ok(None)) as Arc<dyn EventRenderer>))
        .collect(),
    )
  }

  fn mark_sidebar_dirty(&self, session_id: &str) {
    EmptyRuntimeEventHooks.mark_sidebar_dirty(session_id)
  }

  fn drop_session_runtime_state(&self, session_id: &str) {
    EmptyRuntimeEventHooks.drop_session_runtime_state(session_id)
  }
}

/// Drain every frame already queued on a subscription. A frame is queued before its send returns.
async fn drain_frames(subscription: &mut Subscription) -> Vec<Value> {
  let mut frames = Vec::new();
  while let Ok(Some(frame)) =
    tokio::time::timeout(std::time::Duration::from_millis(1), subscription.recv()).await
  {
    frames.push(serde_json::from_str(&frame).unwrap());
  }
  frames
}

/// The stored event without the fields the append and the feed add.
fn strip_stamps(event: ChatEvent) -> Value {
  let mut event = event.to_value();
  let object = event.as_object_mut().unwrap();
  for key in ["id", "timestamp", "event_index"] {
    object.remove(key);
  }
  event
}

async fn seed_session(store: &Store) {
  write_test_session(store, "synthetic");
  store
    .append_chat_event(
      "synthetic",
      json!({
        "type": "user",
        "message": {"content": [{"type": "text", "text": "seed question"}]},
        "timestamp": "2026-09-07T00:00:00Z",
      }),
    )
    .await
    .unwrap();
  let mut answer = assistant_text_event("seed answer");
  answer["timestamp"] = json!("2026-09-07T00:00:01Z");
  store.append_chat_event("synthetic", answer).await.unwrap();
}

struct FeatureEventHook;

impl RuntimeEventHooks for FeatureEventHook {
  fn copy_on_fork(
    &self,
    _parent_dir: &std::path::Path,
    _child_dir: &std::path::Path,
  ) -> StoreResult<()> {
    Ok(())
  }

  fn is_operator_sender(&self, _platform: &str, _sender: &str) -> StoreResult<bool> {
    Ok(false)
  }

  fn event_renderers(&self) -> StoreResult<Vec<(String, Arc<dyn crate::hooks::EventRenderer>)>> {
    let renderer: Arc<dyn crate::hooks::EventRenderer> = Arc::new(|event: &Value| {
      Ok(Some(json!({"role": "feature", "content": event["content"].clone()})))
    });
    Ok(vec![("feature_event".to_string(), renderer)])
  }

  fn mark_sidebar_dirty(&self, _session_id: &str) {}

  fn drop_session_runtime_state(&self, _session_id: &str) {}
}

fn write_test_session(store: &Store, session_id: &str) {
  let metadata = SessionMetadata::new(session_id, "synthetic", TaskProfile::Manager);
  let path = store.metadata_path(session_id);
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(path, metadata.to_json_string(&[], true)).unwrap();
}

#[tokio::test]
async fn persist_broadcast_sends_message_deltas_and_suppresses_replaced_raw_events() {
  let (_home, store) = make_test_store();
  store.prime_aggregator("synthetic").await.unwrap();
  let mut subscription = store.subscribe(&streaming::session_channel("synthetic"));
  // A control fact enters the log without feeding the aggregator, so the fed-event count sits below the
  // event's position. The frame must carry the position, which the catch-up's replay counts from.
  let guard = store.control_lock().await;
  store.append_control_fact(&guard, "synthetic", json!({"type": "run_finished"})).await.unwrap();
  drop(guard);
  let event = store
    .persist_and_broadcast(
      "synthetic",
      json!({
        "type": "assistant",
        "id": "assistant-1",
        "message": {"content": [{"type": "text", "text": "hello"}]},
        "timestamp": "2026-01-01T00:00:00Z",
      }),
    )
    .await
    .unwrap();
  assert_eq!(event["event_index"].as_i64(), Some(1));
  let frame: Value = serde_json::from_str(&subscription.recv().await.unwrap()).unwrap();
  assert_eq!(frame["type"], "stream");
  assert_eq!(frame["append"], "hello");
  assert_eq!(frame["length"], 5);
  assert_eq!(frame["event_index"].as_i64(), event["event_index"].as_i64());
}

#[tokio::test]
async fn sidebar_frames_are_public_and_task_tree_changes_name_the_session() {
  let (_home, store) = make_test_store();
  let mut subscription = store.subscribe(streaming::SIDEBAR_CHANNEL);
  store.broadcast_task_tree_changed("synthetic").await.unwrap();
  let frame: Value = serde_json::from_str(&subscription.recv().await.unwrap()).unwrap();
  assert_eq!(
    frame,
    json!({
      "type": "task_tree_changed",
      "session_id": "synthetic",
    })
  );
}

#[tokio::test]
async fn mark_unread_notifies_once_when_the_flag_flips() {
  let (_home, store) = make_test_store();
  write_test_session(&store, "synthetic");
  let mut subscription = store.subscribe(streaming::SIDEBAR_CHANNEL);

  let marked = store.mark_unread("synthetic").await.unwrap().unwrap();

  assert!(marked.has_unread);
  assert_eq!(
    drain_frames(&mut subscription).await,
    vec![json!({
      "type": "unread_changed",
      "session_id": "synthetic",
      "has_unread": true,
    })]
  );

  let already_unread = store.mark_unread("synthetic").await.unwrap().unwrap();

  assert!(already_unread.has_unread);
  assert!(drain_frames(&mut subscription).await.is_empty());
  assert!(store.mark_unread("missing").await.unwrap().is_none());
  assert!(drain_frames(&mut subscription).await.is_empty());
}

#[tokio::test]
async fn a_view_stores_its_time_and_leaves_activity_time_and_unread_alone() {
  let (_home, store) = make_test_store();
  write_test_session(&store, "synthetic");
  store.mark_unread("synthetic").await.unwrap();
  let before = store.get_session("synthetic").await.unwrap().unwrap();
  assert_eq!(before.last_viewed_at, None);

  let viewed = store.record_viewed("synthetic").await.unwrap().unwrap();
  assert!(viewed.last_viewed_at.is_some());
  assert_eq!(viewed.updated_at, before.updated_at);
  assert!(viewed.has_unread, "a view does not clear unread content");

  let reopened = open_test_store(_home.path(), Arc::new(EmptyRuntimeEventHooks)).unwrap();
  let meta = reopened.get_session("synthetic").await.unwrap().unwrap();
  assert_eq!(meta.last_viewed_at, viewed.last_viewed_at);
  assert!(store.record_viewed("missing").await.unwrap().is_none());
}

#[tokio::test]
async fn mark_read_seen_stores_the_position_and_broadcasts_only_the_flag_flip() {
  let (_home, store) = make_test_store();
  write_test_session(&store, "synthetic");
  let mut subscription = store.subscribe(streaming::SIDEBAR_CHANNEL);
  store.mark_unread("synthetic").await.unwrap();
  assert_eq!(drain_frames(&mut subscription).await.len(), 1);

  // A read that reports no position clears the flag and stores none.
  let meta = store.mark_read_seen("synthetic", None).await.unwrap().unwrap();
  assert!(!meta.has_unread);
  assert_eq!(meta.last_seen_seq, None);
  assert_eq!(
    drain_frames(&mut subscription).await,
    vec![json!({
      "type": "unread_changed",
      "session_id": "synthetic",
      "has_unread": false,
    })]
  );

  // The next read's position lands. The flag is already clear, so nothing broadcasts.
  let meta = store.mark_read_seen("synthetic", Some(40)).await.unwrap().unwrap();
  assert_eq!(meta.last_seen_seq, Some(40));
  assert!(drain_frames(&mut subscription).await.is_empty());

  // The position only moves forward: a lower report keeps it, a higher one moves it.
  let meta = store.mark_read_seen("synthetic", Some(12)).await.unwrap().unwrap();
  assert_eq!(meta.last_seen_seq, Some(40));
  let meta = store.mark_read_seen("synthetic", Some(57)).await.unwrap().unwrap();
  assert_eq!(meta.last_seen_seq, Some(57));
  assert!(drain_frames(&mut subscription).await.is_empty());

  // The stored position survives a reload of the metadata file.
  let reopened = open_test_store(_home.path(), Arc::new(EmptyRuntimeEventHooks)).unwrap();
  let meta = reopened.get_session("synthetic").await.unwrap().unwrap();
  assert_eq!(meta.last_seen_seq, Some(57));
}

#[tokio::test]
async fn mark_read_without_a_position_keeps_the_stored_one() {
  let (_home, store) = make_test_store();
  write_test_session(&store, "synthetic");
  store.mark_unread("synthetic").await.unwrap();
  store.mark_read_seen("synthetic", Some(42)).await.unwrap();

  // A read from a page that reported no position — a legacy render, or another
  // session's stale owed read — clears the flag without touching the position.
  let meta = store.mark_read("synthetic").await.unwrap().unwrap();
  assert!(!meta.has_unread);
  assert_eq!(meta.last_seen_seq, Some(42));
}

#[test]
fn construction_supplies_feature_renderers_to_message_helpers() {
  let (_home, store) = make_test_store_with_runtime(Arc::new(FeatureEventHook));
  let messages = store
    .events_to_messages(&[json!({"type": "feature_event", "content": "feature text"}).into()])
    .unwrap();
  assert_eq!(
    messages,
    vec![json!({
      "role": "feature",
      "content": "feature text",
      "timestamp": null,
      "event_index": 0,
      "id": "legacy:0",
    })]
  );
}

#[tokio::test]
async fn projection_advances_immutably_and_runtime_drop_bumps_the_epoch() {
  let (_home, store) = make_test_store();
  store.append_chat_event("synthetic", json!({"type": "user", "content": "first"})).await.unwrap();
  let first = store.get_message_projection("synthetic").unwrap().unwrap();
  assert_eq!(first.event_count(), 1);

  store
    .append_chat_event(
      "synthetic",
      json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "draft"}]}}),
    )
    .await
    .unwrap();
  let advanced = store.get_message_projection("synthetic").unwrap().unwrap();
  assert_eq!(first.event_count(), 1);
  assert_eq!(advanced.event_count(), 2);
  assert_eq!(advanced.pending_draft().unwrap()["content"], "draft");

  let epoch = store.prime_aggregator("synthetic").await.unwrap();
  store.drop_session_runtime_state("synthetic");
  assert_eq!(store.prime_aggregator("synthetic").await.unwrap(), epoch + 1);
}

#[tokio::test]
async fn an_old_announce_is_skipped_after_the_aggregator_epoch_changes() {
  let (_home, store) = make_test_store();
  let mut subscription = store.subscribe(&streaming::session_channel("synthetic"));
  let epoch = store.prime_aggregator("synthetic").await.unwrap();
  let event = store
    .append_chat_event(
      "synthetic",
      json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "once"}]}}),
    )
    .await
    .unwrap();
  store.drop_session_runtime_state("synthetic");
  store.announce_appended_event("synthetic", &event, epoch).await.unwrap();
  assert!(
    tokio::time::timeout(std::time::Duration::from_millis(1), subscription.recv()).await.is_err()
  );
}

#[tokio::test]
async fn compaction_inputs_persist_the_synthesized_event_shapes() {
  let (_home, store) = make_test_store();
  store.prime_aggregator("synthetic").await.unwrap();
  let mut subscription = store.subscribe(&streaming::session_channel("synthetic"));
  assert!(
    store.handle_compaction_event("synthetic", &json!({"type": "user"})).await.unwrap().is_none()
  );

  let boundary = store
    .handle_compaction_event(
      "synthetic",
      &json!({"type": "system", "subtype": "compact_boundary", "compact_metadata": {"trigger": null}}),
    )
    .await
    .unwrap()
    .unwrap();
  assert_eq!(boundary["type"].as_str(), Some("context_compacted"));
  assert!(boundary["trigger"].is_null());
  assert_eq!(boundary["compact_metadata"].to_value(), json!({"trigger": null}));
  let rendered: Value = serde_json::from_str(&subscription.recv().await.unwrap()).unwrap();
  assert_eq!(rendered["type"], "message");
  assert_eq!(rendered["message"]["content"], "Context compacted");
  let raw: Value = serde_json::from_str(&subscription.recv().await.unwrap()).unwrap();
  assert_eq!(raw["type"], "context_compacted");

  let failed = store
    .handle_compaction_event(
      "synthetic",
      &json!({"type": "system", "subtype": "status", "compact_result": "failed"}),
    )
    .await
    .unwrap()
    .unwrap();
  assert_eq!(failed["type"].as_str(), Some("context_compact_failed"));
  assert!(failed["error"].is_null());
  assert_eq!(failed["event_index"].as_i64(), Some(1));
  assert!(failed["id"].as_str().is_some());
  assert!(failed["timestamp"].as_str().is_some());
}

#[tokio::test]
async fn first_paint_surfaces_are_disjoint() {
  let (_home, store) = make_test_store();
  write_test_session(&store, "synthetic");
  store
    .persist_and_broadcast("synthetic", json!({"type": "user", "content": "q1", "timestamp": "t1"}))
    .await
    .unwrap();
  store.persist_and_broadcast("synthetic", assistant_event("reply1", "a1")).await.unwrap();
  store
    .persist_and_broadcast(
      "synthetic",
      json!({"type": "master_done", "thinking_seconds": 1, "timestamp": "t2"}),
    )
    .await
    .unwrap();
  store
    .persist_and_broadcast("synthetic", json!({"type": "user", "content": "q2", "timestamp": "t3"}))
    .await
    .unwrap();
  store.persist_and_broadcast("synthetic", assistant_event("IN PROGRESS", "a2")).await.unwrap();

  let projection = store.get_message_projection("synthetic").unwrap().unwrap();
  let draft = projection.pending_draft().unwrap().clone();
  assert_eq!(draft["content"], "IN PROGRESS");
  let (page, _, _) = projection.tail(40);
  assert!(!page.contains(&draft));
  assert!(!page.iter().any(|message| message["content"] == "IN PROGRESS"));
  let (older, _, _) = projection.slice_before(projection.committed().len(), 40);
  assert!(!older.iter().any(|message| message["content"] == "IN PROGRESS"));
  assert_eq!(projection.history().last().map(|message| message.as_ref()), Some(&draft));
}

#[tokio::test]
async fn an_archived_session_has_no_message_projection() {
  let (_home, store) = make_test_store();
  write_test_session(&store, "synthetic");
  store
    .append_chat_event(
      "synthetic",
      json!({"type": "user", "content": "old", "timestamp": "2020-01-01T00:00:00Z"}),
    )
    .await
    .unwrap();
  store
    .append_chat_event(
      "synthetic",
      json!({"type": "user", "content": "new", "timestamp": "2030-01-01T00:00:00Z"}),
    )
    .await
    .unwrap();
  assert!(store.get_message_projection("synthetic").unwrap().is_some());
  let cutoff = UtcDateTime::parse("2025-01-01T00:00:00Z").unwrap();
  assert!(store.archive_events_before("synthetic", cutoff).await.unwrap().is_some());
  assert!(store.get_message_projection("synthetic").unwrap().is_none());
}

#[tokio::test]
async fn persist_user_event_broadcasts_message_delta_only() {
  let (_home, store) = make_test_store();
  write_test_session(&store, "synthetic");
  store.prime_aggregator("synthetic").await.unwrap();
  let mut subscription = store.subscribe(&streaming::session_channel("synthetic"));
  store
    .persist_and_broadcast("synthetic", json!({"type": "user", "content": "hi", "timestamp": "ts"}))
    .await
    .unwrap();
  let frames = drain_frames(&mut subscription).await;
  assert_eq!(frames.len(), 1);
  assert_eq!(frames[0]["type"], "message");
  assert_eq!(frames[0]["message"]["role"], "user");
  assert_eq!(frames[0]["message"]["content"], "hi");
}

#[tokio::test]
async fn persist_handler_result_broadcasts_message_delta_and_raw_event() {
  let (_home, store) = make_test_store();
  write_test_session(&store, "synthetic");
  store.prime_aggregator("synthetic").await.unwrap();
  let mut subscription = store.subscribe(&streaming::session_channel("synthetic"));
  store
    .persist_and_broadcast(
      "synthetic",
      json!({"type": "handler_result", "task": "Lint", "status": "ok", "message": "Done", "timestamp": "ts"}),
    )
    .await
    .unwrap();
  let frames = drain_frames(&mut subscription).await;
  assert_eq!(
    frames.iter().map(|frame| frame["type"].as_str().unwrap()).collect::<Vec<_>>(),
    ["message", "handler_result"]
  );
  assert_eq!(frames[0]["message"]["role"], "system");
  assert_eq!(frames[0]["message"]["kind"], "handler_ok");
  assert_eq!(frames[0]["message"]["content"], "Lint: Done");
}

/// A pool switch between two options of different models broadcasts the fallback notice live: the `message` frame
/// the page bands, with the option labels and the unchanged sentence.
#[tokio::test]
async fn a_pool_model_switch_broadcasts_the_fallback_notice() {
  let home = tempfile::tempdir().unwrap();
  let store =
    TestStoreBuilder::new(home.path()).backends(pool_failover_backends()).build().unwrap();
  write_test_session(&store, "synthetic");
  store.prime_aggregator("synthetic").await.unwrap();
  let mut subscription = store.subscribe(&streaming::session_channel("synthetic"));
  store
    .persist_and_broadcast(
      "synthetic",
      json!({
        "type": "quota_failover",
        "set": "mixed",
        "from": "opus",
        "to": "swe",
        "recovers_at": "2030-01-02T03:04+00:00",
      }),
    )
    .await
    .unwrap();
  let frames = drain_frames(&mut subscription).await;
  let message = frames
    .iter()
    .find(|frame| frame["type"] == "message")
    .expect("the switch broadcasts a message frame");
  assert_eq!(message["message"]["role"], event_types::MODEL_FALLBACK_NOTICE);
  assert_eq!(message["message"]["configured_model"], "CC · Opus · product");
  assert_eq!(message["message"]["served_models"], json!(["Devin · SWE-2.1 (xhigh)"]));
  assert!(message["message"]["content"].as_str().unwrap().contains("switched to"));
}

#[tokio::test]
async fn lazy_init_aggregator_after_restart_does_not_replay_history() {
  let (home, store) = make_test_store();
  write_test_session(&store, "synthetic");
  // Root-session creation writes this fact before the three chat events in
  // the recorded fixture, so the new user event has global index 4.
  store.append_chat_event("synthetic", json!({"type": "task_created"})).await.unwrap();
  store
    .persist_and_broadcast("synthetic", json!({"type": "user", "content": "hi", "timestamp": "t1"}))
    .await
    .unwrap();
  let mut answer = assistant_text_event("ok");
  answer["timestamp"] = json!("t2");
  store.persist_and_broadcast("synthetic", answer).await.unwrap();
  store
    .persist_and_broadcast(
      "synthetic",
      json!({"type": "master_done", "thinking_seconds": 1, "timestamp": "t3"}),
    )
    .await
    .unwrap();

  // A restarted process: a fresh store over the same home, with no live aggregator.
  let restarted = open_test_store(home.path(), Arc::new(EmptyRuntimeEventHooks)).unwrap();
  restarted.prime_aggregator("synthetic").await.unwrap();
  let mut subscription = restarted.subscribe(&streaming::session_channel("synthetic"));
  restarted
    .persist_and_broadcast(
      "synthetic",
      json!({"type": "user", "content": "next", "timestamp": "t4"}),
    )
    .await
    .unwrap();
  let frames = drain_frames(&mut subscription).await;
  // Only the new event's delta is broadcast. The four events persisted above stay silent.
  assert_eq!(frames.len(), 1);
  assert_eq!(frames[0]["type"], "message");
  assert_eq!(frames[0]["message"]["role"], "user");
  assert_eq!(frames[0]["message"]["content"], "next");
  assert_eq!(frames[0]["message"]["event_index"], 4);
}

#[tokio::test]
async fn catchup_restores_stream_deltas_and_live_feed_broadcasts() {
  let (_home, store) = make_test_store();
  seed_session(&store).await;

  let aggregator = store.get_or_init_aggregator("synthetic").await.unwrap();
  assert!(aggregator.lock().await.emits_stream_deltas());
  let stored = store.session_events.aggregators.lock().unwrap().get("synthetic").cloned().unwrap();
  assert!(Arc::ptr_eq(&aggregator, &stored));

  let mut subscription = store.subscribe(&streaming::session_channel("synthetic"));
  let mut live = assistant_text_event("live tail");
  live["timestamp"] = json!("2026-09-07T00:00:02Z");
  store.persist_and_broadcast("synthetic", live).await.unwrap();
  let frames = drain_frames(&mut subscription).await;
  assert!(frames.iter().any(|frame| frame["type"] == "stream"));
}

/// A bulk backend switch appends its audit event to each idle session. An append on a session with no aggregator
/// builds none and does not populate the parsed event cache, as `announce_appended_event` skips it.
#[tokio::test]
async fn persist_on_idle_sessions_builds_no_aggregator_or_event_cache() {
  let (_home, store) = make_test_store();
  let sessions: Vec<String> = (0..8).map(|index| format!("idle-{index}")).collect();
  for session_id in &sessions {
    write_test_session(&store, session_id);
    store.append_chat_event(session_id, json!({"type": "user", "content": "seed"})).await.unwrap();
  }
  let reads = store.history_work().file_reads;

  for session_id in &sessions {
    let audit = json!({"type": event_types::BACKEND_SWITCHED, "from": "a", "to": "b"});
    let event = store.persist_and_broadcast(session_id, audit).await.unwrap();
    assert_eq!(event["event_index"].as_i64(), Some(1));
  }

  let counts = store.holder_counts();
  assert_eq!(counts.aggregators_entries, 0, "an append on an idle session builds no aggregator");
  assert_eq!(
    counts.events_cache_sessions, 0,
    "an append on an idle session does not populate the parsed event cache"
  );
  assert_eq!(
    store.history_work().file_reads,
    reads,
    "an append on an idle session loads no parsed live history"
  );
  for session_id in &sessions {
    assert_eq!(
      store.get_chat_event_count_sync(session_id).unwrap(),
      2,
      "the audit event is in the log"
    );
  }
}

/// A session with an open aggregator still folds its appended event and broadcasts it to the subscribers.
#[tokio::test]
async fn subscriber_of_an_open_aggregator_receives_the_backend_switch() {
  let (_home, store) = make_test_store();
  seed_session(&store).await;
  store.prime_aggregator("synthetic").await.unwrap();
  let mut subscription = store.subscribe(&streaming::session_channel("synthetic"));

  let audit = json!({"type": event_types::BACKEND_SWITCHED, "from": "a", "to": "b"});
  let event = store.persist_and_broadcast("synthetic", audit).await.unwrap();

  let frames = drain_frames(&mut subscription).await;
  let frame = frames.iter().find(|frame| frame["type"] == event_types::BACKEND_SWITCHED);
  let frame = frame.expect("the backend switch reaches the subscriber");
  assert_eq!(frame["event_index"].as_i64(), event["event_index"].as_i64());
}

#[tokio::test]
async fn concurrent_first_persists_catch_up_once() {
  let (_home, store) = make_test_store();
  seed_session(&store).await;

  let (first, second) = tokio::join!(
    store.get_or_init_aggregator("synthetic"),
    store.get_or_init_aggregator("synthetic")
  );
  let (first, second) = (first.unwrap(), second.unwrap());
  assert!(Arc::ptr_eq(&first, &second));
  assert_eq!(first.lock().await.pending_draft_message().unwrap()["content"], "seed answer");
}

#[tokio::test]
async fn drop_mid_feed_discards_and_reruns() {
  let (_home, store) = make_test_store();
  seed_session(&store).await;
  let epoch = store.epoch("synthetic");

  let (aggregator, ()) = tokio::join!(store.get_or_init_aggregator("synthetic"), async {
    store.drop_session_runtime_state("synthetic");
  });
  let aggregator = aggregator.unwrap();
  assert_eq!(store.epoch("synthetic"), epoch + 1);
  let stored = store.session_events.aggregators.lock().unwrap().get("synthetic").cloned().unwrap();
  assert!(Arc::ptr_eq(&aggregator, &stored));
  assert!(aggregator.lock().await.emits_stream_deltas());
  assert_eq!(aggregator.lock().await.pending_draft_message().unwrap()["content"], "seed answer");
}

#[tokio::test]
async fn compact_boundary_emits_context_compacted_with_the_payload_whole() {
  let (_home, store) = make_test_store();
  write_test_session(&store, "synthetic");
  let event = store
    .handle_compaction_event(
      "synthetic",
      &json!({
        "type": "system",
        "subtype": "compact_boundary",
        "compact_metadata": {"trigger": "manual", "pre_tokens": 239708},
      }),
    )
    .await
    .unwrap()
    .unwrap();
  assert_eq!(
    strip_stamps(event),
    json!({
      "type": "context_compacted",
      "trigger": "manual",
      "compact_metadata": {"trigger": "manual", "pre_tokens": 239708},
    })
  );
}

#[tokio::test]
async fn status_failed_emits_context_compact_failed() {
  let (_home, store) = make_test_store();
  write_test_session(&store, "synthetic");
  let rows = [
    (
      json!({"type": "system", "subtype": "status", "compact_result": "failed", "compact_error": "context too large"}),
      json!("context too large"),
    ),
    (json!({"type": "system", "subtype": "status", "compact_result": "failed"}), Value::Null),
  ];
  for (input, expected_error) in rows {
    let event = store.handle_compaction_event("synthetic", &input).await.unwrap().unwrap();
    assert_eq!(
      strip_stamps(event),
      json!({"type": "context_compact_failed", "error": expected_error})
    );
  }
}

#[test]
fn an_event_type_rendered_twice_fails_store_construction() {
  let home = tempfile::tempdir().unwrap();
  let error =
    open_test_store(home.path(), Arc::new(RendererHook(vec!["first_event", "first_event"])))
      .err()
      .expect("two renderers for one event type must fail");
  assert!(error.to_string().contains("first_event"));
}

#[test]
fn a_feature_renderer_for_a_builtin_event_type_fails_store_construction() {
  let home = tempfile::tempdir().unwrap();
  let error = open_test_store(home.path(), Arc::new(RendererHook(vec!["master_done"])))
    .err()
    .expect("a feature renderer for a built-in event type must fail");
  assert!(error.to_string().contains("master_done"));
}
