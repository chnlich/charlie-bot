//! The temporary roots that script tests make and remove. A `TempRoot` owns one directory: its drop removes it however
//! the test ends, and the keep switch keeps a panicked test's root for inspection.
//!
//! A process that is killed never runs a drop, so its roots outlive it. A root made by [`TempRoot::owned`] carries its
//! owner in its name, `<prefix><pid>.<start tick>.<random>`, set by the one call that makes the directory. The next
//! `TempRoot` call in the same parent removes the roots whose owner has ended. A kept root carries a marker file, which
//! the sweep never removes.

use std::env;
use std::fs;
use std::io;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_core::proc_identity::{self, PidStatError};
use tempfile::Builder;

/// The environment switch that keeps the temporary roots of a failed test for inspection. `1` keeps them; any other
/// value, or none, removes them when the test ends. The test binaries use libtest's default harness, which rejects an
/// argument it does not know, so the switch travels in the environment.
pub const KEEP_FAILED_SCRIPT_TEST_ROOTS_ENV: &str = "KEEP_FAILED_SCRIPT_TEST_ROOTS";

/// The name prefix of the roots that a sandbox makes.
pub const SANDBOX_ROOT_PREFIX: &str = "charliebot-script-";

/// The file that marks a root kept for inspection. The sweep leaves a marked root alone whatever its owner's state.
const KEPT_MARKER: &str = "KEPT_FOR_INSPECTION";

/// How long removing a root waits for the processes that the test killed to stop writing into it.
const ROOT_REMOVE_TIMEOUT: Duration = Duration::from_secs(10);

/// A temporary directory that its owner removes when it drops, whether the test passed, failed or panicked. Every
/// temporary root of a script test is made through this type, so creation and removal have one owner.
pub struct TempRoot {
  path: PathBuf,
}

impl TempRoot {
  /// A new root named `<prefix><pid>.<start tick>.<random>` in the temporary directory, whose owner is this process.
  /// Before it makes the root, it removes each root with the same prefix in that directory whose owner has ended.
  pub fn owned(prefix: &str) -> Self {
    let parent = env::temp_dir();
    let (pid, start) = own_identity();
    let name = format!("{prefix}{pid}.{start}.");
    let mut builder = Builder::new();
    builder.prefix(&name).rand_bytes(6);
    Self::create_in_dir(&builder, &parent, prefix)
  }

  /// A new directory named by `builder`, made in the temporary directory. Its name carries no owner, so a later sweep
  /// does not reclaim this directory after its owner is killed.
  pub fn new(builder: &Builder<'_, '_>) -> Self {
    Self::in_dir(builder, &env::temp_dir())
  }

  /// A new directory named by `builder`, made in `parent`. Before creating it, this removes orphan sandbox roots in the
  /// same parent. Like [`TempRoot::new`], this root's name carries no owner.
  pub fn in_dir(builder: &Builder<'_, '_>, parent: &Path) -> Self {
    Self::create_in_dir(builder, parent, SANDBOX_ROOT_PREFIX)
  }

  fn create_in_dir(builder: &Builder<'_, '_>, parent: &Path, sweep_prefix: &str) -> Self {
    sweep_orphans(parent, sweep_prefix);
    let dir = builder
      .tempdir_in(parent)
      .unwrap_or_else(|error| panic!("a temporary root in {}: {error}", parent.display()));
    Self { path: dir.keep() }
  }

  /// The path of the directory.
  pub fn path(&self) -> &Path {
    &self.path
  }
}

impl Drop for TempRoot {
  fn drop(&mut self) {
    let keep = env::var(KEEP_FAILED_SCRIPT_TEST_ROOTS_ENV).as_deref() == Ok("1");
    finish_root(&self.path, thread::panicking(), keep);
  }
}

/// The pid and start tick of this process, the identity that names the roots it owns.
fn own_identity() -> (u32, String) {
  let pid = std::process::id();
  let stat = proc_identity::try_read_pid_stat(pid)
    .unwrap_or_else(|error| panic!("read this process's identity for its temporary root: {error}"));
  (pid, stat.pid_start)
}

