use std::ffi::CString;
use std::fs::{self, Permissions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

use super::deadline::{Deadline, StepClock};
use super::records::{PathOutcome, PathResult};
use super::{ApplyContext, Candidate, ClassSelection, Inputs, apply, current_uid, select as select_with_deadline};
use crate::config::{ClassName, DiskSweepConfig};

fn fixed_now() -> DateTime<Utc> {
  DateTime::parse_from_rfc3339("2026-12-04T12:00:00Z").unwrap().with_timezone(&Utc)
}

fn fixed_inputs() -> Inputs {
  Inputs { now: fixed_now(), uid: current_uid() }
}

/// A deadline that never passes in these tests.
fn never_expires() -> Deadline {
  Deadline::start(StepClock::new(Duration::ZERO), Some(300))
}

/// The classes `select` picks when its deadline never passes.
fn select(config: &DiskSweepConfig, inputs: Inputs) -> anyhow::Result<Vec<ClassSelection>> {
  Ok(select_with_deadline(config, inputs, &never_expires())?.classes)
}

/// A `disk_sweep:` section as the config loader parses it, with the two keys every configured class needs set.
fn section(classes: Value) -> DiskSweepConfig {
  serde_json::from_value(json!({"classes": classes, "protected": [], "run_deadline_seconds": 300})).unwrap()
}

/// A section with one class over `roots`.
fn section_for(class: &str, roots: &[&Path], unchanged_hours: u64) -> DiskSweepConfig {
  let roots: Vec<&str> = roots.iter().map(|root| root.to_str().unwrap()).collect();
  section(json!({class: {"roots": roots, "unchanged_hours": unchanged_hours}}))
}

fn epoch_at(seconds: i64) -> SystemTime {
  UNIX_EPOCH + Duration::from_secs(u64::try_from(seconds).unwrap())
}

/// The instant `days` before the fixed clock.
fn days_before_now(days: i64) -> SystemTime {
  epoch_at(fixed_now().timestamp() - days * 24 * 3600)
}

/// Sets the modification time of every entry under `path`, and of `path` itself. Directories are set after their
/// contents, since a change inside a directory moves the directory's own time.
fn set_tree_mtime(path: &Path, timestamp: SystemTime) {
  for entry in fs::read_dir(path).unwrap() {
    let entry = entry.unwrap();
    let entry_path = entry.path();
    if entry.file_type().unwrap().is_dir() {
      set_tree_mtime(&entry_path, timestamp);
    }
    set_mtime(&entry_path, timestamp);
  }
  set_mtime(path, timestamp);
}

/// Sets the access and modification times of `path` by name. Unlike `File::open`, this also works on a socket file.
fn set_mtime(path: &Path, timestamp: SystemTime) {
  let seconds = timestamp.duration_since(UNIX_EPOCH).unwrap().as_secs();
  let name = CString::new(path.as_os_str().as_bytes()).unwrap();
  let time = libc::timespec { tv_sec: seconds as libc::time_t, tv_nsec: 0 };
  // SAFETY: `name` is a NUL-terminated path, and both timespecs are read before the call returns.
  let status =
    unsafe { libc::utimensat(libc::AT_FDCWD, name.as_ptr(), [time, time].as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
  assert_eq!(status, 0, "setting the age of {}: {}", path.display(), std::io::Error::last_os_error());
}

/// The candidate paths one class selected, or none when the class did not run.
fn candidate_paths(selections: &[ClassSelection], class: ClassName) -> Vec<PathBuf> {
  selections
    .iter()
    .filter(|selection| selection.class == class)
    .flat_map(|selection| selection.candidates.iter().map(|candidate| candidate.path.clone()))
    .collect()
}

/// A directory with one file in it, the smallest tree a class can select.
fn make_tree(path: &Path) -> PathBuf {
  fs::create_dir_all(path.join("inner")).unwrap();
  fs::write(path.join("inner").join("file"), b"content").unwrap();
  path.to_path_buf()
}

fn temp_root() -> (TempDir, PathBuf) {
  let base = tempdir().unwrap();
  let root = base.path().join("root");
  fs::create_dir_all(&root).unwrap();
  (base, root)
}

#[test]
fn test_each_class_selects_a_tree_one_second_past_its_age_line_and_keeps_one_a_second_short() {
  let cases = [
    (ClassName::Tmp, "tmp", 24),
    (ClassName::ScriptsDirs, "scripts_dirs", 72),
    (ClassName::ImproveEvidence, "improve_evidence", 168),
  ];
  for (class, name, hours) in cases {
    let (_base, root) = temp_root();
    let tree = make_tree(&root.join("tree"));
    let cutoff = fixed_now().timestamp() - hours * 3600;

    set_tree_mtime(&tree, epoch_at(cutoff - 1));
    let selections = select(&section_for(name, &[&root], hours as u64), fixed_inputs()).unwrap();
    assert_eq!(candidate_paths(&selections, class), vec![tree.clone()], "{name} at its age line plus one second");

    set_tree_mtime(&tree, epoch_at(cutoff + 1));
    let selections = select(&section_for(name, &[&root], hours as u64), fixed_inputs()).unwrap();
    assert!(candidate_paths(&selections, class).is_empty(), "{name} one second short of its age line");
  }
}

#[test]
fn test_one_changed_file_deep_in_a_tree_keeps_the_whole_tree() {
  let (_base, root) = temp_root();
  let tree = make_tree(&root.join("tree"));
  set_tree_mtime(&tree, days_before_now(2));
  set_mtime(&tree.join("inner").join("file"), fixed_now().into());

  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  assert!(candidate_paths(&selections, ClassName::Tmp).is_empty());
}

#[test]
fn test_entry_holding_a_non_listening_socket_is_not_selected() {
  let (_base, root) = temp_root();
  let stale = root.join("stale");
  fs::create_dir_all(&stale).unwrap();
  // Dropping the listener leaves its socket file behind, a socket that nothing listens on.
  drop(UnixListener::bind(stale.join("sock")).unwrap());
  set_tree_mtime(&stale, days_before_now(5));
  let plain = make_tree(&root.join("plain"));
  set_tree_mtime(&plain, days_before_now(5));

  let selections = select(&section_for("scripts_dirs", &[&root], 72), fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::ScriptsDirs), vec![plain]);
}

#[test]
fn test_listening_socket_keeps_its_parent_directories() {
  let (_base, root) = temp_root();
  let parent = root.join("parent");
  fs::create_dir_all(parent.join("sub")).unwrap();
  let _listener = UnixListener::bind(parent.join("sub").join("sock")).unwrap();
  set_tree_mtime(&parent, days_before_now(5));
  let plain = make_tree(&root.join("plain"));
  set_tree_mtime(&plain, days_before_now(5));

  let selections = select(&section_for("scripts_dirs", &[&root], 72), fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::ScriptsDirs), vec![plain]);
}

#[test]
fn test_tmp_entry_owned_by_another_uid_is_not_selected() {
  let (_base, root) = temp_root();
  let entry = make_tree(&root.join("entry"));
  set_tree_mtime(&entry, days_before_now(2));
  let other_uid = Inputs { uid: current_uid().wrapping_add(1), ..fixed_inputs() };

  let own = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&own, ClassName::Tmp), vec![entry]);
  let others = select(&section_for("tmp", &[&root], 24), other_uid).unwrap();
  assert!(candidate_paths(&others, ClassName::Tmp).is_empty());
}

