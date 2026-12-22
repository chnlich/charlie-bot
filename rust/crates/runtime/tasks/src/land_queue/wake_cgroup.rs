//! The session cgroup that a landing wake's command runs in. Every wake that a landing registers takes this path,
//! whichever process registers it: the server's landing read and a run's landing call both place the command in the
//! cgroup that the session's runs use, and create that cgroup when it does not exist. The placement comes from the
//! server configuration, not from the caller's environment, because the server's environment names no session cgroup.

use std::path::PathBuf;

use anyhow::Context as _;
use charliebot_agents::foreground::session_cgroup_dir;
use charliebot_agents::transport::cgroup::{SessionCgroupConfig, prepare_session_cgroup};

/// The session cgroup of `session_id` under `config`, created when it does not exist. A placement that cannot be made
/// is an error that names the session and its cgroup: a wake never starts outside a session cgroup.
pub(crate) fn ensure(config: &SessionCgroupConfig, session_id: &str) -> anyhow::Result<PathBuf> {
  let cgroup = session_cgroup_dir(&config.base_dir, session_id);
  let placed = prepare_session_cgroup(config, Some(session_id)).with_context(|| {
    format!("session {session_id}: cgroup {} cannot be created", cgroup.display())
  })?;
  placed.map(|placed| placed.path).ok_or_else(|| {
    anyhow::anyhow!(
      "session {session_id}: cgroup {} cannot be placed, because cgroup control is off (the session memory cap is 0) \
       or the session id is empty; nothing was started",
      cgroup.display()
    )
  })
}

/// A session cgroup placement over a fake cgroup tree under `root`: its agents slice exists and is writable.
#[cfg(test)]
pub(crate) fn test_config(root: &std::path::Path) -> SessionCgroupConfig {
  charliebot_agents::transport::cgroup::use_fake_cgroup_hierarchy();
  let base_dir = root.join("cgroup-base");
  let slice = charliebot_core::cgroup::agents_slice_dir(&base_dir);
  std::fs::create_dir_all(&slice).expect("the agents slice is created");
  std::fs::write(slice.join("cgroup.subtree_control"), "")
    .expect("the slice's control file is written");
  SessionCgroupConfig {
    base_dir,
    memory_max_mb: 64,
    swap_max_mb: 0,
    tasks_max: 0,
    enable_cpu_weight: false,
    enable_io_weight: false,
  }
}

#[cfg(test)]
mod tests {
  use charliebot_agents::foreground::session_cgroup_dir;
  use charliebot_core::cgroup::system_cgroup_base_dir;
  use charliebot_core::config::{ConfigSchema, load_config};

  use super::*;

  /// A landing called from a run and the server's landing read take their placement from the same profile
  /// configuration, and it is the base that a run's environment is given (`child_env` names
  /// `session_cgroup_dir(&system_cgroup_base_dir(), id)`), so a wake and the runs of its session share one cgroup.
  #[test]
  fn a_wake_is_placed_under_the_base_that_the_runs_of_its_session_are_given() {
    let home = tempfile::tempdir().expect("temporary directory is available");
    let config =
      load_config(home.path(), &ConfigSchema::default()).expect("the profile configuration loads");
    let placed = SessionCgroupConfig::from_config(&config);
    assert_eq!(
      session_cgroup_dir(&placed.base_dir, "task-session"),
      session_cgroup_dir(&system_cgroup_base_dir(), "task-session"),
      "a wake's session cgroup is the one the session's runs use"
    );
  }
}
