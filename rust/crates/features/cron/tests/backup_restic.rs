//! Backup, restore and retention against a local directory restic repository.
//!
//! Each case runs the installed `restic`, so they are integration tests (`cargo test -- --ignored`).

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_cron::backup::RETENTION_ARGS;
use charliebot_cron::backup::config::{ResticAuth, ResticSettings};
use charliebot_cron::backup::restic_program;
use charliebot_services::usage::{RecordKind, UsageRecord};
use charliebot_state_db::{OpenOptions, SessionRow, StateDb, StateReader, USER_VERSION};
use charliebot_usage_page::ledger::UsageLedger;
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
use rusqlite::Connection;
use serde_json::Value;
use tempfile::TempDir;

/// A local directory repository initialized with a synthetic password, beside the home a case backs up.
struct Fixture {
  root: TempDir,
  settings: ResticSettings,
}

impl Fixture {
  fn new() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    fs::write(&key, "synthetic-backup-password\n").unwrap();
    Fixture::init(root, ResticAuth::PasswordFile(key))
  }

  /// A repository whose password is empty.
  fn without_password() -> Fixture {
    Fixture::init(tempfile::tempdir().unwrap(), ResticAuth::InsecureNoPassword)
  }

  fn init(root: TempDir, auth: ResticAuth) -> Fixture {
    let settings =
      ResticSettings { repository: root.path().join("repo").display().to_string(), auth };
    let status = restic_command(&settings).arg("init").status().unwrap();
    assert!(status.success(), "the local repository initializes");
    Fixture { root, settings }
  }

  fn home(&self) -> PathBuf {
    self.root.path().join("home")
  }

  // restic writes a lock as `<id>-tmp-*` and renames it to its 64-hex ID; a killed run strands the
  // temporary name, which `restic unlock` ignores, so the listing holds only finished locks.
  fn locks(&self) -> Vec<PathBuf> {
    fs::read_dir(Path::new(&self.settings.repository).join("locks"))
      .unwrap()
      .map(|entry| entry.unwrap().path())
      .filter(|path| {
        path
          .file_name()
          .and_then(|name| name.to_str())
          .is_some_and(|name| name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()))
      })
      .collect()
  }

  // Keep stdin open so the backup holds its lock until the test releases it.
  fn start_backup(&self) -> Child {
    let previous = self.locks().len();
    let mut child = restic_command(&self.settings)
      .args(["backup", "--stdin"])
      .stdin(Stdio::piped())
      .spawn()
      .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"fixture data").unwrap();
    wait_until(|| {
      assert!(child.try_wait().unwrap().is_none(), "backup exited before taking its lock");
      self.locks().len() > previous
    });
    child
  }

  fn leave_stale_lock(&self) -> PathBuf {
    let mut child = self.start_backup();
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    let [lock]: [PathBuf; 1] = self.locks().try_into().unwrap();
    lock
  }

  // A `forget --prune` as the retention pass runs it, with its output discarded.
  fn start_forget(&self) -> Child {
    restic_command(&self.settings)
      .arg("forget")
      .args(RETENTION_ARGS)
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .spawn()
      .unwrap()
  }
}

fn wait_until(mut ready: impl FnMut() -> bool) {
  let deadline = Instant::now() + Duration::from_secs(30);
  while !ready() {
    assert!(Instant::now() < deadline, "timed out waiting for restic locks");
    thread::sleep(Duration::from_millis(20));
  }
}

/// A restic command against the fixture's repository.
fn restic_command(settings: &ResticSettings) -> Command {
  let mut command = Command::new(restic_program().expect("restic is on PATH"));
  command.arg("--repo").arg(&settings.repository);
  match &settings.auth {
    ResticAuth::PasswordFile(path) => command.arg("--password-file").arg(path),
    ResticAuth::InsecureNoPassword => command.arg("--insecure-no-password"),
  };
  command
}

/// `git -C dir args` that must succeed; commits get a fixed identity from the environment.
fn git(dir: &Path, args: &[&str]) -> Output {
  const IDENTITY: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "backup-test"),
    ("GIT_AUTHOR_EMAIL", "backup-test@example.com"),
    ("GIT_COMMITTER_NAME", "backup-test"),
    ("GIT_COMMITTER_EMAIL", "backup-test@example.com"),
  ];
  let output = charliebot_core::git::output(dir, args, IDENTITY).unwrap();
  assert!(
    output.status.success(),
    "git {args:?} failed: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  output
}

/// One native usage record; `record_file` calls give each one a unique id and file so every call commits one usage
/// row and one `captured_files` row together.
fn usage_record(record_id: &str) -> UsageRecord {
  UsageRecord {
    record_id: record_id.to_string(),
    kind: RecordKind::Native,
    source: "src-a".to_string(),
    model: "model-a".to_string(),
    account: "acct-a".to_string(),
    ts: "2026-01-10T08:00:00+00:00".to_string(),
    in_fresh: 10,
    cache_write: 2,
    cache_write_1h: None,
    cache_read: 3,
    in_unsplit: 0,
    output: 5,
    sessions: vec!["sess-a".to_string()],
  }
}

