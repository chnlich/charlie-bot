use std::ffi::CString;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use charliebot_services::session_path_removal::SessionPathRemoval;
use charliebot_shell_harness::write_executable;
use chrono::{DateTime, TimeDelta, Utc};
use nix::fcntl::{Flock, FlockArg};
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

use super::apply::Removal;
use super::guard_records::GuardRecords;
use super::records::{PathOutcome, PathResult};
use super::session_files::FILE_BYTE_LIMIT;
use super::types::Judge;
use super::{
  AgeLine, ApplyContext, Candidate, ClassSelection, Guard, HostServices, Inputs, apply,
  current_uid, select as select_with_deadline,
};
use crate::config::{ClassName, DiskSweepConfig};
use crate::process::{Unreadable, UnreadableProcesses};
use charliebot_core::deadline::{Deadline, StepClock};

fn fixed_now() -> DateTime<Utc> {
  DateTime::parse_from_rfc3339("2026-12-04T12:00:00Z").unwrap().with_timezone(&Utc)
}

/// The committed profile home with an empty `sessions` directory and no records, which the guards read as empty.
const EMPTY_HOME: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/empty_home");

fn fixed_inputs() -> Inputs {
  inputs_at(Path::new(EMPTY_HOME))
}

/// The crontab command of a user with no crontab, as `crontab -l` reports it.
const NO_CRONTAB: &str = "echo 'no crontab for test' >&2; exit 1";

/// The inputs of a selection whose profile home is `home`. The user's home is `home` too and `/etc` is
/// `home/etc`, so no unit file or system crontab exists for the guards to read, and the user has no crontab.
fn inputs_at(home: &Path) -> Inputs {
  let services = HostServices {
    user_home: home.to_path_buf(),
    etc_dir: home.join("etc"),
    crontab_command: NO_CRONTAB.to_string(),
    devin_command: "devin-not-stubbed".to_string(),
  };
  Inputs {
    now: fixed_now(),
    uid: current_uid(),
    home: home.to_path_buf(),
    services,
    session_remove: None,
    codex_homes: Vec::new(),
  }
}

/// A deadline that never passes in these tests.
pub(crate) fn never_expires() -> Deadline {
  Deadline::start(StepClock::new(Duration::ZERO), Some(300))
}

/// The classes `select` picks when its deadline never passes.
fn select(config: &DiskSweepConfig, inputs: Inputs) -> anyhow::Result<Vec<ClassSelection>> {
  Ok(select_with_deadline(config, inputs, &never_expires())?.classes)
}

/// A `disk_sweep:` section as the config loader parses it, with the two keys every configured class needs set.
fn section(classes: Value) -> DiskSweepConfig {
  serde_json::from_value(json!({"classes": classes, "protected": [], "run_deadline_seconds": 300}))
    .unwrap()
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
  let status = unsafe {
    libc::utimensat(libc::AT_FDCWD, name.as_ptr(), [time, time].as_ptr(), libc::AT_SYMLINK_NOFOLLOW)
  };
  assert_eq!(
    status,
    0,
    "setting the age of {}: {}",
    path.display(),
    std::io::Error::last_os_error()
  );
}

/// Creates a named pipe at `path` without opening it.
fn make_fifo(path: &Path) {
  let name = CString::new(path.as_os_str().as_bytes()).unwrap();
  // SAFETY: `name` is NUL-terminated and remains valid until `mkfifo` returns.
  let status = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
  assert_eq!(
    status,
    0,
    "creating named pipe {}: {}",
    path.display(),
    std::io::Error::last_os_error()
  );
}

/// The candidate paths one class selected, or none when the class did not run.
fn candidate_paths(selections: &[ClassSelection], class: ClassName) -> Vec<PathBuf> {
  selections
    .iter()
    .filter(|selection| selection.class == class)
    .flat_map(|selection| selection.candidates.iter().map(|candidate| candidate.path.clone()))
    .collect()
}

/// The kept rows of one class: each kept path with its guard and record, sorted by path.
fn kept_rows(selections: &[ClassSelection], class: ClassName) -> Vec<(PathBuf, Guard, PathBuf)> {
  selections
    .iter()
    .filter(|selection| selection.class == class)
    .flat_map(|selection| {
      selection.kept.iter().map(|kept| (kept.path.clone(), kept.guard, kept.record.clone()))
    })
    .collect()
}

/// A directory with one file in it, the smallest tree a class can select.
pub(crate) fn make_tree(path: &Path) -> PathBuf {
  fs::create_dir_all(path.join("inner")).unwrap();
  fs::write(path.join("inner").join("file"), b"content").unwrap();
  path.to_path_buf()
}

/// A scratch base with a `root` directory and a `home/sessions` directory, so every guard has its records to read.
fn temp_root() -> (TempDir, PathBuf) {
  let base = tempdir().unwrap();
  let root = base.path().join("root");
  fs::create_dir_all(&root).unwrap();
  fs::create_dir_all(base.path().join("home").join("sessions")).unwrap();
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
    assert_eq!(
      candidate_paths(&selections, class),
      vec![tree.clone()],
      "{name} at its age line plus one second"
    );

    set_tree_mtime(&tree, epoch_at(cutoff + 1));
    let selections = select(&section_for(name, &[&root], hours as u64), fixed_inputs()).unwrap();
    assert!(
      candidate_paths(&selections, class).is_empty(),
      "{name} one second short of its age line"
    );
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
fn test_tmp_trees_with_named_pipes_are_not_selected_or_deleted() {
  let (base, root) = temp_root();
  let nested = root.join("nested-fifo");
  fs::create_dir_all(nested.join("sub")).unwrap();
  let nested_fifo = nested.join("sub").join("pipe");
  make_fifo(&nested_fifo);
  set_tree_mtime(&nested, days_before_now(5));

  let top_level_fifo = root.join("top-level-pipe");
  make_fifo(&top_level_fifo);
  set_mtime(&top_level_fifo, days_before_now(5));

  let plain = make_tree(&root.join("plain"));
  set_tree_mtime(&plain, days_before_now(5));
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Tmp), vec![plain.clone()]);

  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert_eq!(outcome_results(&outcome.outcomes), vec![(plain.clone(), PathResult::Deleted)]);
  assert!(!plain.exists());
  assert!(nested.is_dir() && nested_fifo.exists());
  assert!(top_level_fifo.exists());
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
    serde_json::from_value(json!({"classes": classes.clone(), "run_deadline_seconds": 300}))
      .unwrap();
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
  let section_key: Result<DiskSweepConfig, _> = serde_json::from_value(
    json!({"classes": {}, "protected": [], "run_deadline_seconds": 300, "bogus": 1}),
  );
  assert!(section_key.is_err());
  let class_key: Result<DiskSweepConfig, _> = serde_json::from_value(
    json!({"classes": {"tmp": {"roots": [], "unchanged_hours": 24, "bogus": []}}}),
  );
  assert!(class_key.is_err());
  let class_name: Result<DiskSweepConfig, _> =
    serde_json::from_value(json!({"classes": {"bogus": class}}));
  assert!(class_name.is_err());
  let unknown_marker: Result<DiskSweepConfig, _> = serde_json::from_value(
    json!({"classes": {"scripts_rebuildable": {"roots": [], "unchanged_hours": 24, "markers": ["node_modules"]}}}),
  );
  assert!(unknown_marker.is_err());
}

#[test]
fn test_a_key_a_class_reads_must_be_set_and_a_key_it_does_not_read_is_refused() {
  let cases = [
    (json!({"tmp": {"roots": []}}), "tmp.unchanged_hours is missing"),
    (
      json!({"tmp": {"roots": [], "unchanged_hours": 24, "days": 3}}),
      "tmp.days is set, but the class does not read it",
    ),
    (json!({"run_files": {"roots": []}}), "run_files.roots is set, but the class does not read it"),
    (
      json!({"publish": {"roots": [], "unchanged_hours": 24}}),
      "publish.unchanged_hours is set, but the class does not read it",
    ),
    (
      json!({"closed_transcripts": {"roots": [], "unchanged_hours": 24}}),
      "closed_transcripts.unchanged_hours is set, but the class does not read it",
    ),
    (
      json!({"rebuildable": {"roots": [], "uv_cache": "/x"}}),
      "rebuildable.chrome_cache is missing",
    ),
    (
      json!({"tmp": {"roots": [], "unchanged_hours": 24, "markers": []}}),
      "tmp.markers is set, but the class does not",
    ),
    (
      json!({"scripts_rebuildable": {"roots": [], "unchanged_hours": 24}}),
      "scripts_rebuildable.markers is missing",
    ),
    (
      json!({"pkg_caches": {"roots": [], "unchanged_hours": 24}}),
      "pkg_caches.unchanged_hours is set, but the class does not",
    ),
    (
      json!({"release_logs": {"roots": [], "unchanged_hours": 72, "releases_dir": "/x"}}),
      "release_logs.keep_newest is missing",
    ),
    (
      json!({"release_logs": {"roots": [], "unchanged_hours": 72, "keep_newest": 5}}),
      "release_logs.releases_dir is missing",
    ),
    (
      json!({
        "release_logs": {"roots": [], "unchanged_hours": 72, "keep_newest": 5, "releases_dir": "/x"},
        "tmp": {"roots": [], "unchanged_hours": 24, "keep_newest": 1},
      }),
      "tmp.keep_newest is set, but the class does not",
    ),
    (
      json!({"task_worktrees": {"roots": []}}),
      "task_worktrees.roots is set, but the class does not read it",
    ),
  ];
  for (classes, needle) in cases {
    let error = select(&section(classes.clone()), fixed_inputs()).unwrap_err();
    assert!(format!("{error:#}").contains(needle), "{classes}: {error:#}");
  }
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
fn test_an_unreadable_tree_is_not_selected_and_its_sibling_still_is() {
  assert_ne!(current_uid(), 0, "an unreadable tree needs a non-root test user");
  let (_base, root) = temp_root();
  let locked = make_tree(&root.join("locked"));
  let normal = make_tree(&root.join("normal"));
  set_tree_mtime(&root, days_before_now(5));
  let _restore = lock(&locked.join("inner"));

  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();

  assert_eq!(candidate_paths(&selections, ClassName::Tmp), vec![normal]);
}

/// Makes the directory `path` unreadable until the guard drops.
fn lock(path: &Path) -> RestorePermissions {
  fs::set_permissions(path, Permissions::from_mode(0o000)).unwrap();
  RestorePermissions(path.to_path_buf())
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

/// A `scripts_rebuildable` section over `root`, with both markers the config names.
fn rebuildable_section(root: &Path) -> DiskSweepConfig {
  section(json!({
    "scripts_rebuildable": {"roots": [root.to_str().unwrap()], "unchanged_hours": 24, "markers": ["pyvenv.cfg", ".git"]},
  }))
}

/// The `scripts_rebuildable` candidates under `root`.
fn rebuildable_candidates(root: &Path) -> Vec<PathBuf> {
  candidate_paths(
    &select(&rebuildable_section(root), fixed_inputs()).unwrap(),
    ClassName::ScriptsRebuildable,
  )
}

/// A directory holding a `pyvenv.cfg` and one module under `lib`: the smallest Python environment.
fn make_venv(path: &Path) -> PathBuf {
  fs::create_dir_all(path.join("lib")).unwrap();
  fs::write(path.join("pyvenv.cfg"), b"home = /usr/bin\n").unwrap();
  fs::write(path.join("lib").join("site.py"), b"").unwrap();
  path.to_path_buf()
}

#[test]
fn test_name_matched_build_trees_are_not_selected() {
  let (_base, root) = temp_root();
  // The 20 rows the first run matched by name: `__pycache__`, `*copy*` and `build` directories, and the other build
  // names the old program matched. None is a Python environment or a clone, and each is past its age line.
  let named = [
    "daily/__pycache__",
    "daily/proof/__pycache__",
    "archive/base/apps/copyparty",
    "archive/infra-charts/gdrcopy-installer",
    "seed_copy_check",
    "seed_copy_delete",
    "archive/discovery/build",
    "archive/gpud/build",
    "tool/dist",
    "tool/target",
    "tool/node_modules",
    "tool/.venv",
    "tool/venv",
    "tool/.pytest_cache",
    "tool/.mypy_cache",
    "tool/.next",
    "tool/.eggs",
    "tool/.tox",
    "tool/.pixi",
    "tool/.ruff_cache",
  ];
  for name in named {
    set_tree_mtime(&make_tree(&root.join(name)), days_before_now(5));
  }
  assert!(rebuildable_candidates(&root).is_empty());

  // A `pyvenv.cfg` is the proof, so an environment is selected whatever its directory is called.
  let venv = make_venv(&root.join("tool").join("env"));
  set_tree_mtime(&venv, days_before_now(5));
  assert_eq!(rebuildable_candidates(&root), vec![venv]);
}

#[test]
fn test_a_python_environment_uses_its_whole_tree_age() {
  let (_base, root) = temp_root();
  let venv = make_venv(&root.join("env"));
  let line = fixed_now().timestamp() - 24 * 3600;

  set_tree_mtime(&venv, epoch_at(line - 1));
  assert_eq!(
    rebuildable_candidates(&root),
    vec![venv.clone()],
    "every entry one second past the age line"
  );

  // A module changed inside the line renews the whole tree, though `pyvenv.cfg` is still old.
  set_mtime(&venv.join("lib").join("site.py"), epoch_at(line + 1));
  assert!(rebuildable_candidates(&root).is_empty(), "a changed module keeps the environment");

  // The reverse: a fresh `pyvenv.cfg` keeps the environment while everything else is old.
  set_tree_mtime(&venv, epoch_at(line - 1));
  set_mtime(&venv.join("pyvenv.cfg"), epoch_at(line + 1));
  assert!(rebuildable_candidates(&root).is_empty(), "a changed pyvenv.cfg keeps the environment");
}

#[test]
fn test_an_environment_inside_a_project_is_selected_and_the_project_is_not() {
  let (_base, root) = temp_root();
  let project = make_tree(&root.join("project"));
  let venv = make_venv(&project.join(".venv"));
  set_tree_mtime(&venv, days_before_now(5));
  assert_eq!(rebuildable_candidates(&root), vec![venv]);
}

#[test]
fn test_a_rebuildable_inside_a_selected_scripts_dir_is_not_selected_twice() {
  let (_base, root) = temp_root();
  let outer = make_tree(&root.join("outer"));
  make_venv(&outer.join("env"));
  set_tree_mtime(&outer, days_before_now(5));
  let config = section(json!({
    "scripts_dirs": {"roots": [root.to_str().unwrap()], "unchanged_hours": 72},
    "scripts_rebuildable": {"roots": [root.to_str().unwrap()], "unchanged_hours": 24, "markers": ["pyvenv.cfg", ".git"]},
  }));

  let selections = select(&config, fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::ScriptsDirs), vec![outer]);
  assert!(candidate_paths(&selections, ClassName::ScriptsRebuildable).is_empty());
}

#[test]
fn test_a_pkg_cache_unit_with_a_second_link_is_kept_and_environments_are_untouched() {
  let (_base, root) = temp_root();
  let archive = root.join("archive-v0");
  let linked = make_tree(&archive.join("linked"));
  let environment = root.join("environments-v2").join("env");
  fs::create_dir_all(environment.join("lib")).unwrap();
  // The environment links the unit's file, so the unit holds a second hard link and stays.
  fs::hard_link(linked.join("inner").join("file"), environment.join("lib").join("file")).unwrap();
  // The class has no age line: a unit written a moment ago is still a candidate.
  let alone = make_tree(&archive.join("alone"));
  let wheel = make_tree(&root.join("wheels-v5").join("fetched"));
  set_tree_mtime(&wheel, days_before_now(40));
  // A directory outside every store group is not a unit, and an unlinked tree in an environment store is never one.
  let loose = make_tree(&root.join("misc").join("loose"));
  set_tree_mtime(&loose, days_before_now(40));
  let other_environment = make_tree(&root.join("environments-v2").join("other"));
  set_tree_mtime(&other_environment, days_before_now(40));

  let config = section(json!({"pkg_caches": {"roots": [root.to_str().unwrap()]}}));
  let selections = select(&config, fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::PkgCaches), vec![alone, wheel]);
  assert!(
    environment.join("lib").join("file").is_file(),
    "the environment store keeps its linked file"
  );
  let pkg = selections.iter().find(|selection| selection.class == ClassName::PkgCaches).unwrap();
  assert_eq!(pkg.age, AgeLine::None);
}

