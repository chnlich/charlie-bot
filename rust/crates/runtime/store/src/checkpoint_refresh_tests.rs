//! Tests of the checkpoint's resumed tail, its refresh and the sweep that refreshes due checkpoints.

use std::io::Write;
use std::path::Path;

use charliebot_core::event_types;
use serde_json::{Value, json};

use crate::Store;
use crate::event_types::FileIdentity;
use crate::ndjson;
use crate::store::test_support::make_test_store;

fn event_lines(events: impl IntoIterator<Item = Value>) -> Vec<u8> {
  let mut bytes = Vec::new();
  for event in events {
    bytes.extend_from_slice(event.to_string().as_bytes());
    bytes.push(b'\n');
  }
  bytes
}

/// Write the synthetic session's log as exactly these events.
fn write_log(store: &Store, events: impl IntoIterator<Item = Value>) {
  let path = store.chat_events_path("synthetic");
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(path, event_lines(events)).unwrap();
}

/// Append these events to the synthetic session's log, and return the bytes appended.
fn append_log(store: &Store, events: impl IntoIterator<Item = Value>) -> u64 {
  let bytes = event_lines(events);
  let mut log =
    std::fs::OpenOptions::new().append(true).open(store.chat_events_path("synthetic")).unwrap();
  log.write_all(&bytes).unwrap();
  bytes.len() as u64
}

/// The number that a checkpoint file's header names under `field`.
fn header_u64(path: &Path, field: &str) -> u64 {
  let bytes = std::fs::read(path).unwrap();
  let header_end = bytes.iter().position(|byte| *byte == b'\n').unwrap();
  let header: Value = serde_json::from_slice(&bytes[..header_end]).unwrap();
  header[field].as_u64().unwrap()
}

/// A boot folds a tail of any size past its checkpoint's offset. It reads only the tail's bytes, and it leaves the
/// checkpoint file as it is.
#[test]
fn a_boot_folds_a_tail_of_any_size_and_reads_only_its_bytes() {
  let (_home, store) = make_test_store();
  write_log(&store, [json!({"id": "ask", "type": "user", "content": "first"})]);
  store.scan_live_facts("synthetic").unwrap().expect("nothing writes during the scan");
  let checkpoint = store.fact_checkpoint_path("synthetic");
  let before = std::fs::read(&checkpoint).unwrap();

  // A tail of 200 KiB is far larger than the checkpoint that covers the one event before it.
  let tail =
    append_log(&store, [json!({"id": "big", "type": "user", "content": "x".repeat(200 << 10)})]);
  let resumed =
    store.scan_live_facts("synthetic").unwrap().expect("nothing writes during the scan");
  assert_eq!(resumed.read_bytes(), tail, "the resumed scan reads only the appended bytes");
  assert!(resumed.checkpoint_bytes() > 0, "the resumed scan reads its checkpoint");
  assert_eq!(
    std::fs::read(&checkpoint).unwrap(),
    before,
    "the boot leaves the checkpoint file as it is"
  );
}

/// A refresh writes the file that a full scan writes over the same history, byte for byte. The tail repeats an id the
/// prefix holds and holds an id-less event, so the table's first-occurrence rule is exercised.
#[test]
fn a_refreshed_checkpoint_is_the_file_a_full_scan_writes_over_the_same_history() {
  let (_home, store) = make_test_store();
  write_log(
    &store,
    [
      json!({"id": "ask", "type": "user", "content": "first"}),
      json!({"id": "start", "type": "run_started", "run_id": "run-1"}),
    ],
  );
  store.scan_live_facts("synthetic").unwrap().expect("nothing writes during the scan");

  append_log(
    &store,
    [
      json!({"id": "ask", "type": "user", "content": "repeated"}),
      json!({"type": "tool_use", "name": "without-an-id"}),
      json!({
        "id": "finish",
        "type": "run_finished",
        "run_id": "run-1",
        "outcome": "success",
        "input_event_ids": ["ask"]
      }),
    ],
  );
  let path = store.chat_events_path("synthetic");
  let identity = FileIdentity::read(&path).unwrap().expect("the log exists");
  let archived = store.read_archive_offset("synthetic").unwrap();
  let marks = store.archive_marks("synthetic").unwrap();
  let refreshed = store
    .scan_from_checkpoint("synthetic", &path, identity, archived, marks, Some(1))
    .unwrap()
    .expect("the checkpoint covers the log");
  assert!(refreshed.checkpoint_persisted());
  let refreshed_bytes = std::fs::read(store.fact_checkpoint_path("synthetic")).unwrap();
  assert_eq!(header_u64(&store.fact_checkpoint_path("synthetic"), "covered"), 5);

  std::fs::remove_file(store.fact_checkpoint_path("synthetic")).unwrap();
  store.scan_live_facts("synthetic").unwrap().expect("nothing writes during the scan");
  let full_bytes = std::fs::read(store.fact_checkpoint_path("synthetic")).unwrap();
  assert!(refreshed_bytes == full_bytes, "the refreshed checkpoint is the file a full scan writes");
}

