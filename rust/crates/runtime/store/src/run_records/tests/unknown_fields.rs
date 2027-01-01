use super::*;

/// The fields a newer release wrote into a run's metadata file: one scalar and one object, as that release's reader
/// kept them for the fields this release does not know.
const FUTURE_SCALAR: &str = "future_scalar";
const FUTURE_OBJECT: &str = "future_object";

fn future_fields() -> [(&'static str, Value); 2] {
  [(FUTURE_SCALAR, json!(7)), (FUTURE_OBJECT, json!({"nested": [1, "two"]}))]
}

/// Write `fields` into the run's metadata file the way a newer release's writer left them.
fn seed_future_fields(store: &Store, session_id: &str, run_id: &str) {
  let path = store.run_metadata_path(session_id, run_id);
  let mut record: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
  for (name, value) in future_fields() {
    record[name] = value;
  }
  std::fs::write(&path, serde_json::to_string_pretty(&record).unwrap()).unwrap();
}

/// The run's metadata file still holds each field a newer release wrote, with its value.
fn assert_future_fields_kept(store: &Store, session_id: &str, run_id: &str) {
  let path = store.run_metadata_path(session_id, run_id);
  let record: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
  for (name, value) in future_fields() {
    assert_eq!(record[name], value, "{name} stands in the file");
  }
}

fn queued_run() -> RunRecord {
  serde_json::from_value(json!({
    "id": "run-a", "session_id": "session-a", "kind": "work",
  }))
  .unwrap()
}

#[test]
fn a_run_record_with_fields_a_newer_release_wrote_still_reads() {
  // A release that adds a record field writes it into live runs' metadata.json; a rolled-back reader of the file
  // must not refuse it, or every read of the run fails.
  let (_dir, path) = run_metadata_with(
    br#"{"id":"run-a","session_id":"session-a",
        "sequence_ref":{"kind":"cron","owner_ref":"task-1","position":3,"future_nested":1},
        "future_field":{"nested":true}}"#,
  );
  let record = read_run_record_file(&path).unwrap();
  assert_eq!(record.id, "run-a");
  assert_eq!(
    record.sequence_ref,
    Some(SequenceRef { kind: "cron".to_string(), owner_ref: "task-1".to_string(), position: 3 })
  );
  assert_eq!(
    record.extra.get("future_field"),
    Some(&json!({"nested": true})),
    "the field this release does not know is kept with its value"
  );

  // The known fields and the kept fields round-trip through a write and a second read; a field nested inside a
  // known object is not this release's to keep.
  let written = run_record_text(&record);
  let written_path = path.with_file_name("metadata-roundtrip.json");
  std::fs::write(&written_path, &written).unwrap();
  assert_eq!(read_run_record_file(&written_path).unwrap(), record);
  let written_value: Value = serde_json::from_str(&written).unwrap();
  assert_eq!(written_value["future_field"], json!({"nested": true}));
  assert!(written_value["sequence_ref"].get("future_nested").is_none());
}

#[test]
fn a_run_record_with_a_wrong_typed_known_field_is_still_refused() {
  // Keeping the unknown fields does not loosen the known ones: a field this release declares keeps its type check.
  let (_dir, path) = run_metadata_with(
    br#"{"id":"run-a","session_id":"session-a","pid":"not-a-number","future_field":1}"#,
  );
  assert!(read_run_record_file(&path).is_err());
}

#[tokio::test]
async fn a_run_record_keeps_the_fields_it_does_not_know_through_claim_launch_end_and_stop() {
  let (_home, store) = make_test_store();
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, "session-a", queued_run(), None).await.unwrap();
  seed_future_fields(&store, "session-a", "run-a");

  // Each transition reads the record, changes it and writes it back; the fields a newer release wrote stand.
  store.claim_input_events_locked(&guard, "session-a", "run-a", &["input-a".to_string()]).unwrap();
  assert_future_fields_kept(&store, "session-a", "run-a");

  drop(guard);
  store.record_launch("session-a", "run-a", 999_999, "1-1").await.unwrap();
  assert_future_fields_kept(&store, "session-a", "run-a");

  // The stop request ends the live run through the stop path: the dead pid answers Exited and the
  // Interrupted finish rewrites the record.
  let stopped = store.request_stop("session-a", "run-a", "synthetic stop").await.unwrap();
  assert_eq!(stopped.outcome, Some(RunOutcomeKind::Interrupted));
  assert_future_fields_kept(&store, "session-a", "run-a");
}

#[tokio::test]
async fn a_retry_of_a_run_with_unknown_fields_carries_none_of_them() {
  let (_home, store) = make_test_store();
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, "session-a", queued_run(), None).await.unwrap();
  seed_future_fields(&store, "session-a", "run-a");

  let retried = store
    .create_retry_run_locked(
      &guard,
      "session-a",
      "retry-request",
      "run-a",
      None,
      RetryRunFields {
        kind: RunKind::Work,
        backend: None,
        model: None,
        repo_path: None,
        base_branch: None,
        branch_name: None,
        worktree_path: None,
        work_commits: None,
        review_start_sha: None,
        sequence_ref: None,
        review_of_run_id: None,
        input_event_ids: Vec::new(),
      },
    )
    .await
    .unwrap();
  assert!(retried.extra.is_empty());
  let record: Value = serde_json::from_str(
    &std::fs::read_to_string(store.run_metadata_path("session-a", &retried.id)).unwrap(),
  )
  .unwrap();
  for (name, _) in future_fields() {
    assert!(record.get(name).is_none(), "{name} belongs to the run that carried it");
  }
  assert_future_fields_kept(&store, "session-a", "run-a");
}
