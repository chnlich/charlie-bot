//! The session cgroup at spawn time: every agent process lands in the agents' slice, with that slice's OOM priority.
//! Each test places cgroups under a temporary delegated base, so no test moves a process into a real cgroup.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use charliebot_agents::transport::cgroup::{SessionCgroupConfig, use_fake_cgroup_hierarchy};
use charliebot_agents::transport::spawn::{
  ChildStdin, SpawnSetup, SpawnSpec, spawn_one_shot, spawn_with_setup,
};
use charliebot_core::cgroup::{AGENTS_SLICE, user_slice_dir};

const PARENT_ID: &str = "11112222-3333-4444-5555-666677778888";
const CHILD_ID: &str = "99998888-7777-6666-5555-444433332222";
const CHILD_CGROUP: &str = "charliebot-sess-99998888";

/// A delegated base with the agents' leaf slice.
fn fixture(root: &Path) -> PathBuf {
  let base = root.join("user@1001.service");
  let slice = user_slice_dir(&base, AGENTS_SLICE);
  fs::create_dir_all(&slice).unwrap();
  fs::write(slice.join("cgroup.subtree_control"), "").unwrap();
  base
}

fn cgroup_config(base: &Path) -> SessionCgroupConfig {
  SessionCgroupConfig {
    base_dir: base.to_path_buf(),
    memory_max_mb: 64,
    swap_max_mb: 0,
    tasks_max: 64,
    enable_cpu_weight: false,
    enable_io_weight: false,
  }
}

/// Empty the child session's cgroup in the agents' slice, with the `cgroup.procs` the kernel supplies to a real cgroup.
fn reset_session_cgroup_stand_in(base: &Path) -> PathBuf {
  let directory = user_slice_dir(base, AGENTS_SLICE).join(CHILD_CGROUP);
  fs::create_dir_all(&directory).unwrap();
  // The control files the kernel publishes for a cgroup, which the fake tree must carry.
  for name in [
    "cgroup.procs",
    "cgroup.threads",
    "cgroup.subtree_control",
    "memory.max",
    "memory.swap.max",
    "pids.max",
  ] {
    fs::write(directory.join(name), "").unwrap();
  }
  directory
}

/// The pid of one spawned child of the child session, with the `oom_score_adj` it runs with.
async fn spawn_child_session(config: &SessionCgroupConfig) -> (u32, String) {
  let spec = SpawnSpec::new(
    "/bin/sleep",
    vec!["5".into()],
    None,
    HashMap::new(),
    Some(CHILD_ID.to_string()),
    config.clone(),
  );
  let mut spawned =
    spawn_with_setup(&spec, None, ChildStdin::Null, SpawnSetup::ChildSideCgroup).await.unwrap();
  let pid = spawned.child.id().unwrap();
  let oom = fs::read_to_string(format!("/proc/{pid}/oom_score_adj")).unwrap().trim().to_string();
  spawned.child.kill().await.unwrap();
  spawned.child.wait().await.unwrap();
  (pid, oom)
}

#[tokio::test]
#[ignore = "integration"]
async fn spawn_lands_in_the_agents_slice_with_its_oom_priority() {
  use_fake_cgroup_hierarchy();
  let root = tempfile::tempdir().unwrap();
  let base = fixture(root.path());
  let procs = reset_session_cgroup_stand_in(&base).join("cgroup.procs");

  let (pid, oom) = spawn_child_session(&cgroup_config(&base)).await;
  let content = fs::read_to_string(&procs).unwrap();
  assert!(
    content.contains(&pid.to_string()),
    "{} must hold pid {pid}, got {content:?}",
    procs.display()
  );
  assert_eq!(oom, "500");
}

#[tokio::test]
#[ignore = "integration"]
async fn spawn_fails_with_the_slice_name_when_the_agents_slice_is_missing() {
  let root = tempfile::tempdir().unwrap();
  let base = root.path().join("user@1001.service");
  fs::create_dir_all(&base).unwrap();
  let spec = SpawnSpec::new(
    "/bin/true",
    Vec::new(),
    None,
    HashMap::new(),
    Some(PARENT_ID.to_string()),
    cgroup_config(&base),
  );

  let result = spawn_one_shot(&spec, None).await;
  assert!(
    result.is_err(),
    "a spawn whose agents slice is missing must not start without its memory guard"
  );
  let error = result.err().unwrap().to_string();
  assert!(error.contains(AGENTS_SLICE), "the error must name the missing slice, got {error}");
}
