//! A chat send's admission and dispatch, and how long its answer waits for them.
//!
//! The answer waits for the admission, which stores the message, and only briefly for the dispatch: a dispatch queues on
//! the control lock behind every agent's writes. A dispatch that fails after the answer writes its error into the
//! session's chat.

use std::sync::Arc;
use std::time::{Duration, Instant};

use charliebot_core::event_types;
use charliebot_core::step_laps::{lap, time_steps};
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::{ChatEvent, Store, StoreError, StoreResult};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::detached_run;
use crate::dispatch::Dispatcher;

/// How long the answer waits for the dispatch of the stored message, counted from the start of its admission.
const DISPATCH_ANSWER_WAIT: Duration = Duration::from_secs(1);

/// The dispatch decision of a send answered while its dispatch was still running.
pub(crate) fn still_dispatching() -> Value {
  json!({"launch": false, "reason": "dispatch is still running"})
}

/// Whether `error` refuses the dispatch for a reason that sending again cannot change.
pub(crate) fn is_refusal(error: &StoreError) -> bool {
  matches!(
    error,
    StoreError::Conflict(_)
      | StoreError::Forbidden(_)
      | StoreError::Invalid(_)
      | StoreError::NotFound(_)
  )
}

/// Put the error of a dispatch that failed after its send was answered into the session's chat. The append takes no
/// control lock: it is the session's own log write, and its sync ticket is the durability wait the guard's release
/// used to give it.
async fn record_unanswered_failure(
  store: &Store,
  session_id: &str,
  error: &StoreError,
) -> StoreResult<()> {
  let epoch = store.prime_aggregator(session_id).await?;
  let event = store
    .append_chat_event(
      session_id,
      json!({
        "id": Uuid::new_v4().to_string(),
        "type": event_types::ERROR,
        "source": "send_dispatch",
        "content": error.to_string(),
        "timestamp": UtcDateTime::now().to_isoformat_text(),
      }),
    )
    .await?;
  store.announce_appended_event(session_id, &event, epoch).await
}

/// Store the message and dispatch it, both to their end also when the caller leaves. The second value is the dispatch
/// decision, or `None` when the dispatch is still running at the deadline.
pub(crate) async fn admit_and_dispatch(
  dispatcher: Arc<Dispatcher>,
  session_id: String,
  request_id: String,
  content: String,
  event_type: &'static str,
  actor: &'static str,
  fields: Value,
) -> StoreResult<(ChatEvent, Option<StoreResult<Value>>)> {
  let admit = {
    let dispatcher = Arc::clone(&dispatcher);
    let session_id = session_id.clone();
    async move {
      let started = Instant::now();
      let (admitted, admit_steps) =
        time_steps(dispatcher.admit_input(&session_id, event_type, &content, actor, fields)).await;
      Ok::<_, StoreError>((
        admitted?,
        started.elapsed().as_millis() as u64,
        admit_steps.to_string(),
      ))
    }
  };
  let unanswered = {
    let dispatcher = Arc::clone(&dispatcher);
    let session_id = session_id.clone();
    move |decision: StoreResult<Value>| async move {
      let Err(error) = decision else { return };
      if let Err(record_error) =
        record_unanswered_failure(dispatcher.store(), &session_id, &error).await
      {
        tracing::error!(
          target: "charliebot_tasks",
          session = %session_id,
          error = %error,
          record_error = %record_error,
          "send_message_dispatch_failure_unrecorded"
        );
      }
      // Before the early answer the browser sent such a message again until a dispatch took it.
      if !is_refusal(&error) {
        dispatcher.retry_parent_wake(&session_id, &session_id, "send_message");
      }
    }
  };
  let dispatch = move |(admitted, admit_ms, admit_steps): (ChatEvent, u64, String)| async move {
    let started = Instant::now();
    let (decision, dispatch_steps) = time_steps(async {
      let decision = dispatcher.dispatch_pending(&session_id).await;
      lap("remaining");
      decision
    })
    .await;
    tracing::info!(
      target: "charliebot_tasks",
      session = %session_id,
      admit_ms,
      %admit_steps,
      dispatch_ms = started.elapsed().as_millis() as u64,
      %dispatch_steps,
      "chat_message_dispatched"
    );
    if let Err(error) = &decision {
      tracing::warn!(
        target: "charliebot_tasks",
        session = %session_id,
        request_id = %request_id,
        input_event_id = %admitted.get("id").and_then(CompactValue::as_str).expect("admitted input event has an id"),
        error = %error,
        "send_message_dispatch_failed"
      );
    }
    decision
  };
  let ((admitted, ..), dispatched) =
    detached_run::run_to_end_awaiting_first(admit, dispatch, unanswered, DISPATCH_ANSWER_WAIT)
      .await?;
  Ok((admitted, dispatched))
}

