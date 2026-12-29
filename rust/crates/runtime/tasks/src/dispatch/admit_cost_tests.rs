//! What one session send reads while it holds the control lock, which every session's writes share.

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use charliebot_core::event_types;
use charliebot_core::step_laps::time_steps;
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Value, json};

use crate::completion::TaskCompletion;
use crate::test_fixtures;

const SENDER: &str = "synthetic-sender";

fn request(request_id: &str) -> Value {
  json!({"request_id": request_id, "from_session": SENDER, "from_session_name": "Sender"})
}

/// A receiver's archives can hold a gigabyte, so a send must not load the history to learn whether an earlier try
/// stored its request. A new request and a retry of an archived one both load none, and the retry stores nothing. A
/// receiver with a cold event cache has its live log folded and never loaded.
#[tokio::test]
async fn a_send_to_a_receiver_with_archives_loads_no_history() {
  let home = tempfile::tempdir().unwrap();
  let features =
    test_fixtures::claude_features(&home.path().join("home"), &test_fixtures::claude_config(None));
  let target = test_fixtures::manager_session(
    &features,
    "archived-receiver",
    "fable",
    None,
    "claude-receiver",
  )
  .await
  .id;
  let dispatcher = TaskCompletion::with_dispatcher(std::sync::Arc::clone(&features)).1;
  let send = async |request_id: &str| {
    dispatcher
      .admit_session_message(&target, "synthetic send", SENDER, request(request_id))
      .await
      .unwrap()
  };
  let archived = send("archived-request").await;
  let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
  features
    .store
    .archive_events_before(&target, far_future)
    .await
    .unwrap()
    .expect("the history moves to an archive");

  features.store.evict_recovery_history(&target);
  let before = features.store.history_work().event_history_views;
  let reads = features.store.history_work().file_reads;
  let (sent, laps) = time_steps(send("new-request")).await;
  // The send's append moved the log, so the node state folds again. A send does this before it takes the control lock.
  features.store.warm_node_state(&target).unwrap();
  let parses = features.store.history_work().checkpoint_parses;
  assert_eq!(
    send("archived-request").await,
    test_fixtures::stored_form(&archived),
    "a retry returns the stored event"
  );
  assert_eq!(
    features.store.history_work().event_history_views,
    before,
    "no send loads the history"
  );
  assert_eq!(
    features.store.history_work().file_reads,
    reads,
    "a send to a cold receiver loads no live log"
  );
  assert_eq!(
    features.store.history_work().checkpoint_parses,
    parses,
    "a retry on a folded state parses no checkpoint"
  );

  let history = features.store.load_all_facts_view_sync(&target).unwrap();
  let messages = history.iter().filter(|event| event["type"] == event_types::AGENT_MESSAGE);
  let request_ids: Vec<_> = messages.filter_map(|event| event["request_id"].as_str()).collect();
  assert_eq!(
    request_ids,
    ["archived-request", "new-request"],
    "each request is stored once and in order"
  );
  assert_eq!(history.iter().next_back().unwrap(), &test_fixtures::stored_form(&sent));
  // The steps that the log line of a slow send names.
  assert_eq!(
    laps.steps().collect::<Vec<_>>(),
    ["load", "lock", "state", "replay", "append", "durable", "announce"]
  );
}

/// A page's whole-log load of a long log takes a minute on a loaded host. A send to that session and a write to another
/// session, queued behind it on the control lock, both finish while the load runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_send_during_a_whole_log_load_does_not_hold_up_the_next_write() {
  let home = tempfile::tempdir().unwrap();
  let features =
    test_fixtures::claude_features(&home.path().join("home"), &test_fixtures::claude_config(None));
  let mut ids = Vec::new();
  for name in ["loading", "other"] {
    let meta =
      test_fixtures::manager_session(&features, name, "fable", None, &format!("claude-{name}"))
        .await;
    ids.push(meta.id);
  }
  let (target, other) = (ids[0].clone(), ids[1].clone());
  let store = std::sync::Arc::clone(&features.store);
  let dispatcher = TaskCompletion::with_dispatcher(std::sync::Arc::clone(&features)).1;
  store.clear_chat_events_cache(&target);
  let (entered_tx, entered) = mpsc::channel();
  let (release, released) = mpsc::channel::<()>();
  let released = Mutex::new(released);
  store.set_log_read_hook(Arc::new(move || {
    let _ = entered_tx.send(());
    let _ = released.lock().unwrap().recv_timeout(Duration::from_secs(10));
  }));
  let loading = Arc::clone(&store);
  let loading_id = target.clone();
  let load = tokio::spawn(async move { loading.cache_chat_events(&loading_id).await });
  entered.recv_timeout(Duration::from_secs(5)).expect("the load starts");

  let writes = tokio::spawn(async move {
    for (session, request_id) in [(target, "to-loading"), (other, "to-other")] {
      let fields = json!({"request_id": request_id});
      dispatcher
        .admit_input(&session, event_types::USER, "synthetic send", "user", fields)
        .await
        .unwrap();
    }
  });
  let finished = tokio::time::timeout(Duration::from_secs(1), writes).await;
  release.send(()).unwrap();
  finished.expect("the writes waited for the load").unwrap();
  load.await.unwrap().unwrap();
}
