//! The startup sweep's scope and its session cgroup lines, read through the shared test capture.

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use charliebot_agents::transport::cgroup::{
  sweep_stale_session_cgroups, use_fake_cgroup_hierarchy,
};
use charliebot_core::cgroup::{AGENTS_SLICE, RETIRED_APP_SLICE, user_slice_dir};
use charliebot_core::test_support::RecordedEvents;

type Fields = BTreeMap<String, String>;

/// The recorded events whose `message` field names `message`.
fn message_events(events: &[Fields], message: &str) -> Vec<Fields> {
  events
    .iter()
    .filter(|fields| fields.get("message").is_some_and(|text| text == message))
    .cloned()
    .collect()
}

#[test]
fn sweep_removes_every_empty_session_cgroup_whichever_home_made_it() {
  use_fake_cgroup_hierarchy();
  let base = tempfile::tempdir().unwrap();
  let agents_slice = user_slice_dir(base.path(), AGENTS_SLICE);
  let repair_slice = user_slice_dir(base.path(), "charliebot-repair.slice");
  let retired_slice = user_slice_dir(base.path(), RETIRED_APP_SLICE);
  for slice in [&agents_slice, &repair_slice, &retired_slice] {
    fs::create_dir_all(slice).unwrap();
  }
  // Empty cgroups of this home and of a home that no longer exists: both are removed from the agents' and the retired
  // slice.
  let own_empty = agents_slice.join("charliebot-sess-abcd1234");
  let foreign_empty = agents_slice.join("charliebot-sess-0badc0de");
  let retired_empty = retired_slice.join("charliebot-sess-cafe0000");
  for path in [&own_empty, &foreign_empty, &retired_empty] {
    fs::create_dir(path).unwrap();
  }
  // Populated cgroups stay, whichever home made them: the kernel refuses their removal.
  let agents_populated = agents_slice.join("charliebot-sess-9f8e7d6c");
  let retired_populated = retired_slice.join("charliebot-sess-feed0000");
  for path in [&agents_populated, &retired_populated] {
    fs::create_dir(path).unwrap();
    fs::write(path.join("cgroup.procs"), "1").unwrap();
  }
  // The repair slice is not swept, and a name outside the session prefix is never touched.
  let repair_empty = repair_slice.join("charliebot-sess-abcd1234");
  fs::create_dir(&repair_empty).unwrap();
  let non_session = agents_slice.join("app-other.scope");
  fs::create_dir(&non_session).unwrap();

  let recorded = RecordedEvents::default();
  let _capture = charliebot_core::test_support::install_events(Arc::new(recorded.clone()));
  let removed = sweep_stale_session_cgroups(base.path()).expect("the session slices can be swept");

  assert_eq!(removed, 3);
  assert!(!own_empty.exists());
  assert!(!foreign_empty.exists());
  assert!(!retired_empty.exists());
  assert!(agents_populated.is_dir());
  assert!(retired_populated.is_dir());
  assert!(repair_empty.is_dir());
  assert!(non_session.is_dir());
  let events = recorded.events();
  let removed_lines = message_events(&events, "session_cgroup_sweep_removed");
  assert_eq!(removed_lines.len(), 1);
  assert_eq!(removed_lines[0]["count"], "3");
  assert_eq!(
    removed_lines[0]["names"],
    r#"["charliebot-sess-0badc0de", "charliebot-sess-abcd1234", "charliebot-sess-cafe0000"]"#
  );
  // The populated cgroups give one retained line with their count, not one warning each.
  let retained_lines = message_events(&events, "session_cgroup_sweep_retained");
  assert_eq!(retained_lines.len(), 1);
  assert_eq!(retained_lines[0]["count"], "2");
  assert!(message_events(&events, "session_cgroup_sweep_failed").is_empty());
}
