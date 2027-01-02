//! The move against a synthetic home. The cases that run `restic` are integration tests.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::Cursor;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use charliebot_core::config::{CharlieBotConfig, ConfigSchema, load_config};
use charliebot_core::deadline::{Clock, Deadline, StepClock, SystemClock};
use charliebot_core::switch_sign;
use chrono::Utc;
use nix::fcntl::{Flock, FlockArg};
use tempfile::TempDir;

use super::mover::{self, Totals, compare, remove_compared, same_content};
use super::select::KeptReason;
use super::snapshots::{CUT_AT_RESTIC_START, RESTIC_STARTS, Repository, TAG};
use super::{load_settings, restore};

const CLOSED_AT: &str = "2020-01-01T00:00:00+00:00";

struct Fixture {
  root: TempDir,
  cfg: CharlieBotConfig,
}

impl Fixture {
  fn new(floor_gb: u64) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let repository = root.path().join("repo");
    fs::create_dir_all(home.join("sessions")).unwrap();
    fs::write(root.path().join("key"), "synthetic-password\n").unwrap();
    fs::write(
      home.join("config.yaml"),
      format!(
        "backup:\n  password_file: {}\nsession_files:\n  repository: {}\n  days_after_close: 7\n  days_copy_stays: \
         90\n  free_space_floor_gb: {floor_gb}\n",
        root.path().join("key").display(),
        repository.display()
      ),
    )
    .unwrap();
    let schema = ConfigSchema {
      sections: vec![crate::backup::config::section(), super::config::section()],
      backend_types: Vec::new(),
    };
    let cfg = load_config(&home, &schema).unwrap();
    Fixture { root, cfg }
  }

  fn init_repository(&self) {
    let status = Command::new("restic")
      .arg("--repo")
      .arg(self.root.path().join("repo"))
      .arg("--password-file")
      .arg(self.root.path().join("key"))
      .arg("init")
      .status()
      .unwrap();
    assert!(status.success());
  }

  fn session(&self, id: &str) -> PathBuf {
    self.cfg.charliebot_home.join("sessions").join(id)
  }

  fn write(&self, id: &str, rel: impl AsRef<Path>, bytes: &[u8]) -> PathBuf {
    let path = self.session(id).join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    path
  }

  fn close(&self, id: &str) {
    let line = format!("{{\"type\":\"task_closed\",\"timestamp\":\"{CLOSED_AT}\"}}\n");
    self.write(id, "data/chat_events.jsonl", line.as_bytes());
  }

  fn run(&self) -> anyhow::Result<String> {
    mover::run(&self.cfg, Utc::now(), Arc::new(SystemClock))
  }

  /// The moved files of the next plan, relative to their sessions.
  fn planned(&self) -> (Vec<String>, BTreeMap<String, KeptReason>) {
    let (settings, _) = load_settings(&self.cfg).unwrap();
    let deadline = Deadline::start(std::sync::Arc::new(SystemClock), None);
    let plan = mover::plan(&self.cfg, &settings, Utc::now(), &deadline).unwrap();
    let mut moved = Vec::new();
    let mut kept = BTreeMap::new();
    for session in plan.sessions {
      moved.extend(session.files.iter().map(|file| file.rel.display().to_string()));
      kept.extend(session.kept.iter().map(|file| (file.rel.display().to_string(), file.reason)));
    }
    (moved, kept)
  }
}

/// Whether the release switch would wait: its probe, a shared non-blocking lock of the sign, is refused.
fn switch_waits(home: &Path) -> bool {
  let file = fs::File::options().read(true).write(true).open(switch_sign::lock_path(home)).unwrap();
  Flock::lock(file, FlockArg::LockSharedNonblock).is_err()
}

/// A clock that passes any bound once `moved` is gone, and notes a read at which the switch would not wait.
struct BoundAfter {
  home: PathBuf,
  moved: PathBuf,
  start: Instant,
  unheld: AtomicBool,
}