#[test]
fn test_a_clone_whose_git_dir_is_gone_when_checked_is_kept() {
  // Git is never run in a directory without its own `.git`: it would read an enclosing repository instead.
  let (_base, root) = temp_root();
  let repo = make_tree(&root.join("clone"));
  assert!(!super::rebuildable::clean_clone(&repo).unwrap());
}

/// An installed release directory: the class counts only one that holds the server binary.
fn make_release(release: &Path) {
  fs::create_dir_all(release).unwrap();
  fs::write(release.join("charliebot-server"), "server\n").unwrap();
}

#[test]
fn test_release_logs_are_removed_under_a_protected_profile_home_and_kept_under_other_protection() {
  let (base, root) = temp_root();
  let home = root.join("home");
  fs::create_dir_all(home.join("sessions")).unwrap();
  let logs = charliebot_core::home::release_logs_dir(&home);
  let releases = root.join("releases");
  make_release(&releases.join("sha-current"));
  symlink(releases.join("sha-current"), releases.join("current")).unwrap();
  for name in ["new-1", "new-2", "new-3", "new-4", "new-5"] {
    set_tree_mtime(&make_tree(&logs.join(name)), days_before_now(1));
  }
  set_tree_mtime(&make_tree(&logs.join("aged-stamp")), days_before_now(8));
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let config_with = |protected: &Path| {
    let mut config: DiskSweepConfig =
      serde_json::from_value(json!({"protected": [protected.to_str().unwrap()]})).unwrap();
    config.include_release_logs(&home, logs.clone(), releases.clone());
    config
  };

  for protected in [logs.clone(), logs.join("new-1"), root.clone()] {
    assert!(config_with(&protected).classes.is_empty(), "{}", protected.display());
  }

  let config = config_with(&home);
  let selections = select(&config, inputs_at(&home)).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::ReleaseLogs), vec![logs.join("aged-stamp")]);
  let protected = super::protected_paths(&config).unwrap();
  let deadline = never_expires();
  let context = ApplyContext { home: &home, ..context(&protected, &proc_root, &deadline) };
  let outcome = apply(&selections, &context);
  assert_eq!(outcome.stopped, None);
  assert!(!logs.join("aged-stamp").exists());
  assert!(logs.join("new-1").is_dir());
}

#[test]
fn test_release_logs_keep_the_newest_five_and_the_current_and_rollback_releases() {
  let (base, logs) = temp_root();
  let releases = base.path().join("releases");
  // Each release's own time orders them: `sha-current` is current, and `sha-rollback` is the release just older.
  for (name, days) in
    [("sha-current", 2), ("sha-rollback", 5), ("sha-older", 9), ("sha-oldest", 20)]
  {
    let release = releases.join(name);
    make_release(&release);
    set_mtime(&release, days_before_now(days));
  }
  // A version reduced to its text files sits between `sha-current` and `sha-rollback`, and is no rollback.
  fs::create_dir_all(releases.join("sha-reduced/prompts")).unwrap();
  set_mtime(&releases.join("sha-reduced"), days_before_now(3));
  symlink(releases.join("sha-current"), releases.join("current")).unwrap();
  // Newest first by tree time: the first five are kept by rank, then the rollback, the oldest, the current and the
  // stale log. The rollback and current logs are kept by their release even past the fifth rank.
  let entries = [
    ("new-1", 1),
    ("new-2", 1),
    ("new-3", 1),
    ("new-4", 2),
    ("sha-older-stamp", 4),
    ("sha-rollback-stamp", 11),
    ("sha-oldest-stamp", 20),
    ("sha-current-stamp", 25),
    ("stale-stamp", 30),
  ];
  for (name, days) in entries {
    set_tree_mtime(&make_tree(&logs.join(name)), days_before_now(days));
  }
  let config = section(json!({"release_logs": {
    "roots": [logs.to_str().unwrap()],
    "unchanged_hours": 72,
    "keep_newest": 5,
    "releases_dir": releases.to_str().unwrap(),
  }}));

  let selections = select(&config, fixed_inputs()).unwrap();
  assert_eq!(
    candidate_paths(&selections, ClassName::ReleaseLogs),
    vec![logs.join("sha-oldest-stamp"), logs.join("stale-stamp")]
  );

  let mut defaults = DiskSweepConfig::default();
  defaults.include_release_logs(Path::new(EMPTY_HOME), logs.clone(), releases);
  assert_eq!(
    candidate_paths(&select(&defaults, fixed_inputs()).unwrap(), ClassName::ReleaseLogs),
    candidate_paths(&selections, ClassName::ReleaseLogs)
  );
}

#[test]
fn test_release_logs_fails_the_run_without_a_current_link_or_a_releases_root() {
  let (base, logs) = temp_root();
  let releases = base.path().join("releases");
  // A releases root with no `current` link: the current release cannot be named.
  fs::create_dir_all(releases.join("sha-a")).unwrap();
  let config = |releases: &Path| {
    section(json!({"release_logs": {
      "roots": [logs.to_str().unwrap()],
      "unchanged_hours": 72,
      "keep_newest": 5,
      "releases_dir": releases.to_str().unwrap(),
    }}))
  };
  let error = select(&config(&releases), fixed_inputs()).unwrap_err();
  assert!(format!("{error:#}").contains("resolving"), "{error:#}");
  let error = select(&config(&base.path().join("absent")), fixed_inputs()).unwrap_err();
  assert!(format!("{error:#}").contains("resolving"), "{error:#}");
}

#[test]
fn test_a_release_that_vanishes_after_the_listing_fails_the_run_and_moves_no_rollback() {
  let (base, logs) = temp_root();
  let releases = base.path().join("releases");
  for (name, days) in [("sha-current", 2), ("sha-rollback", 5), ("sha-oldest", 20)] {
    let release = releases.join(name);
    make_release(&release);
    set_mtime(&release, days_before_now(days));
  }
  symlink(releases.join("sha-current"), releases.join("current")).unwrap();
  set_tree_mtime(&make_tree(&logs.join("sha-rollback-stamp")), days_before_now(11));
  let config = section(json!({"release_logs": {
    "roots": [logs.to_str().unwrap()],
    "unchanged_hours": 72,
    "keep_newest": 0,
    "releases_dir": releases.to_str().unwrap(),
  }}));
  // With the release listed, `sha-rollback` is the rollback and its log stays. Were the vanished release left out, the
  // rollback would move to `sha-oldest` and `sha-rollback-stamp` would be selected.
  super::age::VANISH_WHEN_LISTED
    .with(|armed| *armed.borrow_mut() = Some(releases.join("sha-rollback")));
  let error = select(&config, fixed_inputs()).unwrap_err();
  assert!(format!("{error:#}").contains("vanished after the listing"), "{error:#}");
  assert!(!releases.join("sha-rollback").exists(), "the listing did not reach the release");
}

#[test]
fn test_a_current_release_that_vanishes_before_the_listing_fails_the_run_and_moves_no_rollback() {
  let (base, logs) = temp_root();
  let releases = base.path().join("releases");
  for (name, days) in [("sha-current", 2), ("sha-rollback", 5), ("sha-oldest", 20)] {
    let release = releases.join(name);
    make_release(&release);
    set_mtime(&release, days_before_now(days));
  }
  symlink(releases.join("sha-current"), releases.join("current")).unwrap();
  set_tree_mtime(&make_tree(&logs.join("sha-rollback-stamp")), days_before_now(11));
  let config = section(json!({"release_logs": {
    "roots": [logs.to_str().unwrap()],
    "unchanged_hours": 72,
    "keep_newest": 0,
    "releases_dir": releases.to_str().unwrap(),
  }}));
  // The current release vanishes after `current` resolves to it and before the listing. The listing then has no
  // current release, so the rollback would be none and `sha-rollback-stamp` would be selected. The run must fail.
  let current = releases.join("sha-current").canonicalize().unwrap();
  super::age::VANISH_WHEN_LISTED.with(|armed| *armed.borrow_mut() = Some(current));
  let error = select(&config, fixed_inputs()).unwrap_err();
  assert!(format!("{error:#}").contains("vanished while the sweep read"), "{error:#}");
  assert!(!releases.join("sha-current").exists(), "the hook did not reach the current release");
}

#[test]
fn test_a_release_log_that_links_outside_its_root_is_left_out_and_its_target_stays() {
  let (base, logs) = temp_root();
  let releases = base.path().join("releases");
  fs::create_dir_all(releases.join("sha-a")).unwrap();
  symlink(releases.join("sha-a"), releases.join("current")).unwrap();
  let outside = base.path().join("outside");
  fs::create_dir_all(&outside).unwrap();
  let link = logs.join("escape");
  symlink(&outside, &link).unwrap();
  set_mtime(&link, days_before_now(5));
  let config = section(json!({"release_logs": {
    "roots": [logs.to_str().unwrap()],
    "unchanged_hours": 72,
    "keep_newest": 5,
    "releases_dir": releases.to_str().unwrap(),
  }}));

  // The entry is judged as the link inside its root. A link is not a log, so the class leaves it out and never
  // follows it.
  let selections = select(&config, fixed_inputs()).unwrap();
  assert!(candidate_paths(&selections, ClassName::ReleaseLogs).is_empty());
  assert!(outside.is_dir());
}

/// Runs git in `dir` under a fixed identity, and fails the test when git fails. Auto maintenance and auto gc are off:
/// git 2.47 and later detach `git maintenance run --auto` after a commit, and the detached process holds
/// `objects/maintenance.lock` until it finishes, so a test that ages the clone can list the lock and then lose it.
fn git(dir: &Path, arguments: &[&str]) {
  let status = Command::new("git")
    .args(["-c", "user.name=disk-sweep-test", "-c", "user.email=disk-sweep-test@example.invalid"])
    .args(["-c", "commit.gpgSign=false", "-c", "maintenance.auto=false", "-c", "gc.auto=0"])
    .args(arguments)
    .current_dir(dir)
    .status()
    .unwrap();
  assert!(status.success(), "git {arguments:?} in {} failed", dir.display());
}

/// A bare origin whose `main` holds one commit, made by a seed checkout that stays outside the scanned root.
fn origin_with_one_commit(base: &Path) -> PathBuf {
  let origin = base.join("origin.git");
  let seed = base.join("seed");
  git(base, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
  git(base, &["init", "-q", "-b", "main", seed.to_str().unwrap()]);
  fs::write(seed.join("README.md"), b"seed").unwrap();
  git(&seed, &["add", "README.md"]);
  git(&seed, &["commit", "-q", "-m", "seed"]);
  git(&seed, &["push", "-q", origin.to_str().unwrap(), "main"]);
  origin
}

/// A clone of `origin` at `path`, on `main` tracking `origin/main`.
fn clone_of(origin: &Path, path: &Path) {
  git(origin.parent().unwrap(), &["clone", "-q", origin.to_str().unwrap(), path.to_str().unwrap()]);
}

/// Puts a new commit on the new branch `branch` of the clone at `repo` and pushes it, recording no upstream.
fn push_without_upstream(repo: &Path, branch: &str) {
  git(repo, &["checkout", "-q", "--no-track", "-b", branch]);
  git(repo, &["commit", "-q", "--allow-empty", "-m", branch]);
  git(repo, &["push", "-q", "origin", branch]);
}

#[tokio::test]
#[ignore = "integration"]
async fn test_a_clone_is_selected_only_when_git_proves_it_rebuildable() {
  let (base, root) = temp_root();
  let origin = origin_with_one_commit(base.path());
  // Each case is a clone changed one way, then aged past the line. Only the clean clone is rebuildable.
  type Change = fn(&Path);
  let cases: [(&str, Change, bool); 12] = [
    ("clean", |_| {}, true),
    ("edited", |repo| fs::write(repo.join("README.md"), b"edited").unwrap(), false),
    ("untracked", |repo| fs::write(repo.join("notes.txt"), b"notes").unwrap(), false),
    (
      "ignored",
      |repo| {
        fs::write(repo.join(".gitignore"), b"*.ckpt\n").unwrap();
        git(repo, &["add", ".gitignore"]);
        git(repo, &["commit", "-q", "-m", "ignore checkpoints"]);
        git(repo, &["push", "-q", "origin", "main"]);
        fs::write(repo.join("model.ckpt"), b"weights").unwrap();
      },
      false,
    ),
    (
      "stashed",
      |repo| {
        fs::write(repo.join("README.md"), b"edited").unwrap();
        git(repo, &["stash", "push", "-q"]);
      },
      false,
    ),
    (
      "unpushed",
      |repo| {
        fs::write(repo.join("local.txt"), b"local").unwrap();
        git(repo, &["add", "local.txt"]);
        git(repo, &["commit", "-q", "-m", "local"]);
      },
      false,
    ),
    ("branch-without-upstream", |repo| git(repo, &["branch", "-q", "feature"]), false),
    ("detached", |repo| git(repo, &["checkout", "-q", "--detach"]), false),
    ("pushed-without-upstream", |repo| push_without_upstream(repo, "pushed"), true),
    (
      "ahead-without-upstream",
      |repo| {
        push_without_upstream(repo, "ahead");
        git(repo, &["commit", "-q", "--allow-empty", "-m", "ahead"]);
      },
      false,
    ),
    (
      "remotes-disagree",
      |repo| {
        push_without_upstream(repo, "split");
        git(repo, &["update-ref", "refs/remotes/fork/split", "main"]);
        git(repo, &["config", "remote.fork.url", "unused"]);
      },
      false,
    ),
    (
      "unpushed-tag",
      |repo| {
        git(repo, &["checkout", "-q", "--detach"]);
        git(repo, &["commit", "-q", "--allow-empty", "-m", "tagged"]);
        git(repo, &["tag", "local"]);
        git(repo, &["checkout", "-q", "main"]);
      },
      false,
    ),
  ];
  for (name, change, _) in cases {
    let repo = root.join(name);
    clone_of(&origin, &repo);
    change(&repo);
    set_tree_mtime(&repo, days_before_now(5));
  }

  let config = rebuildable_section(&root);
  let selections =
    tokio::task::spawn_blocking(move || select(&config, fixed_inputs())).await.unwrap().unwrap();
  let clean: Vec<PathBuf> =
    cases.iter().filter(|(_, _, clean)| *clean).map(|(name, _, _)| root.join(name)).collect();
  assert_eq!(candidate_paths(&selections, ClassName::ScriptsRebuildable), clean);
}

#[tokio::test]
#[ignore = "integration"]
async fn test_a_git_read_that_fails_fails_the_whole_run() {
  let (base, root) = temp_root();
  let origin = origin_with_one_commit(base.path());
  let repo = root.join("broken");
  clone_of(&origin, &repo);
  // An unterminated section makes every git command in the clone fail.
  let config_path = repo.join(".git").join("config");
  let config_text = fs::read_to_string(&config_path).unwrap();
  fs::write(&config_path, format!("{config_text}[core\n")).unwrap();
  set_tree_mtime(&repo, days_before_now(5));

  let config = rebuildable_section(&root);
  let error = tokio::task::spawn_blocking(move || select(&config, fixed_inputs()))
    .await
    .unwrap()
    .unwrap_err();
  assert!(format!("{error:#}").contains("failed in"), "{error:#}");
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
fn context<'a>(
  protected: &'a [PathBuf],
  proc_root: &'a Path,
  deadline: &'a Deadline,
) -> ApplyContext<'a> {
  ApplyContext {
    now: fixed_now(),
    protected,
    proc_root,
    deadline,
    home: Path::new(""),
    uid: current_uid(),
    session_remove: None,
    devin_command: "devin-not-stubbed",
  }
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

  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![(old.clone(), PathResult::Kept("in-use".to_string()))]
  );
  assert!(old.is_dir());
}

