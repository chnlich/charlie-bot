use std::fs::{self, File};
use std::time::{Duration, SystemTime};

use crate::store::test_support::make_test_store;

#[test]
fn a_missing_input_reaches_the_oldest_archive_regardless_of_modification_time() {
  let (_home, store) = make_test_store();
  let session_id = "synthetic-since";
  let archives = crate::layout::archives_dir(&store.session_dir(session_id));
  fs::create_dir_all(&archives).unwrap();
  fs::write(store.chat_events_path(session_id), "{\"id\": \"live\", \"type\": \"user\"}\n")
    .unwrap();
  for (name, id) in [("chat_events.2026-W01.jsonl", "old"), ("chat_events.2026-W02.jsonl", "new")] {
    fs::write(archives.join(name), format!("{{\"id\": \"{id}\", \"type\": \"user\"}}\n")).unwrap();
  }
  let hour = Duration::from_secs(3600);
  File::options()
    .write(true)
    .open(archives.join("chat_events.2026-W01.jsonl"))
    .unwrap()
    .set_modified(SystemTime::now() - hour * 48)
    .unwrap();
  let read =
    store.load_window_facts_sync(session_id, &["user"], Some("missing"), None, |_| false).unwrap();
  assert!(!read.from_window_start);
  let ids = read.events.iter().map(|event| event.to_value()["id"].clone()).collect::<Vec<_>>();
  assert_eq!(ids, ["old", "new", "live"]);
}
