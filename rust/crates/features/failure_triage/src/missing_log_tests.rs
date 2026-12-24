use std::fs::{self, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use charliebot_store::run_logs;

use super::{example_material, named_log_is_stored};

#[test]
fn a_log_stored_only_compressed_is_stored() {
  let root = tempfile::tempdir().unwrap();
  let plain = root.path().join("events.jsonl");
  fs::write(run_logs::compressed_path(&plain), "").unwrap();
  assert!(named_log_is_stored(&plain).unwrap());
}

#[test]
fn a_log_with_no_file_is_missing() {
  let root = tempfile::tempdir().unwrap();
  assert!(!named_log_is_stored(&root.path().join("events.jsonl")).unwrap());
}

#[test]
fn a_stat_error_other_than_not_found_is_an_error() {
  let root = tempfile::tempdir().unwrap();
  let locked = root.path().join("locked");
  fs::create_dir_all(&locked).unwrap();
  let log = locked.join("events.jsonl");
  fs::write(&log, "{}").unwrap();
  fs::set_permissions(&locked, Permissions::from_mode(0o000)).unwrap();
  let result = named_log_is_stored(&log);
  fs::set_permissions(&locked, Permissions::from_mode(0o755)).unwrap();
  assert_eq!(result.unwrap_err().kind(), ErrorKind::PermissionDenied);
}

#[test]
fn a_missing_log_note_follows_the_anchor_and_names_the_path() {
  let path = Path::new("/runs/run-a/agent.raw.ndjson");
  let note = "the run record names the event log /runs/run-a/agent.raw.ndjson, which is missing";
  assert_eq!(example_material("the cause".to_string(), Some(path)), format!("the cause\n{note}"));
  assert_eq!(example_material(String::new(), Some(path)), note);
}

#[test]
fn a_run_with_a_stored_log_keeps_its_anchor() {
  assert_eq!(example_material("the cause".to_string(), None), "the cause");
}