/// The owner of a root named `<prefix><pid>.<start tick>.<random>`: its pid and start tick. `None` for a name that
/// lacks the owner part, such as a root made before owners were named.
fn parse_owner<'a>(name: &'a str, prefix: &str) -> Option<(u32, &'a str)> {
  let rest = name.strip_prefix(prefix)?;
  let (pid, rest) = rest.split_once('.')?;
  let (start, _random) = rest.split_once('.')?;
  let pid = pid.parse::<u32>().ok()?;
  let all_digits = !start.is_empty() && start.bytes().all(|byte| byte.is_ascii_digit());
  all_digits.then_some((pid, start))
}

/// Whether the process that owns a root has ended. A process with a different start tick under the same pid is another
/// process, and a zombie has stopped and cannot write. A stat file that cannot be read for any other reason is an
/// error, because the owner may still be running.
fn owner_has_ended(path: &Path, pid: u32, start: &str) -> bool {
  match proc_identity::try_read_pid_stat(pid) {
    Ok(stat) => stat.pid_start != start || stat.has_ended(),
    Err(PidStatError::Unreadable(error)) if proc_identity::is_process_gone(&error) => true,
    Err(error) => panic!("read the owner (pid {pid}) of {}: {error}", path.display()),
  }
}

/// Whether a root carries the keep marker. A marker that cannot be read is an error, not a missing marker.
fn is_kept(path: &Path) -> bool {
  match fs::symlink_metadata(path.join(KEPT_MARKER)) {
    Ok(_) => true,
    Err(error) if error.kind() == ErrorKind::NotFound => false,
    Err(error) => panic!("read the keep marker of {}: {error}", path.display()),
  }
}

/// Removes each directory in `parent` named with `prefix` whose owner has ended and that is not kept. A directory that
/// another process removed first is already gone, which counts as removed. Any other failure panics with its path.
fn sweep_orphans(parent: &Path, prefix: &str) {
  let entries = fs::read_dir(parent).unwrap_or_else(|error| {
    panic!("list {} for orphaned temporary roots: {error}", parent.display())
  });
  for entry in entries {
    let entry = entry.unwrap_or_else(|error| {
      panic!("list {} for orphaned temporary roots: {error}", parent.display())
    });
    let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
    let Some((pid, start)) = parse_owner(&name, prefix) else { continue };
    let path = entry.path();
    let file_type =
      entry.file_type().unwrap_or_else(|error| panic!("stat {}: {error}", path.display()));
    if !file_type.is_dir() || !owner_has_ended(&path, pid, start) || is_kept(&path) {
      continue;
    }
    remove_root(&path).unwrap_or_else(|error| {
      panic!("cannot remove orphaned temporary root {}: {error}", path.display())
    });
  }
}

/// Removes `path` unless the test panicked and `keep` is set. A kept root gets its marker, so a later sweep leaves it.
/// A removal that fails panics, unless the test already panicked: then the failure is printed beside the test's own
/// panic, so it does not abort the process.
fn finish_root(path: &Path, panicking: bool, keep: bool) {
  if panicking && keep {
    match fs::write(path.join(KEPT_MARKER), "") {
      Ok(()) => {
        eprintln!("kept {} for inspection ({KEEP_FAILED_SCRIPT_TEST_ROOTS_ENV}=1)", path.display())
      }
      Err(error) => eprintln!("cannot keep {}: writing its marker failed: {error}", path.display()),
    }
    return;
  }
  if let Err(error) = remove_root(path) {
    let message = format!("cannot remove {}: {error}", path.display());
    if panicking {
      eprintln!("{message}");
    } else {
      panic!("{message}");
    }
  }
}

