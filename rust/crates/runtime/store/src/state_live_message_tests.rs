//! The message rows the live passes write: one case for each way a change names a row, and the work for one change.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;

use charliebot_state_db::{MessageRow, StateReader};
use tempfile::TempDir;

use super::*;
use crate::EmptyRuntimeEventHooks;
use crate::state_messages::work;
use crate::store::test_support::{make_test_store, open_test_store, write_manager_session};
use crate::test_doubles::blank_run_record;

const SESSION: &str = "s";

struct Live {
  home: TempDir,
  store: Store,
}

impl Live {
  fn new() -> Self {
    let (home, store) = make_test_store();
    write_manager_session(&store, SESSION);
    fs::create_dir_all(store.chat_events_path(SESSION).parent().unwrap()).unwrap();
    let live = Self { home, store };
    live.log(&[
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#
        .to_string(),
    ]);
    live.session_pass();
    live
  }

  fn log(&self, lines: &[String]) {
    let mut file = fs::OpenOptions::new()
      .create(true)
      .append(true)
      .open(self.store.chat_events_path(SESSION))
      .unwrap();
    for line in lines {
      writeln!(file, "{line}").unwrap();
    }
  }

  fn event(&self, id: &str, kind: &str, fields: &str) {
    let comma = if fields.is_empty() { "" } else { "," };
    self.log(&[format!(
      r#"{{"id":"{id}","type":"{kind}","actor":"user","timestamp":"2020-01-01T00:00:01Z"{comma}{fields}}}"#
    )]);
    self.session_pass();
  }