#[test]
fn test_a_named_pipe_created_after_selection_keeps_the_candidate() {
  let (base, root) = temp_root();
  let old = make_tree(&root.join("old"));
  set_tree_mtime(&old, days_before_now(5));
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Tmp), vec![old.clone()]);

  let fifo = old.join("inner").join("pipe");
  make_fifo(&fifo);
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![(old.clone(), PathResult::Kept("fifo".to_string()))]
  );
  assert!(old.is_dir() && fifo.exists());
}

#[test]
fn test_a_socket_created_after_selection_keeps_the_candidate_as_a_socket() {
  let (base, root) = temp_root();
  let old = make_tree(&root.join("old"));
  set_tree_mtime(&old, days_before_now(5));
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Tmp), vec![old.clone()]);

  let _listener = UnixListener::bind(old.join("inner").join("sock")).unwrap();
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![(old.clone(), PathResult::Kept("socket".to_string()))]
  );
  assert!(old.is_dir());
}

#[test]
fn test_a_process_table_wide_enough_to_split_keeps_only_the_candidate_a_process_holds() {
  let (base, root) = temp_root();
  let held = make_tree(&root.join("held"));
  set_tree_mtime(&held, days_before_now(5));
  let free = make_tree(&root.join("free"));
  set_tree_mtime(&free, days_before_now(5));
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  // Enough same-uid processes that one read splits across threads; only one holds a candidate.
  for index in 0..80 {
    hold_open(
      &proc_root,
      &format!("{}", 1_000 + index),
      &base.path().join(format!("elsewhere-{index}")),
    );
  }
  hold_open(&proc_root, "5000", &held.join("inner"));
  let deadline = never_expires();

  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  let mut results = outcome_results(&outcome.outcomes);
  results.sort_by(|left, right| left.0.cmp(&right.0));
  let mut expected = vec![
    (held.clone(), PathResult::Kept("in-use".to_string())),
    (free.clone(), PathResult::Deleted),
  ];
  expected.sort_by(|left, right| left.0.cmp(&right.0));
  assert_eq!(results, expected);
  assert!(held.is_dir() && !free.exists());
}

#[test]
fn test_a_path_held_through_a_symbolic_link_keeps_the_candidate_the_link_names() {
  let (base, root) = temp_root();
  let old = make_tree(&root.join("old"));
  set_tree_mtime(&old, days_before_now(5));
  let alias = base.path().join("alias");
  symlink(&root, &alias).unwrap();
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();

  // The process names the candidate through the link, so its held path is the link's target.
  hold_open(&proc_root, "4242", &alias.join("old").join("inner"));
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![(old.clone(), PathResult::Kept("in-use".to_string()))]
  );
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
    age: AgeLine::Unchanged { hours: 24 },
    candidates: vec![Candidate {
      path: stray.clone(),
      bytes: 0,
      root: real_root,
      uv_cache: None,
      devin_session: None,
    }],
    in_use: Vec::new(),
    kept: Vec::new(),
    skipped: Vec::new(),
  });

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert!(
    outcome.stopped.as_deref().is_some_and(|reason| reason.contains("outside its class root"))
  );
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
    vec![
      (a.clone(), PathResult::Deleted),
      (b.clone(), PathResult::NotRun),
      (c.clone(), PathResult::NotRun)
    ]
  );
  assert_eq!(outcome.stopped.as_deref(), Some("run deadline of 2 s exceeded"));
  assert!(!a.exists() && b.is_dir() && c.is_dir());
}

#[test]
fn test_deadline_order_attempts_the_largest_candidates_first() {
  let (base, root) = temp_root();
  let small = root.join("small");
  let medium = root.join("medium");
  let large = root.join("large");
  for (path, bytes) in [(&small, 1_024), (&medium, 8_192), (&large, 32_768)] {
    fs::write(path, vec![b'x'; bytes]).unwrap();
    set_mtime(path, days_before_now(5));
  }
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  let deadline = Deadline::start(StepClock::new(Duration::from_secs(1)), Some(2));

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![
      (large.clone(), PathResult::Deleted),
      (medium.clone(), PathResult::NotRun),
      (small.clone(), PathResult::NotRun),
    ]
  );
  assert_eq!(outcome.stopped.as_deref(), Some("run deadline of 2 s exceeded"));
  assert!(!large.exists() && medium.is_file() && small.is_file());
}

/// The bytes an entry's own inode holds on disk, as the sweep measures them.
fn blocks_of(path: &Path) -> u64 {
  fs::symlink_metadata(path).unwrap().blocks() * 512
}

/// The listed bytes a selection gives `path`.
fn listed_of(selections: &[ClassSelection], path: &Path) -> u64 {
  selections
    .iter()
    .flat_map(|selection| &selection.candidates)
    .find(|candidate| candidate.path == path)
    .unwrap()
    .bytes
}

/// The freed bytes of the outcome for `path`.
fn freed_of(outcomes: &[PathOutcome], path: &Path) -> u64 {
  outcomes.iter().find(|outcome| outcome.path == path).unwrap().freed
}

/// Hard links that cross the candidates of the freed rule, under `root`. `env` holds `own.bin`, and `pair_a` with its
/// second link `pair_b`. `shared.bin` in `env` is a link to `outside`, which lies beside the root. `copy1` and `copy2`
/// hold `x.bin`, which has its second link in the other copy. Every entry is older than the age line.
struct SharedLinks {
  env: PathBuf,
  copy1: PathBuf,
  copy2: PathBuf,
  outside: PathBuf,
}

fn shared_link_tree(base: &Path, root: &Path) -> SharedLinks {
  let outside = base.join("outside").join("shared.bin");
  fs::create_dir_all(outside.parent().unwrap()).unwrap();
  fs::write(&outside, vec![b's'; 1 << 20]).unwrap();
  let env = root.join("env");
  fs::create_dir_all(&env).unwrap();
  fs::hard_link(&outside, env.join("shared.bin")).unwrap();
  fs::write(env.join("own.bin"), vec![b'o'; 256 << 10]).unwrap();
  fs::write(env.join("pair_a"), vec![b'p'; 128 << 10]).unwrap();
  fs::hard_link(env.join("pair_a"), env.join("pair_b")).unwrap();
  let copy1 = root.join("copy1");
  let copy2 = root.join("copy2");
  fs::create_dir_all(&copy1).unwrap();
  fs::create_dir_all(&copy2).unwrap();
  fs::write(copy1.join("x.bin"), vec![b'x'; 64 << 10]).unwrap();
  fs::hard_link(copy1.join("x.bin"), copy2.join("x.bin")).unwrap();
  for tree in [&env, &copy1, &copy2] {
    set_tree_mtime(tree, days_before_now(5));
  }
  SharedLinks { env, copy1, copy2, outside }
}

#[test]
fn test_a_shared_inode_frees_once_on_the_removal_that_drops_its_last_link() {
  let (base, root) = temp_root();
  let tree = shared_link_tree(base.path(), &root);
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let own = tree.env.join("own.bin");
  let pair = tree.env.join("pair_a");
  let x = tree.copy1.join("x.bin");
  let x_blocks = blocks_of(&x);
  assert!(blocks_of(&own) > 0, "the fixture must allocate blocks");
  // The env candidate's listed bytes leave out shared.bin, whose other link is outside the root. copy1 and copy2 each
  // list only their directory, because x.bin's second link is in the other candidate.
  let env_listed = blocks_of(&tree.env) + blocks_of(&own) + blocks_of(&pair);
  let copy1_blocks = blocks_of(&tree.copy1);
  let copy2_blocks = blocks_of(&tree.copy2);
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  assert_eq!(listed_of(&selections, &tree.env), env_listed);
  assert_eq!(listed_of(&selections, &tree.copy1), copy1_blocks);
  assert_eq!(listed_of(&selections, &tree.copy2), copy2_blocks);

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert_eq!(outcome.stopped, None);
  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![
      (tree.env.clone(), PathResult::Deleted),
      (tree.copy1.clone(), PathResult::Deleted),
      (tree.copy2.clone(), PathResult::Deleted),
    ]
  );
  assert_eq!(freed_of(&outcome.outcomes, &tree.env), env_listed);
  // copy1 is removed first, since equal listed bytes keep path order, so copy2's removal drops x.bin's last link.
  assert_eq!(freed_of(&outcome.outcomes, &tree.copy1), copy1_blocks);
  assert_eq!(freed_of(&outcome.outcomes, &tree.copy2), copy2_blocks + x_blocks);
  assert_eq!(
    fs::symlink_metadata(&tree.outside).unwrap().nlink(),
    1,
    "the outside link keeps its file"
  );
}

#[test]
fn test_a_shared_inode_is_not_freed_while_its_last_link_sits_in_a_row_the_deadline_cuts() {
  let (base, root) = temp_root();
  let tree = shared_link_tree(base.path(), &root);
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let env_listed = blocks_of(&tree.env)
    + blocks_of(&tree.env.join("own.bin"))
    + blocks_of(&tree.env.join("pair_a"));
  let copy1_blocks = blocks_of(&tree.copy1);
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  // The clock reads once at the start and once before each path: the budget passes before the third path, copy2.
  let deadline = Deadline::start(StepClock::new(Duration::from_secs(1)), Some(3));

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert_eq!(outcome.stopped.as_deref(), Some("run deadline of 3 s exceeded"));
  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![
      (tree.env.clone(), PathResult::Deleted),
      (tree.copy1.clone(), PathResult::Deleted),
      (tree.copy2.clone(), PathResult::NotRun),
    ]
  );
  assert_eq!(freed_of(&outcome.outcomes, &tree.env), env_listed);
  // x.bin's other link survives in copy2, which did not run, so x.bin is counted nowhere.
  assert_eq!(freed_of(&outcome.outcomes, &tree.copy1), copy1_blocks);
  assert_eq!(freed_of(&outcome.outcomes, &tree.copy2), 0);
  assert_eq!(fs::symlink_metadata(tree.copy2.join("x.bin")).unwrap().nlink(), 1);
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
fn test_a_tree_with_another_users_directory_is_kept_unless_the_sweep_is_root() {
  let (base, root) = temp_root();
  let tree = make_tree(&root.join("tree"));
  let inner = tree.join("inner");
  fs::set_permissions(&inner, Permissions::from_mode(0o555)).unwrap();
  let _restore = RestorePermissions(inner.clone());
  set_tree_mtime(&tree, days_before_now(5));
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Tmp), vec![tree.clone()]);

  // Comparing with another uid makes this user's directories another owner's, which needs no root.
  let other = ApplyContext { uid: current_uid() + 1, ..context(&[], &proc_root, &deadline) };
  let outcome = apply(&selections, &other);

  assert_eq!(outcome.stopped, None);
  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![(tree.clone(), PathResult::Kept("other-owner".to_string()))]
  );
  assert!(inner.is_dir());
  assert_eq!(fs::metadata(&inner).unwrap().permissions().mode() & 0o777, 0o555);

  let as_root = ApplyContext { uid: 0, ..context(&[], &proc_root, &deadline) };
  let outcome = apply(&selections, &as_root);
  assert_eq!(outcome_results(&outcome.outcomes), vec![(tree.clone(), PathResult::Deleted)]);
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
fn test_apply_keeps_a_tree_that_became_unreadable_and_removes_the_next() {
  assert_ne!(current_uid(), 0, "an unreadable tree needs a non-root test user");
  let (base, root) = temp_root();
  let locked = make_tree(&root.join("locked"));
  // The larger candidate goes first, so the unreadable one comes before the other.
  fs::write(locked.join("big"), vec![1_u8; 1 << 20]).unwrap();
  let normal = make_tree(&root.join("normal"));
  set_tree_mtime(&root, days_before_now(5));
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();
  let _restore = lock(&locked.join("inner"));

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert_eq!(outcome.stopped, None);
  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![
      (locked.clone(), PathResult::Kept("unreadable".to_string())),
      (normal.clone(), PathResult::Deleted),
    ]
  );
  assert_eq!(freed_of(&outcome.outcomes, &locked), 0);
  assert!(locked.join("big").exists() && !normal.exists());

  // The delete itself cannot walk a `000` directory, and then removes nothing.
  let _restore_again = lock(&locked.join("inner"));
  let metadata = fs::symlink_metadata(&locked).unwrap();
  assert!(super::apply::delete(&locked, &metadata).is_err());
  assert!(locked.join("big").exists());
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
    age: AgeLine::Unchanged { hours: 24 },
    candidates: vec![Candidate {
      path: entry.clone(),
      bytes: 0,
      root: fs::canonicalize(&root).unwrap(),
      uv_cache: None,
      devin_session: None,
    }],
    in_use: Vec::new(),
    kept: Vec::new(),
    skipped: Vec::new(),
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

/// A same-uid process in a fake process table whose fd table and maps the kernel withholds. Its fd 3 holds `held` open,
/// but the fd entries cannot be read and the maps cannot be opened. Its command line names `held` too.
fn withheld_process(proc_root: &Path, pid: &str, held: &Path) -> RestorePermissions {
  let process = proc_root.join(pid);
  fs::create_dir_all(process.join("fd")).unwrap();
  // The fd directory lists, but each entry needs the search permission that the kernel's access check denies.
  symlink(held, process.join("fd").join("3")).unwrap();
  fs::set_permissions(process.join("fd"), Permissions::from_mode(0o400)).unwrap();
  fs::write(process.join("maps"), b"").unwrap();
  fs::set_permissions(process.join("maps"), Permissions::from_mode(0o000)).unwrap();
  fs::write(process.join("cmdline"), format!("sleep\0{}\0", held.display())).unwrap();
  fs::write(process.join("comm"), "sleep\n").unwrap();
  RestorePermissions(process.join("fd"))
}

#[test]
fn test_a_same_uid_process_whose_links_the_kernel_withholds_is_unreadable_and_keeps_its_cmdline_paths()
 {
  assert_ne!(current_uid(), 0, "a denied fd table needs a non-root test user");
  let (base, root) = temp_root();
  let old = make_tree(&root.join("old"));
  set_tree_mtime(&old, days_before_now(5));
  let proc_root = base.path().join("proc");
  let _restore = withheld_process(&proc_root, "4242", &old);
  let deadline = never_expires();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert!(
    outcome.stopped.is_none(),
    "a withheld process does not stop the run: {:?}",
    outcome.stopped
  );
  // The first denied read is the fd table's, so the errno it names is EACCES.
  let withheld = Unreadable::Withheld { comm: "sleep".to_string(), errno: "EACCES" };
  assert_eq!(outcome.unreadable, UnreadableProcesses::from([(4242, withheld)]));
  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![(old.clone(), PathResult::Kept("in-use".to_string()))]
  );
  assert!(old.is_dir());
}

#[test]
fn test_an_eio_read_of_a_same_uid_process_stops_the_run_and_removes_nothing() {
  let (base, root) = temp_root();
  let old = make_tree(&root.join("old"));
  set_tree_mtime(&old, days_before_now(5));
  let proc_root = base.path().join("proc");
  let process = proc_root.join("4242");
  fs::create_dir_all(&process).unwrap();
  fs::write(process.join("comm"), "sleep\n").unwrap();
  // A read of /proc/self/mem at offset 0 fails with EIO, since address 0 of this process is not mapped.
  symlink("/proc/self/mem", process.join("maps")).unwrap();
  let eio = fs::read(process.join("maps")).unwrap_err();
  assert_eq!(eio.raw_os_error(), Some(libc::EIO), "the fixture's read fails with EIO: {eio}");
  let deadline = never_expires();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert!(
    outcome.stopped.as_deref().is_some_and(|reason| reason.contains("4242")),
    "{:?}",
    outcome.stopped
  );
  assert_eq!(outcome_results(&outcome.outcomes), vec![(old.clone(), PathResult::NotRun)]);
  assert!(outcome.unreadable.is_empty(), "an EIO read is not a withheld process");
  assert!(old.is_dir());
}