impl Clock for BoundAfter {
  fn now(&self) -> Instant {
    // The first read starts the deadline, and every later one comes from the search or the moves.
    if !switch_waits(&self.home) {
      self.unheld.store(true, Ordering::SeqCst);
    }
    let late = if self.moved.exists() { 0 } else { 24 * 60 * 60 };
    self.start + Duration::from_secs(late)
  }
}

fn contents(session: &Path) -> BTreeMap<PathBuf, (Vec<u8>, u32)> {
  let mut found = BTreeMap::new();
  let mut pending = vec![session.to_path_buf()];
  while let Some(dir) = pending.pop() {
    for entry in fs::read_dir(dir).unwrap() {
      let entry = entry.unwrap();
      if entry.file_type().unwrap().is_dir() {
        pending.push(entry.path());
      } else if entry.file_type().unwrap().is_file() && entry.file_name() != "moved_files.md" {
        let mode = entry.metadata().unwrap().permissions().mode() & 0o7777;
        found.insert(entry.path(), (fs::read(entry.path()).unwrap(), mode));
      }
    }
  }
  found
}

#[test]
fn only_the_named_and_linked_files_and_the_product_files_stay() {
  let fixture = Fixture::new(0);
  fixture.close("closed-1");
  for rel in [
    "work/harness/run.py",
    "work/harness/out 1.log",
    "work/other.bin",
    "work/harness-old/x",
    "work/linked.csv",
    "work/by-home.txt",
    "artifacts/page.html",
    "data/runs/r1/note",
    "data/cold_read_kept/page.json",
    "data/scratch/tmp.bin",
    "specs/task.md",
    ".claude/token",
    "work/credentials.yaml.bak",
  ] {
    fixture.write("closed-1", rel, b"x");
  }
  fixture.write(
    "closed-1",
    "data/runs/r1/metadata.json",
    br#"{"ended_at":"2020-01-01T00:00:00Z"}"#,
  );
  std::os::unix::fs::symlink("other.bin", fixture.session("closed-1").join("work/link")).unwrap();
  let closed = fixture.session("closed-1");
  fixture.write(
    "open-1",
    "specs/replay.md",
    format!(
      "Read {}/work/harness. Also $CHARLIEBOT_HOME/sessions/closed-1/work/by-home.txt\n",
      closed.display()
    )
    .as_bytes(),
  );
  fixture.write(
    "open-1",
    "artifacts/p.html",
    b"<a href=\"../../closed-1/work/linked.csv\">data</a>",
  );

  let (moved, kept) = fixture.planned();
  assert_eq!(moved, ["data/scratch/tmp.bin", "work/harness-old/x", "work/other.bin"]);
  assert_eq!(kept["work/harness/run.py"], KeptReason::NamedByOpenSession);
  assert_eq!(kept["work/harness/out 1.log"], KeptReason::NamedByOpenSession);
  assert_eq!(kept["work/by-home.txt"], KeptReason::NamedByOpenSession);
  assert_eq!(kept["work/linked.csv"], KeptReason::LinkedByPage);
  assert_eq!(kept[".claude/token"], KeptReason::Secret);
  assert_eq!(kept["work/credentials.yaml.bak"], KeptReason::Secret);
  assert_eq!(kept["work/link"], KeptReason::NotRegular);
  assert_eq!(kept["specs/task.md"], KeptReason::Product);
  assert_eq!(kept["data/cold_read_kept/page.json"], KeptReason::Product);
}