/// A ledger at `path` holding `count` committed files.
fn seed_ledger(path: &Path, count: usize) -> UsageLedger {
  let mut ledger = UsageLedger::open(path).unwrap();
  for index in 0..count {
    ledger
      .record_file(
        "host-a",
        &format!("/logs/{index}.jsonl"),
        &format!("sig-{index}"),
        &[usage_record(&format!("rec-{index}"))],
      )
      .unwrap();
  }
  ledger
}

/// A state database at `path` holding `count` committed session rows and this version's `user_version`, opened
/// the way the server opens it.
fn seed_state_db(path: &Path, count: usize) -> Arc<StateDb> {
  let db = Arc::new(StateDb::open(path, OpenOptions::default()).unwrap());
  for index in 0..count {
    db.write(move |tx| {
      tx.upsert_session(&SessionRow::new(
        format!("seed-{index}"),
        format!(r#"{{"id":"seed-{index}","status":"active"}}"#),
        r#"{"state":"open"}"#,
      ))?;
      Ok(())
    })
    .unwrap();
  }
  db.set_user_version(USER_VERSION).unwrap();
  db
}

/// Every path under `root`, relative and sorted, so a case can assert that a failed run wrote nothing.
fn tree(root: &Path) -> Vec<String> {
  fn walk(directory: &Path, root: &Path, out: &mut Vec<String>) {
    for entry in fs::read_dir(directory).unwrap() {
      let entry = entry.unwrap();
      let path = entry.path();
      out.push(path.strip_prefix(root).unwrap().display().to_string());
      if entry.file_type().unwrap().is_dir() {
        walk(&path, root, out);
      }
    }
  }
  let mut out = Vec::new();
  walk(root, root, &mut out);
  out.sort();
  out
}

#[test]
#[ignore = "integration"]
fn restore_reports_the_snapshot_it_read() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  let settings = &fixture.settings;
  let days = ["2026-11-05", "2026-11-06"];
  for day in days {
    fs::write(home.join("config.yaml"), day).unwrap();
    let status = restic_command(settings)
      .arg("backup")
      .arg(&home)
      .arg("--time")
      .arg(format!("{day} 04:45:00"))
      .status()
      .unwrap();
    assert!(status.success());
  }
  let output = restic_command(settings).args(["snapshots", "--json"]).output().unwrap();
  assert!(output.status.success());
  let mut snapshots: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
  snapshots.sort_by_key(|snapshot| snapshot["time"].as_str().unwrap().to_owned());
  assert_eq!(snapshots.len(), 2);
  let older = snapshots[0]["id"].as_str().unwrap();
  for (selector, index) in [("latest", 1), (older, 0)] {
    for partial in [false, true] {
      let target = tempfile::tempdir().unwrap();
      let restored = if partial {
        settings.restore_paths(&home, selector, target.path(), &["config.yaml".into()])
      } else {
        settings.restore(&home, selector, target.path())
      }
      .unwrap();
      assert_eq!(snapshots[index]["id"], restored.id);
      assert_eq!(snapshots[index]["time"], restored.time);
      assert_eq!(fs::read_to_string(target.path().join("config.yaml")).unwrap(), days[index]);
    }
  }
}

#[test]
#[ignore = "integration"]
fn backup_and_restore_round_trip() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir_all(home.join("sessions/s1/threads/t1")).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  fs::write(home.join("sessions/s1/metadata.json"), "{}\n").unwrap();
  fs::write(home.join("credentials.yaml"), "credentials:\n  access_key: secret\n").unwrap();
  fs::write(home.join("sessions/s1/threads/t1/meta.json"), "{}\n").unwrap();
  write_secret_copies(&home);

  fixture.settings.backup(&home).expect("the snapshot is created");

  // Move the live home past the snapshot: the restore must bring back the snapshot's content, not this state.
  fs::write(home.join("config.yaml"), "changed: true\n").unwrap();
  fs::remove_file(home.join("sessions/s1/metadata.json")).unwrap();
  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();

  fixture.settings.restore(&home, "latest", &target).expect("the snapshot restores");

  assert_eq!(fs::read_to_string(target.join("config.yaml")).unwrap(), "server: {}\n");
  assert_eq!(fs::read_to_string(target.join("sessions/s1/metadata.json")).unwrap(), "{}\n");
  assert!(!target.join("credentials.yaml").exists(), "the secrets file must not be in a snapshot");
  assert_secret_copies_left_out(&target);
  assert!(
    !target.join("sessions/s1/threads").exists(),
    "a session's threads must not be in a snapshot"
  );
}

/// A rotated copy of the secrets file and a per-service secret file, beside a regular file that must be kept.
fn write_secret_copies(home: &Path) {
  fs::create_dir_all(home.join("credentials")).unwrap();
  fs::write(home.join("credentials/service.key"), "secret\n").unwrap();
  fs::write(home.join("credentials.yaml.bak"), "secret\n").unwrap();
  fs::write(home.join("sessions/s1/notes.txt"), "kept\n").unwrap();
}

fn assert_secret_copies_left_out(target: &Path) {
  assert!(!target.join("credentials").exists(), "secret files must not be in a snapshot");
  assert!(!target.join("credentials.yaml.bak").exists(), "secret copies must not be in a snapshot");
  assert_eq!(fs::read_to_string(target.join("sessions/s1/notes.txt")).unwrap(), "kept\n");
}