/// The sweep rewrites a session whose tail reaches its bound. A session without a checkpoint is left to its cold read.
#[test]
fn a_sweep_refreshes_a_due_checkpoint_and_never_scans_a_session_without_one() {
  let (_home, store) = make_test_store();
  write_log(&store, [json!({"id": "ask", "type": "user", "content": "first"})]);
  store.scan_live_facts("synthetic").unwrap().expect("nothing writes during the scan");
  let uncovered = store.chat_events_path("uncovered");
  std::fs::create_dir_all(uncovered.parent().unwrap()).unwrap();
  std::fs::write(&uncovered, event_lines([json!({"id": "other", "type": "user"})])).unwrap();
  append_log(&store, [json!({"id": "second", "type": "user", "content": "more"})]);

  store.refresh_due_checkpoints(u64::MAX).unwrap();
  assert_eq!(
    header_u64(&store.fact_checkpoint_path("synthetic"), "covered"),
    1,
    "a tail below the bound is left"
  );

  store.refresh_due_checkpoints(1).unwrap();
  assert_eq!(
    header_u64(&store.fact_checkpoint_path("synthetic"), "covered"),
    2,
    "a due tail is folded into the checkpoint"
  );
  assert!(
    !store.fact_checkpoint_path("uncovered").exists(),
    "a session without a checkpoint is left to its cold read"
  );
}

/// A tail with a TaskImported event looks up its pending ids through the table. It parses those ids' lines and no other
/// line of the checkpoint's index, and it lists the same candidates that a full scan lists.
#[test]
fn a_task_imported_tail_parses_only_the_lines_of_its_pending_ids() {
  let (_home, store) = make_test_store();
  let prefix: Vec<Value> = (0..300)
    .map(|index| json!({"id": format!("e{index}"), "type": "user", "content": "chat"}))
    .collect();
  write_log(&store, prefix);
  store.scan_live_facts("synthetic").unwrap().expect("nothing writes during the scan");

  append_log(
    &store,
    [json!({
      "id": "import",
      "type": event_types::TASK_IMPORTED,
      "pending_inputs": [{"input_id": "e7"}, {"input_id": "e250"}],
    })],
  );
  ndjson::reset_line_parses();
  let resumed =
    store.scan_live_facts("synthetic").unwrap().expect("nothing writes during the scan");
  let parsed = ndjson::line_parses();
  assert!(
    parsed <= 4,
    "the scan parsed {parsed} lines; a TaskImported tail parses its tail and its two pending lines"
  );

  let candidates: Vec<String> = resumed
    .facts()
    .task()
    .unwrap()
    .input_candidates
    .iter()
    .map(|event| event.to_value()["id"].as_str().unwrap().to_string())
    .collect();
  assert_eq!(candidates, ["e7", "e250"]);
}

/// A covered boot over a checkpoint with a large event index reads no log byte and parses no index line. The index
/// section and its table stay unread until a reader asks for an event by reference.
#[test]
fn a_covered_boot_leaves_a_large_event_index_unread() {
  let (_home, store) = make_test_store();
  let prefix: Vec<Value> = (0..300)
    .map(|index| json!({"id": format!("e{index}"), "type": "user", "content": "chat ".repeat(400)}))
    .collect();
  write_log(&store, prefix);
  store.scan_live_facts("synthetic").unwrap().expect("nothing writes during the scan");
  let checkpoint = store.fact_checkpoint_path("synthetic");
  assert!(
    header_u64(&checkpoint, "index_bytes") > 256 << 10,
    "the checkpoint holds a large event index"
  );
  let before = std::fs::read(&checkpoint).unwrap();

  ndjson::reset_line_parses();
  let booted = store.scan_live_facts("synthetic").unwrap().expect("nothing writes during the scan");
  assert_eq!(booted.read_bytes(), 0, "a covered log with no tail reads no log byte");
  assert_eq!(ndjson::line_parses(), 0, "the boot parses no index line");
  assert_eq!(
    std::fs::read(&checkpoint).unwrap(),
    before,
    "the boot leaves the checkpoint file as it is"
  );
}