#[cfg(test)]
mod tests {
  use std::collections::HashSet;
  use std::sync::Arc;

  use charliebot_services::{FeatureContext, RuntimeHooks, test_home};
  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::{CreateTask, TaskCaller};
  use serde_json::{Map, Value};

  use super::*;

  /// A feature context over a synthetic home.
  fn scratch_features() -> (tempfile::TempDir, Arc<FeatureContext>) {
    let home = tempfile::tempdir().expect("a scratch home");
    std::fs::write(
      home.path().join("config.yaml"),
      test_home::config_with_workspace(home.path(), ""),
    )
    .expect("the synthetic config writes");
    let features = test_home::features_over(home.path(), Arc::new(RuntimeHooks::new()));
    (home, features)
  }

  /// A manager session in the store, so its chat log exists for the appends.
  async fn scratch_session(features: &FeatureContext) -> String {
    features
      .store
      .create_task(
        CreateTask {
          request_id: "synthetic-unanswered-failure".to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some("Synthetic unanswered failure".to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .expect("the session is created")
      .id
  }

  /// The failure record finishes while another task holds the control lock.
  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn the_failure_record_writes_while_the_control_lock_is_held() {
    let (_home, features) = scratch_features();
    let session_id = scratch_session(&features).await;
    let guard = features.store.control_lock().await;
    let write = tokio::spawn({
      let store = Arc::clone(&features.store);
      let session_id = session_id.clone();
      async move {
        record_unanswered_failure(
          &store,
          &session_id,
          &StoreError::new("synthetic dispatch failure"),
        )
        .await
      }
    });
    tokio::time::timeout(Duration::from_secs(30), write)
      .await
      .expect("the failure record finishes while the control lock is held")
      .expect("the write task joins")
      .expect("the failure record writes");
    drop(guard);
    let events = features.store.load_chat_events_sync(&session_id).expect("the chat log reads");
    assert!(
      events.iter().any(|event| {
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::ERROR)
          && event.get("source").and_then(CompactValue::as_str) == Some("send_dispatch")
      }),
      "the dispatch failure is in the chat"
    );
  }

  /// Appends through the freed write and under the lock at the same moment leave whole lines, each event once.
  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn freed_and_locked_appends_leave_whole_lines_and_each_event_once() {
    let (_home, features) = scratch_features();
    let session_id = scratch_session(&features).await;
    let store = Arc::clone(&features.store);
    let guard = store.control_lock().await;
    let mut writes = Vec::new();
    for _ in 0..4 {
      writes.push(tokio::spawn({
        let store = Arc::clone(&store);
        let session_id = session_id.clone();
        async move {
          record_unanswered_failure(
            &store,
            &session_id,
            &StoreError::new("synthetic dispatch failure"),
          )
          .await
        }
      }));
    }
    for index in 0..4 {
      store
        .append_chat_event_locked(
          &guard,
          &session_id,
          json!({"type": "user", "content": format!("locked-{index}")}),
        )
        .expect("the locked append writes");
    }
    for write in writes {
      tokio::time::timeout(Duration::from_secs(30), write)
        .await
        .expect("the failure records finish while the control lock is held")
        .expect("the write task joins")
        .expect("the failure record writes");
    }
    guard.release().await.expect("the control lock's durability wait completes");
    let path = store.chat_events_path(&session_id);
    let text = std::fs::read_to_string(&path).expect("the chat log reads");
    let mut ids = HashSet::new();
    let (mut failures, mut locked) = (0, 0);
    for line in text.lines() {
      let event: Value = serde_json::from_str(line).expect("every log line is whole JSON");
      let id = event["id"].as_str().expect("a log event names its id").to_string();
      assert!(ids.insert(id.clone()), "event {id} appears twice");
      if event["source"].as_str() == Some("send_dispatch") {
        failures += 1;
      } else if event["content"].as_str().is_some_and(|text| text.starts_with("locked-")) {
        locked += 1;
      }
    }
    assert_eq!((failures, locked), (4, 4), "each append landed once");
  }
}