#[test]
#[ignore = "integration"]
fn an_empty_password_repository_backs_up_prunes_and_restores() {
  let fixture = Fixture::without_password();
  let home = fixture.home();
  fs::create_dir_all(home.join("sessions/s1")).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  fs::write(home.join("credentials.yaml"), "secret\n").unwrap();
  write_secret_copies(&home);

  fixture.settings.backup(&home).expect("the snapshot is created");
  fixture.settings.forget().expect("the retention pass runs");
  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();
  fixture.settings.restore(&home, "latest", &target).expect("the snapshot restores");

  assert_eq!(fs::read_to_string(target.join("config.yaml")).unwrap(), "server: {}\n");
  assert!(!target.join("credentials.yaml").exists(), "the secrets file must not be in a snapshot");
  assert_secret_copies_left_out(&target);
}

#[test]
#[ignore = "integration"]
fn an_empty_password_against_a_protected_repository_writes_nothing() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  let settings = ResticSettings {
    repository: fixture.settings.repository.clone(),
    auth: ResticAuth::InsecureNoPassword,
  };

  let before = tree(fixture.root.path());
  let error = settings.backup(&home).expect_err("the repository has a password");

  assert!(error.to_string().contains("restic exit"), "{error:#}");
  assert_eq!(tree(fixture.root.path()), before, "a failed preflight must write nothing");
}

#[test]
#[ignore = "integration"]
fn restore_paths_brings_back_only_the_named_file_and_directory() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir_all(home.join("sessions/s1")).unwrap();
  fs::create_dir_all(home.join("sessions/s1-old")).unwrap();
  fs::create_dir_all(home.join("deep/nested")).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  fs::write(home.join("deep/nested/config.yaml"), "nested: {}\n").unwrap();
  fs::write(home.join("sessions/s1/metadata.json"), "s1-meta\n").unwrap();
  fs::write(home.join("sessions/s1/extra.bin"), [0, 1, 2, 255]).unwrap();
  fs::write(home.join("sessions/s1-old/stale"), "old\n").unwrap();
  fs::write(home.join("notes.txt"), "notes\n").unwrap();

  fixture.settings.backup(&home).expect("the snapshot is created");

  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();

  fixture
    .settings
    .restore_paths(
      &home,
      "latest",
      &target,
      &["config.yaml".to_string(), "sessions/s1".to_string()],
    )
    .expect("the named paths restore");

  assert_eq!(fs::read(target.join("config.yaml")).unwrap(), b"server: {}\n");
  assert_eq!(fs::read(target.join("sessions/s1/metadata.json")).unwrap(), b"s1-meta\n");
  assert_eq!(fs::read(target.join("sessions/s1/extra.bin")).unwrap(), [0, 1, 2, 255]);
  // The same-named file at another depth, the name-prefix neighbour and every unnamed path stay out.
  assert_eq!(
    tree(&target),
    [
      "config.yaml",
      "sessions",
      "sessions/s1",
      "sessions/s1/extra.bin",
      "sessions/s1/metadata.json",
    ]
  );
}

#[test]
#[ignore = "integration"]
fn restore_paths_treats_glob_characters_as_literal() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir_all(home.join("glob[0]")).unwrap();
  fs::create_dir_all(home.join("glob0")).unwrap();
  fs::write(home.join("weird[1].txt"), "bracket\n").unwrap();
  fs::write(home.join("weird1.txt"), "class decoy\n").unwrap();
  fs::write(home.join("weird2.txt"), "class decoy\n").unwrap();
  fs::write(home.join("star*file.txt"), "star\n").unwrap();
  fs::write(home.join("starXfile.txt"), "star decoy\n").unwrap();
  fs::write(home.join("starfile.txt"), "star decoy\n").unwrap();
  fs::write(home.join("plain?.txt"), "question\n").unwrap();
  fs::write(home.join("line\nbreak"), "newline").unwrap();
  fs::write(home.join("plainA.txt"), "question decoy\n").unwrap();
  fs::write(home.join("back\\slash.txt"), "backslash\n").unwrap();
  fs::write(home.join("glob[0]/inner.txt"), "glob dir\n").unwrap();
  fs::write(home.join("glob0/inner.txt"), "glob dir decoy\n").unwrap();

  fixture.settings.backup(&home).expect("the snapshot is created");

  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();

  fixture
    .settings
    .restore_paths(
      &home,
      "latest",
      &target,
      &[
        "weird[1].txt".to_string(),
        "star*file.txt".to_string(),
        "plain?.txt".to_string(),
        "line\nbreak".to_string(),
        "back\\slash.txt".to_string(),
        "glob[0]".to_string(),
      ],
    )
    .expect("the literal paths restore");

  assert_eq!(
    tree(&target),
    [
      "back\\slash.txt",
      "glob[0]",
      "glob[0]/inner.txt",
      "line\nbreak",
      "plain?.txt",
      "star*file.txt",
      "weird[1].txt",
    ]
  );
  assert_eq!(fs::read(target.join("weird[1].txt")).unwrap(), b"bracket\n");
  assert_eq!(fs::read(target.join("glob[0]/inner.txt")).unwrap(), b"glob dir\n");
}

