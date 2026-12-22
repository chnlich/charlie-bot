use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, mpsc};

use charliebot_core::parallel_walk;
use charliebot_core::test_support::LogCapture;
use serde_json::{Value, json};

use crate::Store;
use crate::scanned_facts::ScannedLiveFacts;
use crate::store::test_support::make_test_store;

/// Write `events` as the session's live log, the way a session's chat appends them.
fn write_log(store: &Store, session_id: &str, events: impl IntoIterator<Item = Value>) {
  let path = store.chat_events_path(session_id);
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  let mut lines = Vec::new();
  for event in events {
    serde_json::to_writer(&mut lines, &event).unwrap();
    lines.push(b'\n');
  }
  std::fs::write(path, lines).unwrap();
}

fn append_log(store: &Store, session_id: &str, events: impl IntoIterator<Item = Value>) {
  let mut file =
    std::fs::OpenOptions::new().append(true).open(store.chat_events_path(session_id)).unwrap();
  for event in events {
    writeln!(file, "{event}").unwrap();
  }
}

/// A session's log of one task and its messages: the facts a scan folds, which differ by session.
fn session_events(index: usize) -> Vec<Value> {
  vec![
    json!({"id": format!("created-{index}"), "type": "task_created", "actor": "user"}),
    json!({"id": format!("ask-{index}"), "type": "user", "content": format!("message {index}")}),
  ]
}

/// The task fold a scan answers, as text. Hash-backed collections are sorted first, because their `Debug` order differs
/// between runs.
fn facts_answer(scan: &ScannedLiveFacts) -> String {
  let facts = scan.facts();
  let task = facts.task().expect("the task facts fold");
  let mut outcomes: Vec<_> = task.run_outcomes.iter().collect();
  outcomes.sort();
  let mut confirmed: Vec<_> = task.confirmed_input_ids.iter().collect();
  confirmed.sort();
  format!(
    "{:?} boundary={:?}/{} outcomes={outcomes:?} confirmed={confirmed:?}",
    task.task_state, task.boundary_index, task.boundary_open
  )
}

/// What a scan answers: its task fold and the bytes it read.
fn answer(scan: &ScannedLiveFacts) -> String {
  format!("{} read={}", facts_answer(scan), scan.read_bytes())
}

/// A reader of a log that a scan is reading joins that scan: one scan runs, the reader reads nothing, and both answer the
/// same facts.
#[test]
fn a_reader_of_a_running_scan_joins_it_and_reads_nothing() {
  let (_home, store) = make_test_store();
  write_log(&store, "synthetic", session_events(0));
  let (started_tx, started_rx) = mpsc::channel();
  let (release_tx, release_rx) = mpsc::channel::<()>();
  // The gate holds only the first leader's scan open: a second leader would find the gate taken and run on.
  let gate = Mutex::new(Some(release_rx));
  *store.scan_flights.leader_hook.lock().unwrap() = Some(Arc::new(move || {
    if let Some(release) = gate.lock().unwrap().take() {
      started_tx.send(()).unwrap();
      release.recv().unwrap();
    }
  }));

  let (leader, reader) = std::thread::scope(|scope| {
    let leader = scope.spawn(|| store.scan_live_facts("synthetic"));
    started_rx.recv().unwrap();
    let reader = scope.spawn(|| store.scan_live_facts("synthetic"));
    while store.scan_flights.readers_found_flight.load(Ordering::Acquire) == 0 {
      std::thread::yield_now();
    }
    release_tx.send(()).unwrap();
    (leader.join().unwrap(), reader.join().unwrap())
  });

  assert_eq!(store.scan_flights.leaders.load(Ordering::Acquire), 1, "one scan of the log ran");
  let leader = leader.unwrap().expect("the leader's log is present");
  let reader = reader.unwrap().expect("the reader's log is present");
  assert!(leader.read_bytes() > 0, "the leader read the log");
  assert_eq!(reader.read_bytes(), 0, "the reader joined the leader's scan and read nothing");
  assert_eq!(facts_answer(&reader), facts_answer(&leader));
}