#[test]
fn a_session_with_a_live_run_or_a_recent_line_or_a_reopen_does_not_qualify() {
  let fixture = Fixture::new(0);
  for id in ["live", "recent", "reopened"] {
    fixture.close(id);
    fixture.write(id, "work/a", b"x");
  }
  fixture.write("live", "data/runs/r1/metadata.json", br#"{"ended_at":null}"#);
  let recent = format!(
    "{{\"type\":\"task_closed\",\"timestamp\":\"{CLOSED_AT}\"}}\n{{\"type\":\"note\",\"timestamp\":\"{}\"}}\n",
    Utc::now().to_rfc3339()
  );
  fixture.write("recent", "data/chat_events.jsonl", recent.as_bytes());
  let reopened = format!(
    "{{\"type\":\"task_closed\",\"timestamp\":\"{CLOSED_AT}\"}}\n{{\"type\":\"task_reopened\",\"timestamp\":\"{CLOSED_AT}\"}}\n"
  );
  fixture.write("reopened", "data/chat_events.jsonl", reopened.as_bytes());
  assert!(fixture.planned().0.is_empty());
}

#[test]
fn a_search_that_passes_the_deadline_fails() {
  let fixture = Fixture::new(0);
  fixture.close("closed-1");
  fixture.write("closed-1", "work/a", b"x");
  let (settings, _) = load_settings(&fixture.cfg).unwrap();
  let deadline = Deadline::start(StepClock::new(Duration::from_secs(1)), Some(2));
  let error = mover::plan(&fixture.cfg, &settings, Utc::now(), &deadline).unwrap_err();
  assert!(error.to_string().contains("incomplete"), "{error:#}");
}

#[test]
fn one_unequal_or_changed_file_keeps_every_file_of_the_session() {
  let fixture = Fixture::new(0);
  fixture.close("closed-1");
  let first = fixture.write("closed-1", "work/a", b"aaaa");
  let second = fixture.write("closed-1", "work/b", b"bbbb");
  assert!(same_content(&first, &mut Cursor::new(b"aaaa")).unwrap());
  for copy in [&b"aaab"[..], b"aaa", b"aaaaa"] {
    assert!(!same_content(&first, &mut Cursor::new(copy)).unwrap());
  }
  let (settings, _) = load_settings(&fixture.cfg).unwrap();
  let deadline = Deadline::start(std::sync::Arc::new(SystemClock), None);
  let plan = mover::plan(&fixture.cfg, &settings, Utc::now(), &deadline).unwrap();
  let session = &plan.sessions[0];
  let paths = [first.clone(), second.clone()];
  let mut totals = Totals::default();
  let one_equal = HashSet::from([first.clone()]);
  assert!(remove_compared(session, &paths, &one_equal, &mut totals, |_| Ok(())).is_err());
  assert!(first.exists() && second.exists());
  fs::write(&second, b"changed").unwrap();
  let both = HashSet::from([first.clone(), second.clone()]);
  assert!(remove_compared(session, &paths, &both, &mut totals, |_| Ok(())).is_err());
  assert!(first.exists() && second.exists());
}

#[test]
#[ignore = "integration"]
fn a_moved_session_comes_back_equal_also_after_an_interrupted_move() {
  let fixture = Fixture::new(0);
  fixture.init_repository();
  fixture.close("closed-1");
  fixture.write("closed-1", "work/empty", b"");
  fixture.write("closed-1", OsStr::from_bytes(b"work/odd \xff [1]*?"), b"odd");
  fixture.write("closed-1", "work/deep/nested/file", &[7; 3_000_000]);
  let sparse = fixture.write("closed-1", "work/sparse", b"");
  fs::File::options().write(true).open(&sparse).unwrap().set_len(1 << 22).unwrap();
  let script = fixture.write("closed-1", "work/run.sh", b"#!/bin/sh\n");
  fs::set_permissions(&script, fs::Permissions::from_mode(0o750)).unwrap();
  let session = fixture.session("closed-1");
  let before = contents(&session);

  // A move that was saved and stopped in the middle of its removals: one file is already gone.
  let (_, restic) = load_settings(&fixture.cfg).unwrap();
  let repository = Repository::open(restic).unwrap();
  let scratch = fixture.root.path().join("scratch");
  repository.save(std::slice::from_ref(&script), &scratch, "closed-1").unwrap();
  fs::remove_file(&script).unwrap();

  let summary = fixture.run().unwrap();
  assert!(summary.contains("sessions=1 files=4"), "{summary}");
  assert!(!session.join("work").exists());
  assert!(
    fs::read_to_string(session.join("moved_files.md"))
      .unwrap()
      .contains("restore --session closed-1")
  );

  // A path selects that file or folder only, also with the characters of a pattern or bytes outside UTF-8.
  for (only, count) in
    [(OsStr::from_bytes(b"work/odd \xff [1]*?"), 1), (OsStr::new("work/deep"), 1)]
  {
    let restored = restore(&fixture.cfg, "closed-1", Some(Path::new(only))).unwrap();
    assert!(restored.starts_with(&format!("restored={count} ")), "{restored}");
    assert!(!sparse.exists());
    fs::remove_file(session.join(only))
      .or_else(|_| fs::remove_dir_all(session.join(only)))
      .unwrap();
  }

  let restored = restore(&fixture.cfg, "closed-1", None).unwrap();
  assert!(restored.starts_with("restored=5 "), "{restored}");
  assert_eq!(contents(&session), before);

  fs::write(&script, b"edited").unwrap();
  assert!(restore(&fixture.cfg, "closed-1", Some(Path::new("work/run.sh"))).is_err());
  assert_eq!(fs::read(&script).unwrap(), b"edited");
}

#[test]
#[ignore = "integration"]
fn a_run_at_its_bound_reports_what_is_left_and_the_switch_waits_while_it_runs() {
  let fixture = Fixture::new(0);
  fixture.init_repository();
  for id in ["closed-1", "closed-2"] {
    fixture.close(id);
    fixture.write(id, "work/a", b"xyz");
  }
  let home = &fixture.cfg.charliebot_home;
  let clock = Arc::new(BoundAfter {
    home: home.clone(),
    moved: fixture.session("closed-1").join("work/a"),
    start: Instant::now(),
    unheld: AtomicBool::new(false),
  });
  let summary = mover::run(&fixture.cfg, Utc::now(), clock.clone()).unwrap();
  assert!(summary.contains("sessions=1 files=1"), "{summary}");
  assert!(summary.contains("sessions_left=1 bytes_left=3"), "{summary}");
  assert!(!clock.unheld.load(Ordering::SeqCst), "the sign is held through search and moves");
  assert!(!switch_waits(home), "the sign is free after the run");

  // The next run waits for a sweep that holds the sign, then moves the rest.
  let sweep = switch_sign::hold(home).unwrap();
  std::thread::scope(|scope| {
    let next = scope.spawn(|| fixture.run());
    std::thread::sleep(Duration::from_secs(2));
    assert!(!next.is_finished(), "the move waits for the sweep");
    assert!(fixture.session("closed-2").join("work/a").exists());
    drop(sweep);
    let summary = next.join().unwrap().unwrap();
    assert!(summary.contains("sessions=1 files=1"), "{summary}");
  });
  assert!(!fixture.session("closed-2").join("work/a").exists());
}

#[test]
#[ignore = "integration"]
fn a_changed_or_missing_copy_or_a_restic_error_leaves_no_file_equal_and_no_scratch_copy() {
  let fixture = Fixture::new(0);
  fixture.init_repository();
  let changed = fixture.write("closed-1", "work/changed", b"aaaa");
  let missing = fixture.write("closed-1", "work/missing", b"bbbb");
  // A directory without write permission comes back with that mode and must still be removable.
  let locked = fixture.write("closed-1", "work/locked/a", b"cccc");
  let locked_dir = locked.parent().unwrap();
  fs::set_permissions(locked_dir, fs::Permissions::from_mode(0o500)).unwrap();
  let (_, restic) = load_settings(&fixture.cfg).unwrap();
  let repository = Repository::open(restic).unwrap();
  let scratch = mover::scratch_dir(&fixture.cfg.charliebot_home);
  let snapshot = repository.save(&[changed.clone(), locked.clone()], &scratch, "closed-1").unwrap();
  fs::write(&changed, b"aaab").unwrap();
  let paths = [changed, missing, locked.clone()];
  let equal = compare(&repository, &snapshot, &scratch, &paths).unwrap();
  assert_eq!(equal, HashSet::from([locked.clone()]));
  assert!(!scratch.join("copy").exists());
  assert!(compare(&repository, "0000000000", &scratch, &paths).is_err());
  assert!(!scratch.join("copy").exists());
  fs::set_permissions(locked_dir, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
#[ignore = "integration"]
fn the_restic_processes_of_a_move_and_a_restore_do_not_grow_with_the_files() {
  let starts = |files: usize| {
    let fixture = Fixture::new(0);
    fixture.init_repository();
    fixture.close("closed-1");
    for index in 0..files {
      fixture.write("closed-1", format!("work/{index}"), index.to_string().as_bytes());
    }
    RESTIC_STARTS.set(0);
    let summary = fixture.run().unwrap();
    assert!(summary.contains(&format!("sessions=1 files={files} ")), "{summary}");
    let restored = restore(&fixture.cfg, "closed-1", None).unwrap();
    assert!(restored.starts_with(&format!("restored={files} ")), "{restored}");
    RESTIC_STARTS.get()
  };
  assert_eq!(starts(3), starts(3000));
}

#[test]
#[ignore = "integration"]
fn a_cut_run_leaves_the_records_of_its_finished_sessions_and_the_next_run_its_scratch_removed() {
  let fixture = Fixture::new(0);
  fixture.init_repository();
  for id in ["closed-1", "closed-2", "closed-3"] {
    fixture.close(id);
    fixture.write(id, "work/a", b"x");
  }
  // The listing of old copies, then a save and a fetch per session: the sixth start is the third session's save.
  CUT_AT_RESTIC_START.set(6);
  assert!(std::panic::catch_unwind(AssertUnwindSafe(|| fixture.run())).is_err());
  CUT_AT_RESTIC_START.set(0);
  let home = &fixture.cfg.charliebot_home;
  let record = fs::read_dir(home.join("session-files")).unwrap().next().unwrap().unwrap();
  let lines = fs::read_to_string(record.path()).unwrap();
  assert_eq!(lines.lines().count(), 2, "{lines}");
  assert!(lines.contains("closed-1\t") && lines.contains("closed-2\t"), "{lines}");

  let left = mover::scratch_dir(home).join("copy");
  fs::create_dir_all(left.join("tree")).unwrap();
  std::os::unix::fs::symlink(fixture.session("closed-3"), left.join("tree/link")).unwrap();
  // A second run in the same second would ask for the same record name.
  mover::run(&fixture.cfg, Utc::now() + chrono::Duration::seconds(1), Arc::new(SystemClock))
    .unwrap();
  assert!(!left.exists());
  assert!(fixture.session("closed-3").join("data/chat_events.jsonl").exists());
}

#[test]
#[ignore = "integration"]
fn a_floor_above_the_free_space_moves_nothing() {
  let fixture = Fixture::new(u64::MAX / 2_000_000_000);
  fixture.init_repository();
  fixture.close("closed-1");
  let file = fixture.write("closed-1", "work/a", b"x");
  let error = fixture.run().unwrap_err();
  assert!(error.to_string().starts_with("stopped: "), "{error:#}");
  assert!(file.exists());
}

#[test]
#[ignore = "integration"]
fn a_copy_ends_by_its_own_age_although_it_is_the_only_one_of_its_session() {
  let fixture = Fixture::new(0);
  fixture.init_repository();
  let file = fixture.write("closed-1", "work/a", b"x");
  for (age, id) in [(91, "old"), (89, "young")] {
    let time = (Utc::now() - chrono::Duration::days(age)).format("%Y-%m-%d %H:%M:%S").to_string();
    let status = Command::new("restic")
      .env("TZ", "UTC")
      .arg("--repo")
      .arg(fixture.root.path().join("repo"))
      .arg("--password-file")
      .arg(fixture.root.path().join("key"))
      .args(["backup", "--time", &time, "--tag", TAG, "--tag", &format!("session:{id}")])
      .arg(&file)
      .status()
      .unwrap();
    assert!(status.success());
  }
  let (_, restic) = load_settings(&fixture.cfg).unwrap();
  let repository = Repository::open(restic).unwrap();
  assert_eq!(repository.expire(Utc::now() - chrono::Duration::days(90)).unwrap(), 1);
  assert_eq!(repository.snapshots(&[TAG]).unwrap().len(), 1);
  assert_eq!(repository.snapshots(&["session:young"]).unwrap().len(), 1);
}