#[test]
#[ignore = "integration"]
fn restore_paths_fails_when_the_snapshot_lacks_a_named_path() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  fs::create_dir_all(home.join("sessions/s1")).unwrap();
  fs::write(home.join("sessions/s1/metadata.json"), "{}\n").unwrap();

  fixture.settings.backup(&home).expect("the snapshot is created");

  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();

  let error = fixture
    .settings
    .restore_paths(&home, "latest", &target, &["sessions/nope".to_string()])
    .expect_err("the snapshot does not hold the path");
  assert!(format!("{error:#}").contains("sessions/nope"), "{error:#}");
  assert!(tree(&target).is_empty(), "a missing path writes nothing");

  let error = fixture
    .settings
    .restore_paths(
      &home,
      "latest",
      &target,
      &["config.yaml".to_string(), "sessions/nope".to_string()],
    )
    .expect_err("a missing path fails even beside an existing one");
  assert!(format!("{error:#}").contains("sessions/nope"), "{error:#}");
  assert!(tree(&target).is_empty(), "the check runs before anything is written");
}

#[test]
fn restore_paths_refuses_bad_paths_before_opening_the_repository() {
  // The repository and password file do not exist: a refusal that names `--path` proves the check ran first.
  let settings = ResticSettings {
    repository: "/nonexistent/repo".to_string(),
    auth: ResticAuth::PasswordFile(PathBuf::from("/nonexistent/key")),
  };
  let home = Path::new("/synthetic/home");
  let target = Path::new("/synthetic/target");
  for value in ["", "/absolute/path", "../escape", "a/../b"] {
    let error = settings
      .restore_paths(home, "latest", target, &[value.to_string()])
      .expect_err("the path is refused");
    assert!(format!("{error:#}").contains("--path"), "{value}: {error:#}");
  }

  let error = settings
    .restore_paths(
      home,
      "latest",
      target,
      &["./config.yaml".to_string(), "a//b".to_string(), ".".to_string()],
    )
    .expect_err("the unreachable repository fails the run");
  assert!(!format!("{error:#}").contains("--path"), "{error:#}");
}

#[test]
#[ignore = "integration"]
fn an_unreachable_repository_fails_with_the_reason_and_writes_nothing() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  fs::create_dir(&home).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  let key = root.path().join("key");
  fs::write(&key, "synthetic-backup-password\n").unwrap();
  let settings = ResticSettings {
    repository: root.path().join("absent/repo").display().to_string(),
    auth: ResticAuth::PasswordFile(key),
  };

  let before = tree(root.path());
  let error = settings.backup(&home).expect_err("the repository does not exist");

  assert!(error.to_string().contains("restic exit 10"), "{error:#}");
  assert!(error.to_string().contains("repository does not exist"), "{error:#}");
  assert_eq!(tree(root.path()), before, "a failed preflight must write nothing");
  assert!(
    !root.path().join("home_backup").exists(),
    "the local archive destination must not come back"
  );
}

#[test]
#[ignore = "integration"]
fn a_missing_password_file_fails_with_the_reason_and_writes_nothing() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  let settings = ResticSettings {
    repository: fixture.settings.repository.clone(),
    auth: ResticAuth::PasswordFile(fixture.root.path().join("absent.key")),
  };

  let before = tree(fixture.root.path());
  let error = settings.backup(&home).expect_err("the password file does not exist");

  assert!(error.to_string().contains("backup.password_file"), "{error:#}");
  assert!(error.to_string().contains("is not readable"), "{error:#}");
  assert_eq!(tree(fixture.root.path()), before, "a failed preflight must write nothing");
}

#[test]
#[ignore = "integration"]
fn retention_keeps_the_last_three_days_and_one_snapshot_of_each_recent_week() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  for day in [
    "2026-10-25",
    "2026-11-01",
    "2026-11-02",
    "2026-11-03",
    "2026-11-04",
    "2026-11-05",
    "2026-11-06",
  ] {
    let status = restic_command(&fixture.settings)
      .arg("backup")
      .arg(&home)
      .arg("--time")
      .arg(format!("{day} 04:45:00"))
      .arg("--no-cache")
      .status()
      .unwrap();
    assert!(status.success(), "the {day} snapshot is created");
  }

  fixture.settings.forget().expect("the retention pass runs");

  let output = restic_command(&fixture.settings).arg("snapshots").arg("--json").output().unwrap();
  assert!(output.status.success(), "the snapshot list reads");
  let snapshots: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
  let mut dates: Vec<String> =
    snapshots.iter().map(|snapshot| snapshot["time"].as_str().unwrap()[..10].to_string()).collect();
  dates.sort();
  assert_eq!(dates, ["2026-10-25", "2026-11-01", "2026-11-04", "2026-11-05", "2026-11-06"]);
}

#[test]
#[ignore = "integration"]
fn backup_clears_a_dead_backups_lock() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  fixture.leave_stale_lock();

  fixture.settings.backup(&home).unwrap();

  assert!(fixture.locks().is_empty());
  assert_eq!(tree(&Path::new(&fixture.settings.repository).join("snapshots")).len(), 1);
}

