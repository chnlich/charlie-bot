//! The chat facts that one run's turn wrote, read without the history before the turn.

use charliebot_core::event_types::{RUN_FINISHED, RUN_ID};

use crate::compact::CompactValue;
use crate::event_types::ChatEvent;
use crate::metadata::UtcDateTime;
use crate::{Store, StoreResult};

impl Store {
  /// The run's facts of the given types, newest first.
  ///
  /// The walk reads back from the end of the live log and stops at the first finish record of another run that is older
  /// than this run's start, so a run that started after the last archiving reads no archive. A finish record is stamped under the control lock
  /// that appends it, so the run's later events lie after it. A turn end is stamped before that lock and can land after
  /// the run's input, so it never stops the walk. A run without a start time, and a run without an earlier finish,
  /// walks the whole history.
  pub fn run_turn_facts_sync(
    &self,
    session_id: &str,
    run_id: &str,
    types: &[&str],
  ) -> StoreResult<Vec<ChatEvent>> {
    let run = self.read_run_sync(session_id, run_id)?;
    // The earlier of the two times: the finish claim moves `claimed_at` past the inputs the run already received.
    let started = run.and_then(|run| {
      [run.claimed_at, run.started_at]
        .into_iter()
        .flatten()
        .reduce(|a, b| if b < a { b } else { a })
    });
    let before_the_run = |event: &ChatEvent| {
      let written = event
        .get("timestamp")
        .and_then(CompactValue::as_str)
        .and_then(|text| UtcDateTime::parse(text).ok());
      started.zip(written).is_some_and(|(started, written)| written < started)
    };
    let visited = [types, &[RUN_FINISHED]].concat();
    let mut facts = Vec::new();
    self.newest_chat_fact_sync(session_id, &visited, |event| {
      if event.get(RUN_ID).and_then(CompactValue::as_str) != Some(run_id) {
        let is_finish = event.get("type").and_then(CompactValue::as_str) == Some(RUN_FINISHED);
        return (is_finish && before_the_run(&event)).then_some(());
      }
      if event.get("type").and_then(CompactValue::as_str).is_some_and(|name| types.contains(&name))
      {
        facts.push(event);
      }
      None
    })?;
    Ok(facts)
  }
}

#[cfg(test)]
mod tests {
  use serde_json::{Value, json};

  use crate::metadata::{TaskProfile, UtcDateTime};
  use crate::run_records::RunRecord;
  use crate::task_tree::tests::{create_node, make_store};

  /// A turn end asks for its run's facts under the control lock. The read gives the run's own facts and opens no
  /// archive, which holds the earlier turns.
  #[tokio::test]
  async fn a_run_s_turn_facts_are_read_without_the_archives() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let id = create_node(&store, "turn-facts", None, TaskProfile::Manager).await.id;
    let append = async |event: Value| store.append_chat_event(&id, event).await.unwrap();
    let (archived, earlier, during) =
      ("2026-12-01T00:00:00Z", "2026-12-02T00:00:00Z", "2026-12-03T00:01:00Z");
    append(json!({"id": "old", "type": "master_done", "run_id": "run-old", "timestamp": archived}))
      .await;
    let cutoff = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    store
      .archive_events_before(&id, cutoff)
      .await
      .unwrap()
      .expect("the history moves to an archive");
    append(json!({"id": "earlier", "type": "run_finished", "run_id": "run-earlier", "timestamp": earlier})).await;
    let run: RunRecord =
      serde_json::from_value(json!({"id": "run-now", "session_id": id, "kind": "manager_turn",
      "started_at": "2026-12-03T00:00:00Z"}))
      .unwrap();
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, &id, run, None).await.unwrap();
    drop(guard);
    append(
      json!({"id": "given", "type": "input_delivered", "run_id": "run-now", "timestamp": during}),
    )
    .await;
    append(json!({"id": "done", "type": "master_done", "run_id": "run-now", "timestamp": during}))
      .await;

    let opened = store.history_fact_walk_archive_count();
    let facts = |types: &[&str]| {
      let facts = store.run_turn_facts_sync(&id, "run-now", types).unwrap();
      facts.iter().map(|event| event["id"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    assert_eq!(facts(&["input_delivered"]), ["given"]);
    assert_eq!(facts(&["master_done"]), ["done"]);
    assert_eq!(facts(&["run_stop_requested"]), Vec::<String>::new());
    assert_eq!(store.history_fact_walk_archive_count(), opened, "no archive is opened");
  }

  /// A turn end is stamped before the control lock and appended under it, so another run's turn end can carry an
  /// older stamp than this run's start and land after this run's input. The read still finds the input.
  #[tokio::test]
  async fn a_late_turn_end_of_another_run_does_not_hide_the_run_s_input() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let id = create_node(&store, "turn-facts-late", None, TaskProfile::Manager).await.id;
    let append = async |event: Value| store.append_chat_event(&id, event).await.unwrap();
    let run: RunRecord =
      serde_json::from_value(json!({"id": "run-now", "session_id": id, "kind": "manager_turn",
      "started_at": "2026-12-03T00:00:00Z"}))
      .unwrap();
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, &id, run, None).await.unwrap();
    drop(guard);
    append(json!({"id": "given", "type": "input_delivered", "run_id": "run-now",
      "timestamp": "2026-12-03T00:01:00Z"}))
    .await;
    append(json!({"id": "late", "type": "master_done", "run_id": "run-earlier",
      "timestamp": "2026-12-02T00:00:00Z"}))
    .await;

    let given = store.run_turn_facts_sync(&id, "run-now", &["input_delivered"]).unwrap();
    let ids = given.iter().map(|event| event["id"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(ids, ["given"]);
  }
}
