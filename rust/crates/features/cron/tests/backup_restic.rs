//! Backup, restore and retention against a local directory restic repository.
//!
//! Each case runs the installed `restic`, so they are integration tests (`cargo test -- --ignored`).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_cron::backup::RETENTION_ARGS;
use charliebot_cron::backup::config::ResticSettings;
use charliebot_cron::backup::restic_program;
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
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
    let settings = ResticSettings {
      repository: root.path().join("repo").display().to_string(),
      password_file: key,
    };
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
  command
    .arg("--repo")
    .arg(&settings.repository)
    .arg("--password-file")
    .arg(&settings.password_file);
  command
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
fn backup_and_restore_round_trip() {
  let fixture = Fixture::new();
  let home = fixture.home();
  fs::create_dir_all(home.join("sessions/s1/threads/t1")).unwrap();
  fs::write(home.join("config.yaml"), "server: {}\n").unwrap();
  fs::write(home.join("sessions/s1/metadata.json"), "{}\n").unwrap();
  fs::write(home.join("credentials.yaml"), "credentials:\n  access_key: secret\n").unwrap();
  fs::write(home.join("sessions/s1/threads/t1/meta.json"), "{}\n").unwrap();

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
  assert!(
    !target.join("sessions/s1/threads").exists(),
    "a session's threads must not be in a snapshot"
  );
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
    password_file: key,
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
    password_file: fixture.root.path().join("absent.key"),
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