#[test]
fn test_a_symlink_directly_under_its_root_is_selected_as_a_link_and_judged_by_its_own_path() {
  let (base, root) = temp_root();
  let outside = base.path().join("outside");
  fs::create_dir_all(&outside).unwrap();
  let link = root.join("escape");
  symlink(&outside, &link).unwrap();
  set_mtime(&link, days_before_now(5));
  let config = section_for("tmp", &[&root], 24);

  let selections = select(&config, fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Tmp), vec![link]);
}

#[test]
fn test_a_configured_class_without_protected_or_deadline_fails_the_run() {
  let classes = json!({"tmp": {"roots": [], "unchanged_hours": 24}});
  let no_protected: DiskSweepConfig =
    serde_json::from_value(json!({"classes": classes.clone(), "run_deadline_seconds": 300})).unwrap();
  let error = select(&no_protected, fixed_inputs()).unwrap_err();
  assert!(format!("{error:#}").contains("disk_sweep.protected is missing"), "{error:#}");

  let no_deadline: DiskSweepConfig =
    serde_json::from_value(json!({"classes": classes.clone(), "protected": []})).unwrap();
  let error = select(&no_deadline, fixed_inputs()).unwrap_err();
  assert!(format!("{error:#}").contains("disk_sweep.run_deadline_seconds is missing"), "{error:#}");

  // An explicit empty list is a choice, so the run goes ahead.
  assert_eq!(select(&section(classes), fixed_inputs()).unwrap().len(), 1);
}

