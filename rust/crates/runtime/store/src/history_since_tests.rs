use std::fs::{self, File};
use std::time::{Duration, SystemTime};

use charliebot_core::utc_datetime::UtcDateTime;

use crate::metadata::{SessionMetadata, TaskProfile};
use crate::store::test_support::make_test_store;

#[test]
fn a_read_since_a_time_keeps_every_archive_written_from_then_on() {
  let (_home, store) = make_test_store();
  let session_id = "synthetic-since";
  let archives = crate::layout::archives_dir(&store.session_dir(session_id));
  fs::create_dir_all(&archives).unwrap();
  fs::write(store.chat_events_path(session_id), "{\"id\": \"live\"}\n").unwrap();
  for (name, id) in [("chat_events.2026-W01.jsonl", "old"), ("chat_events.2026-W02.jsonl", "new")] {
    fs::write(archives.join(name), format!("{{\"id\": \"{id}\"}}\n")).unwrap();
  }
  let hour = Duration::from_secs(3600);
  File::options()
    .write(true)
    .open(archives.join("chat_events.2026-W01.jsonl"))
    .unwrap()
    .set_modified(SystemTime::now() - hour * 48)
    .unwrap();
  let mut meta = SessionMetadata::new(session_id, "since", TaskProfile::Manager);
  meta.archive_offset = 2;
  fs::write(store.metadata_path(session_id), meta.to_json_string(&[], true)).unwrap();
  let ids = |since| {
    let history = store.load_facts_since_sync(session_id, since).unwrap();
    history.iter().map(|event| event.to_value()["id"].clone()).collect::<Vec<_>>()
  };

  let since = UtcDateTime::from(time::OffsetDateTime::now_utc() - time::Duration::hours(24));
  assert_eq!(ids(Some(since)), ["new", "live"]);
  assert_eq!(ids(None), ["old", "new", "live"]);
}
