//! The live writer's treatment of a run record that cannot be parsed: the note goes back on a wait that grows to ten
//! minutes instead of retrying every second, the operator gets one report through the once-per-fault path, other
//! sessions and runs are not held up, and a repaired file lands its row within two seconds.

use std::fs;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use charliebot_state_db::StateReader;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::error::TryRecvError;

use crate::Store;
use crate::run_records::run_record_text;
use crate::store::test_support::{make_test_store, wait_until, write_manager_session};
use crate::test_doubles::blank_run_record;

/// How long the test gives the repaired row to land.
const REPAIR_DEADLINE: Duration = Duration::from_secs(2);

/// The row of run `run` of session `id`, or `None`.
fn run_doc(reader: &StateReader, id: &str, run: &str) -> Option<String> {
  reader.get_run(id, run).ok().flatten().map(|row| row.doc)
}

/// The first fault report, within ten seconds.
fn loop_until_report(faults: &mut UnboundedReceiver<String>) -> String {
  let deadline = Instant::now() + Duration::from_secs(10);
  loop {
    match faults.try_recv() {
      Ok(text) => return text,
      Err(TryRecvError::Empty) => {
        assert!(Instant::now() < deadline, "no fault report arrived");
        thread::sleep(Duration::from_millis(10));
      }
      Err(error) => panic!("the fault channel closed: {error}"),
    }
  }
}

/// The wait of run `run`'s held note, once the note has gone back: the fault report reaches the test first.
fn held_note_wait(store: &Store, id: &str, run: &str) -> Duration {
  wait_until("the held note", || store.state_live.held_run_not_before(id, run).is_some());
  store
    .state_live
    .held_run_not_before(id, run)
    .expect("the note is held")
    .saturating_duration_since(Instant::now())
}

#[test]
fn an_unreadable_run_record_backs_off_reports_once_and_repairs() {
  let (home, store) = make_test_store();
  let store = Arc::new(store);
  write_manager_session(&store, "damaged");
  write_manager_session(&store, "other");
  let damaged = blank_run_record("damaged", "run-1");
  let other = blank_run_record("other", "run-1");
  store.write_run_record("damaged", &damaged).unwrap();
  store.write_run_record("other", &other).unwrap();
  store.start_state_live();
  let mut faults = store.take_state_fault_receiver().expect("the fault channel");
  let db_path = home.path().join(charliebot_state_db::FILE_NAME);
  wait_until("the state database", || db_path.try_exists().unwrap_or(false));
  let reader = StateReader::open(&db_path).expect("the state database reads");
  wait_until("both run rows", || {
    run_doc(&reader, "damaged", "run-1").is_some() && run_doc(&reader, "other", "run-1").is_some()
  });

  // Damage the record outside the store, then note it the way the next write of it would.
  let record_path = store.run_metadata_path("damaged", "run-1");
  fs::write(&record_path, "{ this is not a run record").unwrap();
  store.note_state_run("damaged", "run-1");

  // The operator gets one report through the once-per-fault path.
  let report = loop_until_report(&mut faults);
  assert!(report.contains("run-1"), "the report names the run: {report}");

  // The note went back on the first backoff wait, so the first minute holds at most three reads of the file.
  let wait = held_note_wait(&store, "damaged", "run-1");
  assert!(
    wait > Duration::from_secs(20) && wait <= Duration::from_secs(30),
    "the first backoff waits half a minute: {wait:?}"
  );

  // Another session's run keeps its row current while the damaged one waits.
  let mut moved = blank_run_record("other", "run-1");
  moved.error = Some("synthetic probe".to_string());
  let moved_text = run_record_text(&moved);
  store.write_run_record("other", &moved).unwrap();
  wait_until("the other row follows", || {
    run_doc(&reader, "other", "run-1").is_some_and(|doc| doc == moved_text)
  });

  // The damaged row still holds the record's last good text.
  assert_eq!(
    run_doc(&reader, "damaged", "run-1").as_deref(),
    Some(run_record_text(&damaged).as_str())
  );

  // A repaired file lands its row within two seconds.
  let mut fixed = blank_run_record("damaged", "run-1");
  fixed.error = Some("synthetic repair".to_string());
  let fixed_text = run_record_text(&fixed);
  // Nothing notes the repair: it is made outside the store, as by hand.
  fs::write(&record_path, &fixed_text).unwrap();
  let start = Instant::now();
  wait_until("the repaired row", || {
    run_doc(&reader, "damaged", "run-1").is_some_and(|doc| doc == fixed_text)
  });
  assert!(
    start.elapsed() < REPAIR_DEADLINE,
    "the repaired row took {:?}, over {REPAIR_DEADLINE:?}",
    start.elapsed()
  );
  assert!(faults.try_recv().is_err(), "no second fault report");

  store.stop_state_live();
}

#[test]
fn a_run_record_that_is_not_utf8_backs_off_and_is_reported() {
  let (home, store) = make_test_store();
  let store = Arc::new(store);
  write_manager_session(&store, "damaged");
  store.write_run_record("damaged", &blank_run_record("damaged", "run-1")).unwrap();
  store.start_state_live();
  let mut faults = store.take_state_fault_receiver().expect("the fault channel");
  let db_path = home.path().join(charliebot_state_db::FILE_NAME);
  wait_until("the state database", || db_path.try_exists().unwrap_or(false));
  let reader = StateReader::open(&db_path).expect("the state database reads");
  wait_until("the run row", || run_doc(&reader, "damaged", "run-1").is_some());

  fs::write(store.run_metadata_path("damaged", "run-1"), b"{\"id\": \"\xff\"}").unwrap();
  store.note_state_run("damaged", "run-1");

  let report = loop_until_report(&mut faults);
  assert!(report.contains("run-1"), "the report names the run: {report}");
  let wait = held_note_wait(&store, "damaged", "run-1");
  assert!(wait > Duration::from_secs(20), "the first backoff waits half a minute: {wait:?}");

  store.stop_state_live();
}