#[test]
fn test_unknown_config_keys_and_class_names_are_rejected() {
  let class = json!({"roots": [], "unchanged_hours": 24});
  let section_key: Result<DiskSweepConfig, _> =
    serde_json::from_value(json!({"classes": {}, "protected": [], "run_deadline_seconds": 300, "bogus": 1}));
  assert!(section_key.is_err());
  let class_key: Result<DiskSweepConfig, _> =
    serde_json::from_value(json!({"classes": {"tmp": {"roots": [], "unchanged_hours": 24, "markers": []}}}));
  assert!(class_key.is_err());
  let class_name: Result<DiskSweepConfig, _> = serde_json::from_value(json!({"classes": {"bogus": class}}));
  assert!(class_name.is_err());
  // A standing class's age line is required, but the selection reports the missing key, not the parser.
  let missing_hours = section(json!({"tmp": {"roots": []}}));
  let error = select_with_deadline(&missing_hours, fixed_inputs(), &never_expires()).unwrap_err();
  assert!(format!("{error:#}").contains("disk_sweep.classes.tmp.unchanged_hours is missing"), "{error:#}");
  let task_worktrees_with_roots = section(json!({"task_worktrees": {"roots": []}}));
  let error = select_with_deadline(&task_worktrees_with_roots, fixed_inputs(), &never_expires()).unwrap_err();
  assert!(format!("{error:#}").contains("takes no roots or unchanged_hours"), "{error:#}");
}

#[test]
fn test_an_unconfigured_class_does_not_run_and_a_disabled_class_does_not_scan() {
  let (base, root) = temp_root();
  let not_a_directory = base.path().join("not-a-directory");
  fs::write(&not_a_directory, b"x").unwrap();
  // A scan of `improve_evidence` would fail the run on its root, a file. The class is disabled, so it never scans;
  // `scripts_dirs` is not listed, so it never runs.
  let config = section(json!({
    "tmp": {"roots": [root.to_str().unwrap()], "unchanged_hours": 24},
    "improve_evidence": {"enabled": false, "roots": [not_a_directory.to_str().unwrap()], "unchanged_hours": 168},
  }));

  let selections = select(&config, fixed_inputs()).unwrap();
  let classes: Vec<ClassName> = selections.iter().map(|selection| selection.class).collect();
  assert_eq!(classes, vec![ClassName::Tmp]);
}

#[test]
fn test_the_section_dump_carries_each_class_with_its_unchanged_hours() {
  let config = section(json!({
    "improve_evidence": {"roots": ["~/improve/perf/evidence"], "unchanged_hours": 168, "enabled": false},
  }));
  let dump = serde_json::to_value(&config).unwrap();
  assert_eq!(dump["classes"]["improve_evidence"]["unchanged_hours"], 168);
  assert_eq!(dump["classes"]["improve_evidence"]["enabled"], false);
}

#[test]
fn test_an_unreadable_tree_fails_the_whole_run() {
  assert_ne!(current_uid(), 0, "an unreadable tree needs a non-root test user");
  let (_base, root) = temp_root();
  let locked = make_tree(&root.join("locked"));
  fs::set_permissions(&locked, Permissions::from_mode(0o000)).unwrap();

  let result = select(&section_for("scripts_dirs", &[&root], 72), fixed_inputs());
  fs::set_permissions(&locked, Permissions::from_mode(0o755)).unwrap();
  assert!(result.is_err());
}

#[test]
fn test_a_protected_path_under_a_candidate_fails_the_whole_run() {
  let (_base, root) = temp_root();
  let candidate = make_tree(&root.join("candidate"));
  let sessions = candidate.join("sessions");
  fs::create_dir_all(&sessions).unwrap();
  set_tree_mtime(&candidate, days_before_now(5));
  let config: DiskSweepConfig = serde_json::from_value(json!({
    "classes": {"scripts_dirs": {"roots": [root.to_str().unwrap()], "unchanged_hours": 72}},
    "protected": [sessions.to_str().unwrap()],
    "run_deadline_seconds": 300,
  }))
  .unwrap();

  let error = select(&config, fixed_inputs()).unwrap_err();
  assert!(format!("{error:#}").contains("overlaps the protected path"), "{error:#}");
}

/// Restores a directory's owner-writable mode when the test ends, so the fixture can be removed.
struct RestorePermissions(PathBuf);

