//! A waited kernel file lock, shared by the heavy-scan and full-compile queues. The lock holder writes one line that
//! names itself into the lock file, and a waiter reports that line at once, about once a minute, and in its final
//! busy answer. The state machine performs no sleep itself, so a synchronous command and an async runtime share it.

use std::fmt::{self, Display, Formatter};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};

/// A held kernel file lock. Dropping every descriptor of its open file description releases it.
pub type KernelFileLock = Flock<File>;

/// The lock file of the host-wide full-compile queue, under the profile home's `run` directory.
pub const FULL_COMPILE_LOCK_FILE_NAME: &str = "full-compile.lock";

/// The common bound of a wait for the lock and for enough free space.
pub const WAIT_BOUND: Duration = Duration::from_secs(600);

/// How often a waiter polls the lock.
pub const POLL: Duration = Duration::from_millis(200);

/// How often a wait repeats its holder notice.
pub const NOTICE_EVERY: Duration = Duration::from_secs(60);

/// The path of the full-compile lock in the profile home `home`.
pub fn full_compile_lock_path(home: &Path) -> PathBuf {
  home.join("run").join(FULL_COMPILE_LOCK_FILE_NAME)
}

/// One non-blocking step of a lock wait.
pub enum LockStep {
  /// The lock is held by this wait.
  Acquired(KernelFileLock),
  /// Another holder has the lock. `notify` is true on the first step and about once a minute after it.
  Waiting { holder: String, notify: bool },
  /// The wait reached its bound while another holder kept the lock.
  Busy { holder: String },
  /// The caller already holds this lock through an inherited descriptor, so it does not wait for itself.
  Inside,
}

/// A non-blocking lock acquisition that the caller polls. `holder` is written into the lock file when the acquisition
/// succeeds. When `inside` is true, a first refusal means that the caller's own command already holds the lock.
pub struct LockWait {
  path: PathBuf,
  file: Option<File>,
  holder: String,
  inside: bool,
  started: Instant,
  bound: Duration,
  noticed_at: Option<Instant>,
}

impl LockWait {
  /// Opens `path`, creating it owner-only, and starts the wait clock.
  pub fn open(path: &Path, holder: &str, inside: bool, bound: Duration) -> io::Result<Self> {
    if let Some(parent) = path.parent() {
      DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
    }
    let file = OpenOptions::new()
      .create(true)
      .read(true)
      .write(true)
      .truncate(false)
      .mode(0o600)
      .open(path)?;
    Ok(Self {
      path: path.to_path_buf(),
      file: Some(file),
      holder: holder.to_string(),
      inside,
      started: Instant::now(),
      bound,
      noticed_at: None,
    })
  }

  /// Tries the lock once without sleeping.
  pub fn poll(&mut self) -> io::Result<LockStep> {
    let file = self.file.take().expect("a lock wait polls before it finishes");
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
      Ok(mut lock) => {
        lock.set_len(0)?;
        lock.seek(SeekFrom::Start(0))?;
        lock.write_all(self.holder.as_bytes())?;
        lock.write_all(b"\n")?;
        Ok(LockStep::Acquired(lock))
      }
      Err((mut file, errno)) => {
        if errno != Errno::EWOULDBLOCK {
          return Err(io::Error::from(errno));
        }
        file.seek(SeekFrom::Start(0))?;
        let mut holder = String::new();
        file.read_to_string(&mut holder)?;
        let holder = holder.trim_end().to_string();
        self.file = Some(file);
        if self.inside {
          return Ok(LockStep::Inside);
        }
        let now = Instant::now();
        if now.duration_since(self.started) >= self.bound {
          return Ok(LockStep::Busy { holder });
        }
        let notify =
          self.noticed_at.is_none_or(|noticed| now.duration_since(noticed) >= NOTICE_EVERY);
        if notify {
          self.noticed_at = Some(now);
        }
        Ok(LockStep::Waiting { holder, notify })
      }
    }
  }

  /// The path this wait opens, for error text at the caller.
  pub fn path(&self) -> &Path {
    &self.path
  }

  /// The wait's remaining time.
  pub fn remaining(&self) -> Duration {
    self.bound.saturating_sub(self.started.elapsed())
  }
}

/// Why `acquire_within` ended without the lock.
#[derive(Debug)]
pub enum LockFailure {
  /// Opening, reading or writing the lock file failed.
  Io(io::Error),
  /// The bound passed while `holder` kept the lock.
  Busy { holder: String, bound: Duration },
}

impl Display for LockFailure {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    match self {
      LockFailure::Io(error) => write!(formatter, "{error}"),
      LockFailure::Busy { holder, bound } => {
        write!(formatter, "the lock is still held by {holder} after {} s", bound.as_secs())
      }
    }
  }
}

impl std::error::Error for LockFailure {}

/// Polls `path` until the lock is taken, the bound passes, or an `inside` caller finds its own held lock. `notice`
/// receives the current holder at once and about once a minute. The return is `None` only for the `inside` case.
pub fn acquire_within(
  path: &Path,
  holder: &str,
  inside: bool,
  bound: Duration,
  mut notice: impl FnMut(&str),
) -> Result<Option<KernelFileLock>, LockFailure> {
  let mut wait = LockWait::open(path, holder, inside, bound).map_err(LockFailure::Io)?;
  loop {
    match wait.poll().map_err(LockFailure::Io)? {
      LockStep::Acquired(lock) => return Ok(Some(lock)),
      LockStep::Inside => return Ok(None),
      LockStep::Busy { holder } => return Err(LockFailure::Busy { holder, bound }),
      LockStep::Waiting { holder, notify } => {
        if notify {
          notice(&holder);
        }
        thread::sleep(POLL.min(wait.remaining()));
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};

  use super::*;

  #[test]
  fn a_held_lock_reports_its_holder_and_times_out() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let path = directory.path().join("queue.lock");
    let held = acquire_within(&path, "first", false, Duration::ZERO, |_| {})
      .expect("the first acquisition succeeds")
      .expect("the first acquisition holds the lock");
    let notices = AtomicUsize::new(0);
    let failure = acquire_within(&path, "second", false, Duration::ZERO, |_| {
      notices.fetch_add(1, Ordering::SeqCst);
    })
    .expect_err("a zero-length wait of a held lock is busy");
    match failure {
      LockFailure::Busy { holder, .. } => assert_eq!(holder, "first"),
      LockFailure::Io(error) => panic!("the held lock read failed: {error}"),
    }
    assert_eq!(notices.load(Ordering::SeqCst), 0, "a wait that is already over prints no notice");
    drop(held);
    assert!(
      acquire_within(&path, "second", false, Duration::ZERO, |_| {})
        .expect("the freed lock opens")
        .is_some(),
      "the lock is free when its holder drops"
    );
  }

  #[test]
  fn an_inside_waiter_does_not_wait_for_itself() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let path = directory.path().join("queue.lock");
    let held = acquire_within(&path, "outer", false, Duration::ZERO, |_| {})
      .expect("the outer acquisition succeeds")
      .expect("the outer acquisition holds the lock");
    assert!(
      acquire_within(&path, "inner", true, Duration::ZERO, |_| {})
        .expect("the inside acquisition reads the lock")
        .is_none(),
      "the inside caller passes through"
    );
    drop(held);
  }
}
