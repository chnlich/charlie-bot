//! The local-compile coordination of a selected-integration run: the host-wide compile lock, the 30 GiB space gate
//! and the lock forms the script process inherits. It stands apart so the async landing runtime polls locks without
//! blocking and the slot cleanup never waits for a slot this run already holds.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context as _;
use charliebot_core::compile_queue::lock::{
  KernelFileLock, LockStep, LockWait, POLL as COMPILE_LOCK_POLL, WAIT_BOUND as COMPILE_WAIT_BOUND,
  full_compile_lock_path,
};
use charliebot_core::compile_queue::{self, FULL_COMPILE_NEED_BYTES, SPACE_POLL};
use charliebot_core::config::ConfigSection;
use charliebot_core::config_section::load_section;
use charliebot_core::remote_run_config::RemoteRunConfig;

use crate::compile_slots;

/// The compile lock a local selected integration takes, or `None` when the host configuration names build hosts. A
/// section that cannot be read fails closed as local: a compile is safer serialized than unsupervised.
pub(crate) fn local_compile_lock(home: &Path) -> Option<PathBuf> {
  let section = ConfigSection::of::<RemoteRunConfig>(&[]);
  let local = match load_section(home, &section) {
    Ok(value) => {
      value.downcast_ref::<RemoteRunConfig>().is_some_and(|remote| remote.hosts.is_empty())
    }
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", error = %error, "selected_integration_remote_run_read_failed");
      true
    }
  };
  local.then(|| full_compile_lock_path(home))
}

/// A free-space reading for one build path, injectable so a test does not depend on the host's disk.
pub(super) type FreeSpaceProbe = Arc<dyn Fn(&Path) -> io::Result<u64> + Send + Sync>;

/// The production free-space probe: the bytes an unprivileged writer can use on the path's file system.
pub(super) fn production_free_space_probe() -> FreeSpaceProbe {
  Arc::new(compile_queue::free_build_space)
}

/// Takes the full-compile lock without blocking the async runtime. The returned instant is the shared end of the
/// lock and space waits: both together are bounded by `COMPILE_WAIT_BOUND` and by the run's budget.
pub(super) async fn take_compile_lock(
  path: &Path,
  session_dir: &Path,
  sha: &str,
  deadline: Instant,
) -> anyhow::Result<Option<(KernelFileLock, Instant)>> {
  let now = Instant::now();
  let bound = COMPILE_WAIT_BOUND.min(deadline.saturating_duration_since(now));
  let wait_end = now + bound;
  let session = session_dir.file_name().and_then(|name| name.to_str()).unwrap_or("none");
  let holder =
    format!("session {session} (pid {}): selected integration {}", std::process::id(), sha);
  let mut wait = LockWait::open(path, &holder, false, bound)
    .with_context(|| format!("cannot open the full-compile lock {}", path.display()))?;
  loop {
    match wait
      .poll()
      .with_context(|| format!("cannot read the full-compile lock {}", path.display()))?
    {
      LockStep::Acquired(lock) => return Ok(Some((lock, wait_end))),
      LockStep::Busy { .. } | LockStep::Inside => return Ok(None),
      LockStep::Waiting { .. } => {
        tokio::time::sleep(COMPILE_LOCK_POLL.min(wait.remaining())).await;
      }
    }
  }
}

/// Whether the build file system has the 30 GiB a selected integration needs. A shortage first clears idle slots,
/// then polls until `deadline`; the script starts only after the space suffices.
pub(super) async fn compile_space_ready(
  pool_dir: &Path,
  tree: &Path,
  deadline: Instant,
  free_space: &FreeSpaceProbe,
) -> anyhow::Result<bool> {
  let build = compile_queue::cargo_target(tree);
  let needed = FULL_COMPILE_NEED_BYTES;
  let mut cleared = false;
  loop {
    let free = free_space(&build)
      .with_context(|| format!("cannot read the free space of {}", build.display()))?;
    if free >= needed {
      return Ok(true);
    }
    if !cleared {
      cleared = true;
      let root = pool_dir.parent().unwrap_or(pool_dir).to_path_buf();
      let probe = free_space.clone();
      let probe_build = build.clone();
      tokio::task::spawn_blocking(move || {
        let enough = || probe(&probe_build).map(|free| free >= needed);
        compile_slots::clear_idle_slots_in(&root, &probe_build, enough)
      })
      .await
      .context("the idle selected-integration cleanup panicked")??;
      continue;
    }
    if Instant::now() >= deadline {
      return Ok(false);
    }
    tokio::time::sleep(SPACE_POLL.min(deadline.saturating_duration_since(Instant::now()))).await;
  }
}

/// One lock the script inherits. The compile lock is the shared queue's `flock`; the session and slot locks are the
/// pool's file locks.
pub(super) enum InheritedLock {
  File(File),
  Compile(KernelFileLock),
}

impl InheritedLock {
  pub(super) fn fd(&self) -> RawFd {
    match self {
      InheritedLock::File(file) => file.as_raw_fd(),
      InheritedLock::Compile(lock) => lock.as_raw_fd(),
    }
  }
}
