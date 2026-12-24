//! A turn end and an id lookup on a session with archives: they read no archive, and their facts equal the full fold.

use serde_json::{Value, json};

use crate::Store;
use crate::metadata::{TaskProfile, UtcDateTime};
use crate::run_facts::RunFacts;
use crate::run_records::{RunOutcome, RunOutcomeKind, RunRecord};
use crate::task_tree::fold_node_facts_from;
use crate::task_tree::tests::{create_node, make_store};
use crate::task_tree_state::NodeFacts;

fn archive_reads(store: &Store) -> usize {
  store.event_read_caches.lock().unwrap().archive_file_reads
}

async fn register(store: &Store, session_id: &str, run_id: &str) {
  let run: RunRecord =
    serde_json::from_value(json!({"id": run_id, "session_id": session_id, "kind": "manager_turn"}))
      .unwrap();
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, session_id, run, None).await.unwrap();
}

async fn finish(store: &Store, session_id: &str, run_id: &str, inputs: &[&str]) -> RunRecord {
  let mut outcome = RunOutcome::new(RunOutcomeKind::Success);
  outcome.input_event_ids = inputs.iter().map(ToString::to_string).collect();
  let guard = store.control_lock().await;
  store.record_finish_locked(&guard, session_id, run_id, outcome).await.unwrap()
}

/// A session whose first turn and message are archived, reopened as a restarted server finds it: the boot scan left a
/// checkpoint, and no archive is parsed.
async fn reopened_with_archive(home: &std::path::Path) -> (Store, String) {
  let store = make_store(home);
  let id = create_node(&store, "archived-turns", None, TaskProfile::Manager).await.id;
  let append = async |event: Value| store.append_chat_event(&id, event).await.unwrap();
  append(json!({"id": "archived-ask", "type": "user", "content": "first"})).await;
  append(json!({"id": "archived-words", "type": "assistant", "content": "words"})).await;
  register(&store, &id, "archived-run").await;
  finish(&store, &id, "archived-run", &["archived-ask"]).await;
  let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
  store
    .archive_events_before(&id, far_future)
    .await
    .unwrap()
    .expect("the history moves to an archive");
  append(json!({"id": "live-ask", "type": "user", "content": "second"})).await;
  register(&store, &id, "live-run").await;
  drop(store);

  let store = make_store(home);
  store.scan_live_facts(&id).unwrap().expect("nothing writes during the boot scan");
  (store, id)
}

/// Every turn end runs under the control lock that all sessions share. It parses no archive, also when the run is
/// already finished or its finish lies in an archive.
#[tokio::test]
async fn a_turn_end_parses_no_archive() {
  let home = tempfile::tempdir().unwrap();
  let (store, id) = reopened_with_archive(home.path()).await;
  store.load_chat_events_shared_sync(&id).unwrap();
  let parsed = archive_reads(&store);

  for _ in ["the finish", "its repeat"] {
    assert_eq!(finish(&store, &id, "live-run", &["live-ask"]).await.input_event_ids, ["live-ask"]);
  }
  assert_eq!(finish(&store, &id, "archived-run", &[]).await.input_event_ids, ["archived-ask"]);
  assert_eq!(archive_reads(&store), parsed, "no archive is parsed");
}

/// An id presence check answers for archived and live events, and parses no archive. A due fire asks it for its trigger
/// input on every tick that finds the task due, so an archive read there costs the whole history on each fire.
#[tokio::test]
async fn an_id_presence_check_parses_no_archive() {
  let home = tempfile::tempdir().unwrap();
  let (store, id) = reopened_with_archive(home.path()).await;
  let parsed = archive_reads(&store);

  assert!(store.contains_event_id_sync(&id, "archived-ask").unwrap());
  assert!(store.contains_event_id_sync(&id, "live-ask").unwrap());
  assert!(!store.contains_event_id_sync(&id, "absent").unwrap());
  assert_eq!(archive_reads(&store), parsed, "no archive is parsed");
  let history = store.load_all_facts_shared_sync(&id).unwrap();
  assert!(
    history.iter().any(|event| event["id"].as_str() == Some("archived-ask")),
    "the full history holds it too"
  );
}

/// The fold that starts from the checkpoint gives the facts of a fold over every event, and the id lookup returns each
/// event as it was written.
#[tokio::test]
async fn a_fold_from_the_checkpoint_equals_the_full_fold() {
  let home = tempfile::tempdir().unwrap();
  let (store, id) = reopened_with_archive(home.path()).await;
  store
    .append_chat_event(&id, json!({"id": "tail", "type": "user", "content": "third"}))
    .await
    .unwrap();
  let history = store.load_all_facts_shared_sync(&id).unwrap();
  let (mut full, mut full_runs) = (NodeFacts::default(), RunFacts::default());
  assert!(
    fold_node_facts_from(
      &store.fold_session(&id),
      &mut full,
      &history,
      0,
      &mut || false,
      Some(&mut full_runs)
    )
    .unwrap()
  );
  let full = full.task().unwrap();
  let facts = store.node_facts(&id).unwrap();
  let task = facts.task().unwrap();

  assert_eq!(store.run_facts(&id).unwrap().as_ref(), &full_runs);
  assert_eq!(task.task_state, full.task_state);
  assert_eq!(task.run_finish_positions, full.run_finish_positions);
  assert_eq!(task.events_by_id.values().count(), history.len());
  for written in history.iter() {
    let found = store.stored_event_sync(&id, written["id"].as_str().unwrap()).unwrap();
    assert_eq!(found.as_ref(), Some(written.as_ref()));
  }
  assert_eq!(store.stored_event_sync(&id, "absent").unwrap(), None);

  let naming = task.events_by_id.events_naming("archived-run");
  let mut holders = task
    .events_by_id
    .values()
    .filter(|event| event.to_value().to_string().contains("archived-run"));
  assert!(holders.all(|event| naming.contains(event)), "{naming:?}");
  assert!(naming.len() < history.len(), "a line without the text is not parsed");
}
