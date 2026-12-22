//! The fact-checkpoint prewarm. A prewarmed checkpoint serves the boot's tail read and folds the facts a full read folds,
//! and an interrupted prewarm leaves the boot in the state it reaches with no prewarm.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use serde_json::json;

use crate::Store;
use crate::fact_fixture_tests::{
  append_first_leg, append_second_leg, event_lines, scanned_value, set_checkpoint_version,
};
use crate::fact_prewarm::PrewarmCounts;
use crate::layout;
use crate::store::test_support::{make_test_store, open_test_store};

fn open(home: &Path) -> Store {
  open_test_store(home, Arc::new(crate::EmptyRuntimeEventHooks)).unwrap()
}

fn write_session(
  store: &Store,
  session_id: &str,
  events: impl IntoIterator<Item = serde_json::Value>,
) {
  let path = store.chat_events_path(session_id);
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(path, event_lines(events)).unwrap();
}

fn append_session(
  store: &Store,
  session_id: &str,
  events: impl IntoIterator<Item = serde_json::Value>,
) {
  let path = store.chat_events_path(session_id);
  let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
  file.write_all(&event_lines(events)).unwrap();
}

/// A history that one session's log holds before a boot.
fn history(task: &str) -> Vec<serde_json::Value> {
  vec![
    json!({"id": format!("{task}-created"), "type": "task_created", "actor": "user"}),
    json!({"id": format!("{task}-ask"), "type": "user", "content": "do the work"}),
    json!({"id": format!("{task}-said"), "type": "assistant", "run_id": format!("{task}-run"), "content": "working"}),
  ]
}

/// The events a later boot appends to each session's log.
fn tail(task: &str) -> Vec<serde_json::Value> {
  vec![
    json!({"id": format!("{task}-finish"), "type": "run_finished", "run_id": format!("{task}-run"),
           "outcome": "success", "input_event_ids": [format!("{task}-ask")]}),
    json!({"id": format!("{task}-reopen"), "type": "task_reopened"}),
  ]
}

/// A log from an older release: its checkpoint carries the legacy name and the previous format version. The prewarm
/// must not read it, and the current version's file must be built beside it.
#[test]
fn a_prewarmed_checkpoint_serves_the_boot_tail_and_folds_a_full_reads_facts() {
  let (home, writer) = make_test_store();
  let leg = append_first_leg(&writer);
  let current = writer.fact_checkpoint_path("synthetic");
  let legacy = current.with_file_name(layout::LEGACY_FACT_CHECKPOINT_FILE_NAME);
  open(home.path()).scan_live_facts("synthetic").unwrap().expect("nothing writes during the scan");
  std::fs::rename(&current, &legacy).unwrap();
  set_checkpoint_version(&legacy, 6);

  let counts = open(home.path()).prewarm_fact_checkpoints(|| false).unwrap();
  assert_eq!(counts, PrewarmCounts { built: 1, ..PrewarmCounts::default() });
  assert!(current.exists(), "the prewarm writes the current version's file");
  let again = open(home.path()).prewarm_fact_checkpoints(|| false).unwrap();
  assert_eq!(again, PrewarmCounts { already_built: 1, ..PrewarmCounts::default() });

  append_second_leg(&writer);
  let total = std::fs::metadata(writer.chat_events_path("synthetic")).unwrap().len();
  let booted = open(home.path())
    .scan_live_facts("synthetic")
    .unwrap()
    .expect("nothing writes during the scan");
  assert_eq!(
    booted.read_bytes(),
    total - leg,
    "the boot reads only the bytes appended after the prewarm"
  );
  assert!(booted.checkpoint_bytes() > 0, "the boot reads the prewarmed checkpoint");

  std::fs::remove_file(&current).unwrap();
  let full = open(home.path())
    .scan_live_facts("synthetic")
    .unwrap()
    .expect("nothing writes during the scan");
  assert_eq!(full.read_bytes(), total, "the reference scan reads the whole log");
  assert_eq!(scanned_value(&booted), scanned_value(&full));
}

/// A prewarm that stops after its first session leaves the second session without a checkpoint. The boot then reads
/// both sessions to the state a home with no prewarm reaches.
#[test]
fn an_interrupted_prewarm_boots_to_the_state_of_no_prewarm() {
  let (interrupted_home, _) = make_test_store();
  let (plain_home, _) = make_test_store();
  for home in [&interrupted_home, &plain_home] {
    let store = open(home.path());
    write_session(&store, "alpha", history("alpha"));
    write_session(&store, "beta", history("beta"));
  }

  let mut checks = 0;
  let counts = open(interrupted_home.path())
    .prewarm_fact_checkpoints(|| {
      checks += 1;
      checks > 1
    })
    .unwrap();
  assert_eq!(counts, PrewarmCounts { built: 1, ..PrewarmCounts::default() });
  let built = ["alpha", "beta"]
    .iter()
    .filter(|id| open(interrupted_home.path()).fact_checkpoint_path(id).exists())
    .count();
  assert_eq!(built, 1, "the interrupted prewarm left one session without a checkpoint");

  let boot = |home: &Path| -> Vec<serde_json::Value> {
    let store = open(home);
    for id in ["alpha", "beta"] {
      append_session(&store, id, tail(id));
    }
    ["alpha", "beta"]
      .iter()
      .map(|id| {
        scanned_value(&store.scan_live_facts(id).unwrap().expect("nothing writes during the scan"))
      })
      .collect()
  };
  assert_eq!(boot(interrupted_home.path()), boot(plain_home.path()));
}