/// A process that ends while the guard reads it: its command name is still there, and its links, fd table, maps and
/// command line are gone. The guard skips each missing read as a process that has ended, so the run goes on.
#[test]
fn test_a_process_that_ends_during_its_reads_is_skipped_and_the_run_goes_on() {
  let (base, root) = temp_root();
  let old = make_tree(&root.join("old"));
  set_tree_mtime(&old, days_before_now(5));
  let proc_root = base.path().join("proc");
  let process = proc_root.join("4242");
  fs::create_dir_all(&process).unwrap();
  fs::write(process.join("comm"), "sleep\n").unwrap();
  let deadline = never_expires();
  let selections = select(&section_for("tmp", &[&root], 24), fixed_inputs()).unwrap();

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));

  assert!(
    outcome.stopped.is_none(),
    "a process that ended does not stop the run: {:?}",
    outcome.stopped
  );
  assert!(outcome.unreadable.is_empty(), "a process that ended is not named as withheld");
  assert_eq!(outcome_results(&outcome.outcomes), vec![(old.clone(), PathResult::Deleted)]);
  assert!(!old.exists());
}

/// A UUID that a codex rollout file name ends in, which no record names.
const UNNAMED_ID: &str = "11111111-2222-3333-4444-555555555555";
/// The ids that session and run records name in the resume-guard tests.
const NAMED_CLAUDE_ID: &str = "66666666-7777-8888-9999-aaaaaaaaaaaa";
const NAMED_CODEX_ID: &str = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff";
const UNNAMED_CLAUDE_ID: &str = "22222222-3333-4444-5555-666666666666";

/// A section with one `transcripts` class over `roots` at its real age line of 168 hours.
fn transcripts_section(roots: &[PathBuf]) -> DiskSweepConfig {
  let roots: Vec<String> = roots.iter().map(|root| root.display().to_string()).collect();
  section(json!({"transcripts": {"roots": roots, "unchanged_hours": 168}}))
}

/// A step that breaks one record of a fixture home, named by the home directory it receives.
type Break = fn(&Path);

/// A step that writes one unreadable host file under the user's home or `/etc`, given as its two paths, and returns the
/// crontab command the host then uses.
type HostBreak = fn(&Path, &Path) -> String;

/// A codex rollout file named by `id` under `sessions`, last changed `days` days before the fixed clock.
fn codex_rollout(sessions: &Path, id: &str, days: i64) -> PathBuf {
  let directory = sessions.join("2026").join("11").join("01");
  fs::create_dir_all(&directory).unwrap();
  let path = directory.join(format!("rollout-2026-11-01T10-00-00-{id}.jsonl"));
  fs::write(&path, b"{}\n").unwrap();
  set_mtime(&path, days_before_now(days));
  path
}

/// A Claude transcript `<cwd>/<session>.jsonl` with its sidecar directory `<cwd>/<session>/`, which holds a subagent
/// transcript. Both were last changed `days` days before the fixed clock. Returns the transcript and the sidecar.
fn claude_transcript(cwd: &Path, session: &str, days: i64) -> (PathBuf, PathBuf) {
  fs::create_dir_all(cwd).unwrap();
  let transcript = cwd.join(format!("{session}.jsonl"));
  fs::write(&transcript, b"{}\n").unwrap();
  let sidecar = cwd.join(session);
  fs::create_dir_all(sidecar.join("subagents")).unwrap();
  fs::write(sidecar.join("subagents").join("agent.jsonl"), b"{}\n").unwrap();
  set_tree_mtime(&sidecar, days_before_now(days));
  set_mtime(&transcript, days_before_now(days));
  (transcript, sidecar)
}

/// A home whose one session and run records are valid, and one old codex rollout under `root` that names no id. Returns
/// the rollout and a section that selects the codex transcripts under `root`.
fn record_fixture(base: &Path, root: &Path) -> (PathBuf, DiskSweepConfig) {
  let session = base.join("home").join("sessions").join("sid");
  let run = session.join("data").join("runs").join("run1");
  fs::create_dir_all(&run).unwrap();
  fs::write(session.join("metadata.json"), "{}").unwrap();
  fs::write(run.join("metadata.json"), r#"{"id":"run1","session_id":"sid"}"#).unwrap();
  let sessions = root.join(".codex").join("sessions");
  let rollout = codex_rollout(&sessions, UNNAMED_ID, 10);
  (rollout, transcripts_section(&[sessions]))
}

#[test]
fn test_a_failed_record_read_fails_the_run_and_selects_no_transcript() {
  // Each break leaves the intact fixture's transcript selectable, so the failure is the only reason nothing is selected.
  let breaks: [(&str, Break); 3] = [
    ("a session record that is not JSON", |home: &Path| {
      fs::write(home.join("sessions").join("sid").join("metadata.json"), "{").unwrap();
    }),
    ("a sessions directory that is missing", |home: &Path| {
      fs::remove_dir_all(home.join("sessions")).unwrap();
    }),
    ("a run record that is not text", |home: &Path| {
      let record = home
        .join("sessions")
        .join("sid")
        .join("data")
        .join("runs")
        .join("run1")
        .join("metadata.json");
      fs::write(record, [0xff, 0xfe]).unwrap();
    }),
  ];
  for (name, break_record) in breaks {
    let (base, root) = temp_root();
    let (rollout, config) = record_fixture(base.path(), &root);
    let selections = select(&config, inputs_at(&base.path().join("home"))).unwrap();
    assert_eq!(
      candidate_paths(&selections, ClassName::Transcripts),
      vec![rollout],
      "{name}: intact fixture"
    );

    break_record(&base.path().join("home"));
    assert!(select(&config, inputs_at(&base.path().join("home"))).is_err(), "{name} fails the run");
  }
}

#[test]
fn test_an_unreadable_trigger_cron_file_or_host_config_fails_the_run() {
  let breaks: [(&str, Break); 3] = [
    ("a trigger file that cannot be read", |home: &Path| {
      let triggers = home.join("sessions").join("sid").join("triggers");
      fs::create_dir_all(&triggers).unwrap();
      symlink(triggers.join("missing.json"), triggers.join("broken.json")).unwrap();
    }),
    ("a cron file that is not YAML", |home: &Path| {
      let cron = home.join("config.d").join("cron.d");
      fs::create_dir_all(&cron).unwrap();
      fs::write(cron.join("job.yaml"), "job: [unclosed").unwrap();
    }),
    ("a host config that is not YAML", |home: &Path| {
      fs::write(home.join("config.yaml"), "key: [unclosed").unwrap();
    }),
  ];
  for (name, break_read) in breaks {
    let (base, root) = temp_root();
    let candidate = make_tree(&root.join("old"));
    set_tree_mtime(&candidate, days_before_now(5));
    let config = section_for("scripts_dirs", &[&root], 72);
    break_read(&base.path().join("home"));
    assert!(select(&config, inputs_at(&base.path().join("home"))).is_err(), "{name} fails the run");
  }
}

/// The path a test arms to vanish, given the profile home.
type Vanishing = fn(&Path) -> PathBuf;

#[test]
fn test_a_record_or_session_that_vanishes_after_the_load_looks_at_it_fails_the_run() {
  let arms: [(&str, Vanishing); 3] = [
    ("the session record", |home: &Path| home.join("sessions/sid/metadata.json")),
    ("the run record", |home: &Path| home.join("sessions/sid/data/runs/run1/metadata.json")),
    ("the run directory", |home: &Path| home.join("sessions/sid/data/runs/run1")),
  ];
  for (name, vanishing) in arms {
    let (base, root) = temp_root();
    let (rollout, config) = record_fixture(base.path(), &root);
    let home = base.path().join("home");
    let selections = select(&config, inputs_at(&home)).unwrap();
    assert_eq!(
      candidate_paths(&selections, ClassName::Transcripts),
      vec![rollout],
      "{name}: intact fixture"
    );

    super::age::VANISH_WHEN_LISTED.with(|armed| *armed.borrow_mut() = Some(vanishing(&home)));
    assert!(select(&config, inputs_at(&home)).is_err(), "{name} fails the run");
  }
}

#[test]
fn test_a_host_config_that_vanishes_after_the_load_looks_at_it_fails_the_run() {
  let (base, root) = temp_root();
  let candidate = make_tree(&root.join("old"));
  set_tree_mtime(&candidate, days_before_now(5));
  let config = section_for("scripts_dirs", &[&root], 72);
  let home = base.path().join("home");
  fs::create_dir_all(home.join("sessions")).unwrap();
  let host_config = home.join("config.yaml");
  fs::write(&host_config, "key: value\n").unwrap();
  let selections = select(&config, inputs_at(&home)).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::ScriptsDirs), vec![candidate]);

  super::age::VANISH_WHEN_LISTED.with(|armed| *armed.borrow_mut() = Some(host_config));
  assert!(select(&config, inputs_at(&home)).is_err(), "a vanished host config fails the run");
}

#[test]
fn test_a_path_that_config_star_builds_from_parts_is_kept() {
  charliebot_core::config::source::set_config_star_evaluator(charliebot_config_star::evaluate);
  let (base, root) = temp_root();
  let named = make_tree(&root.join("run-a"));
  let unnamed = make_tree(&root.join("run-b"));
  for tree in [&named, &unnamed] {
    set_tree_mtime(tree, days_before_now(5));
  }
  let config = section_for("scripts_dirs", &[&root], 72);
  let home = base.path().join("home");
  fs::create_dir_all(home.join("sessions")).unwrap();
  let source = format!(
    "root = {:?}\n{{\"backup\": {{\"password_file\": root + \"/run-\" + \"a\"}}}}\n",
    root.display().to_string()
  );
  fs::write(home.join("config.star"), source).unwrap();
  let selections = select(&config, inputs_at(&home)).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::ScriptsDirs), vec![unnamed]);

  fs::write(home.join("config.star"), "{\"backup\": nowhere}\n").unwrap();
  assert!(
    select(&config, inputs_at(&home)).is_err(),
    "a config that does not evaluate fails the run"
  );
}

#[test]
fn test_a_unit_directory_that_vanishes_after_the_load_looks_at_it_fails_the_run() {
  let (base, root) = temp_root();
  let candidate = make_tree(&root.join("old"));
  set_tree_mtime(&candidate, days_before_now(5));
  let config = section_for("scripts_dirs", &[&root], 72);
  let home = base.path().join("home");
  let user = base.path().join("user");
  let etc = base.path().join("etc");
  let units = user.join(".config/systemd/user");
  fs::create_dir_all(&units).unwrap();
  fs::write(units.join("ok.service"), "[Service]\nExecStart=/bin/true\n").unwrap();
  select(&config, host_inputs(&home, &user, &etc, NO_CRONTAB.to_string())).unwrap();

  super::age::VANISH_WHEN_LISTED.with(|armed| *armed.borrow_mut() = Some(units));
  let inputs = host_inputs(&home, &user, &etc, NO_CRONTAB.to_string());
  assert!(select(&config, inputs).is_err(), "a unit directory that vanishes fails the run");
}

#[test]
fn test_a_transcript_its_session_or_its_run_resumes_is_kept_and_an_unnamed_one_is_selected() {
  let (base, root) = temp_root();
  let session = base.path().join("home").join("sessions").join("sid");
  let run = session.join("data").join("runs").join("run1");
  fs::create_dir_all(&run).unwrap();
  fs::write(session.join("metadata.json"), json!({"cc_session_id": NAMED_CLAUDE_ID}).to_string())
    .unwrap();
  let run_record = json!({"id": "run1", "session_id": "sid", "native_session_id": NAMED_CODEX_ID});
  fs::write(run.join("metadata.json"), run_record.to_string()).unwrap();

  let cwd = root.join(".claude-work").join("projects").join("-work");
  let named_claude = claude_transcript(&cwd, NAMED_CLAUDE_ID, 10);
  let unnamed_claude = claude_transcript(&cwd, UNNAMED_CLAUDE_ID, 10);
  let named_codex = codex_rollout(&root.join(".codex").join("sessions"), NAMED_CODEX_ID, 10);
  let unnamed_codex = codex_rollout(&root.join(".codex").join("sessions"), UNNAMED_ID, 10);

  // The glob `.claude*` matches the `.claude-work` account directory, as the shell does.
  let config = transcripts_section(&[
    root.join(".claude*").join("projects"),
    root.join(".codex").join("sessions"),
  ]);
  let selections = select(&config, inputs_at(&base.path().join("home"))).unwrap();
  let mut expected = vec![unnamed_claude.0, unnamed_claude.1, unnamed_codex];
  expected.sort();
  assert_eq!(candidate_paths(&selections, ClassName::Transcripts), expected);
  // Each member of a kept unit names the record that keeps it: the session record for a Claude session, and the run
  // record for a codex run.
  let session_record = session.join("metadata.json");
  let mut kept_expected = vec![
    (named_claude.0, Guard::Resume, session_record.clone()),
    (named_claude.1, Guard::Resume, session_record),
    (named_codex, Guard::Resume, run.join("metadata.json")),
  ];
  kept_expected.sort();
  assert_eq!(kept_rows(&selections, ClassName::Transcripts), kept_expected);
}

#[test]
fn test_a_listed_codex_homes_sessions_are_codex_transcripts() {
  let (base, root) = temp_root();
  let login = root.join("second-login");
  let sessions = login.join("sessions");
  let (_, _) = record_fixture(base.path(), &root);
  let rollout = codex_rollout(&sessions, UNNAMED_ID, 10);
  let config = transcripts_section(&[sessions]);
  let home = base.path().join("home");

  assert!(select(&config, inputs_at(&home)).is_err(), "an unlisted home has no known layout");
  let listed = Inputs { codex_homes: vec![login], ..inputs_at(&home) };
  let selections = select(&config, listed).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Transcripts), vec![rollout]);
}

#[test]
fn test_a_codex_rollout_is_kept_by_the_id_that_ends_its_name() {
  let (base, root) = temp_root();
  let session = base.path().join("home").join("sessions").join("sid");
  let run = session.join("data").join("runs").join("run1");
  fs::create_dir_all(&run).unwrap();
  fs::write(session.join("metadata.json"), "{}").unwrap();
  let run_record = json!({"id": "run1", "session_id": "sid", "native_session_id": NAMED_CODEX_ID});
  fs::write(run.join("metadata.json"), run_record.to_string()).unwrap();

  // Both rollouts are equally old, so only the id at the end of the name tells the named one apart.
  let sessions = root.join(".codex").join("sessions");
  let _named = codex_rollout(&sessions, NAMED_CODEX_ID, 10);
  let unnamed = codex_rollout(&sessions, UNNAMED_ID, 10);

  let selections =
    select(&transcripts_section(&[sessions]), inputs_at(&base.path().join("home"))).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Transcripts), vec![unnamed]);
}

#[test]
fn test_a_transcript_root_without_a_known_layout_fails_the_run() {
  let (base, root) = temp_root();
  // CharlieBot's own sessions directory is a hidden home's `sessions`, but its `.jsonl` files are session stores, not
  // transcripts, so it has no known layout.
  let store = root.join(".charliebot").join("sessions");
  fs::create_dir_all(store.join("sid")).unwrap();
  let chat_events = store.join("sid").join("chat_events.jsonl");
  fs::write(&chat_events, b"{}\n").unwrap();
  set_mtime(&chat_events, days_before_now(10));

  let error =
    select(&transcripts_section(&[store]), inputs_at(&base.path().join("home"))).unwrap_err();
  assert!(format!("{error:#}").contains("has no known layout"), "{error:#}");
}

