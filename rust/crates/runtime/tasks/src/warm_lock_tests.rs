//! A memo lost between the preparation and the control lock, for the holders that take it through
//! `Store::lock_with_warm_state`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, header};
use charliebot_core::config::CREDENTIALS_FILENAME;
use charliebot_core::test_support::{RecordedEvents, install_events};
use charliebot_store::run_records::{RunOutcome, RunOutcomeKind};
use charliebot_store::{SharedChatEvent, Store};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::completion::TaskCompletion;
use crate::test_fixtures;

#[derive(Clone, Copy, Debug)]
enum Holder {
  AgentStart,
  Replay,
  WorkerClose,
  Send,
  RunFinish,
  Move,
}

/// The first event's object in the session's facts: a fold resumed from a memo keeps it, a rebuild makes another.
fn first_event(store: &Store, session_id: &str) -> SharedChatEvent {
  Arc::clone(store.node_facts(session_id).unwrap().task().unwrap().events_by_id.get("e0").unwrap())
}

/// The acquisitions of the first hold the operation takes, each with the facts it was accepted with.
type Hold = Arc<Mutex<Vec<Option<SharedChatEvent>>>>;

/// Lose the session's memo at the acquisitions of the first hold whose number `drops` names.
fn lose_facts(store: &Store, session_id: &str, drops: fn(usize) -> bool) -> Hold {
  let hold: Hold = Arc::default();
  let (record, lost) = (Arc::clone(&hold), session_id.to_string());
  let first = Mutex::new(None);
  store.set_warm_lock_hook_for_test(move |store: &Store| {
    let position = store.control_lock_holder();
    if *first.lock().unwrap().get_or_insert_with(|| position.clone()) != position {
      return;
    }
    let mut record = record.lock().unwrap();
    if drops(record.len() + 1) {
      store.drop_node_facts_for_test(&lost);
      record.push(None);
    } else {
      record.push(Some(first_event(store, &lost)));
    }
  });
  hold
}

