//! The git limits of test builds (`test-hooks` feature, dev-dependency only): both are 10 s, which a correct git call
//! keeps on a loaded machine, and a test that hangs a call sets its own shorter limit. Production builds take the
//! limits of the parent module. The git program override that routes these subprocesses through a test's script lives
//! in `charliebot_core::git`, which spawns them.

use std::sync::Mutex;
use std::time::Duration;

/// The write-class limit a test set in place of the hook value; `None` keeps the hook value.
static GIT_WRITE_TIMEOUT_OVERRIDE: Mutex<Option<Duration>> = Mutex::new(None);

/// Holds a write-limit override; dropping it restores the hook value, even when the test panics.
pub struct GitWriteTimeoutOverride;

impl Drop for GitWriteTimeoutOverride {
  fn drop(&mut self) {
    *GIT_WRITE_TIMEOUT_OVERRIDE.lock().expect("git write timeout override is not poisoned") = None;
  }
}

/// Replaces the write-class limit until the returned guard drops.
pub fn override_git_write_timeout(limit: Duration) -> GitWriteTimeoutOverride {
  *GIT_WRITE_TIMEOUT_OVERRIDE.lock().expect("git write timeout override is not poisoned") =
    Some(limit);
  GitWriteTimeoutOverride
}

/// The checkout limit a test set; `None` keeps the hook value.
static GIT_CHECKOUT_TIMEOUT_OVERRIDE: Mutex<Option<Duration>> = Mutex::new(None);

/// Holds a checkout-limit override; dropping it restores the hook value, even when the test panics.
pub struct GitCheckoutTimeoutOverride;

impl Drop for GitCheckoutTimeoutOverride {
  fn drop(&mut self) {
    *GIT_CHECKOUT_TIMEOUT_OVERRIDE.lock().expect("git checkout timeout override is not poisoned") =
      None;
  }
}

/// Replaces the limit of a new worktree's checkout until the returned guard drops.
pub fn override_git_checkout_timeout(limit: Duration) -> GitCheckoutTimeoutOverride {
  *GIT_CHECKOUT_TIMEOUT_OVERRIDE.lock().expect("git checkout timeout override is not poisoned") =
    Some(limit);
  GitCheckoutTimeoutOverride
}

/// The test-build checkout limit, or the one a test set.
pub fn subprocess_git_checkout_timeout() -> Duration {
  let limit =
    *GIT_CHECKOUT_TIMEOUT_OVERRIDE.lock().expect("git checkout timeout override is not poisoned");
  limit.unwrap_or(TEST_HOOK_GIT_WRITE_TIMEOUT)
}

/// The remote-attempt limits a test set, one per call; the last one stays. Empty keeps the hook value.
static GIT_REMOTE_TIMEOUT_OVERRIDE: Mutex<Vec<Duration>> = Mutex::new(Vec::new());

/// Holds a remote-limit override; dropping it restores the hook value, even when the test panics.
pub struct GitRemoteTimeoutOverride;

impl Drop for GitRemoteTimeoutOverride {
  fn drop(&mut self) {
    GIT_REMOTE_TIMEOUT_OVERRIDE
      .lock()
      .expect("git remote timeout override is not poisoned")
      .clear();
  }
}

/// Replaces the per-attempt remote limit until the returned guard drops. Each remote attempt takes the next entry of
/// `limits`, and every attempt after the list ends takes its last entry. So one test can cut a hung attempt early and
/// still give an attempt that must succeed a long limit.
pub fn override_git_remote_attempt_timeouts(limits: &[Duration]) -> GitRemoteTimeoutOverride {
  *GIT_REMOTE_TIMEOUT_OVERRIDE.lock().expect("git remote timeout override is not poisoned") =
    limits.to_vec();
  GitRemoteTimeoutOverride
}

/// The test-build write-class limit. A test that hangs a write on purpose sets a shorter one with
/// [`override_git_write_timeout`].
const TEST_HOOK_GIT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// The test-build remote limit. A test that hangs a remote attempt on purpose sets a shorter one with
/// [`override_git_remote_attempt_timeouts`].
const TEST_HOOK_GIT_REMOTE_TIMEOUT: Duration = Duration::from_secs(10);

/// The write-class limit: the test-build value unless a test replaced it with [`override_git_write_timeout`].
pub fn subprocess_git_write_timeout() -> Duration {
  let limit =
    *GIT_WRITE_TIMEOUT_OVERRIDE.lock().expect("git write timeout override is not poisoned");
  limit.unwrap_or(TEST_HOOK_GIT_WRITE_TIMEOUT)
}

/// The limit of the next remote attempt: the test-build value unless a test replaced it with
/// [`override_git_remote_attempt_timeouts`].
pub fn subprocess_git_remote_attempt_timeout() -> Duration {
  let mut limits =
    GIT_REMOTE_TIMEOUT_OVERRIDE.lock().expect("git remote timeout override is not poisoned");
  match limits.len() {
    0 => TEST_HOOK_GIT_REMOTE_TIMEOUT,
    1 => limits[0],
    _ => limits.remove(0),
  }
}