#[test]
fn test_a_sidecar_directory_is_selected_with_its_transcript_and_kept_with_it() {
  let (base, root) = temp_root();
  let cwd = root.join(".claude-work").join("projects").join("-work");
  let old = claude_transcript(&cwd, "old-session", 10);
  // A fresh transcript keeps its old sidecar: the unit is changed as a whole.
  let fresh = claude_transcript(&cwd, "fresh-session", 10);
  set_mtime(&fresh.0, days_before_now(1));

  let charlie = root.join(".charlie-code").join("sessions");
  fs::create_dir_all(charlie.join("abc.d").join("inner")).unwrap();
  fs::write(charlie.join("abc.json"), b"{}").unwrap();
  fs::write(charlie.join("abc.d").join("inner").join("file"), b"x").unwrap();
  set_tree_mtime(&charlie.join("abc.d"), days_before_now(10));
  set_mtime(&charlie.join("abc.json"), days_before_now(10));

  let config = transcripts_section(&[root.join(".claude*").join("projects"), charlie.clone()]);
  let selections = select(&config, inputs_at(&base.path().join("home"))).unwrap();
  let mut expected = vec![old.0, old.1, charlie.join("abc.json"), charlie.join("abc.d")];
  expected.sort();
  assert_eq!(candidate_paths(&selections, ClassName::Transcripts), expected);
}

#[test]
fn test_a_directory_without_its_transcript_file_is_not_selected() {
  let (base, root) = temp_root();
  // Claude keeps a `memory` directory beside the transcripts of its project. It names no transcript, so it is no unit.
  let cwd = root.join(".claude-work").join("projects").join("-work");
  let memory = cwd.join("memory");
  fs::create_dir_all(&memory).unwrap();
  fs::write(memory.join("notes.md"), b"notes").unwrap();
  set_tree_mtime(&memory, days_before_now(10));

  let charlie = root.join(".charlie-code").join("sessions");
  fs::create_dir_all(charlie.join("orphan.d")).unwrap();
  fs::write(charlie.join("orphan.d").join("file"), b"x").unwrap();
  set_tree_mtime(&charlie.join("orphan.d"), days_before_now(10));

  let config = transcripts_section(&[root.join(".claude*").join("projects"), charlie]);
  let selections = select(&config, inputs_at(&base.path().join("home"))).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Transcripts), Vec::<PathBuf>::new());
}

#[test]
fn test_a_transcript_unit_whose_recent_member_vanishes_mid_scan_is_kept_whole() {
  let (base, root) = temp_root();
  let cwd = root.join(".claude-work").join("projects").join("-work");
  // The sidecar is old and the transcript is recent. The walk lists the transcript and then loses it, so the transcript
  // has no settled age; the old sidecar alone would make the unit selectable.
  let (transcript, _sidecar) = claude_transcript(&cwd, "session", 10);
  set_mtime(&transcript, days_before_now(1));
  super::age::VANISH_WHEN_LISTED.with(|armed| *armed.borrow_mut() = Some(transcript.clone()));

  let config = transcripts_section(&[root.join(".claude*").join("projects")]);
  let selections = select(&config, inputs_at(&base.path().join("home"))).unwrap();
  assert!(!transcript.exists(), "the scan did not list the transcript before it vanished");
  assert_eq!(candidate_paths(&selections, ClassName::Transcripts), Vec::<PathBuf>::new());
}

/// A removal whose tree loses an entry during its owner-writable walk reports the path as gone, not as failed. The walk
/// goes on past the vanished entry, so a read-only directory listed after it is still removable.
#[test]
fn a_tree_that_loses_an_entry_during_the_removal_walk_is_gone_not_failed() {
  let (_base, root) = temp_root();
  let tree = root.join("tree");
  let vanishing = tree.join("a-vanishing");
  fs::create_dir_all(vanishing.join("inner")).unwrap();
  let read_only = tree.join("b-read-only");
  fs::create_dir_all(&read_only).unwrap();
  fs::write(read_only.join("file"), b"content").unwrap();
  fs::set_permissions(&read_only, Permissions::from_mode(0o555)).unwrap();
  let metadata = fs::symlink_metadata(&tree).unwrap();
  super::age::VANISH_WHEN_LISTED.with(|armed| *armed.borrow_mut() = Some(vanishing.clone()));

  let removal = super::apply::delete(&tree, &metadata).expect("a vanished entry is not a failure");

  assert_eq!(removal, Removal::Gone);
  assert!(!vanishing.exists(), "the armed entry vanished during the walk");
  assert!(!tree.exists(), "the rest of the tree is removed");
}

#[test]
fn test_a_transcript_unit_whose_member_vanishes_after_listing_is_kept_whole() {
  let (base, root) = temp_root();
  let projects = root.join(".claude-work").join("projects");
  let cwd = projects.join("-work");
  let (transcript, sidecar) = claude_transcript(&cwd, "session", 10);
  // The unit lists both members, then the transcript vanishes before the unit is admitted. The old sidecar alone is
  // old enough to select, so the unit must stay whole.
  fs::remove_file(&transcript).unwrap();
  let inputs = inputs_at(&base.path().join("home"));
  let records = GuardRecords::load(&inputs).unwrap();
  let mut kept = Vec::new();
  let judge = Judge { now: inputs.now, hours: 168, class: ClassName::Transcripts, resume: true };
  let unit = super::transcripts::admit(
    &charliebot_core::paths::realpath(&projects),
    &[transcript, sidecar],
    &[],
    judge,
    &records,
    &mut kept,
  )
  .unwrap();
  assert!(
    unit.is_none(),
    "a unit whose member vanished is kept whole, not selected by its sidecar alone"
  );
}

#[test]
fn test_paths_named_by_a_pending_trigger_a_cron_prompt_or_a_login_command_are_kept() {
  let (base, root) = temp_root();
  let scripts = root.join("scripts");
  for name in ["by-trigger", "by-fired-trigger", "by-cron", "by-login", "by-other-config", "plain"]
  {
    let tree = make_tree(&scripts.join(name));
    set_tree_mtime(&tree, days_before_now(5));
  }
  let home = base.path().join("home");
  let triggers = home.join("sessions").join("sid").join("triggers");
  fs::create_dir_all(&triggers).unwrap();
  let pending = json!({
    "id": "pending",
    "session_id": "sid",
    "fire_at": "2026-12-05T00:00:00Z",
    "created_at": "2026-12-04T00:00:00Z",
    "message": format!("resume {}", scripts.join("by-trigger").display()),
  });
  fs::write(triggers.join("pending.json"), pending.to_string()).unwrap();
  // Only a pending trigger keeps the path it names; a fired one does not.
  let fired = json!({
    "id": "fired",
    "session_id": "sid",
    "fire_at": "2026-12-05T00:00:00Z",
    "created_at": "2026-12-04T00:00:00Z",
    "message": format!("resume {}", scripts.join("by-fired-trigger").display()),
    "status": "fired",
  });
  fs::write(triggers.join("fired.json"), fired.to_string()).unwrap();
  let cron = home.join("config.d").join("cron.d");
  fs::create_dir_all(&cron).unwrap();
  let prompt = scripts.join("by-cron").join("prompt.md");
  fs::write(
    cron.join("job.yaml"),
    format!("handler: disk_sweep\nprompt_file: \"{}\"\n", prompt.display()),
  )
  .unwrap();
  let other_config = home.join("config.d").join("other.d");
  fs::create_dir_all(&other_config).unwrap();
  fs::write(
    other_config.join("section.yaml"),
    format!("path: \"{}\"\n", scripts.join("by-other-config").display()),
  )
  .unwrap();
  let login = scripts.join("by-login").join("login.sh");
  fs::write(home.join("config.yaml"), format!("login_command: \"sh {}\"\n", login.display()))
    .unwrap();

  let selections = select(&section_for("scripts_dirs", &[&scripts], 72), inputs_at(&home)).unwrap();
  let mut expected =
    vec![scripts.join("by-fired-trigger"), scripts.join("by-other-config"), scripts.join("plain")];
  expected.sort();
  assert_eq!(candidate_paths(&selections, ClassName::ScriptsDirs), expected);
  // Each kept path names the record that keeps it: the pending trigger's file, the cron file or the host config.
  let mut kept_expected = vec![
    (scripts.join("by-trigger"), Guard::Reference, triggers.join("pending.json")),
    (scripts.join("by-cron"), Guard::Reference, cron.join("job.yaml")),
    (scripts.join("by-login"), Guard::Reference, home.join("config.yaml")),
  ];
  kept_expected.sort();
  assert_eq!(kept_rows(&selections, ClassName::ScriptsDirs), kept_expected);
}

/// The `scripts` directory of the user home `user`, with one tree five days old for each of `names`.
fn scripts_with_old_trees(user: &Path, names: &[&str]) -> PathBuf {
  let scripts = user.join("scripts");
  for name in names {
    set_tree_mtime(&make_tree(&scripts.join(name)), days_before_now(5));
  }
  scripts
}

/// The inputs of a host whose user's home is `user`, whose `/etc` is `etc`, and whose crontab command is
/// `crontab_command`. The profile home is `home`.
fn host_inputs(home: &Path, user: &Path, etc: &Path, crontab_command: String) -> Inputs {
  let services = HostServices {
    user_home: user.to_path_buf(),
    etc_dir: etc.to_path_buf(),
    crontab_command,
    devin_command: "devin-not-stubbed".to_string(),
  };
  Inputs { services, ..inputs_at(home) }
}

#[test]
fn test_a_systemd_unit_naming_a_scripts_dir_through_the_home_specifier_keeps_it_and_names_the_unit()
{
  let (base, _root) = temp_root();
  let user = base.path().join("user");
  let scripts = scripts_with_old_trees(&user, &["x", "xy"]);
  let units = user.join(".config/systemd/user");
  fs::create_dir_all(&units).unwrap();
  let unit = units.join("aigw-forwarder.service");
  fs::write(&unit, "[Service]\nExecStart=%h/scripts/x/run.py\n").unwrap();

  let inputs =
    host_inputs(&base.path().join("home"), &user, &base.path().join("etc"), NO_CRONTAB.to_string());
  let selections = select(&section_for("scripts_dirs", &[&scripts], 72), inputs).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::ScriptsDirs), vec![scripts.join("xy")]);
  assert_eq!(
    kept_rows(&selections, ClassName::ScriptsDirs),
    vec![(scripts.join("x"), Guard::Reference, unit)]
  );
}

#[test]
fn test_drop_ins_wants_links_and_system_units_keep_the_paths_they_name_and_other_files_do_not() {
  let (base, _root) = temp_root();
  let user = base.path().join("user");
  let etc = base.path().join("etc");
  let scripts = scripts_with_old_trees(&user, &["b", "c", "d", "e", "g"]);
  let units = user.join(".config/systemd/user");
  // A `.conf` drop-in under `<unit>.d` is read. A file in the unit directory that is no unit file is not.
  fs::create_dir_all(units.join("b.service.d")).unwrap();
  fs::write(units.join("b.service.d/override.conf"), "[Service]\nWorkingDirectory=%h/scripts/b\n")
    .unwrap();
  fs::write(units.join("c.service"), "[Service]\nExecStart=%h/scripts/c/run\n").unwrap();
  fs::write(units.join("notes.txt"), "%h/scripts/e\n").unwrap();
  // A `*.wants` link is read as the unit it points to, here a unit outside every unit directory.
  let linked = base.path().join("lib").join("g.service");
  fs::create_dir_all(linked.parent().unwrap()).unwrap();
  fs::write(&linked, "[Service]\nExecStart=%h/scripts/g/run\n").unwrap();
  fs::create_dir_all(units.join("default.target.wants")).unwrap();
  let wants = units.join("default.target.wants/g.service");
  symlink(&linked, &wants).unwrap();
  // A unit in the system directory is read from `/etc/systemd/system`.
  fs::create_dir_all(etc.join("systemd/system")).unwrap();
  let system_unit = etc.join("systemd/system/d.service");
  fs::write(&system_unit, "[Service]\nExecStart=%h/scripts/d/x.sh\n").unwrap();

  let inputs = host_inputs(&base.path().join("home"), &user, &etc, NO_CRONTAB.to_string());
  let selections = select(&section_for("scripts_dirs", &[&scripts], 72), inputs).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::ScriptsDirs), vec![scripts.join("e")]);
  assert_eq!(
    kept_rows(&selections, ClassName::ScriptsDirs),
    vec![
      (scripts.join("b"), Guard::Reference, units.join("b.service.d/override.conf")),
      (scripts.join("c"), Guard::Reference, units.join("c.service")),
      (scripts.join("d"), Guard::Reference, system_unit),
      (scripts.join("g"), Guard::Reference, wants),
    ]
  );
}

#[test]
fn test_a_wants_link_whose_target_is_absent_names_nothing() {
  let (base, _root) = temp_root();
  let user = base.path().join("user");
  let scripts = scripts_with_old_trees(&user, &["old"]);
  let units = user.join(".config/systemd/user");
  fs::create_dir_all(units.join("default.target.wants")).unwrap();
  symlink(units.join("missing.service"), units.join("default.target.wants/missing.service"))
    .unwrap();

  let inputs =
    host_inputs(&base.path().join("home"), &user, &base.path().join("etc"), NO_CRONTAB.to_string());
  let selections = select(&section_for("scripts_dirs", &[&scripts], 72), inputs).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::ScriptsDirs), vec![scripts.join("old")]);
}

#[test]
fn test_the_user_crontab_and_the_system_crontabs_keep_the_paths_they_name_through_the_home() {
  let (base, _root) = temp_root();
  let user = base.path().join("user");
  let etc = base.path().join("etc");
  let scripts = scripts_with_old_trees(&user, &["f", "g", "h", "y"]);
  // The user's crontab comes from its command, here a file's text: `$HOME` names the user's home.
  let crontab = base.path().join("crontab.txt");
  fs::write(&crontab, "0 3 * * * $HOME/scripts/y/job.sh\n").unwrap();
  let command = format!("cat '{}'", crontab.display());
  fs::create_dir_all(etc.join("cron.d")).unwrap();
  let system_crontab = etc.join("crontab");
  fs::write(&system_crontab, "0 4 * * * root ${HOME}/scripts/f/run.sh\n").unwrap();
  let cron_file = etc.join("cron.d/g-job");
  fs::write(&cron_file, "*/5 * * * * root ~/scripts/g/tick.sh\n").unwrap();

  let inputs = host_inputs(&base.path().join("home"), &user, &etc, command.clone());
  let selections = select(&section_for("scripts_dirs", &[&scripts], 72), inputs).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::ScriptsDirs), vec![scripts.join("h")]);
  assert_eq!(
    kept_rows(&selections, ClassName::ScriptsDirs),
    vec![
      (scripts.join("f"), Guard::Reference, system_crontab),
      (scripts.join("g"), Guard::Reference, cron_file),
      (scripts.join("y"), Guard::Reference, PathBuf::from(command)),
    ]
  );
}