#[test]
#[ignore = "integration"]
fn retention_waits_for_a_live_backup() {
  let fixture = Fixture::new();
  let stale = fixture.leave_stale_lock();
  let mut backup = fixture.start_backup();

  let settings = fixture.settings.clone();
  let retention = thread::spawn(move || settings.forget());
  // The stale lock disappearing proves retention started while the live backup held its lock.
  wait_until(|| !stale.exists());
  thread::sleep(Duration::from_secs(3));
  assert_eq!(fixture.locks().len(), 1);
  assert!(!retention.is_finished());
  assert!(backup.wait().unwrap().success());
  retention.join().unwrap().unwrap();
  assert!(fixture.locks().is_empty());
}

#[test]
#[ignore = "integration"]
fn backup_clears_a_dead_retention_runs_exclusive_lock() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  // Snapshots give the retention pass real work, so its exclusive lock stays up long enough to kill.
  for day in ["2026-12-01", "2026-12-02"] {
    let status = restic_command(&fixture.settings)
      .arg("backup")
      .arg(&home)
      .arg("--time")
      .arg(format!("{day} 04:00:00"))
      .arg("--no-cache")
      .status()
      .unwrap();
    assert!(status.success(), "the {day} snapshot is created");
  }

  // A forget --prune killed mid-run leaves its exclusive lock behind.
  let mut forget = fixture.start_forget();
  wait_until(|| !fixture.locks().is_empty());
  forget.kill().unwrap();
  assert!(!forget.wait().unwrap().success());
  assert_eq!(fixture.locks().len(), 1);

  // The lock is exclusive: the repository check fails on it the way the dead retention run did.
  let probe =
    restic_command(&fixture.settings).arg("cat").arg("config").arg("--no-cache").output().unwrap();
  assert_eq!(probe.status.code(), Some(11), "the dead retention lock is exclusive");

  fixture.settings.backup(&home).unwrap();

  assert!(fixture.locks().is_empty());
  assert_eq!(tree(&Path::new(&fixture.settings.repository).join("snapshots")).len(), 3);
}

#[test]
#[ignore = "integration"]
fn backup_waits_for_a_live_retention_run() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();

  // A forget --prune stopped mid-run stays alive, so its exclusive lock counts as live.
  let mut forget = fixture.start_forget();
  wait_until(|| !fixture.locks().is_empty());
  let pid = Pid::from_raw(forget.id() as i32);
  signal::kill(pid, Signal::SIGSTOP).unwrap();

  let settings = fixture.settings.clone();
  let backup = thread::spawn(move || settings.backup(&home));
  thread::sleep(Duration::from_secs(2));
  let waited = !backup.is_finished();

  signal::kill(pid, Signal::SIGCONT).unwrap();
  assert!(forget.wait().unwrap().success());
  let result = backup.join().unwrap();
  assert!(waited, "the backup finished while a live exclusive lock was held");
  result.unwrap();
  assert!(fixture.locks().is_empty());
}

#[test]
#[ignore = "integration"]
fn the_memory_stores_git_history_round_trips_while_sessions_and_state_git_dirs_stay_out() {
  let fixture = Fixture::new();
  let home = fixture.home();
  let memory = home.join("memory");
  fs::create_dir_all(memory.join("entries")).unwrap();
  git(&memory, &["init"]);
  fs::write(memory.join("entries/one.md"), "first\n").unwrap();
  git(&memory, &["add", "."]);
  git(&memory, &["-c", "commit.gpgsign=false", "commit", "-m", "first"]);
  fs::write(memory.join("entries/two.md"), "second\n").unwrap();
  git(&memory, &["add", "."]);
  git(&memory, &["-c", "commit.gpgsign=false", "commit", "-m", "second"]);

  // `.git` below sessions/ and state/ at any depth stays out; the proposal's pointer file may come in.
  for git_dir in
    [home.join("sessions/.git"), home.join("sessions/s1/.git"), home.join("state/deep/nested/.git")]
  {
    fs::create_dir_all(&git_dir).unwrap();
    fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
  }
  fs::create_dir_all(home.join("memory-proposal")).unwrap();
  fs::write(home.join("memory-proposal/.git"), "gitdir: ../memory/.git\n").unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();

  fixture.settings.backup(&home).expect("the snapshot is created");

  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();
  fixture.settings.restore(&home, "latest", &target).expect("the snapshot restores");

  let restored = target.join("memory");
  let log = git(&restored, &["log", "--format=%s"]);
  let subjects = String::from_utf8_lossy(&log.stdout);
  assert!(subjects.contains("first") && subjects.contains("second"), "{subjects}");
  git(&restored, &["fsck"]);
  assert_eq!(fs::read_to_string(restored.join("entries/two.md")).unwrap(), "second\n");
  assert!(!target.join("sessions/.git").exists());
  assert!(!target.join("sessions/s1/.git").exists());
  assert!(!target.join("state/deep/nested/.git").exists());
  assert!(target.join("memory-proposal/.git").exists());
}

