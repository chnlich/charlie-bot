//! The switch prewarm (`switch-helper prewarm-checkpoints`) on a synthetic home: it writes only missing checkpoints,
//! and it names a file it cannot read and reads the rest. A back run builds the checkpoints and reads nothing more.

use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn write(path: &Path, text: &str) {
  fs::create_dir_all(path.parent().expect("a home file has a directory")).unwrap();
  fs::write(path, text).unwrap();
}

/// One open manager session with a live log, a pending trigger and an unended run.
fn seed_session(home: &Path, id: &str) -> PathBuf {
  let dir = home.join("sessions").join(id);
  write(
    &dir.join("metadata.json"),
    &format!(r#"{{"id":"{id}","name":"{id}","profile":"manager"}}"#),
  );
  write(
    &dir.join("data/chat_events.jsonl"),
    &format!(
      "{{\"id\":\"{id}-1\",\"type\":\"task_created\"}}\n{{\"id\":\"{id}-2\",\"type\":\"user\"}}\n"
    ),
  );
  write(&dir.join("triggers/t1.json"), r#"{"status":"pending","fire_at":"2030-01-01T00:00:00Z"}"#);
  write(
    &dir.join("data/runs/run-1/metadata.json"),
    &format!(r#"{{"id":"run-1","session_id":"{id}"}}"#),
  );
  dir
}

fn prewarm(home: &Path) -> (Option<i32>, String) {
  prewarm_as(home, None)
}

/// The prewarm with `CHARLIEBOT_SWITCH_BACK_RUN` set to `back_run`, or unset.
fn prewarm_as(home: &Path, back_run: Option<&str>) -> (Option<i32>, String) {
  let mut command = Command::new(env!("CARGO_BIN_EXE_charliebot"));
  command.args(["switch-helper", "prewarm-checkpoints"]).arg(home).env("CHARLIEBOT_HOME", home);
  match back_run {
    Some(value) => command.env("CHARLIEBOT_SWITCH_BACK_RUN", value),
    None => command.env_remove("CHARLIEBOT_SWITCH_BACK_RUN"),
  };
  let output = command.output().unwrap();
  let text = [output.stdout, output.stderr].concat();
  (output.status.code(), String::from_utf8_lossy(&text).into_owned())
}

fn files(dir: &Path, into: &mut BTreeMap<PathBuf, Vec<u8>>) {
  for entry in fs::read_dir(dir).unwrap() {
    let path = entry.unwrap().path();
    if path.is_dir() {
      files(&path, into);
    } else {
      into.insert(path.clone(), fs::read(&path).unwrap_or_default());
    }
  }
}

fn snapshot(home: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
  let mut into = BTreeMap::new();
  files(home, &mut into);
  into
}

#[test]
fn the_prewarm_writes_only_missing_checkpoints_and_names_an_unreadable_file() {
  let home = tempfile::tempdir().unwrap();
  let home = home.path();
  let kept = seed_session(home, "kept");
  let broken = seed_session(home, "broken");
  let locked = broken.join("data/chat_events.jsonl");
  fs::set_permissions(&locked, Permissions::from_mode(0o000)).unwrap();
  assert!(fs::read(&locked).is_err(), "the test needs a user that file modes bind");
  let trigger = kept.join("triggers/locked.json");
  write(&trigger, r#"{"status":"pending"}"#);
  fs::set_permissions(&trigger, Permissions::from_mode(0o000)).unwrap();
  let before = snapshot(home);

  let (code, output) = prewarm(home);

  assert!(output.contains("triggers/locked.json"), "{output}");
  assert_eq!(code, Some(1), "the unreadable log has no checkpoint\n{output}");
  assert!(output.contains("built 1 already built 0 skipped 0 failed 1"), "{output}");
  assert!(output.contains("broken"), "{output}");
  let after = snapshot(home);
  for (path, bytes) in &before {
    assert_eq!(after.get(path), Some(bytes), "{} changed\n{output}", path.display());
  }
  let added: Vec<&PathBuf> = after.keys().filter(|path| !before.contains_key(*path)).collect();
  assert_eq!(added.len(), 1, "one checkpoint is added: {added:?}\n{output}");

  // A log that its checkpoint no longer covers makes a scan write a new checkpoint. The reads after the build must not.
  let log = kept.join("data/chat_events.jsonl");
  write(&log, "{\"id\":\"rewritten\",\"type\":\"task_created\"}\n");
  let before = snapshot(home);

  let (_, output) = prewarm(home);

  assert_eq!(snapshot(home), before, "{output}");

  // With every file readable, every group reads to its end.
  fs::set_permissions(&locked, Permissions::from_mode(0o600)).unwrap();
  fs::remove_file(&trigger).unwrap();

  let (code, output) = prewarm(home);

  assert_eq!(code, Some(0), "{output}");
  assert!(!output.contains("prewarm_read_failed"), "{output}");
}

/// The files the named group read, from the output line.
fn group_files(output: &str, name: &str) -> usize {
  let (_, group) = output.split_once(&format!("; {name}: ")).expect("the line names the group");
  group.split_once(" files").unwrap().0.parse().unwrap()
}

#[test]
fn the_first_list_group_reads_no_closed_session() {
  let home = tempfile::tempdir().unwrap();
  let home = home.path();
  seed_session(home, "open");
  let closed: Vec<PathBuf> = (0..5)
    .map(|number| {
      let dir = seed_session(home, &format!("closed-{number}"));
      write(
        &dir.join("data/chat_events.jsonl"),
        "{\"id\":\"c\",\"type\":\"task_closed\",\"outcome\":\"completed\"}\n",
      );
      dir
    })
    .collect();
  // The first run builds the checkpoints, so the two compared runs read the same home.
  prewarm(home);
  let (code, output) = prewarm(home);
  assert_eq!(code, Some(0), "{output}");
  let files_before = group_files(&output, "first list");

  for dir in &closed {
    write(&dir.join("triggers/t2.json"), r#"{"status":"pending"}"#);
    let locked = dir.join("triggers/locked.json");
    write(&locked, r#"{"status":"pending"}"#);
    fs::set_permissions(&locked, Permissions::from_mode(0o000)).unwrap();
  }

  let (code, output) = prewarm(home);

  assert_eq!(code, Some(0), "{output}");
  assert_eq!(group_files(&output, "first list"), files_before, "{output}");
  assert!(!output.contains("closed-"), "{output}");
  assert!(!output.contains("[info"), "the store's info lines stay out of the output\n{output}");
}

#[test]
fn the_session_metas_are_read_from_the_files_after_the_recovery_walk() {
  let home = tempfile::tempdir().unwrap();
  let home = home.path();
  seed_session(home, "one");
  seed_session(home, "two");

  let (code, output) = prewarm(home);

  assert_eq!(code, Some(0), "{output}");
  // The last group: a store answering from an earlier group's memory would report no files.
  let recovery = output.find("; recovery: ").expect("the line names the recovery group");
  let metas = output.find("; session metas: ").expect("the line names the session metas group");
  assert!(recovery < metas, "{output}");
  assert!(group_files(&output, "session metas") >= 2, "{output}");
}

#[test]
fn a_back_run_builds_the_missing_checkpoint_and_reads_no_group() {
  let home = tempfile::tempdir().unwrap();
  let home = home.path();
  seed_session(home, "kept");
  let groups = ["tree index: ", "first list: ", "recovery: ", "session metas: "];

  let (code, output) = prewarm_as(home, Some("1"));

  assert_eq!(code, Some(0), "{output}");
  assert!(output.contains("built 1 already built 0"), "{output}");
  assert!(groups.iter().all(|group| !output.contains(group)), "{output}");

  for back_run in [None, Some("0")] {
    let (code, output) = prewarm_as(home, back_run);
    assert_eq!(code, Some(0), "{output}");
    assert!(groups.iter().all(|group| output.contains(group)), "{back_run:?}: {output}");
  }
}