#[test]
fn test_an_unreadable_unit_or_crontab_fails_the_run_and_missing_ones_name_nothing() {
  // With no unit directory, no `/etc/cron.d` and no `/etc/crontab`, and a user with no crontab, nothing is named.
  let (base, _root) = temp_root();
  let user = base.path().join("user");
  let scripts = scripts_with_old_trees(&user, &["old"]);
  let inputs =
    host_inputs(&base.path().join("home"), &user, &base.path().join("etc"), NO_CRONTAB.to_string());
  let selections = select(&section_for("scripts_dirs", &[&scripts], 72), inputs).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::ScriptsDirs), vec![scripts.join("old")]);

  let breaks: [(&str, HostBreak); 5] = [
    ("a unit file that is a dangling link", |user: &Path, _etc: &Path| {
      let units = user.join(".config/systemd/user");
      fs::create_dir_all(&units).unwrap();
      symlink(units.join("missing.service"), units.join("broken.service")).unwrap();
      NO_CRONTAB.to_string()
    }),
    ("a unit file that is not text", |user: &Path, _etc: &Path| {
      let units = user.join(".config/systemd/user");
      fs::create_dir_all(&units).unwrap();
      fs::write(units.join("bad.service"), [0xff, 0xfe]).unwrap();
      NO_CRONTAB.to_string()
    }),
    ("a system drop-in that is not text", |_user: &Path, etc: &Path| {
      let dropin = etc.join("systemd/system/x.service.d");
      fs::create_dir_all(&dropin).unwrap();
      fs::write(dropin.join("a.conf"), [0xff]).unwrap();
      NO_CRONTAB.to_string()
    }),
    ("a cron.d file that is not text", |_user: &Path, etc: &Path| {
      fs::create_dir_all(etc.join("cron.d")).unwrap();
      fs::write(etc.join("cron.d/bad"), [0xff]).unwrap();
      NO_CRONTAB.to_string()
    }),
    ("a crontab command that fails", |_user: &Path, _etc: &Path| {
      "echo boom >&2; exit 2".to_string()
    }),
  ];
  for (name, break_read) in breaks {
    let (base, _root) = temp_root();
    let user = base.path().join("user");
    let etc = base.path().join("etc");
    let scripts = scripts_with_old_trees(&user, &["old"]);
    let crontab_command = break_read(&user, &etc);
    let inputs = host_inputs(&base.path().join("home"), &user, &etc, crontab_command);
    assert!(
      select(&section_for("scripts_dirs", &[&scripts], 72), inputs).is_err(),
      "{name} fails the run"
    );
  }
}

const DAY: i64 = 24 * 3600;
const OPEN_CLAUDE_ID: &str = "cccccccc-1111-2222-3333-444444444444";
const EDGE_CLAUDE_ID: &str = "dddddddd-0000-4444-8888-cccccccccccc";

/// A removal hook as the session path removal hook performs it: a tree whole, anything else as one entry.
fn remove_session_path(_home: &Path, path: &Path) -> anyhow::Result<SessionPathRemoval> {
  if fs::symlink_metadata(path)?.is_dir() {
    fs::remove_dir_all(path)?;
  } else {
    fs::remove_file(path)?;
  }
  Ok(SessionPathRemoval::Removed)
}

/// A removal hook that refuses every path, so a delete through it leaves each path in place.
fn refuse_session_path(_home: &Path, path: &Path) -> anyhow::Result<SessionPathRemoval> {
  anyhow::bail!("refused {}", path.display())
}

/// The inputs of a selection with the session path removal hook registered.
fn inputs_with_session_remove(home: &Path) -> Inputs {
  Inputs { session_remove: Some(remove_session_path), ..inputs_at(home) }
}

/// The RFC 3339 instant `seconds` before the fixed clock.
fn closed_at(seconds: i64) -> String {
  (fixed_now() - TimeDelta::seconds(seconds)).to_rfc3339()
}

/// A session directory under `home` with its metadata and, when `closed` is set, one `task_closed` event at that time.
fn make_session(home: &Path, id: &str, metadata: &Value, closed: Option<String>) -> PathBuf {
  let session = home.join("sessions").join(id);
  fs::create_dir_all(session.join("data")).unwrap();
  fs::write(session.join("metadata.json"), metadata.to_string()).unwrap();
  if let Some(timestamp) = closed {
    let event = json!({"type": "task_closed", "timestamp": timestamp});
    fs::write(session.join("data").join("chat_events.jsonl"), format!("{event}\n")).unwrap();
  }
  session
}

/// A run of `session`: a run record, a conclusion set, a prompt snapshot, a log, and a tree. Returns the run directory.
fn make_run(session: &Path, run: &str) -> PathBuf {
  let session_id = session.file_name().unwrap().to_str().unwrap();
  let dir = session.join("data").join("runs").join(run);
  fs::create_dir_all(dir.join("work").join("inner")).unwrap();
  fs::write(dir.join("metadata.json"), json!({"id": run, "session_id": session_id}).to_string())
    .unwrap();
  fs::write(dir.join("report.md"), b"# Report").unwrap();
  fs::write(dir.join("findings.md"), b"findings").unwrap();
  fs::write(dir.join("conclusion.md"), b"# Conclusion").unwrap();
  fs::write(dir.join("prompt_snapshot.json"), b"{}").unwrap();
  fs::write(dir.join("output.log"), b"log").unwrap();
  fs::write(dir.join("work").join("inner").join("file"), b"content").unwrap();
  dir
}

#[test]
fn test_run_files_are_selected_past_thirty_days_from_close_and_keep_the_run_record() {
  let (base, _root) = temp_root();
  let home = base.path().join("home");
  let stale = make_session(&home, "stale", &json!({}), Some(closed_at(30 * DAY + 1)));
  let edge = make_session(&home, "edge", &json!({}), Some(closed_at(30 * DAY)));
  let archived = make_session(
    &home,
    "archived",
    &json!({"status": "archived", "updated_at": closed_at(31 * DAY)}),
    None,
  );
  let open = make_session(&home, "open", &json!({}), None);
  let stale_run = make_run(&stale, "run1");
  make_run(&edge, "run1");
  let archived_run = make_run(&archived, "run1");
  make_run(&open, "run1");

  let selections =
    select(&section(json!({"run_files": {}})), inputs_with_session_remove(&home)).unwrap();
  let mut found = candidate_paths(&selections, ClassName::RunFiles);
  found.sort();
  let mut expected = vec![
    stale_run.join("output.log"),
    stale_run.join("prompt_snapshot.json"),
    stale_run.join("work"),
    archived_run.join("output.log"),
    archived_run.join("prompt_snapshot.json"),
    archived_run.join("work"),
  ];
  expected.sort();
  assert_eq!(found, expected);
}

#[test]
fn test_run_files_age_is_the_configured_days_from_close() {
  let (base, _root) = temp_root();
  let home = base.path().join("home");
  let past = make_session(&home, "past", &json!({}), Some(closed_at(6 * DAY)));
  let within = make_session(&home, "within", &json!({}), Some(closed_at(4 * DAY)));
  let past_run = make_run(&past, "run1");
  make_run(&within, "run1");

  let config = section(json!({"run_files": {"days": 5}}));
  let selections = select(&config, inputs_with_session_remove(&home)).unwrap();
  let mut found = candidate_paths(&selections, ClassName::RunFiles);
  found.sort();
  let mut expected =
    vec![past_run.join("output.log"), past_run.join("prompt_snapshot.json"), past_run.join("work")];
  expected.sort();
  assert_eq!(found, expected);
}

#[test]
fn test_run_files_selects_the_pre_land_checkout_of_a_closed_session_on_the_day_of_the_close() {
  let (base, _root) = temp_root();
  let home = base.path().join("home");
  let closed = make_session(&home, "closed", &json!({}), Some(closed_at(1)));
  let open = make_session(&home, "open", &json!({}), None);
  for session in [&closed, &open] {
    fs::create_dir_all(session.join("pre-land-tree")).unwrap();
    for name in ["pre-land.log", "landing.json", "memo.md"] {
      fs::write(session.join(name), b"kept").unwrap();
    }
  }
  // Its run files still wait for `days`.
  make_run(&closed, "run1");

  let selections =
    select(&section(json!({"run_files": {}})), inputs_with_session_remove(&home)).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::RunFiles), [closed.join("pre-land-tree")]);
}

#[test]
fn test_run_files_is_refused_while_the_session_removal_hook_is_absent() {
  let (base, _root) = temp_root();
  let home = base.path().join("home");
  let stale = make_session(&home, "stale", &json!({}), Some(closed_at(31 * DAY)));
  make_run(&stale, "run1");
  let classes = section(json!({"run_files": {}}));

  let error = select(&classes, fixed_inputs()).unwrap_err();
  assert!(format!("{error:#}").contains("run_files"), "{error:#}");
  assert!(format!("{error:#}").contains("session path removal hook"), "{error:#}");
  select(&classes, inputs_with_session_remove(&home)).unwrap();
}

#[test]
fn test_a_run_file_a_process_holds_is_kept_and_the_rest_leave_through_the_hook() {
  let (base, _root) = temp_root();
  let home = base.path().join("home");
  let stale = make_session(&home, "stale", &json!({}), Some(closed_at(31 * DAY)));
  let run = make_run(&stale, "run1");
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let selections =
    select(&section(json!({"run_files": {}})), inputs_with_session_remove(&home)).unwrap();

  hold_open(&proc_root, "4242", &run.join("output.log"));
  let context = ApplyContext {
    home: &home,
    session_remove: Some(remove_session_path),
    ..context(&[], &proc_root, &deadline)
  };
  let outcome = apply(&selections, &context);
  let results = outcome_results(&outcome.outcomes);

  assert_eq!(outcome.stopped, None);
  assert_eq!(results.len(), 3, "{results:?}");
  assert!(results.contains(&(run.join("output.log"), PathResult::Kept("in-use".to_string()))));
  assert!(results.contains(&(run.join("work"), PathResult::Deleted)));
  assert!(results.contains(&(run.join("prompt_snapshot.json"), PathResult::Deleted)));
  assert!(run.join("output.log").exists() && !run.join("work").exists());
  assert!(run.join("metadata.json").exists() && !run.join("prompt_snapshot.json").exists());
  assert!(run.join("report.md").exists() && run.join("findings.md").exists());
  assert!(run.join("conclusion.md").exists());
}

#[test]
fn test_a_run_file_leaves_only_through_the_session_removal_hook() {
  let (base, _root) = temp_root();
  let home = base.path().join("home");
  let stale = make_session(&home, "stale", &json!({}), Some(closed_at(31 * DAY)));
  let run = make_run(&stale, "run1");
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let selections =
    select(&section(json!({"run_files": {}})), inputs_with_session_remove(&home)).unwrap();

  let context = ApplyContext {
    home: &home,
    session_remove: Some(refuse_session_path),
    ..context(&[], &proc_root, &deadline)
  };
  let outcome = apply(&selections, &context);
  let results = outcome_results(&outcome.outcomes);

  assert_eq!(results.len(), 3, "{results:?}");
  assert!(results.iter().all(|(_, result)| matches!(result, PathResult::Failed(_))), "{results:?}");
  assert!(run.join("output.log").exists() && run.join("work").exists());
  assert!(run.join("prompt_snapshot.json").exists() && run.join("metadata.json").exists());
}

/// A `run_files` section whose protected paths are `protected`.
fn run_files_section(protected: &[&Path]) -> DiskSweepConfig {
  let protected: Vec<&str> = protected.iter().map(|path| path.to_str().unwrap()).collect();
  serde_json::from_value(json!({
    "classes": {"run_files": {}},
    "protected": protected,
    "run_deadline_seconds": 300,
  }))
  .unwrap()
}

#[test]
fn test_run_files_removes_a_closed_run_log_under_a_protected_session_store_and_keeps_the_rest() {
  let (base, _root) = temp_root();
  let home = base.path().join("home");
  let sessions = home.join("sessions");
  let stale = make_session(&home, "stale", &json!({}), Some(closed_at(31 * DAY)));
  fs::write(stale.join("memo.md"), b"memo").unwrap();
  let run = make_run(&stale, "run1");
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let config = run_files_section(&[&sessions]);
  let selections = select(&config, inputs_with_session_remove(&home)).unwrap();
  let mut found = candidate_paths(&selections, ClassName::RunFiles);
  found.sort();
  let mut expected =
    vec![run.join("output.log"), run.join("prompt_snapshot.json"), run.join("work")];
  expected.sort();
  assert_eq!(found, expected);

  let protected = super::protected_paths(&config).unwrap();
  let context = ApplyContext {
    home: &home,
    session_remove: Some(remove_session_path),
    ..context(&protected, &proc_root, &deadline)
  };
  let outcome = apply(&selections, &context);
  let results = outcome_results(&outcome.outcomes);

  assert_eq!(outcome.stopped, None);
  assert_eq!(results.len(), 3, "{results:?}");
  assert!(results.contains(&(run.join("output.log"), PathResult::Deleted)), "{results:?}");
  assert!(!run.join("output.log").exists());
  for kept in ["metadata.json", "report.md", "findings.md", "conclusion.md"] {
    assert!(run.join(kept).exists(), "{kept} is kept");
  }
  assert!(stale.join("metadata.json").exists());
  assert!(stale.join("data").join("chat_events.jsonl").exists());
  assert!(stale.join("memo.md").exists());
}

#[test]
fn test_another_class_with_an_entry_under_the_protected_session_store_still_fails_the_run() {
  let (base, _root) = temp_root();
  let home = base.path().join("home");
  let stale = make_session(&home, "stale", &json!({}), Some(closed_at(31 * DAY)));
  let run = make_run(&stale, "run1");
  let config: DiskSweepConfig = serde_json::from_value(json!({
    "classes": {
      "run_files": {},
      "tmp": {"roots": [run.to_str().unwrap()], "unchanged_hours": 24},
    },
    "protected": [home.join("sessions").to_str().unwrap()],
    "run_deadline_seconds": 300,
  }))
  .unwrap();

  let error = select(&config, inputs_with_session_remove(&home)).unwrap_err();
  assert!(format!("{error:#}").contains("overlaps the protected path"), "{error:#}");
}

#[test]
fn test_run_files_still_refuses_other_protected_paths_and_entries_outside_a_run() {
  let (base, _root) = temp_root();
  let home = base.path().join("home");
  let sessions = home.join("sessions");
  let stale = make_session(&home, "stale", &json!({}), Some(closed_at(31 * DAY)));
  fs::write(stale.join("memo.md"), b"memo").unwrap();
  let run = make_run(&stale, "run1");

  for protected in [stale.clone(), stale.join("data"), run.clone(), run.join("output.log")] {
    let config = run_files_section(&[&sessions, &protected]);
    let error = select(&config, inputs_with_session_remove(&home)).unwrap_err();
    assert!(
      format!("{error:#}").contains("overlaps the protected path"),
      "{}: {error:#}",
      protected.display()
    );
  }

  let real_sessions = fs::canonicalize(&sessions).unwrap();
  let chat = stale.join("data").join("chat_events.jsonl");
  for entry in [stale.clone(), stale.join("memo.md"), chat] {
    let error = super::run_files::check_entry(&real_sessions, &entry, &[], None).unwrap_err();
    assert!(format!("{error:#}").contains("not inside a run directory"), "{error:#}");
  }
  let kept = super::run_files::check_entry(&real_sessions, &run.join("report.md"), &[], None);
  assert!(format!("{:#}", kept.unwrap_err()).contains("is a file a closed session keeps"));
}

#[test]
fn test_closed_transcripts_are_selected_past_fourteen_idle_days_when_every_owner_closed() {
  let (base, root) = temp_root();
  let home = base.path().join("home");
  let projects = root.join(".claude-work").join("projects");
  let cwd = projects.join("-work");
  let past_id = NAMED_CLAUDE_ID;
  make_session(&home, "past", &json!({"cc_session_id": past_id}), Some(closed_at(20 * DAY)));
  make_session(&home, "edge", &json!({"cc_session_id": EDGE_CLAUDE_ID}), Some(closed_at(20 * DAY)));
  make_session(&home, "open", &json!({"cc_session_id": OPEN_CLAUDE_ID}), None);
  // The past unit is one second past its fourteen idle days; the edge unit is exactly fourteen days old, so it stays.
  let (past_transcript, past_sidecar) = claude_transcript(&cwd, past_id, 14);
  let cutoff = fixed_now().timestamp() - 14 * DAY;
  set_tree_mtime(&past_sidecar, epoch_at(cutoff - 1));
  set_mtime(&past_transcript, epoch_at(cutoff - 1));
  claude_transcript(&cwd, EDGE_CLAUDE_ID, 14);
  claude_transcript(&cwd, OPEN_CLAUDE_ID, 15);

  let config = section(json!({"closed_transcripts": {"roots": [projects.to_str().unwrap()]}}));
  let selections = select(&config, inputs_at(&home)).unwrap();
  let mut found = candidate_paths(&selections, ClassName::ClosedTranscripts);
  found.sort();
  let mut expected = vec![past_transcript.clone(), past_sidecar.clone()];
  expected.sort();
  assert_eq!(found, expected);

  // The live transcripts class keeps every unit a session names, closed or not, so the same units stay there.
  let live = select(&transcripts_section(&[projects]), inputs_at(&home)).unwrap();
  assert!(candidate_paths(&live, ClassName::Transcripts).is_empty());
  assert!(
    kept_rows(&live, ClassName::Transcripts)
      .iter()
      .any(|(path, guard, _)| path == &past_transcript && matches!(guard, Guard::Resume))
  );

  // The class deletes through the sweep's own removal, so no session path removal hook is registered here.
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  hold_open(&proc_root, "4242", &past_transcript);
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));
  let results = outcome_results(&outcome.outcomes);
  assert!(results.contains(&(past_transcript.clone(), PathResult::Kept("in-use".to_string()))));
  assert!(results.contains(&(past_sidecar.clone(), PathResult::Deleted)));
  assert!(past_transcript.exists() && !past_sidecar.exists());
}