impl Drop for RestorePermissions {
  fn drop(&mut self) {
    if self.0.exists() {
      fs::set_permissions(&self.0, Permissions::from_mode(0o700)).unwrap();
    }
  }
}

/// The apply context of these tests: the fixed clock, the given protected paths and process table, and a deadline.
fn context<'a>(protected: &'a [PathBuf], proc_root: &'a Path, deadline: &'a Deadline) -> ApplyContext<'a> {
  ApplyContext { now: fixed_now(), protected, proc_root, deadline }
}

/// A process that holds `path` open, as its file descriptor 3, in a fake process table at `proc_root`.
fn hold_open(proc_root: &Path, pid: &str, path: &Path) {
  let process = proc_root.join(pid);
  fs::create_dir_all(process.join("fd")).unwrap();
  symlink(path, process.join("fd").join("3")).unwrap();
  symlink(proc_root, process.join("cwd")).unwrap();
  symlink(proc_root, process.join("root")).unwrap();
  symlink(proc_root, process.join("exe")).unwrap();
  fs::write(process.join("maps"), b"").unwrap();
  fs::write(process.join("cmdline"), b"").unwrap();
}

/// The path and result of each outcome, in order.
fn outcome_results(outcomes: &[PathOutcome]) -> Vec<(PathBuf, PathResult)> {
  outcomes.iter().map(|outcome| (outcome.path.clone(), outcome.result.clone())).collect()
}

#[test]
fn test_apply_removes_exactly_the_selected_entries_and_keeps_the_rest() {
  let (base, root) = temp_root();
  let old_dir = make_tree(&root.join("old-dir"));
  set_tree_mtime(&old_dir, days_before_now(5));
  let old_file = root.join("old-file");
  fs::write(&old_file, b"stale").unwrap();
  set_mtime(&old_file, days_before_now(5));
  let fresh = make_tree(&root.join("fresh"));
  let held = make_tree(&root.join("held"));
  let _listener = UnixListener::bind(held.join("sock")).unwrap();
  set_tree_mtime(&held, days_before_now(5));
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();

  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert_eq!(outcome.stopped, None);
  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![(old_dir.clone(), PathResult::Deleted), (old_file.clone(), PathResult::Deleted)]
  );
  assert!(!old_dir.exists() && !old_file.exists());
  assert!(fresh.is_dir() && held.join("sock").exists());
}

#[test]
fn test_a_path_a_process_opens_after_the_scan_is_kept() {
  let (base, root) = temp_root();
  let old = make_tree(&root.join("old"));
  set_tree_mtime(&old, days_before_now(5));
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Tmp), vec![old.clone()]);

  // The process starts between the scan and the delete.
  hold_open(&proc_root, "4242", &old.join("inner"));
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert_eq!(outcome_results(&outcome.outcomes), vec![(old.clone(), PathResult::Kept("in-use".to_string()))]);
  assert!(old.is_dir());
}

#[test]
fn test_a_path_outside_its_class_root_fails_the_run_before_any_delete() {
  let (base, root) = temp_root();
  let old = root.join("old-file");
  fs::write(&old, b"stale").unwrap();
  set_mtime(&old, days_before_now(5));
  let outside = base.path().join("outside");
  let stray = outside.join("stray");
  fs::create_dir_all(&stray).unwrap();
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let mut selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  let real_root = fs::canonicalize(&root).unwrap();
  selections.push(ClassSelection {
    class: ClassName::Tmp,
    unchanged_hours: 24,
    candidates: vec![Candidate { path: stray.clone(), bytes: 0, root: real_root }],
  });

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert!(outcome.stopped.as_deref().is_some_and(|reason| reason.contains("outside its class root")));
  assert!(outcome.outcomes.iter().all(|outcome| outcome.result == PathResult::NotRun));
  assert!(old.exists() && stray.is_dir());
}

#[test]
fn test_the_deadline_stops_at_a_path_boundary_and_records_the_rest_as_not_run() {
  let (base, root) = temp_root();
  let names = ["a", "b", "c"];
  for name in names {
    let path = make_tree(&root.join(name));
    set_tree_mtime(&path, days_before_now(5));
  }
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  // The clock reads once at the start and once per path boundary: a run of 2 s with reads 1 s apart passes its
  // budget at the second boundary, so only the first path goes.
  let deadline = Deadline::start(StepClock::new(Duration::from_secs(1)), Some(2));

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  let [a, b, c] = names.map(|name| root.join(name));
  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![(a.clone(), PathResult::Deleted), (b.clone(), PathResult::NotRun), (c.clone(), PathResult::NotRun)]
  );
  assert_eq!(outcome.stopped.as_deref(), Some("run deadline of 2 s exceeded"));
  assert!(!a.exists() && b.is_dir() && c.is_dir());
}