#[test]
#[ignore = "integration"]
fn the_usage_ledger_rides_the_snapshot_as_one_consistent_copy() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  let ledger_path = home.join("usage").join("ledger.sqlite3");
  let ledger = seed_ledger(&ledger_path, 100);

  // A writer commits to the ledger all through the backup, the way the hourly usage job does, and a second
  // connection checkpoints now and then so the live files churn the way they do on the host.
  let stop = Arc::new(AtomicBool::new(false));
  let writer_stop = Arc::clone(&stop);
  let writer = thread::spawn(move || {
    let mut ledger = ledger;
    let checkpoint = Connection::open(&ledger_path).unwrap();
    checkpoint.busy_timeout(Duration::from_secs(5)).unwrap();
    let mut index = 1000usize;
    let mut commits = 0usize;
    while !writer_stop.load(Ordering::Relaxed) {
      ledger
        .record_file(
          "host-a",
          &format!("/logs/live-{index}.jsonl"),
          &format!("live-sig-{index}"),
          &[usage_record(&format!("live-{index}"))],
        )
        .unwrap();
      index += 1;
      commits += 1;
      if commits.is_multiple_of(20) {
        let _ = checkpoint.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
      }
      thread::sleep(Duration::from_millis(1));
    }
    commits
  });

  fixture.settings.backup(&home).expect("the snapshot is created");
  stop.store(true, Ordering::Relaxed);
  let commits = writer.join().unwrap();
  assert!(commits > 0, "the writer committed during the backup");

  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();
  fixture.settings.restore(&home, "latest", &target).expect("the snapshot restores");

  let usage_dir = target.join("usage");
  assert!(usage_dir.join("ledger.sqlite3").is_file(), "the staged copy is adopted as the ledger");
  assert!(
    !usage_dir.join("ledger.backup.sqlite3").exists(),
    "the staged name does not survive a restore"
  );
  for live in ["ledger.sqlite3-wal", "ledger.sqlite3-shm"] {
    assert!(!usage_dir.join(live).exists(), "the live {live} is not in the snapshot");
  }

  let conn = Connection::open(usage_dir.join("ledger.sqlite3")).unwrap();
  let integrity: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0)).unwrap();
  assert_eq!(integrity, "ok");
  // Every committed file added one usage row and one captured_files row in the same transaction, so the two
  // counts agree at every point in time; a copy taken while the files were written file by file can split them.
  let usage_rows: i64 = conn.query_row("SELECT COUNT(*) FROM usage", [], |row| row.get(0)).unwrap();
  let captured: i64 =
    conn.query_row("SELECT COUNT(*) FROM captured_files", [], |row| row.get(0)).unwrap();
  assert_eq!(usage_rows, captured);
  assert!((100..=100 + commits as i64).contains(&usage_rows), "{usage_rows} rows");
  drop(conn);

  // The server's and `charliebot usage`'s own open path reads the restored ledger.
  let mut opened = UsageLedger::open(usage_dir.join("ledger.sqlite3")).unwrap();
  assert!(!opened.model_rows().unwrap().is_empty());

  // A home with the ledger only gives the same snapshot as before the state database existed.
  assert!(!target.join("state.sqlite3").exists());
  assert!(!target.join("state.backup.sqlite3").exists());
}

#[test]
#[ignore = "integration"]
fn a_stale_ledger_copy_is_replaced_before_the_snapshot() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  let ledger_path = home.join("usage").join("ledger.sqlite3");
  let staged = home.join("usage").join("ledger.backup.sqlite3");

  // What a killed earlier run leaves: a complete-looking copy that is not this ledger.
  let mut stale = UsageLedger::open(&staged).unwrap();
  stale
    .record_file("host-a", "/logs/stale.jsonl", "stale-sig", &[usage_record("stale-0")])
    .unwrap();
  stale.close().unwrap();

  let mut ledger = seed_ledger(&ledger_path, 3);
  ledger
    .record_file("host-a", "/logs/current.jsonl", "current-sig", &[usage_record("current-0")])
    .unwrap();
  ledger.close().unwrap();

  fixture.settings.backup(&home).expect("the snapshot is created");
  assert!(!staged.exists(), "the staged copy is removed once the snapshot has read it");

  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();
  fixture.settings.restore(&home, "latest", &target).expect("the snapshot restores");

  let conn = Connection::open(target.join("usage").join("ledger.sqlite3")).unwrap();
  let stale_rows: i64 = conn
    .query_row("SELECT COUNT(*) FROM usage WHERE record_id = 'stale-0'", [], |row| row.get(0))
    .unwrap();
  let current_rows: i64 = conn
    .query_row("SELECT COUNT(*) FROM usage WHERE record_id = 'current-0'", [], |row| row.get(0))
    .unwrap();
  assert_eq!(stale_rows, 0, "the stale copy must not ride the snapshot");
  assert_eq!(current_rows, 1);
}