#[test]
fn test_an_archived_owner_keeps_its_transcript_past_fourteen_days() {
  let (base, root) = temp_root();
  let home = base.path().join("home");
  let projects = root.join(".claude-work").join("projects");
  let cwd = projects.join("-work");
  // The owner was archived twenty days ago and never closed its task. An archived session can resume by itself, so its
  // transcript is not a closed session's.
  let archived_at = closed_at(20 * DAY);
  let metadata =
    json!({"cc_session_id": NAMED_CLAUDE_ID, "status": "archived", "updated_at": archived_at});
  make_session(&home, "archived", &metadata, None);
  let (transcript, _sidecar) = claude_transcript(&cwd, NAMED_CLAUDE_ID, 20);

  let config = section(json!({"closed_transcripts": {"roots": [projects.to_str().unwrap()]}}));
  let selections = select(&config, inputs_at(&home)).unwrap();
  assert!(candidate_paths(&selections, ClassName::ClosedTranscripts).is_empty());
  let live = select(&transcripts_section(&[projects]), inputs_at(&home)).unwrap();
  assert!(
    kept_rows(&live, ClassName::Transcripts).iter().any(|(path, _, _)| path == &transcript),
    "the archived owner's transcript is kept"
  );
}

/// A `rebuildable` section over `root`, with the uv cache and the Chrome cache under `caches`.
fn rebuildable_config(root: &Path, caches: &Path) -> DiskSweepConfig {
  section(json!({"rebuildable": {
    "roots": [root.to_str().unwrap()],
    "uv_cache": caches.join("uv").to_str().unwrap(),
    "chrome_cache": caches.join("chrome").to_str().unwrap(),
  }}))
}

#[tokio::test]
async fn test_rebuildable_trees_are_git_ignored_untracked_and_idle_for_seven_days() {
  let (base, root) = temp_root();
  let caches = base.path().join("caches");
  git(&root, &["init", "-q"]);
  let project = root.join("project");
  fs::create_dir_all(&project).unwrap();
  fs::write(project.join(".gitignore"), b".pixi/\nbuild/\n.zig-cache/\n").unwrap();
  fs::write(project.join("pixi.lock"), b"lock").unwrap();
  let pixi = make_tree(&project.join(".pixi"));
  let build = make_tree(&project.join("build"));
  let zig = make_tree(&project.join(".zig-cache"));
  let tracked = make_tree(&project.join("tracked").join("build"));
  git(&project, &["add", "-f", "tracked/build/inner/file"]);
  let unignored = make_tree(&root.join("other").join("build"));
  let without_lock = make_tree(&project.join("nolock").join(".pixi"));

  let cutoff = fixed_now().timestamp() - 7 * DAY;
  set_tree_mtime(&pixi, days_before_now(8));
  set_tree_mtime(&build, epoch_at(cutoff - 1));
  set_tree_mtime(&zig, days_before_now(7));
  set_tree_mtime(&tracked, days_before_now(8));
  set_tree_mtime(&unignored, days_before_now(8));
  set_tree_mtime(&without_lock, days_before_now(8));

  let uv = caches.join("uv");
  fs::create_dir_all(uv.join("archive-v0")).unwrap();
  let env_bin = uv.join("environments-v2").join("env").join("bin");
  fs::create_dir_all(&env_bin).unwrap();
  let linked = uv.join("archive-v0").join("linked.whl");
  fs::write(&linked, b"wheel").unwrap();
  fs::hard_link(&linked, uv.join("environments-v2").join("env").join("linked.whl")).unwrap();
  set_mtime(&linked, days_before_now(8));
  let unlinked = uv.join("archive-v0").join("unlinked.whl");
  fs::write(&unlinked, b"wheel").unwrap();
  set_mtime(&unlinked, days_before_now(8));
  let env_tool = env_bin.join("tool");
  fs::write(&env_tool, b"tool").unwrap();
  set_mtime(&env_tool, days_before_now(8));

  let chrome = caches.join("chrome");
  let profile = make_tree(&chrome.join("Default"));
  set_tree_mtime(&profile, days_before_now(8));
  let fresh = make_tree(&chrome.join("Fresh"));
  set_tree_mtime(&fresh, days_before_now(1));

  let config = rebuildable_config(&root, &caches);
  // `git` runs on the runtime's blocking pool, as the sweep handler does.
  let selections =
    tokio::task::spawn_blocking(move || select(&config, fixed_inputs())).await.unwrap().unwrap();
  let mut found = candidate_paths(&selections, ClassName::Rebuildable);
  found.sort();
  let mut expected = vec![pixi.clone(), build.clone(), unlinked.clone(), profile.clone()];
  expected.sort();
  assert_eq!(found, expected);

  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  hold_open(&proc_root, "4242", &profile.join("inner").join("file"));
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));
  let results = outcome_results(&outcome.outcomes);
  assert!(results.contains(&(profile.clone(), PathResult::Kept("in-use".to_string()))));
  assert!(results.contains(&(pixi.clone(), PathResult::Deleted)));
  assert!(results.contains(&(build.clone(), PathResult::Deleted)));
  assert!(results.contains(&(unlinked.clone(), PathResult::Deleted)));
  assert!(!pixi.exists() && !build.exists() && !unlinked.exists());
  assert!(profile.exists() && linked.exists() && env_tool.exists() && tracked.exists());
}

#[test]
fn test_list_previews_each_new_class_with_its_default_age() {
  let (base, root) = temp_root();
  let home = base.path().join("home");
  let projects = root.join(".claude-work").join("projects");
  let config = section(json!({
    "run_files": {},
    "closed_transcripts": {"roots": [projects.to_str().unwrap()]},
    "rebuildable": {
      "roots": [],
      "uv_cache": base.path().join("uv").to_str().unwrap(),
      "chrome_cache": base.path().join("chrome").to_str().unwrap(),
    },
  }));
  let selections = select(&config, inputs_with_session_remove(&home)).unwrap();
  let lines = super::list_lines(&selections);
  for expected in [
    "class\trun_files\t0\t0\tclosed-30d",
    "class\tclosed_transcripts\t0\t0\tunchanged-336h",
    "class\trebuildable\t0\t0\tunchanged-168h",
  ] {
    assert!(lines.iter().any(|line| line == expected), "{expected} in {lines:?}");
  }
}

/// An unlinked uv cache file, idle for eight days, under `caches`. Its environment store is absent.
fn unlinked_uv_file(caches: &Path) -> PathBuf {
  let archive = caches.join("uv").join("archive-v0");
  fs::create_dir_all(&archive).unwrap();
  let unlinked = archive.join("unlinked.whl");
  fs::write(&unlinked, b"wheel").unwrap();
  set_mtime(&unlinked, days_before_now(8));
  unlinked
}

/// The uv cache lock file under `caches`, created as uv creates it.
fn uv_lock_file(caches: &Path) -> PathBuf {
  let lock = caches.join("uv").join(".lock");
  fs::create_dir_all(lock.parent().unwrap()).unwrap();
  fs::write(&lock, b"").unwrap();
  lock
}

/// Takes the flock `kind` on `lock`, which must be free. The drop of the returned value unlocks the file at once, also
/// while a child that another test has forked still holds a copy of the descriptor.
fn hold_lock(lock: &Path, kind: FlockArg) -> Flock<File> {
  Flock::lock(File::open(lock).unwrap(), kind).map_err(|(_, errno)| errno).unwrap()
}

#[test]
fn test_a_uv_cache_whose_lock_a_process_holds_is_skipped_and_the_holder_is_named() {
  let (base, root) = temp_root();
  let caches = base.path().join("caches");
  let unlinked = unlinked_uv_file(&caches);
  // A running `uv` holds its cache's lock shared for as long as it runs; this test process stands for it.
  let _running_uv = hold_lock(&uv_lock_file(&caches), FlockArg::LockSharedNonblock);

  let config = rebuildable_config(&root, &caches);
  let selections = select(&config, fixed_inputs()).unwrap();
  assert!(!candidate_paths(&selections, ClassName::Rebuildable).contains(&unlinked));
  let lines = super::lock_lines(&selections);
  let holder_line = format!("\tlock\tkept\t/proc/{}/cmdline", std::process::id());
  // A child that another test has forked holds the descriptor until it execs, so it may be named beside this process.
  assert!(lines.iter().all(|line| line.starts_with("rebuildable\t")), "{lines:?}");
  assert!(lines.iter().any(|line| line.ends_with(&holder_line)), "{lines:?}");
}

#[test]
fn test_an_unlinked_uv_file_is_kept_while_the_cache_lock_is_held_at_delete() {
  let (base, root) = temp_root();
  let caches = base.path().join("caches");
  let unlinked = unlinked_uv_file(&caches);
  let lock = uv_lock_file(&caches);
  let config = rebuildable_config(&root, &caches);
  let selections = select(&config, fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Rebuildable), vec![unlinked.clone()]);

  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  // A `uv cache prune` takes the lock exclusively after the scan and before the delete stage reaches the file.
  let prune = hold_lock(&lock, FlockArg::LockExclusiveNonblock);
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));
  let results = outcome_results(&outcome.outcomes);
  assert!(results.contains(&(unlinked.clone(), PathResult::Kept("uv-lock-held".to_string()))));
  assert!(unlinked.exists());

  drop(prune);
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));
  let results = outcome_results(&outcome.outcomes);
  assert!(results.contains(&(unlinked.clone(), PathResult::Deleted)), "{results:?}");
  assert!(!unlinked.exists());
}

#[test]
fn test_an_unlinked_uv_file_linked_after_the_scan_is_kept() {
  let (base, root) = temp_root();
  let caches = base.path().join("caches");
  let unlinked = unlinked_uv_file(&caches);
  let config = rebuildable_config(&root, &caches);
  let selections = select(&config, fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Rebuildable), vec![unlinked.clone()]);

  // An environment links the file after the scan, so the file is no longer unlinked.
  let environment = caches.join("uv").join("environments-v2").join("env");
  fs::create_dir_all(&environment).unwrap();
  fs::hard_link(&unlinked, environment.join("linked.whl")).unwrap();
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));
  let results = outcome_results(&outcome.outcomes);
  assert!(results.contains(&(unlinked.clone(), PathResult::Kept("linked".to_string()))));
  assert!(unlinked.exists());
}

#[test]
fn test_a_sweep_takes_an_archive_directory_only_whole_and_only_when_no_link_reaches_it() {
  let (base, root) = temp_root();
  let caches = base.path().join("caches");
  let uv = caches.join("uv");
  let archive = uv.join("archive-v0");
  // Two cached environments of the same shape. Each has a link of its own, as `lib64` is, and a `pyvenv.cfg` with one
  // hard link. `environments-v2` links to the first alone.
  let [linked, orphan] = ["linked", "orphan"].map(|name| {
    let environment = archive.join(name);
    fs::create_dir_all(environment.join("lib")).unwrap();
    fs::write(environment.join("pyvenv.cfg"), b"home = /usr/bin").unwrap();
    symlink("lib", environment.join("lib64")).unwrap();
    set_tree_mtime(&environment, days_before_now(8));
    environment
  });
  let store = uv.join("environments-v2").join("tool");
  fs::create_dir_all(&store).unwrap();
  symlink(&linked, store.join("hash")).unwrap();

  let config = rebuildable_config(&root, &caches);
  let selections = select(&config, fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Rebuildable), vec![orphan.clone()]);

  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  // A file of the directory that gains a hard link after the scan keeps the whole directory.
  let hard_link = store.join("pyvenv.cfg");
  fs::hard_link(orphan.join("pyvenv.cfg"), &hard_link).unwrap();
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));
  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![(orphan.clone(), PathResult::Kept("linked".to_string()))]
  );

  fs::remove_file(&hard_link).unwrap();
  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));
  assert_eq!(outcome_results(&outcome.outcomes), vec![(orphan.clone(), PathResult::Deleted)]);
  assert!(!orphan.exists() && linked.join("pyvenv.cfg").exists());
}

#[test]
fn test_the_uv_cache_root_files_and_git_database_are_never_candidates_even_when_idle() {
  let (base, root) = temp_root();
  let caches = base.path().join("caches");
  let unlinked = unlinked_uv_file(&caches);
  let uv = caches.join("uv");
  // Idle for eight days, none of these is a cache file: the lock, the cache tag and the ignore file sit at the root,
  // and the git database cache is removed whole or not at all.
  let lock = uv_lock_file(&caches);
  let root_files = [lock, uv.join("CACHEDIR.TAG"), uv.join(".gitignore")];
  for file in &root_files {
    fs::write(file, b"tag").unwrap();
    set_mtime(file, days_before_now(8));
  }
  let git_file = uv.join("git-v0").join("db").join("objects").join("pack");
  fs::create_dir_all(&git_file).unwrap();
  fs::write(git_file.join("pack.idx"), b"index").unwrap();
  set_tree_mtime(&uv.join("git-v0"), days_before_now(8));
  let config = rebuildable_config(&root, &caches);
  let selections = select(&config, fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Rebuildable), vec![unlinked]);
}

#[test]
fn test_a_pkg_caches_unit_covers_the_unlinked_files_inside_it_for_rebuildable() {
  let (base, _root) = temp_root();
  let caches = base.path().join("caches");
  let uv = caches.join("uv");
  let unit = uv.join("archive-v0").join("unit");
  fs::create_dir_all(&unit).unwrap();
  let unlinked = unit.join("unlinked.whl");
  fs::write(&unlinked, b"wheel").unwrap();
  set_mtime(&unlinked, days_before_now(8));
  set_tree_mtime(&unit, days_before_now(8));
  let config = section(json!({
    "pkg_caches": {"roots": [uv.to_str().unwrap()]},
    "rebuildable": {
      "roots": [],
      "uv_cache": uv.to_str().unwrap(),
      "chrome_cache": caches.join("chrome").to_str().unwrap(),
    },
  }));
  let selections = select(&config, fixed_inputs()).unwrap();
  // The unit's removal takes the file with it, so `rebuildable` drops the file and the unit is its one selection.
  assert_eq!(candidate_paths(&selections, ClassName::PkgCaches), vec![unit]);
  assert!(candidate_paths(&selections, ClassName::Rebuildable).is_empty());
}

/// The tables of a Devin `sessions.db` that hold a session id, as far as the sweep reads them.
const DEVIN_SCHEMA: &str = "CREATE TABLE sessions (id TEXT PRIMARY KEY, last_activity_at INTEGER NOT NULL); \
  CREATE TABLE message_nodes (session_id TEXT NOT NULL); \
  CREATE VIRTUAL TABLE message_search USING fts5(content);";