/// Removes `path` and everything in it. A process that the test killed may still be writing into the root, and a
/// removal that races with it fails with ENOTEMPTY until that process ends. So the removal retries for up to
/// `ROOT_REMOVE_TIMEOUT`, and the last error is returned when the root still stands. A root that is already gone counts
/// as removed.
fn remove_root(path: &Path) -> io::Result<()> {
  let deadline = Instant::now() + ROOT_REMOVE_TIMEOUT;
  loop {
    match fs::remove_dir_all(path) {
      Ok(()) => return Ok(()),
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
      Err(error) if Instant::now() >= deadline => return Err(error),
      Err(_) => thread::sleep(Duration::from_millis(20)),
    }
  }
}

#[cfg(test)]
mod tests {
  use std::env::VarError;
  use std::io::{BufRead, BufReader};
  use std::process::{Child, Command, Stdio};
  use std::sync::Arc;
  use std::sync::Barrier;

  use super::*;

  /// The environment variable that tells the child helper which root to make.
  const CHILD_MODE_ENV: &str = "TEMP_ROOT_TEST_CHILD";

  /// The keep switch keeps the root of a test that panicked and removes every other root.
  #[test]
  fn the_keep_switch_keeps_only_the_root_of_a_panicked_test() {
    let make = || Builder::new().prefix("keep-switch-").tempdir().expect("a root").keep();
    let kept = make();
    finish_root(&kept, true, true);
    assert!(kept.is_dir(), "a panicked test with the switch on keeps its root");
    assert!(kept.join(KEPT_MARKER).is_file(), "a kept root carries its marker");
    let removed_on_success = make();
    finish_root(&removed_on_success, false, true);
    assert!(
      !removed_on_success.exists(),
      "a passing test removes its root even with the switch on"
    );
    let removed_when_off = make();
    finish_root(&removed_when_off, true, false);
    assert!(!removed_when_off.exists(), "a panicked test removes its root with the switch off");
    fs::remove_dir_all(&kept).expect("remove the kept root");
  }

  /// The owner part of a root name is the pid and the start tick; a name without it has no owner.
  #[test]
  fn a_root_name_carries_its_owner_and_an_older_name_has_none() {
    let prefix = SANDBOX_ROOT_PREFIX;
    assert_eq!(parse_owner("charliebot-script-1234.98765.AbC_12", prefix), Some((1234, "98765")));
    assert_eq!(
      parse_owner("charliebot-script-AbCdEf", prefix),
      None,
      "a name from before owners has none"
    );
    assert_eq!(
      parse_owner("charliebot-script-12.x.abc", prefix),
      None,
      "a start tick must be digits"
    );
    assert_eq!(
      parse_owner("charliebot-script-12.34", prefix),
      None,
      "a name needs the random part after it"
    );
    assert_eq!(parse_owner("other-12.34.abc", prefix), None, "a name needs the prefix");
  }

  /// The child helper. The tests below run it as a child process, with `--exact` and `--ignored`: `hold` makes an owned
  /// root and sleeps until it is killed, and `panic-after-root` makes one and panics. Without the variable it does
  /// nothing, so an integration run that includes it passes.
  #[ignore = "integration"]
  #[test]
  fn root_child_process() {
    let mode = match env::var(CHILD_MODE_ENV) {
      Ok(mode) => mode,
      Err(VarError::NotPresent) => return,
      Err(error) => panic!("read {CHILD_MODE_ENV}: {error}"),
    };
    let root = TempRoot::owned(SANDBOX_ROOT_PREFIX);
    println!("ROOT {}", root.path().display());
    match mode.as_str() {
      "hold" => {
        thread::sleep(Duration::from_secs(600));
      }
      "panic-after-root" => panic!("the test fails after making its root"),
      other => panic!("unknown child mode {other}"),
    }
  }

  /// Starts the test binary again to run `root_child_process` in `mode`, with the keep switch set to `keep`. It returns
  /// the child and the root it printed.
  fn spawn_child(mode: &str, keep: Option<&str>) -> (Child, PathBuf) {
    spawn_child_in(&env::temp_dir(), mode, keep)
  }

