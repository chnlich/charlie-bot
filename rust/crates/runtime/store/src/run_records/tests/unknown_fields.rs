use super::*;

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

  // The known fields round-trip through a write and a second read; the unknown fields are not written back.
  let written = run_record_text(&record);
  let written_path = path.with_file_name("metadata-roundtrip.json");
  std::fs::write(&written_path, &written).unwrap();
  assert_eq!(read_run_record_file(&written_path).unwrap(), record);
  let written_value: Value = serde_json::from_str(&written).unwrap();
  assert!(written_value.get("future_field").is_none());
  assert!(written_value["sequence_ref"].get("future_nested").is_none());
}
