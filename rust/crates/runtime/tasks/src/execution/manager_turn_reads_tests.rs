//! The run records that a continued manager turn reads.

use std::fs;
use std::fs::File;
use std::time::Duration;
use std::time::SystemTime;

use charliebot_core::config::BackendOption;
use charliebot_store::metadata::UtcDateTime;
use serde_json::json;

use super::launch_timing::LaunchTimer;
use super::support::manager_run_record;
use crate::prompts::PromptSnapshot;
use crate::test_fixtures;
use crate::test_support::task_runtime_over;

#[tokio::test]
async fn a_continued_manager_turn_reads_only_the_newest_of_many_past_runs() {
  let home = tempfile::tempdir().unwrap();
  let features =
    test_fixtures::claude_features(&home.path().join("home"), &test_fixtures::claude_config(None));
  let tasks = task_runtime_over(features);
  let features = &tasks.features;
  let meta = test_fixtures::manager_session(
    features,
    "dispatch-many-runs",
    "fable",
    None,
    "claude-dispatch",
  )
  .await;
  let option = BackendOption {
    id: "fable".to_string(),
    label: "Fable".to_string(),
    model: "claude-fable-5-1".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "cc-claude".to_string(),
    type_fields: Default::default(),
    visible: true,
    manager_turns_only: false,
  };
  let past = UtcDateTime::parse("2025-01-01T00:00:00Z").unwrap();
  let written =
    SystemTime::UNIX_EPOCH + Duration::from_secs(past.into_inner().unix_timestamp() as u64);
  let guard = features.store.control_lock().await;
  for index in 0..40 {
    let id = format!("past-run-{index}");
    let mut run = manager_run_record(&meta.id, &id, "fable", None);
    run.started_at = Some(past);
    run.ended_at = Some(past);
    features.store.register_run_locked(&guard, &meta.id, run, None).await.unwrap();
    let path = features.store.run_metadata_path(&meta.id, &id);
    File::options().write(true).open(path).unwrap().set_modified(written).unwrap();
  }
  guard.release().await.unwrap();
  for index in 0..40 {
    features
      .store
      .append_chat_event(
        &meta.id,
        json!({"type": "run_finished", "run_id": format!("past-run-{index}"), "outcome": "success"}),
      )
      .await
      .unwrap();
  }
  // The conversation that the measured turn continues, and its one turn.
  features.store.persist_cc_session_id(&meta.id, "native-conversation", None).await.unwrap();
  let snapshot = PromptSnapshot::default();
  features
    .store
    .record_native_anchor_with_reset(
      &meta.id,
      &snapshot.prompt_hash(),
      &option.id,
      Some(&option.model),
      false,
    )
    .await
    .unwrap();
  let mut previous = manager_run_record(&meta.id, "previous-run", "fable", None);
  previous.started_at = Some(UtcDateTime::now());
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, &meta.id, previous, None).await.unwrap();
  guard.release().await.unwrap();
  features
    .store
    .append_chat_event(&meta.id, json!({"id":"input", "type":"user", "content":"Go on"}))
    .await
    .unwrap();
  let mut run = manager_run_record(&meta.id, "measured-run", "fable", None);
  run.input_event_ids = vec!["input".to_string()];
  let run_dir = features.store.run_dir(&meta.id, &run.id);
  fs::write(&run_dir, "the test stops before starting a backend").unwrap();
  let config = features.config.get().unwrap();
  let before = features.store.run_record_read_count();

  tasks
    .adapter
    .execute_manager_turn(&config, &meta, &run, &option, &snapshot, &mut LaunchTimer::start())
    .await
    .expect_err("the occupied run path stops the test before it starts a backend");

  let reads = features.store.run_record_read_count() - before;
  assert!(reads <= 4, "the turn read {reads} run records of 41");
}