  fn message(&self, id: &str) {
    self.event(id, "user", r#""content":"made up""#);
  }

  fn session_pass(&self) {
    self.store.live_session_once(SESSION, false).unwrap();
  }

  /// Write the record of `run`, which binds `inputs` and was claimed at `minute`, and run its pass.
  fn run(&self, run: &str, inputs: &[&str], minute: u8) {
    let mut record = blank_run_record(SESSION, run);
    record.input_event_ids = inputs.iter().map(|id| id.to_string()).collect();
    record.claimed_at =
      Some(crate::metadata::UtcDateTime::parse(&format!("2020-01-01T00:{minute:02}:00Z")).unwrap());
    self.store.write_run_record(SESSION, &record).unwrap();
    self.store.live_run_once(SESSION, run).unwrap();
  }

  fn rows(&self) -> BTreeMap<String, MessageRow> {
    StateReader::open(self.home.path().join("state.sqlite3"))
      .unwrap()
      .session_messages(SESSION)
      .unwrap()
      .into_iter()
      .map(|row| (row.id.clone(), row))
      .collect()
  }

  fn row(&self, id: &str) -> MessageRow {
    self.rows().remove(id).expect("the row")
  }

  fn assert_rows_follow(&self) {
    let (stored, derived, _) = self.store.message_rows_for_test(SESSION).unwrap();
    assert_eq!(stored, derived);
  }
}

// The affected ids of the session pass.

#[test]
fn a_new_event_gets_its_row() {
  let live = Live::new();
  live.message("m");
  assert_eq!(live.row("m").state, "waiting");
  live.assert_rows_follow();
}

#[test]
fn a_named_input_is_read_again() {
  let live = Live::new();
  live.message("m");
  live.event("ack", "task_input_acknowledged", r#""input_ids":["m"]"#);
  live.event("d", "input_delivered", r#""input_event_id":"m","run_id":"r""#);
  assert_eq!(live.row("m").delivered_run.as_deref(), Some("r"));
  live.assert_rows_follow();
}

#[test]
fn the_inputs_of_a_named_run_are_read_again() {
  let live = Live::new();
  live.message("m");
  live.run("a", &["m"], 1);
  live.event("close", "task_closed", "");
  assert_eq!(live.row("m").run_id.as_deref(), Some("a"));
  live.event("stop", "run_stop_requested", r#""run_id":"a","request_id":"q""#);
  assert_eq!(live.row("m").run_id, None);
  live.assert_rows_follow();
}

#[test]
fn a_close_reads_the_waiting_rows_again() {
  let live = Live::new();
  live.message("m");
  live.event("close", "task_closed", "");
  assert_eq!(live.row("m").state, "passed_over");
  live.assert_rows_follow();
}

#[test]
fn an_import_makes_a_listed_input_wait_again() {
  let live = Live::new();
  live.message("m");
  live.event("close", "task_closed", "");
  live.event("import", "task_imported", r#""pending_inputs":[{"input_id":"m"}]"#);
  assert_eq!(live.row("m").state, "waiting");
  live.assert_rows_follow();
}

#[test]
fn a_reopen_after_a_clone_start_reads_the_candidates_again() {
  let live = Live::new();
  live.event("clone", "clone_start", "");
  live.message("m");
  assert_eq!(live.row("m").state, "passed_over");
  live.event("reopen", "task_reopened", "");
  assert_eq!(live.row("m").state, "waiting");
  live.assert_rows_follow();
}

// The run pass.

#[test]
fn a_newer_run_takes_an_input_and_an_older_one_does_not() {
  let live = Live::new();
  live.message("m");
  live.run("a", &["m"], 2);
  live.run("b", &["m"], 3);
  assert_eq!(live.row("m").run_id.as_deref(), Some("b"));
  live.run("old", &["m"], 1);
  assert_eq!(live.row("m").run_id.as_deref(), Some("b"));
  live.assert_rows_follow();
}

#[test]
fn a_holder_that_lets_go_leaves_the_input_to_another_run() {
  let live = Live::new();
  live.message("m");
  live.run("a", &["m"], 1);
  live.run("b", &["m"], 2);
  live.run("b", &[], 2);
  assert_eq!(live.row("m").run_id.as_deref(), Some("a"));
  live.assert_rows_follow();
}

#[test]
fn a_holder_whose_order_goes_down_yields_to_the_newer_run() {
  let live = Live::new();
  live.message("m");
  live.run("a", &["m"], 2);
  live.run("b", &["m"], 3);
  live.run("b", &["m"], 1);
  assert_eq!(live.row("m").run_id.as_deref(), Some("a"));
  live.assert_rows_follow();
}

#[test]
fn a_run_pass_keeps_the_signature_fitting() {
  let live = Live::new();
  live.message("m");
  live.run("a", &["m"], 1);
  let reader = StateReader::open(live.home.path().join("state.sqlite3")).unwrap();
  let session = reader.get_session(SESSION).unwrap().unwrap();
  let sig = session.msg_sig.as_deref().and_then(parse_message_sig).expect("a signature");
  assert_eq!(sig.marks, marks_hash(&session, &reader.session_runs(SESSION).unwrap()));
}

/// Run A fails with a message, its retry B takes it, and B is stopped before its launch.
#[test]
fn a_stopped_retry_leaves_the_message_to_the_failed_run() {
  let live = Live::new();
  live.message("m");
  live.run("a", &["m"], 1);
  live.event("fail", "run_finished", r#""run_id":"a","outcome":"failed""#);
  live.run("b", &["m"], 2);
  assert_eq!(live.row("m").run_id.as_deref(), Some("b"));
  live.event("stop", "run_stop_requested", r#""run_id":"b","request_id":"q""#);
  assert_eq!(live.row("m").run_id.as_deref(), Some("a"));
  live.assert_rows_follow();
}

/// A whole note stands for run records that no run pass will see.
#[test]
fn a_whole_pass_takes_the_holder_from_the_run_records_on_disk() {
  let live = Live::new();
  live.message("m");
  let mut record = blank_run_record(SESSION, "a");
  record.input_event_ids = vec!["m".to_string()];
  live.store.write_run_record(SESSION, &record).unwrap();
  // A session pass covers the finish while the run has no row yet.
  live.event("end", "run_finished", r#""run_id":"a","outcome":"success","input_event_ids":["m"]"#);
  live.store.live_session_once(SESSION, true).unwrap();
  assert_eq!(live.row("m").run_id.as_deref(), Some("a"));
  live.assert_rows_follow();
}

#[test]
fn state_check_names_a_message_whose_live_write_failed() {
  let live = Live::new();
  live.store.sync_state(|| false).unwrap();
  rusqlite::Connection::open(live.home.path().join("state.sqlite3"))
    .unwrap()
    .execute_batch(
      "CREATE TRIGGER planted BEFORE INSERT ON message BEGIN SELECT RAISE(ABORT, 'planted'); END",
    )
    .unwrap();
  live.message("lost");
  let reader = StateReader::open(live.home.path().join("state.sqlite3")).unwrap();
  let report = live.store.walk_state(&reader, None, || false).unwrap();
  assert!(
    report.differences.iter().any(|line| line == "message lost row=false file=true"),
    "{:?}",
    report.differences
  );
}

/// The work of one new message and of one changed run record, after `old` handled messages.
fn work_after(old: usize) -> (work::Work, work::Work) {
  let live = Live::new();
  let ids: Vec<String> = (0..old).map(|index| format!("old-{index}")).collect();
  let mut lines: Vec<String> = ids
    .iter()
    .map(|id| format!(r#"{{"id":"{id}","type":"user","content":"made up","actor":"user"}}"#))
    .collect();
  lines.push(
    serde_json::json!({"id": "ack", "type": "task_input_acknowledged", "input_ids": ids})
      .to_string(),
  );
  live.log(&lines);
  live.session_pass();
  // A cold read writes the checkpoint, so each measured store reads the history from it.
  let cold = || open_test_store(live.home.path(), Arc::new(EmptyRuntimeEventHooks)).unwrap();
  cold().node_state(SESSION).unwrap();

  live.log(&[r#"{"id":"new","type":"user","content":"made up","actor":"user"}"#.to_string()]);
  let store = cold();
  work::take();
  store.live_session_once(SESSION, false).unwrap();
  let message = work::take();

  let mut record = blank_run_record(SESSION, "a");
  record.input_event_ids = vec!["new".to_string()];
  let store = cold();
  store.write_run_record(SESSION, &record).unwrap();
  work::take();
  store.live_run_once(SESSION, "a").unwrap();
  (message, work::take())
}

fn assert_work_does_not_grow_to(old: usize) {
  let few = work_after(50);
  assert_eq!(few.0.rows_written, 1);
  assert_eq!(few.1.rows_written, 1);
  assert_eq!(few, work_after(old));
}

#[test]
fn the_work_for_one_change_does_not_grow_with_old_messages() {
  assert_work_does_not_grow_to(1_000);
}

/// A longer history than the unit-test time limit allows.
#[test]
#[ignore = "integration"]
fn the_work_for_one_change_does_not_grow_with_many_old_messages() {
  assert_work_does_not_grow_to(5_000);
}