/// A reader whose log grew after the running scan read it does not join that scan. It waits for the scan to end and
/// then scans the grown log, so each answer covers its own history.
#[test]
fn a_reader_of_a_grown_log_scans_its_own_history_after_the_running_scan() {
  let (_home, store) = make_test_store();
  write_log(&store, "synthetic", session_events(0));
  let (started_tx, started_rx) = mpsc::channel();
  let (release_tx, release_rx) = mpsc::channel::<()>();
  let gate = Mutex::new(Some(release_rx));
  *store.scan_flights.leader_hook.lock().unwrap() = Some(Arc::new(move || {
    if let Some(release) = gate.lock().unwrap().take() {
      started_tx.send(()).unwrap();
      release.recv().unwrap();
    }
  }));

  let (leader, reader) = std::thread::scope(|scope| {
    let leader = scope.spawn(|| store.scan_live_facts("synthetic"));
    started_rx.recv().unwrap();
    append_log(
      &store,
      "synthetic",
      [json!({"id": "ask-late", "type": "user", "content": "appended"})],
    );
    let reader = scope.spawn(|| store.scan_live_facts("synthetic"));
    while store.scan_flights.readers_found_flight.load(Ordering::Acquire) == 0 {
      std::thread::yield_now();
    }
    release_tx.send(()).unwrap();
    (leader.join().unwrap(), reader.join().unwrap())
  });

  assert_eq!(
    store.scan_flights.leaders.load(Ordering::Acquire),
    2,
    "the grown log is scanned on its own"
  );
  let leader = leader.unwrap().expect("the leader's log is present");
  let reader = reader.unwrap().expect("the reader's log is present");
  let grown = std::fs::metadata(store.chat_events_path("synthetic")).unwrap().len();
  assert_eq!(
    reader.read_bytes(),
    grown - leader.read_bytes(),
    "the reader folds the bytes the running scan did not cover"
  );
}

/// Sessions past the walk's batch floor, each with no checkpoint, scanned by the bounded parallel walk as the pre-port
/// walk scans them. The walk's answers are the answers of the same scans run one after another.
#[test]
fn the_parallel_walk_of_distinct_logs_answers_what_serial_scans_answer() {
  let count = parallel_walk::MIN_ITEMS + 16;
  let sessions: Vec<String> = (0..count).map(|index| format!("session-{index:03}")).collect();
  let (_walk_home, walk_store) = make_test_store();
  let (_serial_home, serial_store) = make_test_store();
  for (index, session) in sessions.iter().enumerate() {
    write_log(&walk_store, session, session_events(index));
    write_log(&serial_store, session, session_events(index));
  }

  // The costs reverse the sessions' order, so the walk claims the last session first.
  let costs: Vec<u64> = (0..count as u64).rev().collect();
  let walk = parallel_walk::map_until_costliest_first(&sessions, &costs, &|| false, |session| {
    answer(&walk_store.scan_live_facts(session).unwrap().expect("the log is present"))
  })
  .expect("a walk without a stop request maps every session");
  let serial: Vec<String> = sessions
    .iter()
    .map(|session| {
      answer(&serial_store.scan_live_facts(session).unwrap().expect("the log is present"))
    })
    .collect();

  assert_eq!(walk, serial);
  assert_eq!(walk_store.scan_flights.leaders.load(Ordering::Acquire), sessions.len());
}

/// A scan whose task facts fail cannot store a checkpoint. The scan still answers, and it logs the one reason, with no
/// checkpoint file left behind.
#[test]
fn a_scan_whose_task_facts_fail_logs_one_reason_and_writes_no_checkpoint() {
  let (_home, store) = make_test_store();
  let mut events = session_events(0);
  events.push(json!({"id": "import", "type": "task_imported", "pending_inputs": "malformed"}));
  write_log(&store, "synthetic", events);
  let log = LogCapture::default();
  let _capture = log.install();

  let scan = store.scan_live_facts("synthetic").unwrap().expect("the log is present");

  assert!(scan.facts().task().is_err(), "the malformed task fact fails the task fold");
  assert!(!scan.checkpoint_persisted(), "a checkpoint of failed task facts is not written");
  assert!(!store.fact_checkpoint_path("synthetic").exists(), "no checkpoint file is left behind");
  assert_eq!(log.text().matches("fact_checkpoint_not_written").count(), 1, "one reason is logged");
}
