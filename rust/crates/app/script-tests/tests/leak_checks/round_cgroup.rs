//! The round cgroup of a pr-merge test. Inside a round, `github-post.sh pr-merge` runs its merge as a holder job that
//! `round-job.sh` starts in the cgroup that `CHARLIEBOT_SESSION_CGROUP` names, and `round-job.sh` refuses to start the
//! job without it. A test round names a real cgroup under the user's systemd manager, as the improve-remote tests do for
//! the same entry, so the entry's own move into the cgroup runs.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// How long a round cgroup's processes take to end once the cgroup is killed.
const END_LIMIT: Duration = Duration::from_secs(10);

/// A cgroup under this user's systemd manager that a test round names in `CHARLIEBOT_SESSION_CGROUP`. Dropping it ends
/// every process the cgroup still holds and removes the cgroup, as the runner does when a round ends.
pub struct RoundCgroup {
  path: PathBuf,
}

impl RoundCgroup {
  /// Makes the cgroup. It needs the user's systemd manager, which the integration job starts; a host without one fails
  /// here by name.
  pub fn new() -> RoundCgroup {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let uid = fs::metadata("/proc/self").expect("the test process's proc entry").uid();
    let name =
      format!("charliebot-test-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
    let path = PathBuf::from(format!(
      "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/{name}"
    ));
    fs::create_dir(&path)
      .expect("a round cgroup under the user manager, which needs a systemd user session");
    RoundCgroup { path }
  }

  /// The cgroup's directory: the value of `CHARLIEBOT_SESSION_CGROUP` in the test's round environment.
  pub fn path(&self) -> &Path {
    &self.path
  }
}

impl Drop for RoundCgroup {
  fn drop(&mut self) {
    let Err(error) = end_and_remove(&self.path) else {
      return;
    };
    let message = format!("the round cgroup {} was not removed: {error}", self.path.display());
    // A test that unwinds keeps its own failure; a second panic here would abort the test binary.
    if thread::panicking() {
      eprintln!("{message}");
    } else {
      panic!("{message}");
    }
  }
}

/// Kills what the cgroup holds, waits until it is empty, and removes the directory.
fn end_and_remove(path: &Path) -> io::Result<()> {
  fs::write(path.join("cgroup.kill"), "1")?;
  let start = Instant::now();
  while !fs::read_to_string(path.join("cgroup.events"))?.contains("populated 0") {
    if start.elapsed() >= END_LIMIT {
      return Err(io::Error::other("it still holds processes"));
    }
    thread::sleep(Duration::from_millis(20));
  }
  fs::remove_dir(path)
}
