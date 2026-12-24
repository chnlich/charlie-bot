//! The `disk_sweep` handler on a home whose config names no `disk_sweep` section: the run succeeds and removes
//! nothing, because an unset section enables no class.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use charliebot_core::config::CONFIG_FILENAME;
use charliebot_services::test_home;
use charliebot_services::worktree_removal::WorktreeRemoval;
use charliebot_services::{FeatureContext, RuntimeHooks};
use futures_util::future::BoxFuture;
use serde_json::Map;
use tokio::runtime::Runtime;

/// The removal the sweep asks for; an empty run asks for none.
fn remove_worktree(_request: WorktreeRemoval<'_>) -> BoxFuture<'_, Option<String>> {
  Box::pin(async { None })
}

/// A feature context over `home` holding the disk-sweep package and a worktree remover.
fn features_over(home: &Path) -> Arc<FeatureContext> {
  let mut hooks = RuntimeHooks::new();
  hooks
    .install_package("features.disk_sweep", charliebot_disk_sweep::register)
    .expect("the disk-sweep package registers");
  hooks.worktree_removal(remove_worktree).expect("the worktree removal registers");
  test_home::features_over(home, Arc::new(hooks))
}

#[test]
fn a_home_with_no_disk_sweep_section_runs_the_handler_and_removes_nothing() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  fs::create_dir(&home).unwrap();
  fs::write(home.join(CONFIG_FILENAME), test_home::config_with_workspace(&home, "")).unwrap();

  // A sentinel file under the home's session store: an empty class list leaves it in place.
  let run_file = home.join("sessions/s1/data/runs/r1/agent.raw.ndjson");
  fs::create_dir_all(run_file.parent().unwrap()).unwrap();
  fs::write(&run_file, "raw\n").unwrap();

  let features = features_over(&home);
  let handler =
    features.hooks.scheduled_handler_named("disk_sweep").expect("the disk_sweep handler registers");
  let summary = Runtime::new()
    .unwrap()
    .block_on(handler(Arc::clone(&features), Map::new()))
    .expect("a home with no disk_sweep section still runs the sweep");
  assert!(run_file.exists(), "the empty class list removes nothing");
  let total = summary.lines().last().expect("the summary ends with its total line");
  assert!(total.starts_with("total\t0\t"), "{summary}");
}