/// Run `holder` over a parent whose memo is lost as `drops` says, check its result, and return the first hold's
/// acquisitions and the parent's facts after the operation.
async fn run(
  holder: Holder,
  drops: fn(usize) -> bool,
) -> (Vec<Option<SharedChatEvent>>, SharedChatEvent) {
  let home = tempfile::tempdir().unwrap();
  let features =
    test_fixtures::claude_features(&home.path().join("home"), &test_fixtures::claude_config(None));
  std::fs::write(
    features.store.config().charliebot_home.join(CREDENTIALS_FILENAME),
    "charliebot:\n  access_key: synthetic-access-key\n",
  )
  .unwrap();
  let store = Arc::clone(&features.store);
  let parent = test_fixtures::manager_session(&features, "lost-parent", "fable", None, "c").await;
  let worker =
    test_fixtures::dispatched_worker_session(&features, &parent.id, "w", "w", "/tmp/x").await;
  let tasks = crate::test_support::task_runtime_over(Arc::clone(&features));
  tasks.dispatch.set_executor(None);
  let event = json!({"id": "e0", "type": "assistant", "content": "x"});
  store.append_chat_event(&parent.id, event).await.unwrap();
  let (completion, dispatcher) = TaskCompletion::with_dispatcher(Arc::clone(&features));
  let hold;
  match holder {
    Holder::AgentStart | Holder::Replay => {
      let body = json!({
        "session_id": parent.id,
        "description": "Synthetic task.\n\n## Expected Outputs\n- (none)\n",
        "task_type": "script-run",
        "request_id": "start",
        "backend": "fable",
      });
      let request = || {
        Request::post(crate::routes::DELEGATE_PATH)
          .header(header::AUTHORIZATION, "Bearer synthetic-access-key")
          .header(header::CONTENT_TYPE, "application/json")
          .body(Body::from(body.to_string()))
          .unwrap()
      };
      let children = store.child_ids(&parent.id).unwrap().len();
      let target = if matches!(holder, Holder::Replay) {
        let first = crate::routes::routes(&tasks).oneshot(request()).await.unwrap();
        let bytes = axum::body::to_bytes(first.into_body(), usize::MAX).await.unwrap();
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        let child = answer["session_id"].as_str().unwrap().to_string();
        let event = json!({"id": "e0", "type": "assistant", "content": "x"});
        store.append_chat_event(&child, event).await.unwrap();
        child
      } else {
        parent.id.clone()
      };
      hold = lose_facts(&store, &target, drops);
      let response = crate::routes::routes(&tasks).oneshot(request()).await.unwrap();
      let status = response.status();
      let answer = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
      let answer: Value = serde_json::from_slice(&answer).unwrap();
      assert!(status.is_success(), "{answer}");
      let child = answer["session_id"].as_str().unwrap();
      assert_eq!(store.child_ids(&parent.id).unwrap().len(), children + 1);
      assert_eq!(store.list_run_records_sync(child).unwrap().len(), 1);
      let acquisitions = hold.lock().unwrap().clone();
      return (acquisitions, first_event(&store, &target));
    }
    Holder::WorkerClose => {
      let evidence = crate::completion_evidence::CompletionEvidence {
        summary: "done".to_string(),
        result_refs: vec!["none:synthetic".to_string()],
        ..Default::default()
      };
      let none = HashSet::new();
      hold = lose_facts(&store, &parent.id, drops);
      completion
        .close_now(&worker.id, "req", &evidence, "system", "cancelled", &none, &none)
        .await
        .unwrap();
      assert_eq!(store.task_state(&worker.id).unwrap(), "cancelled");
      let events = store.load_chat_events_sync(&parent.id).unwrap();
      let reports = events.iter().filter(|event| event.to_value()["type"] == "child_report");
      assert_eq!(reports.count(), 1);
    }
    Holder::Send => {
      hold = lose_facts(&store, &parent.id, drops);
      dispatcher
        .admit_input(&parent.id, "user", "hello", "user", json!({"request_id": "send"}))
        .await
        .unwrap();
      let events = store.load_chat_events_sync(&parent.id).unwrap();
      let sent = events.iter().filter(|event| event.to_value()["request_id"] == "send");
      assert_eq!(sent.count(), 1);
    }
    Holder::RunFinish => {
      let guard = store.control_lock().await;
      let run = serde_json::from_value(
        json!({"id": "turn", "session_id": parent.id, "kind": "manager_turn", "backend": "fable"}),
      )
      .unwrap();
      store.register_run_locked(&guard, &parent.id, run, None).await.unwrap();
      guard.release().await.unwrap();
      hold = lose_facts(&store, &parent.id, drops);
      store
        .record_finish(&parent.id, "turn", RunOutcome::new(RunOutcomeKind::Success))
        .await
        .unwrap();
      assert!(store.run_has_terminal_outcome(&parent.id, "turn").unwrap());
    }
    Holder::Move => {
      let other = test_fixtures::manager_session(&features, "new-parent", "fable", None, "d").await;
      let manager = test_fixtures::child_manager_session(&features, &parent.id, "moved", "e").await;
      hold = lose_facts(&store, &parent.id, drops);
      let patch = charliebot_store::PatchTask {
        task_parent_id: Some(Some(other.id.clone())),
        ..Default::default()
      };
      store
        .patch_task(&manager.id, patch, charliebot_store::TaskCaller::Operator, dispatcher.as_ref())
        .await
        .unwrap();
      let moved = store.load_task_meta(&manager.id).await.unwrap();
      assert_eq!(moved.task_parent_id.as_deref(), Some(other.id.as_str()));
    }
  }
  let acquisitions = hold.lock().unwrap().clone();
  (acquisitions, first_event(&store, &parent.id))
}

async fn assert_rebuilt_outside_the_lock(holders: &[Holder]) {
  for &holder in holders {
    let (acquisitions, after) = run(holder, |acquisition| acquisition == 1).await;
    assert_eq!(acquisitions.len(), 2, "{holder:?}");
    let accepted = acquisitions[1].as_ref().unwrap();
    assert!(Arc::ptr_eq(accepted, &after), "{holder:?}: the facts were rebuilt under the lock");
  }
}

// Two tests, so each stays within the time limit of one unit test.
#[tokio::test]
async fn a_start_or_close_whose_memo_is_lost_before_its_lock_rebuilds_it_outside_the_lock() {
  assert_rebuilt_outside_the_lock(&[Holder::AgentStart, Holder::Replay, Holder::WorkerClose]).await;
}

#[tokio::test]
async fn a_send_finish_or_move_whose_memo_is_lost_before_its_lock_rebuilds_it_outside_the_lock() {
  assert_rebuilt_outside_the_lock(&[Holder::Send, Holder::RunFinish, Holder::Move]).await;
}

#[tokio::test]
async fn a_holder_that_loses_its_memo_every_round_goes_on_under_the_lock_with_one_warning() {
  use Holder::{AgentStart, RunFinish, Send};
  for holder in [AgentStart, Send, RunFinish] {
    let events = RecordedEvents::default();
    let _capture = install_events(Arc::new(events.clone()));
    let (acquisitions, _) = run(holder, |_| true).await;
    assert_eq!(acquisitions.len(), 3, "{holder:?}");
    let warnings = events
      .events()
      .into_iter()
      .filter(|line| {
        line.get("message").is_some_and(|name| name == "control_lock_facts_not_in_memory")
      })
      .collect::<Vec<_>>();
    assert_eq!(warnings.len(), 1, "{holder:?} {warnings:?}");
    assert!(warnings[0]["session_ids"].contains("-"), "{warnings:?}");
  }
}
