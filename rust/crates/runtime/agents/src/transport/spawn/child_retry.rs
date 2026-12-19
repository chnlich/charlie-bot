//! The child-side retry of a spawn whose session cgroup the startup sweep removed after its creation.
//!
//! A child-side attach runs in the child before exec, so an attach to a removed cgroup fails the spawn with `ENOENT`.
//! `retry_removed_cgroup` creates the cgroup again and spawns once more. The spawn step is the caller's closure, so
//! this module names nothing from its parent. The parent-side attach recreates its cgroup in `move_process_to_cgroup`.

use std::future::Future;
use std::io::{self, ErrorKind};

use crate::transport::cgroup::SessionCgroup;

/// Run `spawn_once` into `cgroup`. When `child_side` is set and that spawn fails with `ENOENT` while the cgroup
/// directory is gone, `prepare_cgroup` creates the cgroup again and `spawn_once` runs once more. Any other outcome
/// returns as it is.
pub(super) async fn retry_removed_cgroup<T, Spawn, Fut>(
  child_side: bool,
  cgroup: Option<SessionCgroup>,
  prepare_cgroup: impl FnOnce() -> io::Result<Option<SessionCgroup>>,
  spawn_once: Spawn,
) -> io::Result<T>
where
  Spawn: Fn(Option<SessionCgroup>) -> Fut,
  Fut: Future<Output = io::Result<T>>,
{
  match spawn_once(cgroup.clone()).await {
    Err(error)
      if child_side
        && error.kind() == ErrorKind::NotFound
        && cgroup.as_ref().is_some_and(|cgroup| !cgroup.path.is_dir()) =>
    {
      spawn_once(prepare_cgroup()?).await
    }
    result => result,
  }
}

#[cfg(test)]
mod tests {
  use std::cell::Cell;
  use std::fs;

  use super::*;
  use crate::transport::cgroup::{SessionCgroupConfig, prepare_session_cgroup};

  #[tokio::test]
  async fn child_side_spawn_creates_the_session_cgroup_again_when_the_sweep_removed_it() {
    let base = tempfile::tempdir().unwrap();
    let slice = charliebot_core::cgroup::agents_slice_dir(base.path());
    fs::create_dir_all(&slice).unwrap();
    fs::write(slice.join("cgroup.subtree_control"), "").unwrap();
    let config = SessionCgroupConfig {
      base_dir: base.path().to_path_buf(),
      memory_max_mb: 64,
      swap_max_mb: 32,
      tasks_max: 0,
      enable_cpu_weight: false,
      enable_io_weight: false,
    };
    let prepare = || prepare_session_cgroup(&config, Some("abcd1234-session"));
    let cgroup = prepare().unwrap();
    let path = cgroup.as_ref().unwrap().path.clone();
    // The startup sweep removes the empty cgroup between its creation and the child's attach.
    fs::remove_dir_all(&path).unwrap();

    let attempts = Cell::new(0);
    let spawned = retry_removed_cgroup(true, cgroup, prepare, |cgroup| {
      attempts.set(attempts.get() + 1);
      // A child-side attach to a removed cgroup fails with ENOENT, as the child's write to its procs file does.
      let removed = cgroup.as_ref().is_some_and(|cgroup| !cgroup.path.is_dir());
      let result =
        if removed { Err(io::Error::from_raw_os_error(libc::ENOENT)) } else { Ok(cgroup) };
      async move { result }
    })
    .await
    .unwrap();

    assert_eq!(attempts.get(), 2);
    assert!(path.is_dir());
    assert!(spawned.is_some());
  }
}
