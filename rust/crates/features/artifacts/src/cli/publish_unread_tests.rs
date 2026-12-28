//! The cold-read hold of `publish.rs` for a worker session and for a call with no session. Kept out of `publish.rs`,
//! whose key-file growth is capped.

use std::fs;

use charliebot_store::layout;

use super::tests::{manager_page, publish_error_message, setup_directory_lane, test_host};
use super::*;

#[test]
fn worker_and_sessionless_publish_hold_unread_pages() {
  let home = tempfile::tempdir().unwrap();
  let lane = home.path().join("publish");
  setup_directory_lane(home.path(), &lane);
  let page = manager_page(home.path(), "manager-session");
  let worker = home.path().join("sessions/worker");
  fs::create_dir_all(&worker).unwrap();
  fs::write(layout::metadata_path(&worker), r#"{"id":"worker","profile":"worker"}"#).unwrap();
  let host = test_host(home.path());
  let args = PublishArgs { artifact: page, lane_options: Vec::new() };
  for caller in [None, Some("worker")] {
    let message = publish_error_message(publish_parsed_for_session(&args, &host, caller));
    assert!(message.contains("unread page"), "{message}");
  }
  assert_eq!(fs::read_dir(&lane).unwrap().count(), 1);
}