  /// [`spawn_child`] with `temp_dir` as the child's temporary directory, where it makes its root.
  fn spawn_child_in(temp_dir: &Path, mode: &str, keep: Option<&str>) -> (Child, PathBuf) {
    let mut command = Command::new(env::current_exe().expect("the test binary"));
    command
      .args(["--exact", "temp_root::tests::root_child_process", "--ignored", "--nocapture"])
      .env(CHILD_MODE_ENV, mode)
      .env("TMPDIR", temp_dir)
      .stdout(Stdio::piped())
      .stderr(Stdio::null());
    match keep {
      Some(value) => command.env(KEEP_FAILED_SCRIPT_TEST_ROOTS_ENV, value),
      None => command.env_remove(KEEP_FAILED_SCRIPT_TEST_ROOTS_ENV),
    };
    let mut child = command.spawn().expect("start the child helper");
    // The pipe stays open in `child`, so the child's later output does not meet a closed pipe.
    let stdout = child.stdout.as_mut().expect("the child's stdout");
    for line in BufReader::new(stdout).lines() {
      let line = line.expect("read the child's stdout");
      if let Some(path) = line.strip_prefix("ROOT ") {
        return (child, PathBuf::from(path));
      }
    }
    let status = child.wait().expect("reap the child helper");
    panic!("the child helper ended before it printed its root: {status}");
  }

  /// A root whose owner was killed is removed by the next TempRoot, and a root whose owner is alive is not.
  #[ignore = "integration"]
  #[test]
  fn a_root_of_a_killed_process_is_removed_and_a_live_owners_root_stays() {
    // Every other test sweeps the shared temporary directory, and would remove the live child's root once this test kills
    // that child. So both roots go in a directory that only this test sweeps.
    let parent = tempfile::tempdir().expect("a private temporary directory");
    let (mut live, live_root) = spawn_child_in(parent.path(), "hold", None);
    let (mut killed, killed_root) = spawn_child_in(parent.path(), "hold", None);
    killed.kill().expect("kill the child helper");
    killed.wait().expect("reap the child helper");
    let fresh = TempRoot::in_dir(Builder::new().prefix("trigger-"), parent.path());
    assert!(!killed_root.exists(), "the killed owner's root is removed: {}", killed_root.display());
    assert!(live_root.is_dir(), "the live owner's root stays: {}", live_root.display());
    drop(fresh);
    live.kill().expect("kill the live child helper");
    live.wait().expect("reap the live child helper");
    fs::remove_dir_all(&live_root).expect("remove the live child's root");
  }

  /// Several processes may reclaim the same orphan at once: each makes its root and no call fails.
  #[ignore = "integration"]
  #[test]
  fn concurrent_reclaims_of_one_orphan_all_succeed() {
    let (mut killed, killed_root) = spawn_child("hold", None);
    killed.kill().expect("kill the child helper");
    killed.wait().expect("reap the child helper");
    let threads = 4;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
      .map(|_| {
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
          barrier.wait();
          drop(TempRoot::owned(SANDBOX_ROOT_PREFIX));
        })
      })
      .collect();
    for handle in handles {
      handle.join().expect("a concurrent reclaim succeeds");
    }
    assert!(!killed_root.exists(), "the orphan is removed: {}", killed_root.display());
  }

  /// A root kept for a panicked test survives the next owned root's sweep.
  #[ignore = "integration"]
  #[test]
  fn a_kept_root_of_a_panicked_test_survives_the_next_sweep() {
    let (mut child, kept_root) = spawn_child("panic-after-root", Some("1"));
    let status = child.wait().expect("reap the panicking child helper");
    assert!(!status.success(), "the child helper panicked");
    assert!(
      kept_root.join(KEPT_MARKER).is_file(),
      "the kept root is marked: {}",
      kept_root.display()
    );
    drop(TempRoot::owned(SANDBOX_ROOT_PREFIX));
    assert!(kept_root.is_dir(), "the kept root survives: {}", kept_root.display());
    fs::remove_dir_all(&kept_root).expect("remove the kept root");
  }
}
