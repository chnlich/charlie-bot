//! The continuation of an outside stop (`outside_stop.rs`) for a sequence run that persisted no
//! launch text. The continuation takes its text from the stopped run, so the refusal happens before
//! the retry record is written.

use charliebot_store::run_records::{RunRecord, SequenceRef};

use crate::test_fixtures;

const STOPPED_RUN: &str = "run-sequence";

/// A sequence run that an outside stop ended, with no launch text on record: its continuation
/// starts no record.
#[tokio::test]
async fn a_sequence_run_with_no_launch_text_writes_no_continuation_record() {
  let home = tempfile::tempdir().expect("temporary directory is available");
  let login = home.path().join("login");
  test_fixtures::write_login(&login);
  let tasks = test_fixtures::claude_tasks(
    &home.path().join("home"),
    &test_fixtures::claude_config(Some(login.as_path())),
  );
  let meta = test_fixtures::manager_session(
    &tasks.features,
    "outside-stop-no-launch-text",
    "fable",
    None,
    "claude-outside",
  )
  .await;
  let stopped = RunRecord {
    sequence_ref: Some(SequenceRef {
      kind: "improve".to_string(),
      owner_ref: "improve:synthetic".to_string(),
      position: 0,
    }),
    ..super::worker_run_record(&meta.id, STOPPED_RUN, "fable", None)
  };
  let store = &tasks.features.store;
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &meta.id, stopped.clone(), None).await.unwrap();
  drop(guard);

  let result = tasks.adapter.continue_outside_stop(&meta, &stopped).await;

  assert!(result.is_err(), "a sequence run with no launch text has no text to continue with");
  let runs = store.list_run_records_sync(&meta.id).unwrap();
  assert!(
    runs.iter().all(|run| run.retry_of_run_id.is_none()),
    "no continuation record remains beside the stopped run"
  );
}
