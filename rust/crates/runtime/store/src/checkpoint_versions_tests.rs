//! The superseded checkpoint files. A scan writes only the current version's name, so an older release's writer cannot
//! reach a newer release's file, and the cleanup removes only the legacy name and older versions.

use crate::fact_fixture_tests::append_first_leg;
use crate::layout;
use crate::store::test_support::make_test_store;

#[test]
fn an_older_writer_leaves_a_newer_version_checkpoint_intact() {
  let (_home, store) = make_test_store();
  append_first_leg(&store);
  store.scan_live_facts("synthetic").unwrap().expect("nothing writes during the scan");
  let current = store.fact_checkpoint_path("synthetic");
  let data = current.parent().unwrap().to_path_buf();
  let legacy = data.join(layout::LEGACY_FACT_CHECKPOINT_FILE_NAME);
  assert!(current.exists());
  assert!(!legacy.exists(), "a scan writes only the current version's name");

  let newer = data.join(layout::fact_checkpoint_file_name(layout::FACT_CHECKPOINT_VERSION + 1));
  let older = data.join(layout::fact_checkpoint_file_name(layout::FACT_CHECKPOINT_VERSION - 1));
  let temporary = data.join(".fact_checkpoint.json.0123456789abcdef0123456789abcdef.tmp");
  std::fs::write(&newer, b"a newer release's checkpoint").unwrap();
  std::fs::write(&older, b"an older release's checkpoint").unwrap();
  std::fs::write(&legacy, b"the old server's checkpoint").unwrap();
  std::fs::write(&temporary, b"a torn write of the old server").unwrap();

  let removed = store.remove_superseded_fact_checkpoints(|| {}).unwrap();
  assert_eq!(removed, 3, "the legacy file, the older version and the legacy temporary sibling go");
  assert_eq!(std::fs::read(&newer).unwrap(), b"a newer release's checkpoint");
  assert!(current.exists(), "the current version's file stays");
  assert!(!older.exists());
  assert!(!legacy.exists());
  assert!(!temporary.exists());
}

#[test]
fn the_cleanup_pauses_once_for_each_file_it_removes() {
  let (_home, store) = make_test_store();
  let data = layout::data_dir(&store.session_dir("synthetic"));
  std::fs::create_dir_all(&data).unwrap();
  std::fs::write(
    data.join(layout::fact_checkpoint_file_name(layout::FACT_CHECKPOINT_VERSION - 1)),
    b"an older release's checkpoint",
  )
  .unwrap();
  std::fs::write(
    data.join(layout::LEGACY_FACT_CHECKPOINT_FILE_NAME),
    b"the old server's checkpoint",
  )
  .unwrap();

  let mut pauses = 0;
  let removed = store.remove_superseded_fact_checkpoints(|| pauses += 1).unwrap();
  assert_eq!(removed, 2);
  assert_eq!(pauses, 2, "one pause for each removed file");

  let removed = store.remove_superseded_fact_checkpoints(|| pauses += 1).unwrap();
  assert_eq!(removed, 0);
  assert_eq!(pauses, 2, "a walk that removes nothing takes no pause");
}