#[test]
#[ignore = "integration"]
fn a_home_without_databases_omits_stale_copies() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir_all(home.join("usage")).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  // A leftover staged file with no live ledger is removed, not snapshotted.
  fs::write(home.join("usage").join("ledger.backup.sqlite3"), b"leftover").unwrap();

  fs::write(home.join("state.backup.sqlite3"), b"leftover").unwrap();
  fs::write(home.join("state.backup.sqlite3-journal"), b"leftover").unwrap();
  let report = fixture.settings.backup(&home).unwrap();
  assert!(report.warnings.is_empty(), "{:?}", report.warnings);
  assert!(!home.join("usage").join("ledger.backup.sqlite3").exists());

  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();
  fixture.settings.restore(&home, "latest", &target).expect("the snapshot restores");
  assert_eq!(fs::read_to_string(target.join("config.yaml")).unwrap(), "server: {}\n");
  assert!(!target.join("state.sqlite3").exists());
  assert!(!target.join("state.backup.sqlite3").exists());
  assert!(!target.join("state.backup.sqlite3-journal").exists());
  assert!(!target.join("usage").join("ledger.sqlite3").exists());
  assert!(!target.join("usage").join("ledger.backup.sqlite3").exists());
}

#[test]
#[ignore = "integration"]
fn a_ledger_copy_failure_warns_and_the_rest_of_the_home_still_backs_up() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir_all(home.join("usage")).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  // A ledger file that is no database fails the copy.
  fs::write(home.join("usage").join("ledger.sqlite3"), b"not a sqlite ledger").unwrap();

  let report = fixture.settings.backup(&home).expect("the snapshot is still created");
  assert!(
    report.warnings.iter().any(|warning| warning.contains("usage ledger")),
    "the result names the failed copy: {:?}",
    report.warnings
  );
  assert!(!home.join("usage").join("ledger.backup.sqlite3").exists(), "no partial copy is left");

  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();
  fixture.settings.restore(&home, "latest", &target).expect("the snapshot restores");
  assert_eq!(fs::read_to_string(target.join("config.yaml")).unwrap(), "server: {}\n");
  assert!(!target.join("usage").join("ledger.sqlite3").exists(), "no torn ledger is installed");
  assert!(!target.join("usage").join("ledger.backup.sqlite3").exists());
}

#[test]
#[ignore = "integration"]
fn the_state_database_rides_the_snapshot_as_one_consistent_copy() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  let state_path = home.join("state.sqlite3");
  let db = seed_state_db(&state_path, 100);

  // The server keeps committing while the snapshot runs: one write per 20 ms, the rate the latency bound is
  // checked against.
  let stop = Arc::new(AtomicBool::new(false));
  let writer_stop = Arc::clone(&stop);
  let writer_db = Arc::clone(&db);
  let writer = thread::spawn(move || {
    let mut index = 1000usize;
    let mut commits = 0usize;
    while !writer_stop.load(Ordering::Relaxed) {
      let row_index = index;
      writer_db
        .write(move |tx| {
          tx.upsert_session(&SessionRow::new(
            format!("live-{row_index}"),
            format!(r#"{{"id":"live-{row_index}"}}"#),
            r#"{"state":"open"}"#,
          ))?;
          Ok(())
        })
        .unwrap();
      index += 1;
      commits += 1;
      thread::sleep(Duration::from_millis(20));
    }
    commits
  });

  fixture.settings.backup(&home).expect("the snapshot is created");
  stop.store(true, Ordering::Relaxed);
  let commits = writer.join().unwrap();
  assert!(commits > 0, "the writer committed during the backup");
  db.close().unwrap();
  assert!(
    !home.join("state.backup.sqlite3").exists(),
    "the staged copy is removed after the snapshot"
  );

  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();
  fixture.settings.restore(&home, "latest", &target).expect("the snapshot restores");

  let restored = target.join("state.sqlite3");
  assert!(restored.is_file(), "the staged copy is adopted as the state database");
  assert!(!target.join("state.backup.sqlite3").exists(), "the staged name does not survive");
  for live in ["state.sqlite3-wal", "state.sqlite3-shm"] {
    assert!(!target.join(live).exists(), "the live {live} is not in the snapshot");
  }

  let reader = StateReader::open(&restored).expect("the restored database opens read-only");
  reader.quick_check().expect("the restored database passes quick_check");
  assert_eq!(reader.user_version().unwrap(), USER_VERSION);
  let session =
    reader.get_session("seed-0").unwrap().expect("a row committed before the copy began is in it");
  assert_eq!(session.status.as_deref(), Some("active"));

  let conn = Connection::open(&restored).unwrap();
  let mut tables = conn
    .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
    .unwrap()
    .query_map([], |row| row.get::<_, String>(0))
    .unwrap()
    .collect::<rusqlite::Result<Vec<_>>>()
    .unwrap();
  tables.sort();
  assert_eq!(
    tables,
    ["message", "run", "session"],
    "the restored database holds this version's tables"
  );
  let seed_rows: i64 = conn
    .query_row("SELECT COUNT(*) FROM session WHERE id GLOB 'seed-*'", [], |row| row.get(0))
    .unwrap();
  assert_eq!(seed_rows, 100, "every seeded row is in the copy");
  let total: i64 = conn.query_row("SELECT COUNT(*) FROM session", [], |row| row.get(0)).unwrap();
  assert!(
    (100..=100 + commits as i64).contains(&total),
    "{total} session rows, between the seeds and the seeds plus every committed write"
  );
}