#[test]
fn test_a_symlink_under_its_root_pointing_outside_is_removed_as_a_link_and_its_target_stays() {
  let (base, root) = temp_root();
  let outside = base.path().join("outside");
  let target = outside.join("target-file");
  fs::create_dir_all(&outside).unwrap();
  fs::write(&target, b"keep me").unwrap();
  set_mtime(&target, days_before_now(5));
  let link = root.join("escape");
  symlink(&target, &link).unwrap();
  set_mtime(&link, days_before_now(5));
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert_eq!(outcome_results(&outcome.outcomes), vec![(link.clone(), PathResult::Deleted)]);
  assert!(fs::symlink_metadata(&link).is_err(), "the link is gone");
  assert_eq!(fs::read(&target).unwrap(), b"keep me", "the link's target keeps its content");
}

#[test]
fn test_a_read_only_tree_is_removed_and_the_outside_link_target_keeps_its_mode() {
  let (base, root) = temp_root();
  let tree = make_tree(&root.join("readonly"));
  let outside = base.path().join("outside-file");
  fs::write(&outside, b"target").unwrap();
  fs::set_permissions(&outside, Permissions::from_mode(0o640)).unwrap();
  symlink(&outside, tree.join("link")).unwrap();
  fs::set_permissions(tree.join("inner"), Permissions::from_mode(0o555)).unwrap();
  let _restore = RestorePermissions(tree.join("inner"));
  set_tree_mtime(&tree, days_before_now(5));
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Tmp), vec![tree.clone()]);

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert_eq!(outcome_results(&outcome.outcomes), vec![(tree.clone(), PathResult::Deleted)]);
  assert!(!tree.exists());
  assert_eq!(fs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o640);
}

#[test]
fn test_removing_a_tree_prunes_the_parents_it_empties_and_never_the_root() {
  let (base, root) = temp_root();
  let entry = make_tree(&root.join("group").join("entry"));
  set_tree_mtime(&entry, days_before_now(5));
  let sibling = make_tree(&root.join("kept").join("sibling"));
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let selections = vec![ClassSelection {
    class: ClassName::Tmp,
    unchanged_hours: 24,
    candidates: vec![Candidate { path: entry.clone(), bytes: 0, root: fs::canonicalize(&root).unwrap() }],
  }];

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert_eq!(outcome_results(&outcome.outcomes), vec![(entry.clone(), PathResult::Deleted)]);
  assert!(!root.join("group").exists(), "the emptied parent is pruned");
  assert!(root.is_dir(), "the root is kept");
  assert!(sibling.is_dir());
}

#[test]
fn test_a_failed_guard_read_stops_the_run_and_removes_nothing() {
  let (base, root) = temp_root();
  let old = make_tree(&root.join("old"));
  set_tree_mtime(&old, days_before_now(5));
  // The process table does not exist, so the process check cannot run.
  let missing_proc = base.path().join("no-such-proc");
  let deadline = never_expires();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();

  let outcome = apply(&selections, &context(&[], &missing_proc, &deadline));

  assert!(outcome.stopped.is_some(), "a guard that cannot read stops the run");
  assert_eq!(outcome_results(&outcome.outcomes), vec![(old.clone(), PathResult::NotRun)]);
  assert!(old.is_dir());
}

#[test]
fn test_an_unreadable_process_guard_entry_stops_the_run_and_removes_nothing() {
  let (base, root) = temp_root();
  let old = make_tree(&root.join("old"));
  set_tree_mtime(&old, days_before_now(5));
  let proc_root = base.path().join("proc");
  let process = proc_root.join("4242");
  fs::create_dir_all(&process).unwrap();
  fs::write(process.join("fd"), b"not a directory").unwrap();
  let deadline = never_expires();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert!(outcome.stopped.as_deref().is_some_and(|reason| reason.contains("4242")));
  assert_eq!(outcome_results(&outcome.outcomes), vec![(old.clone(), PathResult::NotRun)]);
  assert!(old.is_dir());
}