/// A Devin CLI directory under `data_home` whose database holds each conversation with its idle days.
fn devin_root(data_home: &Path, conversations: &[(&str, i64)]) -> PathBuf {
  let root = data_home.join("devin").join("cli");
  fs::create_dir_all(&root).unwrap();
  let database = Connection::open(root.join("sessions.db")).unwrap();
  database.execute_batch(DEVIN_SCHEMA).unwrap();
  for (id, days) in conversations {
    let last = fixed_now().timestamp() - days * DAY;
    database.execute("INSERT INTO sessions VALUES (?1, ?2)", (id, last)).unwrap();
    database.execute("INSERT INTO message_nodes VALUES (?1)", [id]).unwrap();
  }
  root
}

fn devin_ids(root: &Path, table: &str, column: &str) -> Vec<String> {
  let database = Connection::open(root.join("sessions.db")).unwrap();
  let mut statement =
    database.prepare(&format!("SELECT {column} FROM {table} ORDER BY {column}")).unwrap();
  statement.query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
}

/// The `devin` stand-in: a script that runs this test binary's `fake_devin` with the script's arguments.
fn devin_stub(base: &Path) -> String {
  let script = base.join("devin");
  let test_binary = std::env::current_exe().unwrap();
  let body = format!(
    "#!/bin/sh\nFAKE_DEVIN_ARGS=\"$*\" exec '{}' --exact standing::tests::fake_devin --nocapture\n",
    test_binary.display()
  );
  write_executable(&script, body);
  script.to_str().unwrap().to_string()
}

/// Not a test: the program behind `devin_stub`, and nothing in a test run. It deletes the named conversation from the
/// database under `XDG_DATA_HOME`, and fails for an id that starts with `fails`. A `reopens` file there names a chat log,
/// whose task the program then reopens.
#[test]
fn fake_devin() {
  let Ok(args) = std::env::var("FAKE_DEVIN_ARGS") else {
    return;
  };
  let Some(id) = args.strip_prefix("rm --force --process-model in-process -- ") else {
    std::process::exit(2);
  };
  if id.starts_with("fails") {
    std::process::exit(1);
  }
  let data_home = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
  let database = Connection::open(data_home.join("devin/cli/sessions.db")).unwrap();
  database.execute("DELETE FROM sessions WHERE id = ?1", [id]).unwrap();
  database.execute("DELETE FROM message_nodes WHERE session_id = ?1", [id]).unwrap();
  if let Ok(log) = fs::read_to_string(data_home.join("reopens")) {
    let mut log = OpenOptions::new().append(true).open(log).unwrap();
    writeln!(log, "{}", json!({"type": "task_reopened"})).unwrap();
  }
}

#[test]
fn test_a_devin_conversation_stays_when_its_task_reopens_during_the_delete_stage() {
  let base = tempdir().unwrap();
  let base_path = charliebot_core::paths::realpath(base.path());
  let home = base_path.join("home");
  // One closed task owns both conversations: its own, and a run's.
  let done = make_session(&home, "done", &json!({"cc_session_id": "a-old"}), Some(closed_at(DAY)));
  let run = make_run(&done, "run");
  fs::write(
    run.join("metadata.json"),
    json!({"id": "run", "session_id": "done", "native_session_id": "b-old"}).to_string(),
  )
  .unwrap();
  let data_home = base_path.join("data");
  let root = devin_root(&data_home, &[("a-old", 4), ("b-old", 4)]);
  let config = section(json!({
    "closed_transcripts": {"roots": [root.to_str().unwrap()], "days": 3},
  }));
  let selections = select(&config, inputs_at(&home)).unwrap();
  // The delete of the first conversation reopens the task.
  let log = done.join("data").join("chat_events.jsonl");
  fs::write(data_home.join("reopens"), log.to_str().unwrap()).unwrap();
  let proc_root = base_path.join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let command = devin_stub(&base_path);
  let context =
    ApplyContext { home: &home, devin_command: &command, ..context(&[], &proc_root, &deadline) };

  let outcome = apply(&selections, &context);

  assert_eq!(
    outcome_results(&outcome.outcomes),
    vec![
      (root.join("a-old"), PathResult::Deleted),
      (root.join("b-old"), PathResult::Kept("resume".to_string())),
    ]
  );
  assert_eq!(devin_ids(&root, "sessions", "id"), ["b-old"]);
}

#[test]
fn test_devin_conversations_leave_only_when_idle_and_unowned_or_closed() {
  let base = tempdir().unwrap();
  let base_path = charliebot_core::paths::realpath(base.path());
  let home = base_path.join("home");
  make_session(&home, "done", &json!({"cc_session_id": "closed-old"}), Some(closed_at(DAY)));
  make_session(&home, "open", &json!({"cc_session_id": "open-old"}), None);
  // A live run of an open session names its conversation in the run record alone.
  let running = make_session(&home, "running", &json!({}), None);
  let run = make_run(&running, "run");
  fs::write(
    run.join("metadata.json"),
    json!({"id": "run", "session_id": "running", "native_session_id": "live-old"}).to_string(),
  )
  .unwrap();
  let root = devin_root(
    &base_path.join("data"),
    &[
      ("closed-old", 4),
      ("fails-orphan", 4),
      ("fresh", 2),
      ("live-old", 40),
      ("open-old", 40),
      ("orphan-old", 4),
      ("taken-up", 4),
    ],
  );
  let roots = json!([root.to_str().unwrap()]);
  let config = section(json!({
    "transcripts": {"roots": roots, "unchanged_hours": 72},
    "closed_transcripts": {"roots": roots, "days": 3},
  }));

  let selections = select(&config, inputs_at(&home)).unwrap();
  let paths = |ids: &[&str]| ids.iter().map(|id| root.join(id)).collect::<Vec<_>>();
  assert_eq!(
    candidate_paths(&selections, ClassName::Transcripts),
    paths(&["fails-orphan", "orphan-old", "taken-up"])
  );
  assert_eq!(candidate_paths(&selections, ClassName::ClosedTranscripts), paths(&["closed-old"]));

  // One conversation is used again between the selection and its delete.
  Connection::open(root.join("sessions.db"))
    .unwrap()
    .execute(
      "UPDATE sessions SET last_activity_at = ?1 WHERE id = 'taken-up'",
      [fixed_now().timestamp()],
    )
    .unwrap();
  let proc_root = base_path.join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let command = devin_stub(&base_path);
  let context =
    ApplyContext { home: &home, devin_command: &command, ..context(&[], &proc_root, &deadline) };
  let outcome = apply(&selections, &context);

  assert_eq!(outcome.stopped, None);
  let mut results = outcome_results(&outcome.outcomes);
  results.sort_by(|left, right| left.0.cmp(&right.0));
  assert!(
    matches!(&results[1], (path, PathResult::Failed(_)) if *path == root.join("fails-orphan"))
  );
  results.remove(1);
  assert_eq!(
    results,
    vec![
      (root.join("closed-old"), PathResult::Deleted),
      (root.join("orphan-old"), PathResult::Deleted),
      (root.join("taken-up"), PathResult::Kept("changed".to_string())),
    ]
  );
  let left = ["fails-orphan", "fresh", "live-old", "open-old", "taken-up"];
  assert_eq!(devin_ids(&root, "sessions", "id"), left);
  assert_eq!(devin_ids(&root, "message_nodes", "session_id"), left);
}

#[test]
fn test_a_devin_database_of_an_unknown_layout_skips_its_root_with_the_reason() {
  let base = tempdir().unwrap();
  let root = base.path().join("data").join("devin").join("cli");
  fs::create_dir_all(&root).unwrap();
  Connection::open(root.join("sessions.db"))
    .unwrap()
    .execute_batch("CREATE TABLE sessions (id TEXT PRIMARY KEY, updated TEXT)")
    .unwrap();

  let selections =
    select(&transcripts_section(std::slice::from_ref(&root)), fixed_inputs()).unwrap();

  assert!(candidate_paths(&selections, ClassName::Transcripts).is_empty());
  let [skipped] = selections[0].skipped.as_slice() else {
    panic!("expected one skipped root, got {:?}", selections[0].skipped);
  };
  assert!(skipped.reason.contains("unknown table layout"), "{}", skipped.reason);
}

/// A session directory under `home` whose chat log was last written `idle_days` before the fixed time, with `files`.
fn session_with_files(
  home: &Path,
  id: &str,
  status: &str,
  idle_days: i64,
  files: &[(&str, String)],
) {
  let session = home.join("sessions").join(id);
  fs::create_dir_all(session.join("data")).unwrap();
  fs::write(session.join("metadata.json"), json!({"id": id, "status": status}).to_string())
    .unwrap();
  for (name, text) in files {
    let path = session.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
  }
  let log = session.join("data/chat_events.jsonl");
  if !log.exists() {
    fs::write(&log, "").unwrap();
  }
  set_mtime(&log, days_before_now(idle_days));
}

#[test]
fn test_the_memo_and_scripts_of_an_open_recent_session_keep_the_scratch_entries_they_name() {
  let (_base, root) = temp_root();
  let home = root.join("home");
  let scratch = home.join("scripts");
  let names =
    ["memo", "memo-longer", "script", "tilde", "dollar", "closed", "idle", "archived", "unnamed"];
  let entry = |name: &str| scratch.join(name);
  for name in names {
    let tree = make_tree(&entry(name));
    set_tree_mtime(&tree, days_before_now(5));
  }
  let path = |name: &str| entry(name).display().to_string();
  let close = json!({"type": "task_closed", "timestamp": "2026-12-04T00:00:00Z"}).to_string();
  session_with_files(
    &home,
    "open",
    "active",
    13,
    &[
      ("memo.md", format!("inputs in {}/data and {}-old\n", path("memo"), path("memo-longer"))),
      ("scripts/run.sh", format!("cd {}\n", path("script"))),
      ("keep/job.py", "p = '~/scripts/tilde'\n".to_string()),
      ("watch.mjs", "read('$HOME/scripts/dollar')\n".to_string()),
    ],
  );
  session_with_files(
    &home,
    "closed",
    "active",
    1,
    &[("memo.md", path("closed")), ("data/chat_events.jsonl", close + "\n")],
  );
  session_with_files(&home, "idle", "active", 15, &[("memo.md", path("idle"))]);
  session_with_files(&home, "archived", "archived", 1, &[("memo.md", path("archived"))]);
  // A memo that cannot be read (too large, so the test holds as root too) is reported and stops nothing.
  let oversized = "x".repeat(usize::try_from(FILE_BYTE_LIMIT).unwrap() + 1);
  session_with_files(&home, "unreadable", "active", 1, &[("memo.md", oversized)]);

  let selection =
    select_with_deadline(&section_for("tmp", &[&scratch], 24), inputs_at(&home), &never_expires())
      .unwrap();

  assert_eq!(
    candidate_paths(&selection.classes, ClassName::Tmp),
    ["archived", "closed", "idle", "memo-longer", "unnamed"].map(entry)
  );
  let kept: Vec<PathBuf> =
    kept_rows(&selection.classes, ClassName::Tmp).into_iter().map(|(path, ..)| path).collect();
  assert_eq!(kept, ["dollar", "memo", "script", "tilde"].map(entry));
  let report = selection.session_files.unwrap();
  assert_eq!(report.kept, 4);
  assert_eq!(report.unread.keys().collect::<Vec<_>>(), [&home.join("sessions/unreadable")]);
}

/// A `publish` section over `root`, with `extra` keys merged into the class entry.
fn publish_section(root: &Path, extra: Value) -> DiskSweepConfig {
  let mut class = json!({"roots": [root.to_str().unwrap()]});
  class.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
  section(json!({ "publish": class }))
}

/// A publish root holding its index page, one stale page directory with a nested index page, one stale file, one fresh
/// directory and one directory exactly at the 60-day line.
fn publish_root(root: &Path) -> (PathBuf, PathBuf) {
  let index = root.join("index.html");
  fs::write(&index, b"index").unwrap();
  set_mtime(&index, days_before_now(90));
  let stale = root.join("stale-token");
  fs::create_dir_all(&stale).unwrap();
  fs::write(stale.join("page.html"), b"page").unwrap();
  fs::write(stale.join("index.html"), b"nested").unwrap();
  set_tree_mtime(&stale, days_before_now(61));
  let stale_file = root.join("stale.html");
  fs::write(&stale_file, b"old").unwrap();
  set_mtime(&stale_file, days_before_now(61));
  set_tree_mtime(&make_tree(&root.join("fresh-token")), days_before_now(1));
  set_tree_mtime(&make_tree(&root.join("boundary-token")), days_before_now(60));
  (stale, stale_file)
}

#[test]
fn test_publish_selects_stale_entries_and_never_the_root_index_page() {
  let (_base, root) = temp_root();
  let (stale, stale_file) = publish_root(&root);
  let socket = root.join("socket-token");
  fs::create_dir_all(&socket).unwrap();
  drop(UnixListener::bind(socket.join("sock")).unwrap());
  set_tree_mtime(&socket, days_before_now(90));
  let pipe = root.join("pipe");
  make_fifo(&pipe);
  set_mtime(&pipe, days_before_now(90));

  let selections = select(&publish_section(&root, json!({})), fixed_inputs()).unwrap();
  assert_eq!(selections[0].age, AgeLine::Unchanged { hours: 1440 });
  assert_eq!(
    candidate_paths(&selections, ClassName::Publish),
    vec![stale.clone(), stale_file.clone()]
  );

  // A link named as the index page is refused like the file.
  fs::remove_file(root.join("index.html")).unwrap();
  symlink(&stale_file, root.join("index.html")).unwrap();
  set_mtime(&root.join("index.html"), days_before_now(90));
  let selections = select(&publish_section(&root, json!({})), fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Publish), vec![stale, stale_file]);

  let selections = select(&publish_section(&root, json!({"days": 30})), fixed_inputs()).unwrap();
  assert_eq!(selections[0].age, AgeLine::Unchanged { hours: 720 });
  assert!(candidate_paths(&selections, ClassName::Publish).contains(&root.join("boundary-token")));
}

#[test]
fn test_publish_keeps_a_referenced_entry_and_fails_on_a_protected_overlap() {
  let (_base, root) = temp_root();
  let (stale, stale_file) = publish_root(&root);
  let mut config = publish_section(&root, json!({}));
  config.reference_command = Some(format!("echo '[{{\"path\": \"{}\"}}]'", stale.display()));

  let selections = select(&config, fixed_inputs()).unwrap();
  assert_eq!(candidate_paths(&selections, ClassName::Publish), vec![stale_file]);
  assert_eq!(kept_rows(&selections, ClassName::Publish)[0].0, stale);

  config.protected = Some(vec![stale.join("page.html")]);
  let error = select(&config, fixed_inputs()).unwrap_err();
  assert!(format!("{error:#}").contains("overlaps the protected path"), "{error:#}");
}

#[test]
fn test_publish_apply_keeps_the_root_index_page_even_when_a_candidate_names_it() {
  let (base, root) = temp_root();
  let (stale, stale_file) = publish_root(&root);
  let proc_root = base.path().join("proc");
  fs::create_dir_all(&proc_root).unwrap();
  let deadline = never_expires();
  let selections = select(&publish_section(&root, json!({})), fixed_inputs()).unwrap();

  let mut forged = selections.clone();
  let named_index = Candidate { path: root.join("index.html"), ..forged[0].candidates[0].clone() };
  forged[0].candidates.push(named_index);
  let outcome = apply(&forged, &context(&[], &proc_root, &deadline));
  assert!(outcome.stopped.unwrap().contains("index page"));
  assert!(outcome.outcomes.iter().all(|outcome| outcome.result == PathResult::NotRun));
  assert!(stale.is_dir() && stale_file.exists() && root.join("index.html").exists());

  let outcome = apply(&selections, &context(&[], &proc_root, &deadline));
  assert_eq!(outcome.stopped, None);
  assert!(!stale.exists() && !stale_file.exists());
  assert!(root.join("index.html").exists() && root.join("fresh-token").is_dir());
}