#[test]
#[ignore = "integration"]
fn a_damaged_state_database_warns_and_the_rest_of_the_home_still_backs_up() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  // A state database file that is no database fails the copy.
  fs::write(home.join("state.sqlite3"), b"not a sqlite database").unwrap();

  let report = fixture.settings.backup(&home).expect("the snapshot is still created");
  assert!(
    report.warnings.iter().any(|warning| warning.contains("state database")),
    "the result names the failed copy: {:?}",
    report.warnings
  );
  assert!(!home.join("state.backup.sqlite3").exists(), "no partial copy is left");

  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();
  fixture.settings.restore(&home, "latest", &target).expect("the snapshot restores");
  assert_eq!(fs::read_to_string(target.join("config.yaml")).unwrap(), "server: {}\n");
  assert!(!target.join("state.sqlite3").exists(), "no torn state database is installed");
  assert!(!target.join("state.backup.sqlite3").exists());
}

#[test]
#[ignore = "integration"]
fn a_state_database_copy_without_room_warns_and_the_rest_still_backs_up() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  // A sparse file as large as the filesystem's free space asks for twice that space, so the copy is refused before
  // it starts, even while other processes free space on a shared filesystem. This needs a filesystem that takes a
  // sparse file of that size.
  let state_path = home.join("state.sqlite3");
  let file = fs::File::create(&state_path).unwrap();
  let free = charliebot_core::fsutil::free_bytes(&state_path).unwrap();
  file.set_len(free).unwrap();
  drop(file);

  let report = fixture.settings.backup(&home).expect("the snapshot is still created");
  assert!(
    report
      .warnings
      .iter()
      .any(|warning| warning.contains("state database") && warning.contains("free space")),
    "the result names the refused copy: {:?}",
    report.warnings
  );
  assert!(!home.join("state.backup.sqlite3").exists(), "no partial copy is left");

  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();
  fixture.settings.restore(&home, "latest", &target).expect("the snapshot restores");
  assert_eq!(fs::read_to_string(target.join("config.yaml")).unwrap(), "server: {}\n");
  assert!(!target.join("state.sqlite3").exists());
  assert!(!target.join("state.backup.sqlite3").exists());
}

#[test]
#[ignore = "integration"]
fn a_damaged_memory_store_warns_and_the_home_still_backs_up() {
  let fixture = Fixture::new();
  let home = fixture.home();
  let memory = home.join("memory");
  fs::create_dir_all(&memory).unwrap();
  git(&memory, &["init"]);
  // What an interrupted write can leave: git no longer takes the directory for a repository.
  fs::write(memory.join(".git/HEAD"), "").unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();

  let report = fixture.settings.backup(&home).expect("the snapshot is still created");
  assert!(
    report.warnings.iter().any(|warning| warning.contains("memory store")),
    "the result names the unreadable history: {:?}",
    report.warnings
  );

  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();
  fixture.settings.restore(&home, "latest", &target).expect("the snapshot restores");
  assert_eq!(fs::read_to_string(target.join("config.yaml")).unwrap(), "server: {}\n");
}

/// A directory nobody may list, until the value drops: the temporary directory around it can then be removed.
struct LockedDirectory(PathBuf);

impl LockedDirectory {
  fn new(path: PathBuf) -> LockedDirectory {
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    let locked = LockedDirectory(path);
    assert!(
      fs::read_dir(&locked.0).is_err(),
      "run this test as a user that mode 000 stops, not root"
    );
    locked
  }
}

impl Drop for LockedDirectory {
  fn drop(&mut self) {
    fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700)).unwrap();
  }
}

#[test]
#[ignore = "integration"]
fn an_unreadable_directory_keeps_the_snapshot_and_still_applies_retention() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir(&home).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  // Three old days: with the new snapshot, the daily rule no longer keeps the first.
  for day in ["2026-01-01", "2026-01-02", "2026-01-03"] {
    let status = restic_command(&fixture.settings)
      .arg("backup")
      .arg(&home)
      .arg("--time")
      .arg(format!("{day} 04:45:00"))
      .status()
      .unwrap();
    assert!(status.success(), "the {day} snapshot is created");
  }
  fs::write(home.join("notes.txt"), "kept\n").unwrap();
  let _locked = LockedDirectory::new(home.join("locked-dir"));

  let report = fixture.settings.backup(&home).expect("the snapshot is saved");

  assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
  assert!(report.warnings[0].contains("locked-dir"), "{:?}", report.warnings);
  let output = restic_command(&fixture.settings).args(["snapshots", "--json"]).output().unwrap();
  assert!(output.status.success(), "the snapshot list reads");
  let snapshots: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
  assert_eq!(snapshots.len(), 3, "retention removed the expired snapshot");
  assert!(snapshots.iter().all(|s| !s["time"].as_str().unwrap().starts_with("2026-01-01")));
  let target = fixture.root.path().join("target");
  fs::create_dir(&target).unwrap();
  fixture.settings.restore(&home, "latest", &target).expect("the snapshot restores");
  assert_eq!(fs::read_to_string(target.join("notes.txt")).unwrap(), "kept\n");
  assert_eq!(fs::read_to_string(target.join("config.yaml")).unwrap(), "server: {}\n");
}
